//! 被动续录只换来源时，依次传递已经冻结的输入。写入器不等旧段，最后一段只发布一次。
//! 交接通道任何一端消失即退回逐段收尾。发布日志落库后则只能由日志推进，不能再分别发布。
use super::*;
use crate::{chat_archive, cross_clip, db::SourceDelivery, postprocess};
use std::fs;
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) struct Links {
    prev: Option<oneshot::Receiver<Vec<Member>>>,
    next: Option<(String, PathBuf, oneshot::Sender<Vec<Member>>)>,
}

impl Links {
    pub(super) fn linked(&self) -> bool {
        self.prev.is_some() || self.next.is_some()
    }
    pub(super) fn detach_next(&mut self) {
        self.next = None;
    }
}

struct Member {
    row: RecordSession,
    tl: timeline::Timeline,
    chat: bool,
    result: Option<oneshot::Sender<Outcome>>,
}
enum Outcome {
    Joined,
    Pending,
}

fn plain(a: &Active) -> bool {
    a.split.max_duration.is_none()
        && a.split.max_size.is_none()
        && !a.split.on_title
        && a.title_changes.is_empty()
        && a.title_review.is_none()
        && !a.chat_create_failed
        && a.post.mode == "source"
        && !(a.danmaku.is_some() && a.auto_ass)
        && a.confirmed_media
        && a.waiting_trial.is_none()
        && a.wait.is_none()
        && a.stop_reason.is_none()
        && !a.upgrading
}
pub(super) fn link(old: &mut Active, new: &mut Active) {
    if !plain(old)
        || !plain(new)
        || old.format == new.format
        || old.qn == 0
        || old.qn != new.qn
        || old.codec.is_none()
        || old.codec != new.codec
        || old.danmaku.is_some() != new.danmaku.is_some()
        || old.recording.room_id != new.recording.room_id
        || old
            .live_started_at
            .zip(new.live_started_at)
            .is_some_and(|(a, b)| a != b)
    {
        return;
    }
    let (tx, rx) = oneshot::channel();
    old.delivery.next = Some((
        new.recording.session_id.clone(),
        PathBuf::from(&new.recording.file_path),
        tx,
    ));
    new.delivery.prev = Some(rx);
}

fn unsafe_input() -> AppError {
    AppError::User(
        crate::i18n::text(
            "无法核实共同保存的录像，已保留原始分片待恢复。",
            "Could not verify the combined recording. Original parts were kept for recovery.",
        )
        .into(),
    )
}

async fn initial(old: &Path, new: &Path) -> bool {
    let Some(tail) = segment::collect_parts(old).pop() else {
        return false;
    };
    let available = fs4::available_space(&tail).unwrap_or(0);
    let old_bytes = segment::collect_parts(old)
        .iter()
        .try_fold(0u64, |n, p| p.metadata().map(|m| n.saturating_add(m.len())));
    if old_bytes.is_err() || available < old_bytes.unwrap_or(u64::MAX).saturating_mul(4) {
        return false;
    }
    let Some(first) = segment::collect_parts(new).into_iter().next() else {
        return false;
    };
    // 只复制已经写出的有限前缀，不能把正在写入的文件传给可能长时间扫描的探测器。
    let copy = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        use std::io::Read;
        let file = fs::File::open(&first)?;
        let n = file.metadata()?.len().min(8 * 1024 * 1024) / 188 * 188;
        let mut tmp = tempfile::Builder::new()
            .suffix(".ts")
            .tempfile_in(first.parent().unwrap())?;
        if std::io::copy(&mut file.take(n), &mut tmp)? != n {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(tmp)
    })
    .await;
    let Ok(Ok(snapshot)) = copy else { return false };
    source_compat::compatible(&tail, snapshot.path()).await
}

