//! 298：只接收新任务明确登记的交接，整场结束与各段就绪的先后顺序不限。
//! 后台只允许无损合并。确认转码仍需通过录像页和任务中心的手动命令。
use super::{
    finish_merge_registration, is_merge_cancel_error, merge_lock_key, merge_plan,
    merge_publication, run_merge_inner, selected_clips, AppError, AppHandle, AppState, Emitter,
    MergeRequest, Path, State,
};
use crate::{
    cross_clip::Preview,
    db::{auto_merge::AutoMergeRow, Db},
    i18n::text,
};
use tauri::Manager;

pub(super) const CHANGED: &str = "auto-merge://changed";

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Item {
    group_id: String,
    title: String,
    room_id: String,
    platform: Option<String>,
    session_ids: Vec<String>,
    state: String,
    message: Option<String>,
    output_width: Option<u32>,
    output_height: Option<u32>,
    mixed_dimensions: Option<bool>,
}

/// 仅从全部输入段已确认持久化的实际分辨率推导输出规格；任一段未知则返回全 None，绝不猜测。
fn output_specs_for_sessions(
    sessions: &[omnirec_ipc::RecordSession],
) -> (Option<u32>, Option<u32>, Option<bool>) {
    if sessions.is_empty() {
        return (None, None, None);
    }
    let mut sizes = Vec::with_capacity(sessions.len());
    for session in sessions {
        let Some((w, h)) = session
            .video_width
            .zip(session.video_height)
            .filter(|&(w, h)| w > 0 && h > 0)
        else {
            return (None, None, None);
        };
        sizes.push((w, h));
    }
    let mixed = sizes.windows(2).any(|w| w[0] != w[1]);
    let largest = sizes
        .iter()
        .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
        .copied()
        .expect("sessions non-empty");
    (
        Some(largest.0.next_multiple_of(2)),
        Some(largest.1.next_multiple_of(2)),
        Some(mixed),
    )
}

#[tauri::command]
pub(crate) async fn auto_merge_items(state: State<'_, AppState>) -> Result<Vec<Item>, AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || collect_auto_merge_items(&db))
        .await
        .map_err(|err| AppError::Internal(err.to_string()))?
}

fn collect_auto_merge_items(db: &Db) -> Result<Vec<Item>, AppError> {
    let rows: Vec<AutoMergeRow> = db
        .auto_rows()?
        .into_iter()
        .filter(|row| matches!(row.state.as_str(), "confirm" | "failed"))
        .collect();
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut wanted: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for row in &rows {
        for id in std::iter::once(&row.group_id).chain(row.ids.iter()) {
            if seen.insert(id.clone()) {
                wanted.push(id.clone());
            }
        }
    }
    let sessions = db.sessions_by_ids(&wanted)?;
    let roots: Vec<(AutoMergeRow, omnirec_ipc::RecordSession)> = rows
        .into_iter()
        .filter_map(|row| {
            let root = sessions.get(&row.group_id).cloned()?;
            Some((row, root))
        })
        .collect();
    let mut room_ids: Vec<String> = Vec::new();
    let mut seen_rooms: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, root) in &roots {
        if seen_rooms.insert(root.room_id.clone()) {
            room_ids.push(root.room_id.clone());
        }
    }
    let platforms = db.room_platforms_by_ids(&room_ids)?;
    let mut items = Vec::with_capacity(roots.len());
    for (row, root) in roots {
        let mut members = Vec::with_capacity(row.ids.len());
        let mut complete = true;
        for id in &row.ids {
            match sessions.get(id) {
                Some(session) => members.push(session.clone()),
                None => {
                    complete = false;
                    break;
                }
            }
        }
        let (output_width, output_height, mixed_dimensions) = if complete {
            output_specs_for_sessions(&members)
        } else {
            (None, None, None)
        };
        let title = root
            .file_path
            .as_deref()
            .and_then(|s| Path::new(s).file_stem())
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.room_id.clone());
        items.push(Item {
            group_id: row.group_id,
            platform: platforms.get(&root.room_id).cloned(),
            room_id: root.room_id,
            title,
            session_ids: row.ids,
            state: row.state,
            message: row.message,
            output_width,
            output_height,
            mixed_dimensions,
        });
    }
    Ok(items)
}