pub(super) async fn deliver(
    db: &Arc<Db>,
    app: &AppHandle,
    a: &mut Active,
    at: i64,
    reason: &str,
    job: &crate::jobs::JobGuard,
) -> Result<bool, AppError> {
    let id = &a.recording.session_id;
    let Ok(Some(row)) = db.get_session(id) else {
        return Ok(false);
    };
    let group = row.group_id.clone().unwrap_or_else(|| id.clone());
    let notify = || {
        let _ = app.emit("recording://report-changed", &group);
    };
    let path = Path::new(&a.recording.file_path);
    if row.file_path.as_deref() != path.to_str()
        || a.timeline.has_splicing()
        || a.timeline.duration_ms() <= 0
        || a.timeline.save_snapshot(path).is_err()
        || a.waiting_trial.is_some()
    {
        return Ok(false);
    }
    let Links { prev, next } = std::mem::take(&mut a.delivery);
    let next = if let Some((key, file, tx)) = next {
        if tokio::time::timeout(Duration::from_secs(15), initial(path, &file))
            .await
            .unwrap_or(false)
            && db.wait_delivery(id, &key).is_ok()
        {
            Some(tx)
        } else {
            None
        }
    } else {
        None
    };
    let mut members = if let Some(rx) = prev {
        rx.await.unwrap_or_default()
    } else {
        vec![]
    };
    let (tx, rx) = oneshot::channel();
    members.push(Member {
        row,
        tl: a.timeline.clone(),
        chat: a.danmaku.is_some(),
        result: Some(tx),
    });
    if let Some(next) = next {
        notify();
        job.progress(
            0,
            "finalizing",
            Some(crate::i18n::text(
                "前段已落盘，停录或下次分段时一起保存",
                "Earlier part is on disk. It will be saved at the next split or stop.",
            )),
        );
        let _ = next.send(members);
        let result = rx.await;
        if !matches!(result, Ok(Outcome::Pending)) {
            if result.is_err() {
                db.end_delivery(std::slice::from_ref(id), false)?;
            }
            notify();
        }
        return match result {
            Ok(Outcome::Joined) => Ok(true),
            Ok(Outcome::Pending) => Err(unsafe_input()),
            Err(_) => Ok(false),
        };
    }
    if members.len() < 2 {
        return Ok(false);
    }
    let _permit = MERGES.acquire().await.expect("合并队列不关闭");
    let (receipt, dir) = match prepare(db, &members, at, reason).await {
        Ok(value) => value,
        Err(err) => {
            tracing::info!(%err,"无法确认同档跨来源拼接，分别保存");
            return Ok(false);
        }
    };
    let first = &receipt.ids[0];
    if db.pending_members(first).ok().as_ref() != Some(&receipt.ids)
        || crate::process::shutting_down()
    {
        return Ok(false);
    }
    let Ok(json) = serde_json::to_string(&receipt) else {
        return Ok(false);
    };
    if db.seal_delivery(first, &json).is_err() {
        return Ok(false);
    }
    let _owned = dir.keep();
    let publisher = db.clone();
    let done = tokio::task::spawn_blocking(move || publish(&publisher, &receipt))
        .await
        .unwrap_or_else(|_| Err(unsafe_input()));
    for m in &mut members {
        if let Some(sender) = m.result.take() {
            let _ = sender.send(if done.is_ok() {
                Outcome::Joined
            } else {
                Outcome::Pending
            });
        }
    }
    notify();
    done.map(|_| true)
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    version: u32,
    ids: Vec<String>,
    sources: Vec<PathBuf>,
    stage: PathBuf,
    parts: Vec<(PathBuf, PathBuf, u64)>,
    output_ms: i64,
    closed_at: i64,
    reason: String,
    chat: bool,
    replay: bool,
    removed: Vec<i64>,
    #[serde(default)]
    retained: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_counts: Option<crate::db::RetainedCounts>,
    #[serde(default)]
    video_width: Option<u32>,
    #[serde(default)]
    video_height: Option<u32>,
    hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceJoinRetention {
    Chat,
    Overlap,
    Cut,
    Unclassified,
}

fn classify_join_retention(
    outcome: cross_clip::sample::DetectOutcome,
    chat_check: cross_clip::ChatCheck,
    cut_safe: bool,
) -> Option<SourceJoinRetention> {
    match outcome {
        cross_clip::sample::DetectOutcome::NoOverlap => None,
        cross_clip::sample::DetectOutcome::Insufficient => Some(SourceJoinRetention::Overlap),
        cross_clip::sample::DetectOutcome::Confirmed { overlap_ms } if overlap_ms <= 0 => {
            Some(SourceJoinRetention::Overlap)
        }
        cross_clip::sample::DetectOutcome::Confirmed { .. } => match chat_check {
            cross_clip::ChatCheck::Protected => Some(SourceJoinRetention::Chat),
            cross_clip::ChatCheck::Unknown => Some(SourceJoinRetention::Unclassified),
            cross_clip::ChatCheck::Safe if cut_safe => None,
            cross_clip::ChatCheck::Safe => Some(SourceJoinRetention::Cut),
        },
    }
}

fn receipt_retained_counts(r: &Receipt) -> crate::db::RetainedCounts {
    match r.retained_counts {
        Some(counts) => counts.normalized(),
        None => crate::db::RetainedCounts::from_legacy(r.retained),
    }
}

fn snapshot(input: &Path, alias: &Path) -> Result<u64, AppError> {
    let m = input.symlink_metadata()?;
    if !m.is_file() {
        return Err(unsafe_input());
    }
    fs::hard_link(input, alias)?;
    Ok(m.len())
}

fn unchanged(file: &Path, alias: &Path, size: u64) -> bool {
    file.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == size)
        && same_file::is_same_file(file, alias).unwrap_or(false)
}

async fn prepare(
    db: &Db,
    members: &[Member],
    at: i64,
    reason: &str,
) -> Result<(Receipt, tempfile::TempDir), AppError> {
    let sources = members
        .iter()
        .map(|m| {
            m.row
                .file_path
                .as_ref()
                .map(PathBuf::from)
                .ok_or_else(unsafe_input)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let first = &sources[0];
    let dir = tempfile::Builder::new()
        .prefix(".omnirec-source-")
        .tempdir_in(first.parent().ok_or_else(unsafe_input)?)?;
    let nonce = uuid::Uuid::new_v4().to_string();
    db.register_workspace(
        &members[0].row.id,
        dir.path().to_str().ok_or_else(unsafe_input)?,
        &nonce,
    )?;
    fs::write(dir.path().join("owner"), nonce)?;
    let stage = dir
        .path()
        .join("delivery")
        .with_extension(first.extension().ok_or_else(unsafe_input)?);
    let mut rows = vec![];
    let mut archives = vec![];
    let mut parts = vec![];
    let mut inputs: Vec<PathBuf> = vec![];
    let mut durations = vec![];
    let mut bytes = 0u64;
    for (i, src) in sources.iter().enumerate() {
        if snapshot(src, &dir.path().join(format!("reserved-{i}")))? != 0 {
            return Err(unsafe_input());
        }
        let files = segment::try_collect_parts(src)?;
        if files.is_empty() {
            return Err(unsafe_input());
        }
        for part in files {
            let alias = dir.path().join(format!("original-{}", parts.len()));
            let len = snapshot(&part, &alias)?;
            bytes = bytes.saturating_add(len);
            parts.push((part, alias, len));
        }
        if members[i].chat && src.with_extension("jsonl").try_exists()? {
            snapshot(
                &src.with_extension("jsonl"),
                &dir.path().join(format!("chat-{i}")),
            )?;
        }
    }
    if fs4::available_space(dir.path())? < bytes.saturating_mul(4) {
        return Err(unsafe_input());
    }
    for (i, m) in members.iter().enumerate() {
        let scratch = dir.path().join(i.to_string());
        fs::create_dir(&scratch)?;
        let scan =
            internal_finalize::discover(&sources[i], &m.tl, &[], &[], m.chat, true, |_, _| {})
                .await;
        if scan.scan_incomplete
            || !scan.hits.is_empty()
            || scan.protected > 0
            || scan.protected_unverified > 0
            || scan.unsafe_count > 0
        {
            return Err(unsafe_input());
        }
        let (row, archive) =
            source_stage::stage(m.row.clone(), m.tl.clone(), m.chat, &scratch).await?;
        let path = PathBuf::from(row.file_path.as_ref().ok_or_else(unsafe_input)?);
        if let Some(prev) = inputs.last() {
            if !source_compat::compatible(prev, &path).await {
                return Err(unsafe_input());
            }
        }
        if row.duration_ms <= 0 || archive.is_some() != m.chat {
            return Err(unsafe_input());
        }
        durations.push(row.duration_ms);
        inputs.push(path);
        rows.push(row);
        archives.push(archive);
    }
    let mut ranges: Vec<_> = durations.iter().map(|&d| (0, d)).collect();
    let mut removed = vec![0; rows.len()];
    let mut retained_counts = crate::db::RetainedCounts::default();
    for i in 1..inputs.len() {
        let (old, new) = (&inputs[i - 1], &inputs[i]);
        let (a, b) = (durations[i - 1], durations[i]);
        let outcome = cross_clip::detect::detect(old, new, a, b)
            .await
            .map_err(|_| unsafe_input())?;
        let mut chat_check = cross_clip::ChatCheck::Unknown;
        let mut cut_safe = false;
        if let cross_clip::sample::DetectOutcome::Confirmed { overlap_ms: ms } = outcome {
            if ms > 0 {
                chat_check = cross_clip::check_merge_safe(&rows[i], ms, &archives[i]).await;
                if chat_check == cross_clip::ChatCheck::Safe {
                    if let Some((tail, head)) =
                        cross_clip::profile::safe_cut(old, new, a, b, ms).await
                    {
                        if a - tail - ranges[i - 1].0 < 500 || b - head < 500 {
                            return Err(unsafe_input());
                        }
                        ranges[i - 1].1 -= tail;
                        ranges[i].0 = head;
                        removed[i] = ms;
                        cut_safe = true;
                    }
                }
            }
        }
        match classify_join_retention(outcome, chat_check, cut_safe) {
            Some(SourceJoinRetention::Chat) => retained_counts.add_chat(1),
            Some(SourceJoinRetention::Overlap) => retained_counts.add_overlap(1),
            Some(SourceJoinRetention::Cut) => retained_counts.add_cut(1),
            Some(SourceJoinRetention::Unclassified) => retained_counts.add_unclassified(1),
            None => {}
        }
    }
    let expected: i64 = ranges.iter().map(|(a, b)| b - a).sum();
    if removed.iter().any(|&n| n != 0) {
        postprocess::render_clips::render(&inputs, &ranges, None, &stage, None, None).await?;
    } else {
        segment::merge_parts(&inputs, &stage)
            .await
            .map_err(AppError::Ffmpeg)?;
        postprocess::verify_merge_packets(&inputs, &stage).await?;
    }
    if postprocess::render_clips::verify(&stage, &ranges, &removed, None)
        .await?
        .is_some()
    {
        return Err(unsafe_input());
    }
    let probed = crate::post::probe_burn_source(&stage)
        .await
        .ok()
        .ok_or_else(unsafe_input)?;
    let output_ms = (probed.duration_ms > 0)
        .then_some(probed.duration_ms as i64)
        .ok_or_else(unsafe_input)?;
    let (video_width, video_height) = probed.display_size().unzip();
    if expected.abs_diff(output_ms) > 100 {
        return Err(unsafe_input());
    }
    let chat = members[0].chat;
    let out = stage.clone();
    let cuts = removed.clone();
    let (replay, hash) = tokio::task::spawn_blocking(move || -> Result<_, AppError> {
        let merged =
            chat_archive::merge::merge(&archives, &rows, &durations, &cuts, &out, output_ms)?;
        if chat {
            let archive = chat_archive::read_unregistered(&out)?;
            if !archive.summary.complete
                || archive.summary.raw
                    != archives
                        .iter()
                        .flatten()
                        .map(|a| a.summary.raw)
                        .sum::<u64>()
                || archive.summary.replay
                    != archives
                        .iter()
                        .flatten()
                        .map(|a| a.summary.replay)
                        .sum::<u64>()
            {
                return Err(unsafe_input());
            }
        }
        Ok((merged.path.is_some(), crate::fsutil::file_sha256(&out)?))
    })
    .await
    .map_err(|_| unsafe_input())??;
    if parts.iter().any(|(p, a, n)| !unchanged(p, a, *n)) {
        return Err(unsafe_input());
    }
    for ext in ["chat.map.json", "chat.raw.jsonl"] {
        if first.with_extension(ext).try_exists()? {
            return Err(unsafe_input());
        }
    }
    Ok((
        Receipt {
            version: 1,
            ids: members.iter().map(|m| m.row.id.clone()).collect(),
            sources,
            parts,
            stage,
            output_ms,
            closed_at: at,
            reason: reason.to_owned(),
            chat,
            replay,
            removed,
            retained: retained_counts.total,
            retained_counts: (!retained_counts.is_empty()).then_some(retained_counts),
            video_width,
            video_height,
            hash,
        },
        dir,
    ))
}

// 所有目标均为本次预留的空文件或尚未创建。仅在硬链接仍证明身份时撤销占位。
// 崩溃后目标若已是暂存成品的同一文件，则直接补登记，不再次拷贝或覆盖。
fn install(src: &Path, dst: &Path, reserved: Option<&Path>) -> Result<(), AppError> {
    if dst.try_exists()? {
        if unchanged(dst, src, src.metadata()?.len()) {
            return Ok(());
        }
        let prior = reserved.ok_or_else(unsafe_input)?;
        if !unchanged(dst, prior, prior.metadata()?.len()) {
            return Err(unsafe_input());
        }
        fs::remove_file(dst)?;
    }
    fs::hard_link(src, dst)?;
    Ok(())
}

fn owned_workspace(db: &Db, id: &str) -> Result<Option<PathBuf>, AppError> {
    let Some((path, nonce)) = db.delivery_workspace(id)? else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    if !path.try_exists()? {
        return Ok(None);
    }
    let first = db
        .get_session(id)?
        .and_then(|r| r.file_path)
        .ok_or_else(unsafe_input)?;
    if path.parent() != Path::new(&first).parent()
        || !path
            .file_name()
            .is_some_and(|x| x.to_string_lossy().starts_with(".omnirec-source-"))
        || !path.symlink_metadata()?.is_dir()
        || fs::read_to_string(path.join("owner"))? != nonce
    {
        return Err(unsafe_input());
    }
    Ok(Some(path))
}

fn publish(db: &Db, r: &Receipt) -> Result<(), AppError> {
    let dir = r.stage.parent().ok_or_else(unsafe_input)?;
    let output = &r.sources[0];
    let first = db.get_session(&r.ids[0])?.ok_or_else(unsafe_input)?;
    if owned_workspace(db, &r.ids[0])?.as_deref() != Some(dir)
        || first.file_path.as_deref() != output.to_str()
        || dir.parent() != output.parent()
        || !dir
            .file_name()
            .is_some_and(|v| v.to_string_lossy().starts_with(".omnirec-source-"))
        || dir.symlink_metadata()?.file_type().is_symlink()
    {
        return Err(unsafe_input());
    }
    if first.status == "recording" {
        for (i, (id, src)) in r.ids.iter().zip(&r.sources).enumerate() {
            let row = db.get_session(id)?.ok_or_else(unsafe_input)?;
            if row.status != "recording"
                || row.file_path.as_deref() != src.to_str()
                || row.file_size != 0
                || db.capture_closed_at(id)?.is_none()
                || (i > 0 && !unchanged(src, &dir.join(format!("reserved-{i}")), 0))
            {
                return Err(unsafe_input());
            }
        }
        if crate::fsutil::file_sha256(&r.stage)? != r.hash
            || r.parts.iter().any(|(p, a, n)| !unchanged(p, a, *n))
        {
            return Err(unsafe_input());
        }
        let archive = if r.chat {
            Some(chat_archive::read_unregistered(&r.stage)?)
        } else {
            None
        };
        let staged = archive.as_ref().map(|a| a.row_for(output)).transpose()?;
        for ext in ["chat.map.json", "chat.raw.jsonl", "jsonl"] {
            let src = r.stage.with_extension(ext);
            if src.try_exists()? {
                let old = dir.join("chat-0");
                install(
                    &src,
                    &output.with_extension(ext),
                    (ext == "jsonl").then_some(old.as_path()),
                )?;
            }
        }
        install(&r.stage, output, Some(&dir.join("reserved-0")))?;
        db.commit_source_delivery(&SourceDelivery {
            ids: r.ids.clone(),
            output: output.display().to_string(),
            size: r.stage.metadata()?.len() as i64,
            duration_ms: r.output_ms,
            ended_at: r.closed_at,
            reason: r.reason.clone(),
            replay: r
                .replay
                .then(|| output.with_extension("jsonl").display().to_string()),
            count: archive.as_ref().map_or(0, |a| a.summary.replay as i64),
            archive: staged,
            video_width: r.video_width,
            video_height: r.video_height,
        })?;
    } else if first.status != "finished" || !unchanged(output, &r.stage, first.file_size as u64) {
        return Err(unsafe_input());
    }
    for (file, alias, size) in &r.parts {
        if unchanged(file, alias, *size) {
            fs::remove_file(file)?
        }
    }
    for (i, src) in r.sources.iter().enumerate() {
        if unchanged(src, &dir.join(format!("reserved-{i}")), 0) {
            fs::remove_file(src)?
        }
        if r.chat {
            let original = src.with_extension("jsonl");
            let old = dir.join(format!("chat-{i}"));
            if old.try_exists()? && unchanged(&original, &old, old.metadata()?.len()) {
                fs::remove_file(original)?;
            }
            chat_tracks::cleanup(src, &r.ids[i])?;
        }
        timeline::Timeline::cleanup(src, None);
    }
    let counts = receipt_retained_counts(r);
    if let Some(message) = internal_finalize::retained_notice_message(counts) {
        let event = omnirec_ipc::TaskEvent {
            id: 0,
            task_id: format!("finalize:notice:{}:source_delivery", r.ids[0]),
            run_id: Some(format!("session:{}", r.ids[0])),
            kind: "finalize".to_string(),
            stage: "fallback".to_string(),
            state: "done".to_string(),
            percent: 100,
            message: Some(message),
            at: crate::db::now_ts(),
        };
        db.task_event_once(&event)?;
    }
    db.close_delivery_classified(&r.ids, true, counts)?;
    if let Err(err) = fs::remove_dir_all(dir) {
        tracing::warn!(%err,"共同保存完成，暂存目录未清理")
    }
    Ok(())
}

pub(crate) fn recover(db: &Db, deferred: &mut HashSet<String>) -> Result<(), AppError> {
    for (id, raw) in db.delivery_receipts()? {
        let Some(raw) = raw else {
            if !deferred.contains(&id) {
                // 未封口的暂存件不参与发布，先保留独立原件和恢复信息。
                match owned_workspace(db, &id) {
                    Ok(Some(dir)) => {
                        if let Err(err) = fs::remove_dir_all(dir) {
                            tracing::warn!(%err,"待交付暂存未清理");
                        }
                    }
                    Ok(None) => {}
                    Err(err) => tracing::warn!(%err,"暂存目录归属不明，保留现场"),
                }
                db.end_delivery(&[id], false)?;
            }
            continue;
        };
        let chain = db.pending_members(&id)?;
        let Some(r) = serde_json::from_str::<Receipt>(&raw).ok().filter(|r| {
            r.version == 1
                && r.ids.len() >= 2
                && r.ids.len() == r.sources.len()
                && r.ids[0] == id
                && r.ids == chain
        }) else {
            tracing::warn!(%id,"共同保存清单待复核，保留相关分片");
            deferred.extend(chain);
            continue;
        };
        if r.ids.iter().any(|s| deferred.contains(s)) || publish(db, &r).is_err() {
            tracing::warn!(%id,"共同保存的输入待复核，跳过逐段恢复");
            deferred.extend(r.ids);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::tests::seed_recovery_session;
    #[tokio::test]
    async fn same_tier_label_suffix_only_is_not_a_change_of_quality() {
        use crate::recorder::tests::{dummy_child, stop_test_active, test_active};
        let mut a = test_active("r1", "s1", Path::new("first.flv"), dummy_child(), "title");
        let mut b = test_active("r1", "s2", Path::new("next.ts"), dummy_child(), "title");
        for item in [&mut a, &mut b] {
            item.split.on_title = false;
            item.codec = Some(crate::platform::Codec::H264);
        }
        b.format = crate::platform::StreamFormat::Hls;
        a.recording.quality = "原画 · FLV".into();
        b.recording.quality = "原画 · HLS".into();
        a.split.on_title = true;
        link(&mut a, &mut b);
        assert!(!a.delivery.linked());
        a.split.on_title = false;
        link(&mut a, &mut b);
        assert!(a.delivery.linked() && b.delivery.linked());
        stop_test_active(&mut a).await;
        stop_test_active(&mut b).await;
    }
    #[test]
    fn never_replaces_a_foreign_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = |name: &str| dir.path().join(name);
        fs::write(p("reserved"), []).unwrap();
        fs::write(p("incoming"), b"new").unwrap();
        fs::write(p("target"), b"old").unwrap();
        assert!(install(&p("incoming"), &p("target"), Some(&p("reserved"))).is_err());
        assert_eq!(fs::read(p("target")).unwrap(), b"old");
        fs::hard_link(p("reserved"), p("file")).unwrap();
        install(&p("incoming"), &p("file"), Some(&p("reserved"))).unwrap();
        install(&p("incoming"), &p("file"), Some(&p("reserved"))).unwrap();
        assert_eq!(fs::read(p("file")).unwrap(), b"new");
    }

    #[test]
    fn classifies_source_delivery_retention_and_legacy_receipts() {
        use cross_clip::sample::DetectOutcome;
        use cross_clip::ChatCheck;
        assert_eq!(
            classify_join_retention(DetectOutcome::NoOverlap, ChatCheck::Safe, true),
            None
        );
        assert_eq!(
            classify_join_retention(DetectOutcome::Insufficient, ChatCheck::Safe, true),
            Some(SourceJoinRetention::Overlap)
        );
        assert_eq!(
            classify_join_retention(
                DetectOutcome::Confirmed { overlap_ms: 0 },
                ChatCheck::Safe,
                true
            ),
            Some(SourceJoinRetention::Overlap)
        );
        assert_eq!(
            classify_join_retention(
                DetectOutcome::Confirmed { overlap_ms: 1500 },
                ChatCheck::Protected,
                true
            ),
            Some(SourceJoinRetention::Chat)
        );
        assert_eq!(
            classify_join_retention(
                DetectOutcome::Confirmed { overlap_ms: 1500 },
                ChatCheck::Unknown,
                true
            ),
            Some(SourceJoinRetention::Unclassified)
        );
        assert_eq!(
            classify_join_retention(
                DetectOutcome::Confirmed { overlap_ms: 1500 },
                ChatCheck::Safe,
                false
            ),
            Some(SourceJoinRetention::Cut)
        );
        assert_eq!(
            classify_join_retention(
                DetectOutcome::Confirmed { overlap_ms: 1500 },
                ChatCheck::Safe,
                true
            ),
            None
        );

        let base = Receipt {
            version: 1,
            ids: vec!["s1".into(), "s2".into()],
            sources: vec![],
            stage: PathBuf::new(),
            parts: vec![],
            output_ms: 1000,
            closed_at: 1,
            reason: "stopped".into(),
            chat: true,
            replay: true,
            removed: vec![0, 0],
            retained: 2,
            retained_counts: None,
            video_width: None,
            video_height: None,
            hash: String::new(),
        };
        assert_eq!(
            receipt_retained_counts(&base),
            crate::db::RetainedCounts::from_legacy(2)
        );
        let classified = Receipt {
            retained_counts: Some(crate::db::RetainedCounts::from_parts(1, 1, 0, 0)),
            ..base
        };
        assert_eq!(
            receipt_retained_counts(&classified),
            crate::db::RetainedCounts::from_parts(1, 1, 0, 0)
        );
    }

    #[tokio::test]
    #[ignore = "uses ffmpeg and ffprobe"]
    async fn source_change_commit_restart_and_chat() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        let first = tmp.path().join("a.flv");
        seed_recovery_session(&db, &first);
        let mut members = vec![];
        for i in 0..3 {
            let id = format!("s{}", i + 1);
            let src = tmp.path().join(["a.flv", "b.ts", "c.flv"][i]);
            fs::write(&src, []).unwrap();
            if i > 0 {
                let mut row = db.get_session("s1").unwrap().unwrap();
                row.id = id.clone();
                row.file_path = Some(src.display().to_string());
                row.started_at += 10 * i as i64;
                row.group_id = Some("s1".into());
                row.clip_index = i as i64;
                db.create_session(&row).unwrap();
                db.set_session_group(&id, "s1", i as i64, Some("quality_upgrade"))
                    .unwrap();
                let previous = format!("s{i}");
                db.mark_handover(&previous, &id).unwrap();
                db.wait_delivery(&previous, &id).unwrap();
            }
            db.mark_capture_closed("r1", &id, 110 + i as i64 * 10)
                .unwrap();
            let part = segment::part_name(&src, 0);
            let video = format!(
                "testsrc2=size=640x360:rate=25,trim=start={}:duration=8,setpts=PTS-STARTPTS",
                i * 8
            );
            let audio = format!(
                "sine=frequency={}:sample_rate=48000:duration=8",
                440 + i * 50
            );
            let generated = std::process::Command::new(crate::ffmpeg::binary())
                .args([
                    "-v", "error", "-nostdin", "-f", "lavfi", "-i", &video, "-f", "lavfi", "-i",
                    &audio, "-c:v", "libx264", "-threads", "2", "-preset", "veryfast", "-g", "50",
                    "-c:a", "aac", "-ac", "2", "-f", "mpegts", &part,
                ])
                .status()
                .unwrap();
            assert!(generated.success());
            let mut tl = timeline::Timeline::default();
            let t = 1_700_000_000_000 + i as i64 * 10_000;
            tl.set_session(&id);
            tl.update(
                &src,
                t,
                0,
                &timeline::Progress::fixed_at(8000, None, t, t + 8000),
            );
            tl.note_part(0);
            tl.save_snapshot(&src).unwrap();
            let message = serde_json::json!({"rid":format!("rx-{id}"),"rx":t+3000,"t":3000,"text":"同文","uid":i+1,"kind":"chat"});
            fs::write(src.with_extension("jsonl"), format!("{message}\n")).unwrap();
            chat_tracks::freeze(&src, &id, &tl, 1, 0, 0, Default::default()).unwrap();
            members.push(Member {
                row: db.get_session(&id).unwrap().unwrap(),
                tl,
                chat: true,
                result: None,
            });
        }
        assert!(initial(&first, &tmp.path().join("b.ts")).await);
        let (receipt, dir) = prepare(&db, &members, 130, "stopped").await.unwrap();
        db.seal_delivery("s1", &serde_json::to_string(&receipt).unwrap())
            .unwrap();
        let _ = dir.keep();
        db.exec_batch_for_test("CREATE TRIGGER abort_delivery BEFORE UPDATE OF status ON record_session BEGIN SELECT RAISE(ABORT,'test'); END").unwrap();
        assert!(publish(&db, &receipt).is_err());
        assert!(first.metadata().unwrap().len() > 0);
        assert_eq!(db.get_session("s1").unwrap().unwrap().status, "recording");
        db.exec_batch_for_test("DROP TRIGGER abort_delivery")
            .unwrap();
        let mut deferred = HashSet::new();
        recover(&db, &mut deferred).unwrap();
        assert!(deferred.is_empty());
        recover(&db, &mut deferred).unwrap();
        let rows = db.group_sessions("s1").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].duration_ms.abs_diff(24000) < 300);
        assert_eq!(rows[0].status, "finished");
        assert_eq!(db.delivery_receipts().unwrap().len(), 0);
        assert_eq!(
            chat_archive::locate(&db, &rows[0])
                .unwrap()
                .unwrap()
                .summary
                .raw,
            3
        );
        assert!(std::process::Command::new(crate::ffmpeg::binary())
            .args(["-nostdin", "-v", "error", "-xerror", "-i"])
            .arg(&first)
            .args(["-f", "null", "-"])
            .status()
            .unwrap()
            .success());
    }
}