#[tauri::command]
pub(crate) async fn auto_merge_dismiss(
    app: AppHandle,
    state: State<'_, AppState>,
    group_id: String,
) -> Result<(), AppError> {
    let db = state.db.clone();
    let changed = tauri::async_runtime::spawn_blocking(move || -> Result<bool, AppError> {
        for from in ["confirm", "failed"] {
            if db.auto_transition(&group_id, from, "ignored", None, None)? {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))??;
    if changed {
        let _ = app.emit(CHANGED, ());
    }
    Ok(())
}

fn changed() -> AppError {
    AppError::User(
        text(
            "合并条件已变化，请重新查看方案",
            "Merge conditions changed. Review the preview again.",
        )
        .into(),
    )
}

pub(super) fn authorize(preview: &Preview, expected: &str) -> Result<(), AppError> {
    if preview.transcode || preview.token != expected {
        return Err(changed());
    }
    Ok(())
}

pub(super) fn claim(db: &Db, group: &str, version: &str) -> Result<(), AppError> {
    if !crate::settings::load(db).auto_merge_quality
        || !db.auto_eligible(group)?
        || !db.auto_transition(group, "waiting", "running", None, Some(version))?
    {
        return Err(changed());
    }
    Ok(())
}

// 同时只进行一场后台合并。后续任务在前一场发布之后重新检查实际可用空间。
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn schedule(app: &AppHandle, session: Option<String>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // 启动恢复可能早于 AppState 注册完成。
        while app.try_state::<AppState>().is_none() {
            if crate::process::shutting_down() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let state = app.state::<AppState>();
        let _serial = SERIAL.lock().await;
        let Ok(_admission) = state.admit_media_command().await else {
            return;
        };
        let rows = match state.db.auto_rows() {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(%err,"无法读取自动合并安排");
                return;
            }
        };
        for row in rows {
            if crate::process::shutting_down() {
                break;
            }
            if session.as_ref().is_some_and(|id| !row.ids.contains(id)) {
                continue;
            }
            let result = match row.state.as_str() {
                "running" if session.is_none() => recover(&state, &row).await,
                "waiting" => process(&app, &state, &row).await,
                _ => continue,
            };
            if let Err(err) = result {
                let msg = err.localized_message();
                tracing::warn!(group=%row.group_id,%err,"自动合并未完成");
                let to = if is_merge_cancel_error(&err) {
                    "ignored"
                } else {
                    "failed"
                };
                for from in ["running", "waiting"] {
                    if state
                        .db
                        .auto_transition(&row.group_id, from, to, Some(&msg), None)
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            }
            let _ = app.emit(CHANGED, ());
        }
    });
}

async fn process(app: &AppHandle, state: &AppState, row: &AutoMergeRow) -> Result<(), AppError> {
    let db = &state.db;
    let group = &row.group_id;
    let settings = crate::settings::load(db);
    if !settings.auto_merge_quality {
        return db.auto_disable();
    }
    if !db.auto_eligible(group)? {
        // 旧段可能还在转封装或登记。下一次收尾完成事件再检查，绝不合并部分分段。
        let rows = db.group_sessions(group)?;
        if rows.iter().any(|r| {
            r.status == "recording"
                || matches!(
                    r.post_state.as_str(),
                    "sealed" | "posting" | "validating" | "committing" | "recording"
                )
        }) || db.pending_finalize_groups()?.contains(group)
        {
            return Ok(());
        }
        return Err(AppError::User(
            text(
                "部分分段缺失、收尾失败或交接记录不完整，自动合并已跳过",
                "Some clips or handover records are incomplete. Automatic merge skipped.",
            )
            .into(),
        ));
    }
    let (sessions, _media) = selected_clips(state, row.ids.clone())?;
    let plan = merge_plan(sessions);
    if !plan.missing.is_empty() {
        return Err(super::missing_files_error(&plan.missing));
    }
    let preview = crate::cross_clip::prepare(db, &plan.rows, &plan.files)
        .await?
        .preview;
    if preview.transcode {
        db.auto_transition(group, "waiting", "confirm", None, Some(&preview.token))?;
        return Ok(());
    }
    let parent = plan.output_dir.as_deref().ok_or_else(changed)?;
    let free = fs4::available_space(parent)?;
    let used = if settings.max_total_gb > 0 {
        library_bytes(db)?
    } else {
        0
    };
    check_space(&preview, free, used, settings.max_total_gb)?;
    let res = run_merge_inner(
        db,
        &state.jobs,
        Path::new(&state.info.data_dir),
        plan.rows,
        Some(app),
        None,
        MergeRequest::Automatic {
            group: group.clone(),
            version: preview.token,
        },
    )
    .await;
    if let Err(err) = res {
        // 最终文件在预检后变更时，不能把预检当作允许重新编码的依据。
        if matches!(err, AppError::User(_)) && db.auto_eligible(group)? {
            let refreshed = merge_plan(db.group_sessions(group)?);
            if let Ok(edit) =
                crate::cross_clip::prepare(db, &refreshed.rows, &refreshed.files).await
            {
                if edit.preview.transcode
                    && db.auto_transition(
                        group,
                        "running",
                        "confirm",
                        None,
                        Some(&edit.preview.token),
                    )?
                {
                    return Ok(());
                }
            }
        }
        return Err(err);
    }
    Ok(())
}

fn library_bytes(db: &Db) -> Result<u64, AppError> {
    Ok(db
        .retention_rows()?
        .into_iter()
        .fold(0u64, |total, r| total.saturating_add(r.size.max(0) as u64)))
}

fn check_space(preview: &Preview, free: u64, used: u64, limit_gb: u32) -> Result<(), AppError> {
    let size = preview.input_bytes.saturating_add(preview.archive_bytes);
    if size == 0 || size == u64::MAX || preview.space.required_bytes == 0 {
        return Err(AppError::User(
            text(
                "临时空间不足，已保留原片",
                "Insufficient temporary space. Originals kept.",
            )
            .into(),
        ));
    }
    crate::cross_clip::space::check(Some(free), preview.space.required_bytes)?;
    check_capacity(size, used, limit_gb)
}

// 文件已在同一卷暂存，发布只需预留登记空间。容量按实际视频及附属文件复算。
pub(super) fn before_publish(db: &Db, parent: &Path, size: u64) -> Result<(), AppError> {
    let limit = crate::settings::load(db).max_total_gb;
    if fs4::available_space(parent)? < 64 * 1024 * 1024 {
        return Err(AppError::User(
            text(
                "磁盘空间不足，已保留原片",
                "Insufficient disk space. Originals kept.",
            )
            .into(),
        ));
    }
    if limit != 0 {
        check_capacity(size, library_bytes(db)?, limit)?;
    }
    Ok(())
}

fn check_capacity(size: u64, used: u64, limit_gb: u32) -> Result<(), AppError> {
    if limit_gb != 0 && used.saturating_add(size) > u64::from(limit_gb) * 1024 * 1024 * 1024 {
        return Err(AppError::User(
            text(
                "合并后可能超过媒体库容量限制，已保留原片",
                "A merged copy could exceed the library limit. Originals kept.",
            )
            .into(),
        ));
    }
    Ok(())
}

// 只补登记已有完整成片，绝不在重启时重新运行 FFmpeg。
async fn recover(state: &AppState, row: &AutoMergeRow) -> Result<(), AppError> {
    let interrupted = || {
        AppError::User(
            text(
                "自动合并中断，原片已保留。可以手动重试",
                "Automatic merge interrupted. Originals kept. Retry manually.",
            )
            .into(),
        )
    };
    let key = merge_lock_key(&row.ids.iter().map(String::as_str).collect::<Vec<_>>())?;
    let dir = Path::new(&state.info.data_dir).join("pending-merges");
    let receipt = dir.join(format!("{key}.json"));
    if !receipt.is_file() {
        return Err(interrupted());
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(dir.join(format!("{key}.lock")))?;
    lock.try_lock().map_err(|_| interrupted())?;
    let (sessions, _media) = selected_clips(state, row.ids.clone())?;
    let plan = merge_plan(sessions);
    let parent = plan.output_dir.as_deref().ok_or_else(interrupted)?;
    let pending = match merge_publication::load(&receipt)? {
        merge_publication::Journal::Ready(pending) => *pending,
        merge_publication::Journal::Encoding { work } => {
            let path = merge_publication::work_dir(parent, &work)?;
            merge_publication::staged_checkpoint(&path)?
                .filter(|p| p.session.id == work)
                .ok_or_else(interrupted)?
        }
    };
    if !pending.edit.as_ref().is_some_and(|edit| {
        edit.ids == row.ids && row.token.as_deref() == Some(edit.token.as_str())
    }) || merge_publication::resume(parent, &pending)? != merge_publication::Resume::Publish
    {
        return Err(interrupted());
    }
    let _ = finish_merge_registration(&state.db, &receipt, parent, pending).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Preview {
        Preview {
            token: "current".into(),
            transcode: false,
            width: 1920,
            height: 1080,
            mixed_dimensions: false,
            removed_ms: 0,
            retained: 0,
            removed_joins: 0,
            retained_chat: 0,
            retained_overlap: 0,
            retained_cut: 0,
            duration_ms: 30000,
            input_bytes: 500_000_000,
            archive_bytes: 10_000_000,
            space: crate::cross_clip::space::Space {
                required_bytes: 637_108_864,
                ..Default::default()
            },
            legacy_clips: 0,
        }
    }

    #[test]
    fn automatic_preflight_never_authorizes_transcoding_or_stale_input() {
        let mut p = example();
        assert!(authorize(&p, "current").is_ok());
        assert!(authorize(&p, "older").is_err());
        p.transcode = true;
        assert!(authorize(&p, "current").is_err());
    }

    #[test]
    fn respect_free_space_and_shared_library_capacity_including_chat() {
        let mut p = example();
        assert!(check_space(&p, 2_000_000_000, 569_000_000, 1).is_err());
        assert!(check_space(&p, 2_000_000_000, 569_000_000, 0).is_ok());
        assert!(check_space(&p, 2_000_000_000, 560_000_000, 1).is_ok());
        assert!(check_space(&p, p.space.required_bytes - 1, 0, 0).is_err());
        assert!(check_space(&p, p.space.required_bytes, 0, 0).is_ok());
        p.space.required_bytes = 1_187_108_864;
        assert!(check_space(&p, 1_050_000_000, 0, 0).is_err());
        p.input_bytes = u64::MAX;
        assert!(check_space(&p, 2_000_000_000, 0, 0).is_err());
    }

    #[test]
    fn auto_merge_output_specs_require_all_persisted_dimensions() {
        let make = |id: &str, size: Option<(u32, u32)>| omnirec_ipc::RecordSession {
            id: id.into(),
            room_id: "r".into(),
            started_at: 1,
            ended_at: Some(2),
            status: "finished".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: Some("stopped".into()),
            file_path: None,
            file_size: 10,
            duration_ms: 1000,
            quality: None,
            video_width: size.map(|(w, _)| w),
            video_height: size.map(|(_, h)| h),
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: None,
            error: None,
            danmaku_path: None,
            danmaku_count: 0,
            source_path: None,
            post_mode: "source".into(),
            post_state: "done".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        };
        assert_eq!(
            output_specs_for_sessions(&[
                make("a", Some((1280, 720))),
                make("b", Some((1280, 720)))
            ]),
            (Some(1280), Some(720), Some(false))
        );
        assert_eq!(
            output_specs_for_sessions(&[
                make("a", Some((720, 1270))),
                make("b", Some((1087, 1919)))
            ]),
            (Some(1088), Some(1920), Some(true))
        );
        assert_eq!(
            output_specs_for_sessions(&[make("a", Some((1920, 1080))), make("b", None)]),
            (None, None, None)
        );
    }

    #[test]
    fn batched_pending_items_keep_order_metadata_and_specs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("auto-merge-items.db")).unwrap();
        db.init_auto_merge().unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r1','bilibili','1','https://live.bilibili.com/1','主播','标题',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_path,file_size,duration_ms,video_width,video_height,post_mode,post_state)
             VALUES ('g1','r1',1,2,'finished','/tmp/clip-a.mp4',100,1000,1280,720,'source','done'),
                    ('g2','r1',3,4,'finished','/tmp/clip-b.mp4',100,1000,1280,720,'source','done');
             INSERT INTO auto_merge(group_id,state,quality_changed,blocked,message,token,created_at,updated_at)
             VALUES ('g1','confirm',1,0,'等待确认','tok',1,1),
                    ('ignore-me','ignored',1,0,NULL,NULL,2,2);
             INSERT INTO auto_merge_member(session_id,group_id,ordinal)
             VALUES ('g1','g1',0),('g2','g1',1);",
        )
        .unwrap();
        let items = collect_auto_merge_items(&db).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].group_id, "g1");
        assert_eq!(items[0].title, "clip-a");
        assert_eq!(items[0].platform.as_deref(), Some("bilibili"));
        assert_eq!(
            items[0].session_ids,
            vec!["g1".to_string(), "g2".to_string()]
        );
        assert_eq!(items[0].state, "confirm");
        assert_eq!(items[0].message.as_deref(), Some("等待确认"));
        assert_eq!(
            (
                items[0].output_width,
                items[0].output_height,
                items[0].mixed_dimensions
            ),
            (Some(1280), Some(720), Some(false))
        );
    }
}
