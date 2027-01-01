use std::path::{Path, PathBuf};
use std::time::Instant;

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use omnirec_ipc::{
    ActiveTask, AddRoomResult, AppInfo, BurnOptions, BurnPreflight, CredentialInfo, DanmakuMessage,
    DanmakuProfile, DouyinFollow, DouyinFollowingPage, DouyinPoolAddResult, DouyuFollowingPage,
    FfmpegStatus, FilenamePreview, FollowingPage, HuyaFollowingPage, ImportFailure,
    ImportRoomInput, LineInfo, LiveStatus, LogStatus, MediaFile, MediaItem, MediaPage,
    MonitorStatus, Playback, PostResult, QrPoll, QrTicket, QualityInfo, RecordSession,
    RecordingUsage, RefreshStatus, RemovedRoom, RoomRecord, RoomView, SessionSummary, Settings,
    StreamOptions, TaskCenter, TaskEventSearch, TrashInfo, UninstallPreview, UninstallResult,
    UpdateCheckResult, UpdateDownloadResult, ViewCodecSupport, ViewSlotInfo,
};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_notification::NotificationExt;

use crate::db::{now_ts, MediaFilter};
use crate::error::AppError;
use crate::monitor::room_ref;
use crate::platform::{resolve_input, RoomInfo, RoomRef};
use crate::postprocess;
use crate::recorder::EVENT_ROOMS_CHANGED;
use crate::state::AppState;
#[cfg(debug_assertions)]
use crate::stream::demo;
#[cfg(debug_assertions)]
use omnirec_ipc::StreamDescriptor;

pub(crate) mod auto_merge;
mod title_rules;

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> Result<AppInfo, AppError> {
    let mut info = state.info.clone();
    info.ffmpeg_path = tokio::task::spawn_blocking(crate::ffmpeg::path_string)
        .await
        .map_err(|err| AppError::Internal(err.to_string()))?;
    Ok(info)
}

/// 在系统文件管理器中打开应用数据目录（含数据库与凭据配置）。
#[tauri::command]
pub fn app_open_data_dir(state: State<'_, AppState>) -> Result<(), AppError> {
    let dir = std::path::PathBuf::from(&state.info.data_dir);
    std::fs::create_dir_all(&dir)
        .map_err(|err| open_directory_error("数据目录", "data directory", err))?;
    open_directory(&dir, "数据目录", "data directory")
}

#[tauri::command]
pub async fn app_check_update(
    state: State<'_, AppState>,
    route: String,
) -> Result<UpdateCheckResult, AppError> {
    Ok(crate::updater::check_for_updates(&state, &route).await)
}

#[tauri::command]
pub async fn app_download_update(
    app: AppHandle,
    state: State<'_, AppState>,
    version: String,
    route: String,
) -> Result<UpdateDownloadResult, AppError> {
    crate::updater::download(&app, &state, &version, &route)
        .await
        .map_err(crate::updater::user_error)
}

#[tauri::command]
pub fn app_cached_update(state: State<'_, AppState>) -> Option<UpdateCheckResult> {
    crate::updater::cached(&state)
}

#[tauri::command]
pub fn app_discard_update(state: State<'_, AppState>) -> Result<(), AppError> {
    crate::updater::discard(&state).map_err(crate::updater::user_error)
}

#[tauri::command]
pub fn app_cancel_update() {
    crate::updater::cancel();
}

#[tauri::command]
pub async fn app_install_update(app: AppHandle, ticket: String) -> Result<(), AppError> {
    crate::updater::apply(&app, &ticket)
        .await
        .map_err(crate::updater::user_error)
}

#[tauri::command]
pub async fn app_update_ready(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, AppError> {
    crate::updater::app_ready(&app, &state)
        .await
        .map_err(crate::updater::user_error)
}

/// macOS 卸载与数据清理预检（只读扫描缓存、日志、配置档案字节数与当前活跃任务）。
#[tauri::command]
pub async fn app_uninstall_preview(
    state: State<'_, AppState>,
) -> Result<UninstallPreview, AppError> {
    crate::uninstall_mac::preview(&state)
}

/// 执行 macOS 卸载前的数据清理，并可选在访达中定位 `OmniRec.app`。
#[tauri::command]
pub async fn app_uninstall_execute(
    app: AppHandle,
    state: State<'_, AppState>,
    purge_data: bool,
    reveal_app: bool,
) -> Result<UninstallResult, AppError> {
    crate::uninstall_mac::execute(&app, &state, purge_data, reveal_app).await
}

/// 当前实际使用的 ffmpeg：手动配置、PATH、候选目录或缺失。
#[tauri::command]
pub async fn ffmpeg_status() -> Result<FfmpegStatus, AppError> {
    tokio::task::spawn_blocking(crate::ffmpeg::status)
        .await
        .map_err(|err| AppError::Internal(err.to_string()))
}

/// 生成（或复用）演示流并注册到本地回环服务，返回可直接交给 hls.js 的地址。
#[cfg(debug_assertions)]
#[tauri::command]
pub async fn demo_stream(state: State<'_, AppState>) -> Result<StreamDescriptor, AppError> {
    let mut guard = state.demo.lock().await;
    let dir = demo::ensure_demo(&state.cache_root).await?;
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }

    state.server.register("demo", dir);

    let descriptor = StreamDescriptor {
        url: state.server.playlist_url("demo"),
        session_id: "demo".into(),
        kind: "demo".into(),
        quality: "720p".into(),
        format: "hls-fmp4".into(),
    };
    *guard = Some(descriptor.clone());
    Ok(descriptor)
}

#[tauri::command]
pub async fn rooms_list(state: State<'_, AppState>) -> Result<Vec<RoomView>, AppError> {
    let db = state.db.clone();
    let recorder = state.recorder.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let rooms = db.list_rooms()?;
        Ok(rooms
            .into_iter()
            .map(|room| recorder.view_for_room(room))
            .collect())
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

#[tauri::command]
pub async fn room_aux_counts(state: State<'_, AppState>) -> Result<(i64, i64), AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || db.room_aux_counts())
        .await
        .map_err(|err| AppError::Internal(err.to_string()))?
}

/// 已移除的直播间：房间信息 + 剩余录像汇总，供监控页底部入口找回。
#[tauri::command]
pub async fn removed_rooms(state: State<'_, AppState>) -> Result<Vec<RemovedRoom>, AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || db.list_removed_rooms())
        .await
        .map_err(|err| AppError::Internal(err.to_string()))?
}

/// 配置/暂停/身份边界到来时清掉该房间的检查统计与排期快照，避免展示旧状态或旧路径。
fn forget_monitor_progress(state: &AppState, room_id: &str) {
    state.monitor_stats.forget_room(room_id);
    if let Ok(mut statuses) = state.monitor_status.lock() {
        statuses.remove(room_id);
    }
    crate::monitor::note_room_snapshot_changed_for(room_id);
}

/// 恢复一个已移除的直播间；下一次监控轮询会立刻刷新它。
#[tauri::command]
pub async fn room_restore(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<RoomView, AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, "恢复房间");
    state.db.restore_room(&id)?;
    // 恢复视作新身份：清掉旧证据与代次，旧回包/旧任务不得接续；旧在播快照不触发自动开录。
    crate::monitor::bump_room_epoch(&id);
    crate::monitor::forget_room_evidence(&id);
    forget_monitor_progress(&state, &id);
    let room = state
        .db
        .get_room(&id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    state.broker.invalidate(&room_ref(&room));
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    Ok(state.recorder.view_for_room(room))
}

#[tauri::command]
pub async fn monitor_status(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<Option<MonitorStatus>, AppError> {
    Ok(state
        .monitor_status
        .lock()
        .map_err(|_| AppError::Internal("监控状态锁被污染".into()))?
        .get(&room_id)
        .cloned())
}

/// 把短号/别名归一成平台稳定 ID，避免同一场直播被录两遍。
fn canonical_reference(reference: &RoomRef, info: &RoomInfo) -> RoomRef {
    let Some(stable) = info
        .stable_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return reference.clone();
    };
    if stable == reference.room_key {
        return reference.clone();
    }
    let canonical_url = match reference.platform.as_str() {
        "bilibili" => format!("https://live.bilibili.com/{stable}"),
        // 斗鱼别名同样归一到数字房间号，后续导入数字 room_id 才能命中同一行。
        "douyu" => format!("https://www.douyu.com/{stable}"),
        "soop" => format!("https://play.sooplive.com/{stable}"),
        // 虎牙别名同样归一到数字房号，手动添加 lpl 与 660000 只保留一行。
        "huya" => format!("https://www.huya.com/{stable}"),
        "douyin" => format!("https://live.douyin.com/{stable}"),
        _ => reference.canonical_url.clone(),
    };
    RoomRef {
        platform: reference.platform.clone(),
        room_key: stable.to_string(),
        canonical_url,
        input: reference.input.clone(),
    }
}

/// 添加/恢复/导入房间时是否满足立即自动开录的用户意图与已知标题规则。
fn room_auto_start_on_add(room: &RoomRecord, trusted_title: Option<&str>) -> bool {
    room.is_live
        && room.auto_record
        && !room.monitor_paused
        && title_rules::title_gate_allows_start(room, trusted_title)
}

/// 新建或软删重加都算新身份：先清掉旧刷新/旧任务/旧离线证据，再登记本次新鲜房态响应，
/// 让 start_checked 能取到本场真实标题与开播时间来源；旧观测不得污染重加。
fn register_fresh_room_observation(room: &RoomRecord, info: &crate::platform::RoomInfo) -> bool {
    // 先使旧缓存快照失效，再推进身份代次，避免旧缓存行配新 epoch。
    crate::monitor::note_room_snapshot_changed_for(&room.id);
    crate::monitor::bump_room_epoch(&room.id);
    crate::monitor::forget_room_evidence(&room.id);
    crate::monitor::evidence::observe(room, info) != crate::monitor::evidence::Verdict::Stale
}

/// 抖音开播时间来源只接受平台明确标为 start_time 的本次响应；create_time/未知不算。
fn import_douyin_start_source(value: Option<&str>) -> Option<&'static str> {
    match value.map(str::trim) {
        Some(crate::platform::douyin::START_SOURCE_START) => {
            Some(crate::platform::douyin::START_SOURCE_START)
        }
        Some(crate::platform::douyin::START_SOURCE_CREATE) => {
            Some(crate::platform::douyin::START_SOURCE_CREATE)
        }
        _ => None,
    }
}

/// 已确认立即自动开录且缺可靠开播时间依据的抖音房间，才需要一次新鲜房态查询；
/// 不逐条查询全部导入关注。若本场仍会进行唯一一次标题补查，该补查会顺带取得
/// 新鲜房态/来源，这里不重复请求；包含词仍缺标题时本来就会等待，也不再单独查房。
/// 仅排除词且补查已经结束、标题仍未知时会放行开录，因此仍须一次新鲜房态核实来源。
fn douyin_start_needs_fresh_query(room: &RoomRecord, trusted_title: Option<&str>) -> bool {
    if room.platform != "douyin" || !room.is_live || !room.auto_record || room.monitor_paused {
        return false;
    }
    if room
        .started_at
        .and_then(crate::scene::usable_start_seconds)
        .is_some()
        && crate::monitor::evidence::session_started_source(&room.id, room.started_at)
            == Some(crate::platform::douyin::START_SOURCE_START)
    {
        return false;
    }
    // 本场标题规则与补查状态仍不允许放行（包含词等待标题、仅排除但补查在途/未结束）：
    // 由 start_checked 的唯一一次标题补查或等待处理，不再单独发新鲜房态查询。
    if trusted_title.is_none()
        && title_rules::keywords_active(room)
        && !crate::recorder::title_allows_missing(room)
    {
        return false;
    }
    true
}

/// 添加、导入、重新开启自动录制及规则保存重判共用相同的标题和场次检查。
/// 手动添加刚做过单房查询，不重复请求。导入或恢复时缺失来源才通过监控取得新鲜房态。
async fn start_from_command_parts(
    app: &AppHandle,
    db: &crate::db::Db,
    broker: &crate::broker::StreamBroker,
    recorder: &std::sync::Arc<crate::recorder::Recorder>,
    room: &RoomRecord,
    just_queried: bool,
) {
    let title = crate::monitor::evidence::committed_title(&room.id);
    if !room_auto_start_on_add(room, title.as_deref()) || recorder.is_recording(&room.id) {
        return;
    }
    if crate::settings::load(db).monitor_interval_sec == 0
        || title_rules::auto_start_limited(recorder, room)
    {
        return;
    }
    if !just_queried
        && (room.platform == "soop" || douyin_start_needs_fresh_query(room, title.as_deref()))
    {
        crate::monitor::check_room(app, db, broker, recorder, room).await;
        return;
    }
    if let Err(err) = recorder.start_checked(app, broker, room).await {
        if matches!(&err, AppError::StartDeferred(message) if message == "等待确认本场标题")
        {
            recorder.report_scene_title_waiting(Some(app), room);
            return;
        }
        if crate::recorder::auto_start_stopped(&err) {
            return;
        }
        let message = err.localized_message();
        if recorder.last_error(&room.id).as_deref() != Some(message.as_str()) {
            tracing::warn!(room_id = %room.id, error = %err, "自动开录未完成");
            recorder.set_error(&room.id, message);
            recorder.broadcast_room(app, &room.id);
        }
    }
}

async fn start_from_command(
    app: &AppHandle,
    state: &AppState,
    room: &RoomRecord,
    just_queried: bool,
) {
    start_from_command_parts(
        app,
        &state.db,
        &state.broker,
        &state.recorder,
        room,
        just_queried,
    )
    .await;
}

/// 添加房间：先解析稳定 ID，再查重；同一直播间只保留一条记录。
#[tauri::command]
pub async fn room_add(
    app: AppHandle,
    state: State<'_, AppState>,
    input: String,
    // 是否加入监控；关掉后不参与自动检测，也不自动录制。
    monitor: Option<bool>,
    // 是否开播自动录制；仅在监控开启时有效。
    auto_record: Option<bool>,
) -> Result<AddRoomResult, AppError> {
    // b23.tv 短链先跟随跳转，拿到真实房间号后再走统一解析。
    // 网络/代理失败必须原样返回，不能把可重试的短链误报成房间不存在。
    let expanded = match crate::platform::bilibili::expand_short_link(&input).await {
        Ok(url) => url,
        Err(err) => return Err(err.into()),
    };
    let reference = resolve_input(expanded.as_deref().unwrap_or(&input))?;
    let info =
        crate::proxy::notice::with_rooms(Vec::new(), state.broker.room_info_fresh(&reference))
            .await?;
    let canonical = canonical_reference(&reference, &info);
    let monitor = monitor.unwrap_or(true);
    // 不监控就没有「自动录制」可言，直接按关闭处理，避免出现看不见的录制。
    let auto_record = monitor && auto_record.unwrap_or(true);

    // 先按稳定 ID 查；再查旧短号行，把历史数据并到稳定 ID 上。
    let canonical_existing = state
        .db
        .find_room(&canonical.platform, &canonical.room_key)?;
    let alias_existing = if canonical.room_key != reference.room_key {
        state
            .db
            .find_room(&reference.platform, &reference.room_key)?
    } else {
        None
    };
    let mut existing = canonical_existing;
    if let Some(alias) = alias_existing {
        match existing.take() {
            None => {
                state
                    .db
                    .rekey_room(&alias.id, &canonical.room_key, &canonical.canonical_url)?;
                existing = state.db.get_room(&alias.id)?;
            }
            Some(canonical_row) if canonical_row.id != alias.id => {
                // 两边都有记录时，优先保留仍在监控中的那条。
                let canonical_active = !state.db.room_removed(&canonical_row.id)?;
                let alias_active = !state.db.room_removed(&alias.id)?;
                let (keep, drop) = if !canonical_active && alias_active {
                    (&alias, &canonical_row)
                } else {
                    (&canonical_row, &alias)
                };
                state.db.merge_room(&keep.id, &drop.id)?;
                if keep.room_key != canonical.room_key {
                    state
                        .db
                        .rekey_room(&keep.id, &canonical.room_key, &canonical.canonical_url)?;
                }
                existing = state.db.get_room(&keep.id)?;
            }
            _ => {}
        }
    }
    if let Some(ref existing) = existing {
        if !state.db.room_removed(&existing.id)? {
            let _commit = state.recorder.room_commit(&existing.id).await;
            // 与监控/刷新共用判定顺序：身份不符或比已提交房态更旧的迟到回应不得反向覆盖资料。
            let observed = crate::monitor::evidence::matches_room(existing, &info)
                && crate::monitor::evidence::observe(existing, &info)
                    != crate::monitor::evidence::Verdict::Stale;
            if observed {
                state.db.update_room_info(&existing.id, &info)?;
            }
            let room = state
                .db
                .get_room(&existing.id)?
                .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
            if observed {
                if let Some(started) = crate::broker::room_observation_start(&info) {
                    state
                        .recorder
                        .review_live_title(Some(&app), &room, &info, started, false);
                }
            }
            let view = state.recorder.view_for_room(room);
            return Ok(AddRoomResult {
                room: view.room,
                recording: view.recording,
                error: view.error,
                title_state: view.title_state,
                title_missing: view.title_missing,
                created: false,
            });
        }
    }

    let settings = crate::settings::load(&state.db);
    let timestamp = now_ts();
    let fallback_host = existing
        .as_ref()
        .map(|row| row.host_name.as_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(canonical.room_key.as_str());
    let host_name = if info.host_name.trim().is_empty() {
        fallback_host.to_string()
    } else {
        info.host_name.clone()
    };
    let draft = RoomRecord {
        soop_start_source: None,
        id: uuid::Uuid::new_v4().to_string(),
        platform: canonical.platform.clone(),
        room_key: canonical.room_key.clone(),
        canonical_url: canonical.canonical_url.clone(),
        title: info.room_name.clone(),
        host_name,
        avatar_url: info.avatar_url.clone(),
        cover_url: info.cover_url.clone(),
        area_name: info.area_name.clone(),
        is_live: info.is_live,
        started_at: info.started_at,
        online: info.online,
        auto_record,
        monitor_paused: !monitor,
        // 0 表示跟随全局设置：设置页改画质后，新房间不用逐个重设。
        record_qn: 0,
        view_qn: settings.default_view_qn,
        record_line: None,
        last_checked_at: Some(timestamp),
        last_session_id: None,
        last_session_started_at: None,
        last_session_duration_ms: 0,
        last_session_status: None,
        last_session_reason: None,
        last_session_file_size: 0,
        last_session_quality: None,
        last_session_video_width: None,
        last_session_video_height: None,
        last_session_specs_mixed: false,
        removed_at: None,
        note: String::new(),
        tags: String::new(),
        title_include: None,
        title_exclude: None,
        split_max_duration_sec: None,
        split_max_size_mb: None,
        notify_live: None,
        notify_error: None,
        created_at: timestamp,
        updated_at: timestamp,
        platform_uid: crate::db::platform_uid_of(&info),
        // 手动添加的房间不保证在关注列表里，继续走单房检查。
        batch_follow: false,
        internal_room_id: crate::db::internal_room_id_of(&info),
    };

    let room = state.db.insert_room(&draft, &info)?;
    // 新建或软删重加都算新身份：先清掉旧监控进度与证据，再登记本次新鲜房态响应，
    // 保留真实标题与开播时间来源（与手动开录的 observe 语义一致）。
    forget_monitor_progress(&state, &room.id);
    let observed = register_fresh_room_observation(&room, &info);
    state.recorder.clear_detect_error(&room.id);
    tracing::info!(
        target: "omnirec_lib::commands",
        room_id = %room.id,
        platform = %room.platform,
        room_key = %room.room_key,
        monitor = !room.monitor_paused,
        auto_record = room.auto_record,
        "添加房间"
    );
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());

    if observed {
        start_from_command(&app, &state, &room, true).await;
    }

    let view = state.recorder.view_for_room(room);
    Ok(AddRoomResult {
        room: view.room,
        recording: view.recording,
        error: view.error,
        title_state: view.title_state,
        title_missing: view.title_missing,
        created: true,
    })
}

/// 纯函数校验平台登录态，便于单测而不触碰进程级凭据表。
fn check_platform_login(platform: &str, logged_in: bool) -> Result<(), AppError> {
    if logged_in {
        return Ok(());
    }
    let message = match platform {
        "bilibili" => "B 站登录已失效，请重新扫码登录",
        "douyu" => "斗鱼登录已失效，请重新扫码登录",
        "huya" => "虎牙登录已失效，请重新扫码登录",
        "douyin" => "抖音登录已失效，请重新粘贴 Cookie",
        _ => "登录已失效，请重新登录",
    };
    Err(AppError::User(message.into()))
}

/// 关注导入前台统一校验登录态，避免过期 Cookie 仍发出匿名请求撞上平台风控码。
fn require_platform_login(platform: &str) -> Result<(), AppError> {
    if !crate::credential::has(platform) {
        return Err(AppError::Platform {
            code: if platform == "douyin" {
                "account_cookie_required"
            } else {
                "account_login_required"
            },
            message: "请先在设置中登录该平台".into(),
        });
    }
    if crate::credential::is_suspended(platform) {
        return Err(crate::account::check_unavailable());
    }
    check_platform_login(platform, crate::credential::is_ok(platform))
}

fn follow_error(
    platform: &str,
    err: crate::platform::PlatformError,
    map: fn(crate::platform::PlatformError) -> AppError,
) -> AppError {
    if err.is_risk_blocked()
        || err.is_rate_limited()
        || (err.is_auth_expired() && !crate::account::recovery::signal(platform, &err, true))
    {
        return err.into();
    }
    if (err.is_auth_expired() && crate::credential::is_ok(platform))
        || crate::credential::is_suspended(platform)
    {
        return crate::account::check_unavailable();
    }
    map(err)
}

/// 当前登录的 B 站账号 UID；关注列表只能用自己的账号拉。
fn bilibili_uid(state: &AppState) -> Result<String, AppError> {
    state
        .db
        .credentials()?
        .into_iter()
        .find(|row| row.platform == "bilibili" && !row.uid.trim().is_empty())
        .map(|row| row.uid)
        .ok_or_else(|| AppError::User("未登录 B 站，请先在设置中登录".into()))
}

/// B 站接口的 -101 / 登录态失效统一翻译成「重新登录」，22115 给出隐私/登录提示。
fn map_bilibili_error(err: crate::platform::PlatformError) -> AppError {
    if matches!(
        err,
        crate::platform::PlatformError::Upstream { code: 22115, .. }
    ) {
        return AppError::User("B 站关注列表受隐私或登录态限制，请确认已登录本人账号后重试".into());
    }
    if matches!(
        err,
        crate::platform::PlatformError::Upstream { code: -101, .. }
    ) || err.is_auth_expired()
    {
        return AppError::User("B 站登录已失效，请重新扫码登录".into());
    }
    err.into()
}

#[tauri::command]
pub async fn bilibili_followings(
    state: State<'_, AppState>,
    page: Option<u32>,
) -> Result<FollowingPage, AppError> {
    // 关注列表的分页状态由前端持有，这里只负责转成稳定 ID。
    // 先查登录态再看数据库 UID：过期态不能继续匿名请求撞上 22115。
    require_platform_login("bilibili")?;
    let session = crate::account::recovery::Session::capture("bilibili");
    let uid = bilibili_uid(&state)?;
    crate::account::recovery::follow("bilibili", || async {
        session.check_identity("bilibili")?;
        crate::platform::bilibili::fetch_followings(&uid, page.unwrap_or(1)).await
    })
    .await
    .map_err(|err| follow_error("bilibili", err, map_bilibili_error))
}

/// B 站批量状态的完整结果：成功项、失败 UID、因冷却未请求 UID 与冷却秒数。
/// 完整响应中缺失的 UID 不在任何列表中，仍按原缺项规则处理，不算离线。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BilibiliFollowStatusBatch {
    pub statuses: Vec<LiveStatus>,
    pub failed_uids: Vec<String>,
    pub unrequested_uids: Vec<String>,
    pub cooldown: Option<u64>,
}

#[tauri::command]
pub async fn bilibili_follow_statuses(
    uids: Vec<String>,
) -> Result<BilibiliFollowStatusBatch, AppError> {
    crate::platform::bilibili::fetch_live_statuses(&uids)
        .await
        .map(|batch| BilibiliFollowStatusBatch {
            statuses: batch.statuses,
            failed_uids: batch.failed_uids,
            unrequested_uids: batch.unrequested_uids,
            cooldown: batch.cooldown,
        })
        .map_err(|err| follow_error("bilibili", err, map_bilibili_error))
}

/// 斗鱼接口的 -1 或其它登录态失效错误统一翻译成重新登录提示；其余错误保持原样。
fn map_douyu_error(err: crate::platform::PlatformError) -> AppError {
    if matches!(
        err,
        crate::platform::PlatformError::Upstream { code: -1, .. }
    ) || err.is_auth_expired()
    {
        return AppError::User("斗鱼登录已失效，请重新扫码登录".into());
    }
    err.into()
}

#[tauri::command]
pub async fn douyu_follow_page(page: Option<u32>) -> Result<DouyuFollowingPage, AppError> {
    require_platform_login("douyu")?;
    crate::account::recovery::follow("douyu", || {
        crate::platform::douyu_follow::fetch_follow_page(page.unwrap_or(1))
    })
    .await
    .map_err(|err| follow_error("douyu", err, map_douyu_error))
}

/// 虎牙 WUP 关注列表的 905 或登录态相关错误统一翻译成友好的用户提示；其余错误保持原样。
fn map_huya_error(err: crate::platform::PlatformError) -> AppError {
    match err {
        crate::platform::PlatformError::Upstream { code: 905, .. } => {
            AppError::User("虎牙登录已失效，请重新扫码登录".into())
        }
        crate::platform::PlatformError::Upstream { code: -1, message }
            if message.contains("登录") =>
        {
            AppError::User(message)
        }
        other if other.is_auth_expired() => AppError::User("虎牙登录已失效，请重新扫码登录".into()),
        other => other.into(),
    }
}

/// 虎牙关注列表的一页。
#[tauri::command]
pub async fn huya_follow_page(page: Option<u32>) -> Result<HuyaFollowingPage, AppError> {
    require_platform_login("huya")?;
    crate::account::recovery::follow("huya", || {
        crate::platform::huya_follow::fetch_follow_page(page.unwrap_or(1))
    })
    .await
    .map_err(|err| follow_error("huya", err, map_huya_error))
}

/// 抖音接口登录态失效（8/20003/401/403 等）统一翻译成重新粘贴 Cookie 提示。
fn map_douyin_error(err: crate::platform::PlatformError) -> AppError {
    if err.is_auth_expired() {
        AppError::User("抖音登录已失效，请重新粘贴 Cookie".into())
    } else {
        err.into()
    }
}

fn mark_douyin_membership(db: &crate::db::Db, items: &mut [DouyinFollow]) -> Result<(), AppError> {
    let by_uid = db.douyin_follow_membership(items)?;
    for item in items {
        if let Some(promoted) = by_uid.get(&item.uid) {
            item.in_pool = true;
            item.promoted_room_id = promoted.clone();
        }
    }
    Ok(())
}

/// 抖音关注列表的一页；顺带标记哪些关注已经在关注池里。
#[tauri::command]
pub async fn douyin_follow_page(
    state: State<'_, AppState>,
    cursor: Option<String>,
) -> Result<DouyinFollowingPage, AppError> {
    require_platform_login("douyin")?;
    let mut page = crate::account::recovery::follow("douyin", || {
        crate::platform::douyin_follow::fetch_follow_page(cursor.as_deref())
    })
    .await
    .map_err(|err| follow_error("douyin", err, map_douyin_error))?;
    mark_douyin_membership(&state.db, &mut page.items)?;
    Ok(page)
}

/// 抖音当前正在开播的关注主播；首屏快速返回，随后再由关注列表补齐离线项。
#[tauri::command]
pub async fn douyin_live_follows(
    state: State<'_, AppState>,
) -> Result<Vec<DouyinFollow>, AppError> {
    require_platform_login("douyin")?;
    let lives = crate::account::recovery::follow(
        "douyin",
        crate::platform::douyin_follow::fetch_live_follows,
    )
    .await
    .map_err(|err| follow_error("douyin", err, map_douyin_error))?;
    let mut items: Vec<DouyinFollow> = lives
        .into_iter()
        .map(crate::platform::douyin_follow::live_follow_to_douyin_follow)
        .collect();
    mark_douyin_membership(&state.db, &mut items)?;
    Ok(items)
}

/// 待首播关注池列表：只返回尚未转成正式房间的抖音关注。
#[tauri::command]
pub async fn douyin_pool_list(state: State<'_, AppState>) -> Result<Vec<DouyinFollow>, AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || db.pending_douyin_follows())
        .await
        .map_err(|err| AppError::Internal(err.to_string()))?
}

/// 修改待首播关注项的监控与自动录制开关。
#[tauri::command]
pub fn douyin_pool_update(
    state: State<'_, AppState>,
    uid: String,
    monitor: bool,
    auto_record: bool,
) -> Result<bool, AppError> {
    state
        .db
        .update_douyin_follow_flags(&uid, monitor, auto_record)
}

/// 从待首播关注池移除指定项，返回实际删除条数。
#[tauri::command]
pub fn douyin_pool_remove(state: State<'_, AppState>, uids: Vec<String>) -> Result<u32, AppError> {
    state
        .db
        .remove_douyin_follows(&uids)
        .map(|removed| removed as u32)
}

/// 把暂时没有直播间的抖音关注放进关注池，开播后由后台扫描自动转成房间。
#[tauri::command]
pub fn douyin_pool_add(
    state: State<'_, AppState>,
    items: Vec<DouyinFollow>,
    monitor: Option<bool>,
    auto_record: Option<bool>,
) -> Result<DouyinPoolAddResult, AppError> {
    let monitor = monitor.unwrap_or(true);
    let auto_record = monitor && auto_record.unwrap_or(false);
    let existing = state.db.douyin_follow_membership(&items)?;
    let mut added = 0u32;
    let mut updated = 0u32;
    for item in items {
        if item.uid.trim().is_empty() {
            continue;
        }
        if existing.contains_key(&item.uid) {
            updated += 1;
        } else {
            added += 1;
        }
        state.db.upsert_douyin_follow(&item, monitor, auto_record)?;
    }
    tracing::info!(
        target: "omnirec_lib::commands",
        added,
        updated,
        monitor,
        auto_record,
        "抖音关注加入关注池"
    );
    Ok(DouyinPoolAddResult { added, updated })
}

/// 批量导入关注的主播：只写本地库，不逐房间请求平台。
///
/// 已经存在的房间只刷新展示字段，不覆盖用户设置的画质/线路/备注/自动录制；
/// 没有直播间的关注记为失败，而不是当成离线房间加进来。
fn import_room_info(
    item: &ImportRoomInput,
    platform: &str,
    uid: &str,
    uname: &str,
) -> crate::platform::RoomInfo {
    // 两个平台的 extra 是刷新时回填状态的缓存，键不能混用：
    // 斗鱼没有 UID，轮播标记必须保留；B 站继续用 UID 做批量状态映射。
    let mut extra = if platform == "douyu" {
        serde_json::json!({
            "roomId": item.room_id.trim(),
            "liveStatus": if item.is_live { 1 } else { 0 },
            "videoLoop": item.video_loop.unwrap_or(false),
        })
    } else if platform == "douyin" {
        // 抖音的 room_id 是页面 web_rid，批量状态要用内部 19 位号，不能混写。
        serde_json::json!({
            "uid": uid,
            "roomId": item.internal_room_id.as_deref().unwrap_or_default(),
            "shortId": item.short_id,
            "liveStatus": if item.is_live { 1 } else { 0 },
        })
    } else if platform == "huya" {
        // 虎牙批量按账号 UID 匹配；数字房号就是 room_key，不再重复写 internal。
        serde_json::json!({
            "uid": uid,
            "shortId": item.short_id,
            "liveStatus": if item.is_live { 1 } else { 0 },
        })
    } else {
        serde_json::json!({
            "uid": uid,
            "roomId": item.room_id.trim(),
            "shortId": item.short_id,
            "liveStatus": if item.is_live { 1 } else { 0 },
        })
    };
    if platform == "soop" {
        extra = serde_json::json!({
            "soopId": uid,
            "roomId": item.internal_room_id,
            "pending": item.started_at_source.as_deref() == Some("pending"),
            "soopStartSource": item.started_at_source.as_deref().filter(|v|matches!(*v,"favorite_minute"|"favorite_second")),
        });
    }
    if platform == "douyin" {
        let source = if item.is_live && item.started_at.is_some() {
            import_douyin_start_source(item.started_at_source.as_deref())
        } else {
            None
        };
        extra = crate::platform::douyin::with_start_source(extra, source);
    }
    // 只有这次关注快照确实带回的标题/开播时间才算本场响应依据；
    // 没来源（旧调用方或空值）时保留展示值，但绝不能标成可靠 start_time。
    crate::scene::mark_title_from_response(
        &mut extra,
        item.is_live && !item.title.trim().is_empty(),
    );
    crate::scene::mark_started_at_from_response(
        &mut extra,
        item.is_live && item.started_at.is_some(),
    );
    crate::platform::RoomInfo {
        host_name: uname.to_string(),
        room_name: item.title.clone(),
        avatar_url: item.avatar_url.clone(),
        cover_url: item.cover_url.clone(),
        area_name: item.area_name.clone(),
        is_live: item.is_live,
        started_at: item.started_at,
        online: item.online,
        stable_id: Some(item.room_id.trim().to_string()),
        extra,
    }
}

/// 把导入时命中的别名/UID 行折叠到数字房号行。
///
/// 虎牙和 B 站都有「别名 + 数字房号」两种写法。导入只能修复这一次命中的行；
/// 如果库里同时有软删的数字行和活跃的别名行，必须按活跃者优先合并，
/// 否则导入后仍会留下两条指向同一场直播的记录。
fn fold_import_alias(
    db: &crate::db::Db,
    known: &mut Option<RoomRecord>,
    alias: RoomRecord,
    room_id: &str,
    canonical_url: &str,
    uid: &str,
) -> Result<(u32, u32), AppError> {
    if known.as_ref().is_some_and(|room| room.id == alias.id) {
        return Ok((0, 0));
    }
    let mut merged = 0;
    let mut rekeyed = 0;
    match known.take() {
        None => {
            if alias.room_key != room_id {
                db.rekey_room(&alias.id, room_id, canonical_url)?;
                rekeyed = 1;
            }
            *known = db.get_room(&alias.id)?;
        }
        Some(primary) => {
            let primary_active = !db.room_removed(&primary.id)?;
            let alias_active = !db.room_removed(&alias.id)?;
            let (keep, drop) = if !primary_active && alias_active {
                (&alias, &primary)
            } else {
                (&primary, &alias)
            };
            db.merge_room(&keep.id, &drop.id)?;
            merged = 1;
            tracing::info!(
                target: "omnirec_lib::commands",
                keep = %keep.id,
                keep_key = %keep.room_key,
                drop = %drop.id,
                drop_key = %drop.room_key,
                uid,
                "导入关注：合并重复房间"
            );
            if keep.room_key != room_id {
                db.rekey_room(&keep.id, room_id, canonical_url)?;
                rekeyed = 1;
            }
            *known = db.get_room(&keep.id)?;
        }
    }
    Ok((merged, rekeyed))
}
/// 找出勾选导入的虎牙在播房间，按房间号去重；只对这些真正要入库的项排重播。
fn collect_huya_live_confirm_targets(items: &[ImportRoomInput]) -> Vec<LiveStatus> {
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for item in items {
        if item.platform.as_deref() != Some("huya") || !item.is_live {
            continue;
        }
        let room_id = item.room_id.trim();
        if room_id.is_empty() || !seen.insert(room_id.to_string()) {
            continue;
        }
        targets.push(LiveStatus {
            uid: item.uid.trim().to_string(),
            room_id: Some(room_id.to_string()),
            short_id: item.short_id.clone(),
            uname: item.uname.clone(),
            title: item.title.clone(),
            avatar_url: item.avatar_url.clone(),
            cover_url: item.cover_url.clone(),
            area_name: item.area_name.clone(),
            is_live: true,
            video_loop: item.video_loop.unwrap_or(false),
            started_at: item.started_at,
            online: item.online,
        });
    }
    targets
}

/// 把虎牙逐房复核结果写回待导入项：重播/下播判为未开播，真直播补齐开播时间与在线人数；
/// 复核失败或缺少房号的未复核项按未开播登记（不进入 outcome.started），并返回待确认房间号。
fn apply_huya_import_confirmations(
    items: &mut [ImportRoomInput],
    outcome: &crate::platform::huya_follow::ConfirmLiveOutcome,
) -> Vec<String> {
    let by_room: std::collections::HashMap<&str, &LiveStatus> = outcome
        .reviewed
        .iter()
        .filter_map(|status| {
            status
                .room_id
                .as_deref()
                .map(str::trim)
                .filter(|room_id| !room_id.is_empty())
                .map(|room_id| (room_id, status))
        })
        .collect();
    let mut pending = Vec::new();
    for item in items {
        if item.platform.as_deref() != Some("huya") || !item.is_live {
            continue;
        }
        let room_id = item.room_id.trim();
        if let Some(status) = by_room.get(room_id) {
            if status.is_live {
                item.is_live = true;
                item.started_at = status.started_at;
                item.online = status.online;
            } else {
                item.is_live = false;
                item.started_at = None;
                item.online = None;
            }
            continue;
        }
        // 未进入已复核结果的在播项不能按在播导入，也不能在本次导入后自动开录。
        item.is_live = false;
        item.started_at = None;
        item.online = None;
        if !room_id.is_empty() && !pending.iter().any(|key| key == room_id) {
            pending.push(room_id.to_string());
        }
    }
    pending
}

/// 合并多个平台的待确认房间号，保留原有项且避免重复。
fn extend_pending_follow(pending: &mut Vec<String>, extra: Vec<String>) {
    for key in extra {
        if !key.is_empty() && !pending.iter().any(|existing| existing == &key) {
            pending.push(key);
        }
    }
}

/// 批量导入返回；`pending` 是已登记但开播状态待确认的房间号（未计入本次自动开录）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomsImportResult {
    pub added: u32,
    pub existing: u32,
    pub failed: Vec<ImportFailure>,
    pub pending: Vec<String>,
}

#[tauri::command]
pub async fn rooms_import(
    app: AppHandle,
    state: State<'_, AppState>,
    items: Vec<ImportRoomInput>,
    monitor: Option<bool>,
    auto_record: Option<bool>,
    soop_batch: Option<String>,
) -> Result<RoomsImportResult, AppError> {
    let mut items = items;
    let mut pending_follow = Vec::new();
    let huya_targets = collect_huya_live_confirm_targets(&items);
    let huya_session = items
        .iter()
        .any(|i| i.platform.as_deref() == Some("huya"))
        .then(|| crate::account::recovery::Session::capture("huya"));
    if let Some(session) = huya_session.filter(|_| !huya_targets.is_empty()) {
        let outcome =
            crate::platform::huya_follow::confirm_live(&state.broker, session, huya_targets)
                .await?;
        extend_pending_follow(
            &mut pending_follow,
            apply_huya_import_confirmations(&mut items, &outcome),
        );
    }
    let monitor = monitor.unwrap_or(true);
    let auto_record = monitor && auto_record.unwrap_or(false);
    let settings = crate::settings::load(&state.db);
    let timestamp = now_ts();
    let import_started = Instant::now();
    let outcome = {
        let soop = items.iter().any(|i| i.platform.as_deref() == Some("soop"));
        let _guard = (soop || huya_session.is_some()).then(crate::account::credential_write_guard);
        if let Some(session) = huya_session {
            session.check_identity("huya")?;
        }
        if soop {
            let soop_pending =
                crate::platform::soop_follow::validate(&mut items, soop_batch.as_deref())?;
            extend_pending_follow(&mut pending_follow, soop_pending);
        }
        import_rooms_batch(&state.db, items, monitor, auto_record, &settings, timestamp)?
    };
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    tracing::info!(
        target: "omnirec_lib::commands",
        total = outcome.total,
        added = outcome.added,
        existing = outcome.existing,
        restored = outcome.restored,
        merged = outcome.merged,
        rekeyed = outcome.rekeyed,
        upgraded = outcome.upgraded,
        failed = outcome.failed.len(),
        pending = pending_follow.len(),
        monitor,
        auto_record,
        elapsed_ms = import_started.elapsed().as_millis() as u64,
        "批量导入关注"
    );
    for failure in &outcome.failed {
        tracing::warn!(
            target: "omnirec_lib::commands",
            uid = %failure.uid,
            uname = %failure.uname,
            error = %failure.message,
            "导入关注跳过"
        );
    }
    for room in outcome.started {
        start_from_command(&app, &state, &room, false).await;
    }

    Ok(RoomsImportResult {
        added: outcome.added,
        existing: outcome.existing,
        failed: outcome.failed,
        pending: pending_follow,
    })
}

struct ImportBatchOutcome {
    total: usize,
    added: u32,
    existing: u32,
    restored: u32,
    merged: u32,
    rekeyed: u32,
    upgraded: u32,
    failed: Vec<ImportFailure>,
    started: Vec<RoomRecord>,
}

/// 批量导入的纯数据层：空 UID 归一为 None，跳过按 UID 查重，避免两个无 UID 房间互相覆盖。
fn import_rooms_batch(
    db: &crate::db::Db,
    items: Vec<ImportRoomInput>,
    monitor: bool,
    auto_record: bool,
    settings: &Settings,
    timestamp: i64,
) -> Result<ImportBatchOutcome, AppError> {
    let total = items.len();
    let mut added = 0u32;
    let mut existing = 0u32;
    let mut restored = 0u32;
    let mut merged = 0u32;
    let mut rekeyed = 0u32;
    let mut upgraded = 0u32;
    let mut failed = Vec::new();
    let mut started: Vec<RoomRecord> = Vec::new();

    for item in items {
        // 缺省按 B 站处理，兼容旧前端；斗鱼没有独立 UID，房间号就是稳定键。
        let platform = item.platform.as_deref().unwrap_or("bilibili");
        let is_bilibili = platform == "bilibili";
        let uid = item.uid.trim();
        let uid_opt = (!uid.is_empty()).then_some(uid);
        let room_id = item.room_id.trim();
        let identity = if is_bilibili && !uid.is_empty() {
            uid
        } else {
            room_id
        };
        let uname = if item.uname.trim().is_empty() {
            if uid.is_empty() {
                room_id.to_string()
            } else {
                uid.to_string()
            }
        } else {
            item.uname.trim().to_string()
        };
        if room_id.is_empty() {
            failed.push(ImportFailure {
                uid: identity.to_string(),
                uname,
                message: "没有可用的直播间".into(),
            });
            continue;
        };

        // B 站同一个主播可能已经用短号加过：先按真实房间号查，再按 UID 兜底。
        // 两边都命中时合并，避免导入后又留下两条指向同一直播间的记录。
        // 斗鱼没有短号别名，直接按房间号查。
        let canonical_url = match platform {
            "bilibili" => format!("https://live.bilibili.com/{room_id}"),
            "douyu" => format!("https://www.douyu.com/{room_id}"),
            "douyin" => format!("https://live.douyin.com/{room_id}"),
            "soop" => format!("https://play.sooplive.com/{room_id}"),
            "huya" => format!("https://www.huya.com/{room_id}"),
            _ => return Err(AppError::User("不支持的导入平台".into())),
        };
        let mut known = db.find_room(platform, room_id)?;
        // 虎牙房间同时有数字房号、别名（如 lpl）和账号 UID。用户可能先按别名
        // 手动加过，导入关注时要把它改挂到数字房号，再补 UID 才能进批量。
        if platform == "huya" {
            if known.is_none() {
                if let Some(short) = item
                    .short_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    known = db.find_room(platform, short)?;
                }
            }
            if known.is_none() {
                if let Some(uid_key) = uid_opt {
                    known = db.find_room_by_uid(platform, uid_key)?;
                }
            }
            // 别名行与数字行可能同时存在（手动加过别名、后来又加过数字房号，
            // 或数字行已软删而别名仍活跃）。逐条折叠，活跃者优先保留。
            // short_id 与 UID 可能指向同一行；去重后再折叠，避免第二次合并
            // 拿着已经删掉的 drop 行去迁移会话。
            let mut aliases: Vec<RoomRecord> = Vec::new();
            if let Some(short) = item
                .short_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if let Some(row) = db.find_room(platform, short)? {
                    aliases.push(row);
                }
            }
            if let Some(uid_key) = uid_opt {
                if let Some(row) = db.find_room_by_uid(platform, uid_key)? {
                    if !aliases.iter().any(|existing| existing.id == row.id) {
                        aliases.push(row);
                    }
                }
            }
            for alias in aliases {
                let (m, r) =
                    fold_import_alias(db, &mut known, alias, room_id, &canonical_url, uid)?;
                merged += m;
                rekeyed += r;
            }
        }
        if is_bilibili {
            if let Some(alias) = uid_opt
                .map(|uid_key| db.find_room_by_uid(platform, uid_key))
                .transpose()?
                .flatten()
            {
                if known.as_ref().is_none_or(|room| room.id != alias.id) {
                    match known.take() {
                        None => {
                            db.rekey_room(&alias.id, room_id, &canonical_url)?;
                            rekeyed += 1;
                            tracing::info!(
                                target: "omnirec_lib::commands",
                                room_id = %alias.id,
                                room_key = room_id,
                                uid,
                                "导入关注：短号行改挂真实房间号"
                            );
                            known = db.get_room(&alias.id)?;
                        }
                        Some(primary) => {
                            // 短号行可能已经软删、而 UID 行还在用：这时保留仍在
                            // 使用的那条，把它的设置当作 keep，不能反过来吞掉。
                            let primary_active = !db.room_removed(&primary.id)?;
                            let alias_active = !db.room_removed(&alias.id)?;
                            let (keep, drop) = if !primary_active && alias_active {
                                (&alias, &primary)
                            } else {
                                (&primary, &alias)
                            };
                            db.merge_room(&keep.id, &drop.id)?;
                            merged += 1;
                            tracing::info!(
                                target: "omnirec_lib::commands",
                                keep = %keep.id,
                                keep_key = %keep.room_key,
                                drop = %drop.id,
                                drop_key = %drop.room_key,
                                uid,
                                "导入关注：合并重复房间"
                            );
                            if keep.room_key != room_id {
                                db.rekey_room(&keep.id, room_id, &canonical_url)?;
                                rekeyed += 1;
                            }
                            known = db.get_room(&keep.id)?;
                        }
                    }
                }
            }
        }
        if let Some(room) = known {
            if room.room_key != room_id {
                db.rekey_room(&room.id, room_id, &canonical_url)?;
                rekeyed += 1;
            }
            let info = import_room_info(&item, platform, uid, &uname);
            // 软删除的行不在界面上，导入时必须恢复，否则会误报「已存在」。
            if db.room_removed(&room.id)? {
                let draft = RoomRecord {
                    room_key: room_id.to_string(),
                    canonical_url: canonical_url.clone(),
                    auto_record,
                    monitor_paused: !monitor,
                    platform_uid: if is_bilibili
                        || platform == "douyin"
                        || platform == "huya"
                        || platform == "soop"
                    {
                        uid_opt.map(str::to_string)
                    } else {
                        None
                    },
                    batch_follow: matches!(platform, "douyin" | "huya" | "douyu" | "soop"),
                    internal_room_id: crate::db::internal_room_id_of(&info),
                    updated_at: timestamp,
                    ..room
                };
                match db.insert_room(&draft, &info) {
                    Ok(restored_room) => {
                        added += 1;
                        restored += 1;
                        tracing::info!(
                            target: "omnirec_lib::commands",
                            room_id = %restored_room.id,
                            room_key = %restored_room.room_key,
                            uid,
                            "导入关注：恢复已移除房间"
                        );
                        let observed = register_fresh_room_observation(&restored_room, &info);
                        let trusted_title =
                            crate::monitor::evidence::committed_title(&restored_room.id);
                        if observed
                            && room_auto_start_on_add(&restored_room, trusted_title.as_deref())
                        {
                            started.push(restored_room);
                        }
                    }
                    Err(err) => failed.push(ImportFailure {
                        uid: identity.to_string(),
                        uname,
                        message: err.to_string(),
                    }),
                }
            } else {
                // 单行刷新失败不应该让整批导入停在半路。
                match db.update_room_info(&room.id, &info) {
                    Ok(()) => {
                        existing += 1;
                        // 先手动添加、后导入关注：房间已存在，但 batch_follow 还是 0。
                        // 这里补标记，让它下一次调度就进 follow/feed 批量。
                        if platform == "douyin" {
                            let internal = crate::db::internal_room_id_of(&info);
                            if !room.batch_follow
                                || room.platform_uid.as_deref() != uid_opt
                                || room.internal_room_id.is_none()
                            {
                                match db.mark_douyin_batch_room(
                                    &room.id,
                                    uid_opt,
                                    internal.as_deref(),
                                ) {
                                    Ok(()) => {
                                        upgraded += 1;
                                        tracing::info!(
                                            target: "omnirec_lib::commands",
                                            room_id = %room.id,
                                            room_key = room_id,
                                            uid,
                                            internal_room_id = internal.as_deref().unwrap_or_default(),
                                            "导入关注：已有抖音房间加入批量状态"
                                        );
                                    }
                                    Err(err) => tracing::warn!(
                                        target: "omnirec_lib::commands",
                                        room_id = %room.id,
                                        error = %err,
                                        "导入关注：补写批量标记失败"
                                    ),
                                }
                            }
                        }
                        // 虎牙：先按别名手动添加的房间此时已 rekey 到数字房号，
                        // 补 batch_follow 与平台 UID 后就能进关注列表批量。
                        if platform == "huya"
                            && (!room.batch_follow || room.platform_uid.as_deref() != uid_opt)
                        {
                            match db.mark_platform_batch_room(&room.id, "huya", uid_opt) {
                                Ok(()) => {
                                    upgraded += 1;
                                    tracing::info!(
                                        target: "omnirec_lib::commands",
                                        room_id = %room.id,
                                        room_key = room_id,
                                        uid,
                                        "导入关注：已有虎牙房间加入批量状态"
                                    );
                                }
                                Err(err) => tracing::warn!(
                                    target: "omnirec_lib::commands",
                                    room_id = %room.id,
                                    error = %err,
                                    "导入关注：补写虎牙批量标记失败"
                                ),
                            }
                        }
                        // 斗鱼：先手动添加的房间导入关注后补写 batch_follow，下一拍即可进入关注列表批量。
                        if platform == "douyu" && !room.batch_follow {
                            match db.mark_platform_batch_room(&room.id, "douyu", None) {
                                Ok(()) => {
                                    upgraded += 1;
                                    tracing::info!(
                                        target: "omnirec_lib::commands",
                                        room_id = %room.id,
                                        room_key = room_id,
                                        "导入关注：已有斗鱼房间加入批量状态"
                                    );
                                }
                                Err(err) => tracing::warn!(
                                    target: "omnirec_lib::commands",
                                    room_id = %room.id,
                                    error = %err,
                                    "导入关注：补写斗鱼批量标记失败"
                                ),
                            }
                        }
                    }
                    Err(err) => failed.push(ImportFailure {
                        uid: identity.to_string(),
                        uname,
                        message: err.to_string(),
                    }),
                }
            }
            continue;
        }
        let info = import_room_info(&item, platform, uid, &uname);
        let draft = RoomRecord {
            soop_start_source: None,
            id: uuid::Uuid::new_v4().to_string(),
            platform: platform.to_string(),
            room_key: room_id.to_string(),
            canonical_url,
            title: item.title.clone(),
            host_name: uname.clone(),
            avatar_url: item.avatar_url.clone(),
            cover_url: item.cover_url.clone(),
            area_name: item.area_name.clone(),
            is_live: item.is_live,
            started_at: item.started_at,
            online: item.online,
            auto_record,
            monitor_paused: !monitor,
            record_qn: 0,
            view_qn: settings.default_view_qn,
            record_line: None,
            last_checked_at: Some(timestamp),
            last_session_id: None,
            last_session_started_at: None,
            last_session_duration_ms: 0,
            last_session_status: None,
            last_session_reason: None,
            last_session_file_size: 0,
            last_session_quality: None,
            last_session_video_width: None,
            last_session_video_height: None,
            last_session_specs_mixed: false,
            removed_at: None,
            note: String::new(),
            tags: String::new(),
            title_include: None,
            title_exclude: None,
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: timestamp,
            updated_at: timestamp,
            platform_uid: if is_bilibili
                || platform == "douyin"
                || platform == "huya"
                || platform == "soop"
            {
                uid_opt.map(str::to_string)
            } else {
                None
            },
            batch_follow: matches!(platform, "douyin" | "huya" | "douyu" | "soop"),
            internal_room_id: crate::db::internal_room_id_of(&info),
        };
        match db.insert_room(&draft, &info) {
            Ok(room) => {
                added += 1;
                tracing::debug!(
                    target: "omnirec_lib::commands",
                    room_id = %room.id,
                    room_key = %room.room_key,
                    platform,
                    uid,
                    "导入关注：新建房间"
                );
                let observed = register_fresh_room_observation(&room, &info);
                let trusted_title = crate::monitor::evidence::committed_title(&room.id);
                if observed && room_auto_start_on_add(&room, trusted_title.as_deref()) {
                    started.push(room);
                }
            }
            Err(err) => failed.push(ImportFailure {
                uid: identity.to_string(),
                uname,
                message: err.to_string(),
            }),
        }
    }

    Ok(ImportBatchOutcome {
        total,
        added,
        existing,
        restored,
        merged,
        rekeyed,
        upgraded,
        failed,
        started,
    })
}
fn room_broker_target(
    db: &crate::db::Db,
    room_id: &str,
) -> Result<Option<(String, String)>, AppError> {
    Ok(db
        .get_room(room_id)?
        .map(|room| (room.platform, room.room_key)))
}

/// 房间移除后清理录制侧与 broker 侧的内存缓存（F-63.3）。
/// 目标 `(platform, room_key)` 必须在软删前读取，避免清理时已经丢失定位信息。
fn purge_removed_room(
    recorder: &crate::recorder::Recorder,
    broker: &crate::broker::StreamBroker,
    room_id: &str,
    target: Option<&(String, String)>,
) {
    recorder.purge_room_state(room_id);
    if let Some((platform, room_key)) = target {
        broker.purge_room(platform, room_key);
        if platform == "soop" {
            crate::platform::soop::access::clear(room_key);
        }
    }
}

#[tauri::command]
pub async fn room_remove(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, "移除房间");
    // 先记下 broker 清理所需的平台/房间键；mark_room_removed 之后房间行已被软删。
    let target = room_broker_target(&state.db, &id)?;
    // 删除重加后旧刷新/旧任务不得接管新房间：先让旧缓存失效，再递增身份代次并清空证据与通知成员。
    forget_monitor_progress(&state, &id);
    crate::monitor::bump_room_epoch(&id);
    crate::monitor::forget_room_evidence(&id);
    crate::proxy::notice::remove_room(&id);
    // 先使正在取流或排队的旧开录失效。已实际启动的录制再走正常停录收尾。
    let follow_removed = state.recorder.mark_room_removed(&id).await?;
    if state.recorder.is_recording(&id) {
        if let Err(err) = state.recorder.stop(&app, &id, "stopped").await {
            tracing::warn!(target: "omnirec_lib::commands", room_id = %id, error = %err, "移除房间时停止录制失败");
        }
    }
    state.view.close_room(&app, &id).await;
    purge_removed_room(&state.recorder, &state.broker, &id, target.as_ref());
    // 停止录制会顺手打上「手动停录」标记；房间都移除了，别让它跨到下次重新添加。
    state.recorder.resume_auto(&id);
    // 关注池项一起删掉：只解绑会让池扫描把刚移除的房间重新转正。
    // 用户想恢复关注批量，重新导入关注即可。
    if follow_removed > 0 {
        tracing::info!(
            target: "omnirec_lib::commands",
            room_id = %id,
            follow_removed,
            "移除房间：同时删除关注池项"
        );
    }
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    Ok(())
}

/// 主动刷新一个房间；返回刷新后的视图，前端不用再整表重拉。
#[tauri::command]
pub async fn room_refresh(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<RoomView, AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, "手动刷新房间");
    let room = state
        .db
        .get_room(&id)?
        .filter(|room| room.removed_at.is_none())
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    let epoch = crate::monitor::room_epoch(&room.id);
    let generation = crate::monitor::room_check_generation(&room.id);
    let reference = room_ref(&room);
    state.broker.invalidate(&reference);
    let fetched =
        crate::proxy::notice::with_rooms(vec![room.id.clone()], state.broker.room_info(&reference))
            .await;
    let info = match fetched {
        Ok(info) => info,
        Err(err) => {
            // 失败只留尝试记录（仅 updated_at）：保留上次有效资料与成功时间、在播状态和录制状态，
            // 也不失效健康快照或伪造调度成功；与成功落库按同房提交锁串行。
            if crate::monitor::room_epoch(&room.id) == epoch {
                let _commit = state.recorder.room_commit(&room.id).await;
                if crate::monitor::room_epoch(&room.id) == epoch
                    && !state.db.room_removed(&id).unwrap_or(true)
                {
                    let _ = state.db.touch_room(&room.id);
                }
            }
            return Err(err.into());
        }
    };
    tracing::debug!(target: "omnirec_lib::commands", room_id = %id, live = info.is_live, "房间刷新完成");
    // 与监控/录像复核共用同一份离线证据、顺序去重、增长复核和开停录门槛。
    crate::monitor::apply_refreshed_room(
        &app,
        &state.db,
        &state.broker,
        &state.recorder,
        &room,
        info,
        Some(crate::monitor::CheckIdentity { epoch, generation }),
    )
    .await;

    let room = state
        .db
        .get_room(&id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    // 单房间刷新只推这一行；集合级变化（添加/导入/移除）才用 rooms://changed。
    if room.removed_at.is_none() {
        state.recorder.broadcast_room(&app, &room.id);
    }
    Ok(state.recorder.view_for_room(room))
}

#[tauri::command]
pub async fn room_set_auto_record(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, enabled, "设置自动录制");
    let commit = state.recorder.room_commit(&id).await;
    let room = state
        .db
        .get_room(&id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    if enabled && room.monitor_paused {
        return Err(AppError::User(
            "监控已暂停，恢复监控后才能开启自动录制".into(),
        ));
    }
    let changed = room.auto_record != enabled;
    state.db.set_auto_record(&id, enabled)?;
    if changed {
        // 自动录制开关影响监控判断：旧检查状态、路径与在途回包不得跨配置复用。
        forget_monitor_progress(&state, &id);
    }
    let mut room = room;
    room.auto_record = enabled;

    if enabled {
        state.recorder.resume_auto(&id);
    } else {
        // 关闭自动录制只撤销尚未接管的自动开录与待启动，不停止已开始的录像，也不取消手动开录。
        state.recorder.cancel_auto_start(&id);
    }
    // 先释放提交锁再触发新自动开录，避免开录接管复查与这里互相等待。
    drop(commit);
    if enabled && room.is_live && !room.monitor_paused && !state.recorder.is_recording(&id) {
        if state.recorder.scene_start_tracked(&id) {
            // 新场阶段恢复自动录制也回到统一调度（可信标题/一次补查规则）。
            state.recorder.reactivate_scene_start(&app, &id);
        } else {
            start_from_command(&app, &state, &room, false).await;
        }
    }
    state.recorder.broadcast_room(&app, &id);
    Ok(())
}

/// 暂停/恢复直播状态监控。暂停后定时轮询跳过该房间，已有录制不受影响。
#[tauri::command]
pub async fn room_set_monitor(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    paused: bool,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, paused, "设置房间监控");
    let _commit = state.recorder.room_commit(&id).await;
    let current = state
        .db
        .get_room(&id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    let changed = current.monitor_paused != paused;
    state.db.set_monitor_paused(&id, paused)?;
    if changed {
        // 暂停/恢复都是边界：旧在途检查、旧监控状态与最近检查路径不得跨暂停复用。
        // 重复设置相同暂停值不清空当前健康状态。
        forget_monitor_progress(&state, &id);
    }
    if paused {
        // 暂停监控只撤销待启动/补试，不打断正在录制的健康会话。
        state.recorder.cancel_scene_start(&id);
    }
    state.recorder.broadcast_room(&app, &id);
    Ok(())
}

#[tauri::command]
pub async fn room_set_quality(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    record_qn: Option<u32>,
    view_qn: Option<u32>,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, record_qn, view_qn, "设置房间画质");
    state.db.set_quality(&id, record_qn, view_qn)?;
    state.recorder.broadcast_room(&app, &id);
    Ok(())
}

/// 单房切分规则校验：None 跟随全局，Some(0) 单房关闭切分；
/// 其余值必须落在与全局一致的合法区间内，不能静默夹紧后写坏数据库。
fn validate_room_split_rule(
    duration: Option<i64>,
    size_mb: Option<i64>,
) -> Result<(Option<i64>, Option<i64>), AppError> {
    const MIN_DURATION_SEC: i64 = 60;
    const MAX_DURATION_SEC: i64 = 86_400;
    const MIN_SIZE_MB: i64 = 64;
    const MAX_SIZE_MB: i64 = 1_048_576;
    fn check(value: Option<i64>, label: &str, min: i64, max: i64) -> Result<Option<i64>, AppError> {
        match value {
            None => Ok(None),
            Some(0) => Ok(Some(0)),
            Some(value) if (min..=max).contains(&value) => Ok(Some(value)),
            Some(value) => Err(AppError::User(format!(
                "{label}需在 {min} 到 {max} 之间（0 表示单房关闭切分）：{value}"
            ))),
        }
    }
    Ok((
        check(duration, "单房切分时长", MIN_DURATION_SEC, MAX_DURATION_SEC)?,
        check(size_mb, "单房切分体积", MIN_SIZE_MB, MAX_SIZE_MB)?,
    ))
}

/// 写回单房规则并返回标题关键词是否发生有效变化；写库失败时原规则保持不变。
#[allow(clippy::too_many_arguments)]
fn save_room_rules(
    db: &crate::db::Db,
    id: &str,
    note: &str,
    tags: &str,
    title_include: Option<&str>,
    title_exclude: Option<&str>,
    split_max_duration_sec: Option<i64>,
    split_max_size_mb: Option<i64>,
    notify_live: Option<bool>,
    notify_error: Option<bool>,
) -> Result<bool, AppError> {
    let previous = db.get_room(id)?;
    let keywords_changed = previous
        .as_ref()
        .is_some_and(|room| title_rules::rules_changed(room, title_include, title_exclude));
    db.set_room_rules(
        id,
        note,
        tags,
        title_include,
        title_exclude,
        split_max_duration_sec,
        split_max_size_mb,
        notify_live,
        notify_error,
    )?;
    Ok(keywords_changed)
}

/// 单房间规则/备注：一次写回，前端保存按钮触发。
// 前端一次提交完整规则表，保持扁平参数与 IPC 形状一致。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn room_set_rules(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    note: String,
    tags: String,
    title_include: Option<String>,
    title_exclude: Option<String>,
    split_max_duration_sec: Option<i64>,
    split_max_size_mb: Option<i64>,
    notify_live: Option<bool>,
    notify_error: Option<bool>,
) -> Result<(), AppError> {
    let clean = |value: Option<String>| {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let (split_max_duration_sec, split_max_size_mb) =
        validate_room_split_rule(split_max_duration_sec, split_max_size_mb)?;
    let clean_include = clean(title_include);
    let clean_exclude = clean(title_exclude);
    let _commit = state.recorder.room_commit(&id).await;
    let keywords_changed = save_room_rules(
        &state.db,
        &id,
        note.trim(),
        tags.trim(),
        clean_include.as_deref(),
        clean_exclude.as_deref(),
        split_max_duration_sec,
        split_max_size_mb,
        notify_live,
        notify_error,
    )?;
    if keywords_changed {
        // 正式录制中实质修改规则：结束尚未完成的首次标题核对，不拿新规则追删当前录像。
        state.recorder.cancel_title_review(&id);
        forget_monitor_progress(&state, &id);
    }
    state.recorder.broadcast_room(&app, &id);
    if keywords_changed {
        // 保存成功立即返回；重判、查房与开录都在后台按最新已保存规则异步进行。
        title_rules::schedule_rule_review(
            &app,
            state.db.clone(),
            state.broker.clone(),
            state.recorder.clone(),
            &id,
        );
    }
    Ok(())
}

/// 当前房间的画质与线路能力：线路与画质来自同一次解析，前端不再维护平台映射表。
#[tauri::command]
pub async fn room_stream_options(
    state: State<'_, AppState>,
    id: String,
    recording: Option<bool>,
    qn: Option<u32>,
    support: Option<ViewCodecSupport>,
) -> Result<StreamOptions, AppError> {
    let room = state
        .db
        .get_room(&id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    let settings = crate::settings::load(&state.db);
    let recording = recording.unwrap_or(false);
    let (requested_qn, record_prefs) = if recording {
        let requested_qn = crate::settings::effective_record_qn(
            settings.default_record_qn,
            qn.unwrap_or(room.record_qn),
        );
        (
            requested_qn,
            Some(crate::recorder::StreamPrefs::from_settings(
                &settings,
                requested_qn,
            )),
        )
    } else {
        (qn.unwrap_or(room.view_qn), None)
    };
    let reference = room_ref(&room);
    let plan = state.broker.plan(&reference, requested_qn);
    let plan = if recording {
        crate::platform::for_recording(plan).await?
    } else {
        plan.await?
    };
    tracing::debug!(
        target: "omnirec_lib::commands",
        room_id = %id,
        groups = plan.groups.len(),
        qualities = plan.qualities.len(),
        "查询房间画质与线路"
    );
    let support = support.unwrap_or_default();
    Ok(StreamOptions {
        qualities: plan.qualities.clone(),
        lines: line_infos(&room.platform, &plan, record_prefs, requested_qn, &support),
    })
}

fn line_infos(
    platform: &str,
    plan: &crate::platform::StreamPlan,
    recording: Option<crate::recorder::StreamPrefs>,
    watch_target: u32,
    support: &ViewCodecSupport,
) -> Vec<LineInfo> {
    plan.groups
        .iter()
        .map(|group| match recording {
            Some(prefs) => {
                let selected =
                    crate::recorder::menu_candidate(platform, group, &plan.qualities, prefs);
                let unavailable_reason = crate::recorder::menu_unavailable_reason(
                    platform,
                    group,
                    &plan.qualities,
                    prefs,
                );
                LineInfo {
                    name: group.name.clone(),
                    line_id: selected
                        .or_else(|| group.candidates.first())
                        .map(|c| crate::platform::line_id(platform, group, c)),
                    priority: group.priority,
                    quality: selected
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "—".into()),
                    codec: selected.and_then(|c| {
                        c.codec
                            .filter(|codec| *codec != crate::platform::Codec::Unknown)
                            .map(|codec| codec.as_str().to_string())
                    }),
                    source_format: selected.map(|c| c.format.as_str().to_string()),
                    unavailable_reason: unavailable_reason.map(str::to_string),
                    candidates: group.candidates.iter().filter(|c| c.url.is_some()).count(),
                }
            }
            None => {
                let picked = crate::view::selection::pick(
                    platform,
                    &plan.qualities,
                    std::slice::from_ref(group),
                    watch_target,
                    None,
                    0,
                    support,
                );
                match picked {
                    Some((selected, _)) => watch_line_info(group, &selected, &plan.qualities),
                    None => LineInfo {
                        name: group.name.clone(),
                        line_id: None,
                        priority: group.priority,
                        quality: "—".into(),
                        codec: None,
                        source_format: None,
                        unavailable_reason: Some(
                            watch_line_unavailable_reason(plan, group, watch_target, support)
                                .to_string(),
                        ),
                        candidates: group.candidates.iter().filter(|c| c.url.is_some()).count(),
                    },
                }
            }
        })
        .collect()
}

pub(crate) fn watch_line_info(
    group: &crate::platform::StreamGroup,
    selected: &crate::platform::StreamCandidate,
    qualities: &[QualityInfo],
) -> LineInfo {
    LineInfo {
        name: group.name.clone(),
        line_id: None,
        priority: group.priority,
        quality: candidate_quality_name(selected, qualities),
        codec: selected
            .codec
            .filter(|codec| *codec != crate::platform::Codec::Unknown)
            .map(|codec| codec.as_str().to_string()),
        source_format: Some(selected.format.as_str().to_string()),
        unavailable_reason: None,
        candidates: group.candidates.iter().filter(|c| c.url.is_some()).count(),
    }
}

fn candidate_quality_name(
    candidate: &crate::platform::StreamCandidate,
    qualities: &[QualityInfo],
) -> String {
    if let Some(label) = candidate
        .attrs
        .get("label")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return label.to_string();
    }
    if let Some(qn) = candidate
        .attrs
        .get("qn")
        .and_then(|value| value.parse::<u32>().ok())
    {
        if let Some(quality) = qualities.iter().find(|quality| quality.qn == qn) {
            let label = quality.label.trim();
            if !label.is_empty() {
                return label.to_string();
            }
            if let Some(short) = quality
                .short_label
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return short.to_string();
            }
        }
    }
    strip_candidate_suffix(&candidate.name)
}

fn strip_candidate_suffix(name: &str) -> String {
    let mut label = name.trim();
    while let Some((head, tail)) = label.rsplit_once(" · ") {
        if !is_candidate_suffix_token(tail.trim()) {
            break;
        }
        label = head.trim_end();
    }
    label.to_string()
}

fn is_candidate_suffix_token(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "FLV"
            | "HLS"
            | "HLS/FMP4"
            | "HLS/TS"
            | "HTTP-TS"
            | "TS"
            | "DASH"
            | "AUDIO"
            | "H264"
            | "H.264"
            | "H265"
            | "H.265"
            | "HEVC"
            | "AV1"
            | "AAC"
            | "未知编码"
    )
}

fn watch_line_unavailable_reason(
    plan: &crate::platform::StreamPlan,
    group: &crate::platform::StreamGroup,
    target: u32,
    support: &ViewCodecSupport,
) -> &'static str {
    let target_quality = if target != 0 && target != crate::settings::RECORD_QN_HIGHEST {
        plan.qualities.iter().find(|quality| quality.qn == target)
    } else {
        None
    };
    if target_quality.is_some_and(|quality| crate::view::selection::unsupported(quality, support)) {
        return "unsupported_codec";
    }
    let playable: Vec<&crate::platform::StreamCandidate> = group
        .candidates
        .iter()
        .filter(|candidate| {
            candidate
                .url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
        })
        .collect();
    if !playable.is_empty()
        && playable
            .iter()
            .all(|candidate| candidate_codec_unsupported(candidate, support))
    {
        return "unsupported_codec";
    }
    "unavailable"
}

fn candidate_codec_unsupported(
    candidate: &crate::platform::StreamCandidate,
    support: &ViewCodecSupport,
) -> bool {
    match candidate.codec {
        Some(crate::platform::Codec::H264) => support.h264 == Some(false),
        Some(crate::platform::Codec::H265) => support.h265 == Some(false),
        Some(crate::platform::Codec::Av1) => support.av1 == Some(false),
        _ => false,
    }
}

/// 指定录制线路；传 None 回到自动选择。只影响下一次开录/续录，不打断当前录制。
#[tauri::command]
pub async fn room_set_line(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    line: Option<String>,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, line = ?line, "设置录制线路");
    state.db.set_record_line(&id, line.as_deref())?;
    state.recorder.broadcast_room(&app, &id);
    Ok(())
}

#[tauri::command]
pub async fn record_start(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), AppError> {
    let room = state
        .db
        .get_room(&id)?
        .filter(|room| room.removed_at.is_none())
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    let epoch = crate::monitor::room_epoch(&room.id);
    // 手动开录也是用户明确发起的真实操作：库中旧在播标记先做一次实时复核，
    // 读取失败或已离线时不拿旧快照启动；不改变长期自动录制偏好。
    let reference = room_ref(&room);
    let fetched = crate::proxy::notice::with_rooms(
        vec![room.id.clone()],
        state.broker.room_info_fresh(&reference),
    )
    .await;
    let info = match fetched {
        Ok(info) => info,
        Err(crate::platform::PlatformError::NotLive) => {
            tracing::warn!(target: "omnirec_lib::commands", room_id = %id, "手动开录被拒绝：房间未开播");
            return Err(AppError::Internal("房间未开播".into()));
        }
        Err(err) => {
            if crate::monitor::room_epoch(&room.id) == epoch {
                let _ = state.db.touch_room(&room.id);
            }
            return Err(err.into());
        }
    };
    if !info.is_live {
        tracing::warn!(target: "omnirec_lib::commands", room_id = %id, "手动开录被拒绝：房间未开播");
        return Err(AppError::Internal("房间未开播".into()));
    }
    if crate::monitor::room_epoch(&room.id) != epoch
        || state.db.room_removed(&room.id).unwrap_or(true)
    {
        return Err(AppError::User("房间已移除".into()));
    }
    if !crate::monitor::evidence::matches_room(&room, &info)
        || crate::monitor::evidence::observe_capture(
            &room,
            &info,
            state.recorder.capturing_media(&id),
        ) == crate::monitor::evidence::Verdict::Stale
    {
        return Err(AppError::User("开录场次已变更".into()));
    }
    state.db.update_room_info(&room.id, &info)?;
    let fresh = state
        .db
        .get_room(&id)?
        .filter(|room| room.removed_at.is_none())
        .ok_or_else(|| AppError::User("房间已移除".into()))?;
    state
        .recorder
        .seed_manual_start_scene(&state.broker, &fresh, &info);
    state.recorder.clear_detect_error(&fresh.id);
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, "手动开始录制");
    // SOOP 由录制器在成功接管后解除本场手停。取流或权限检查失败仍保留用户选择。
    if fresh.platform != "soop" {
        state.recorder.resume_auto(&id);
    } else {
        // A manual start must reauthorize even after a successful menu preview.
        state.broker.invalidate_address(&reference);
    }
    match state.recorder.start(&app, &state.broker, &fresh).await {
        Ok(_) => Ok(()),
        Err(err) => {
            state.recorder.set_error(&id, err.localized_message());
            state.recorder.broadcast_room(&app, &id);
            Err(err)
        }
    }
}

#[tauri::command]
pub async fn record_stop(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    expected_session_id: Option<String>,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", room_id = %id, "手动停止录制");
    match expected_session_id {
        Some(expected_session_id) => {
            state
                .recorder
                .stop_expected_session(&app, &id, &expected_session_id, "stopped")
                .await?;
        }
        None => state.recorder.stop(&app, &id, "stopped").await?,
    }
    Ok(())
}

#[tauri::command]
pub async fn session_summary(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<SessionSummary, AppError> {
    state.db.session_summary(&room_id)
}

/// 录制中的文件增长与磁盘剩余；详情抽屉打开时按 3 秒轮询。
#[tauri::command]
pub async fn recording_usage(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<RecordingUsage, AppError> {
    let session = state
        .db
        .get_session(&session_id)?
        .ok_or_else(|| AppError::User("录像不存在".into()))?;
    let path = session.file_path.map(std::path::PathBuf::from);
    let fallback_root = state.recorder.media_root();
    tokio::task::spawn_blocking(move || {
        // 录制中 ffmpeg 用 segment 封装，落盘的是 .partNNNN.omnirec-ts，主文件要等收尾合并后才出现；
        // 只 stat 主文件会让详情抽屉在整场录制期间一直显示「已写入 —」。两边取较大值，收尾后互不重复。
        let bytes = path
            .as_deref()
            .map(|path| {
                let master = std::fs::metadata(path)
                    .map(|meta| meta.len() as i64)
                    .unwrap_or(0);
                let parts = crate::segment::parts_total(path) as i64;
                master.max(parts)
            })
            .unwrap_or(0);
        let dir = path
            .as_deref()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
            .unwrap_or(fallback_root);
        let disk_free = available_space(&dir).unwrap_or(0) as i64;
        RecordingUsage { bytes, disk_free }
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))
}

#[tauri::command]
pub async fn view_slots(state: State<'_, AppState>) -> Result<Vec<ViewSlotInfo>, AppError> {
    Ok(state.view.snapshot())
}

/// 把房间放进空闲观看槽位。qn 为空表示使用房间的观看画质设置。
#[tauri::command]
pub async fn view_open(
    app: AppHandle,
    state: State<'_, AppState>,
    room_id: String,
    qn: Option<u32>,
    support: Option<ViewCodecSupport>,
) -> Result<ViewSlotInfo, AppError> {
    let room = state
        .db
        .get_room(&room_id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    if !room.is_live {
        tracing::warn!(target: "omnirec_lib::commands", room_id = %room_id, "观看请求被拒绝：房间未开播");
        return Err(AppError::User("房间未开播".into()));
    }
    if let Some(qn) = qn {
        if room.view_qn != qn {
            state.db.set_quality(&room.id, None, Some(qn))?;
        }
    }
    let room = state
        .db
        .get_room(&room_id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    tracing::info!(target: "omnirec_lib::commands", room_id = %room_id, qn = ?qn, "打开观看");
    let slot = state
        .view
        .open(&app, state.broker.clone(), &room, support)
        .await?;
    tracing::info!(target: "omnirec_lib::commands", room_id = %room_id, slot = slot.slot, "观看已打开");
    Ok(slot)
}

#[tauri::command]
pub async fn view_close(
    app: AppHandle,
    state: State<'_, AppState>,
    slot: u8,
) -> Result<(), AppError> {
    tracing::debug!(target: "omnirec_lib::commands", slot, "关闭观看槽位");
    state.view.close(&app, slot).await
}

/// 原子替换槽位里的房间：同一槽位停旧起新，前端不必先 close 再 open。
#[tauri::command]
pub async fn view_replace(
    app: AppHandle,
    state: State<'_, AppState>,
    slot: u8,
    room_id: String,
    support: Option<ViewCodecSupport>,
) -> Result<ViewSlotInfo, AppError> {
    let room = state
        .db
        .get_room(&room_id)?
        .ok_or_else(|| AppError::Internal("房间不存在".into()))?;
    if !room.is_live {
        tracing::warn!(target: "omnirec_lib::commands", room_id = %room_id, slot, "替换观看被拒绝：房间未开播");
        return Err(AppError::User("房间未开播".into()));
    }
    tracing::info!(target: "omnirec_lib::commands", room_id = %room_id, slot, "替换观看槽位");
    state
        .view
        .replace(&app, state.broker.clone(), slot, &room, support)
        .await
}

/// 离开观看页：停掉全部观看管道，保留房间与布局，回来时再按布局恢复。
#[tauri::command]
pub async fn view_suspend(app: AppHandle, state: State<'_, AppState>) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", "离开观看页，挂起全部观看");
    state.view.suspend_all(&app).await;
    Ok(())
}

/// 切换某个槽位的观看画质：只换这一路的租约，录制进程不受影响。
#[tauri::command]
pub async fn view_set_quality(
    app: AppHandle,
    state: State<'_, AppState>,
    slot: u8,
    qn: u32,
    support: Option<ViewCodecSupport>,
) -> Result<ViewSlotInfo, AppError> {
    tracing::info!(target: "omnirec_lib::commands", slot, qn, "切换观看画质");
    state
        .view
        .set_quality(&app, state.broker.clone(), slot, qn, support)
}

#[tauri::command]
pub fn view_set_line(
    app: AppHandle,
    state: State<'_, AppState>,
    slot: u8,
    line: Option<String>,
    support: Option<ViewCodecSupport>,
) -> Result<ViewSlotInfo, AppError> {
    tracing::info!(target: "omnirec_lib::commands", slot, line = ?line, "切换观看线路");
    state
        .view
        .set_line(&app, state.broker.clone(), slot, line, support)
}

#[tauri::command]
pub async fn view_retry(
    app: AppHandle,
    state: State<'_, AppState>,
    slot: u8,
    support: Option<ViewCodecSupport>,
) -> Result<ViewSlotInfo, AppError> {
    tracing::info!(target: "omnirec_lib::commands", slot, "重试观看");
    state
        .view
        .retry(&app, state.broker.clone(), slot, support)
        .await
}

/// 播放器回报当前媒体源已解码首帧、确证解码失败或轻量回退原因；返回反馈是否被当前槽位接受。
#[tauri::command]
pub fn view_playback_feedback(
    app: AppHandle,
    state: State<'_, AppState>,
    slot: u8,
    room_id: String,
    source_generation: String,
    decoded: bool,
    reason: Option<String>,
) -> bool {
    let accepted = state.view.playback_feedback(
        slot,
        &room_id,
        &source_generation,
        decoded,
        reason.as_deref(),
    );
    tracing::debug!(
        target: "omnirec_lib::commands",
        slot,
        room_id = %room_id,
        source_generation = %source_generation,
        decoded,
        reason = reason.as_deref().unwrap_or("-"),
        accepted,
        "观看播放反馈"
    );
    if accepted && decoded {
        crate::soop_auth::decoded_view(&app, &state, &room_id);
    }
    accepted
}

// ---- M5 本地后处理 ----

fn session_file(state: &AppState, session_id: &str) -> Result<RecordSession, AppError> {
    state
        .db
        .get_session(session_id)?
        .ok_or_else(|| AppError::Internal("录像不存在".into()))
}

/// 删除/删源/保留策略前确认没有正在读写的烧录或后处理任务。
/// 仅看 `status == recording` 不够：烧录是独立任务，session 早已 finished。
fn ensure_session_idle(session: &RecordSession) -> Result<(), AppError> {
    if session.burn_state == "running" {
        return Err(AppError::User("这段正在烧录，先取消烧录再操作".into()));
    }
    if crate::post::session_active(&session.id) {
        return Err(AppError::User(
            "这段还有后处理任务在运行，先取消再操作".into(),
        ));
    }
    Ok(())
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn require_post_registered(db: &crate::db::Db, id: &str) -> Result<(), AppError> {
    if db.has_pending_post_output(id)? {
        return Err(AppError::User(crate::i18n::text(
            "这段录像有待登记的后处理成品，请先重试后处理",
            "This recording has an output waiting to be registered. Retry post-processing first.",
        ).into()));
    }
    Ok(())
}

fn session_video(session: &RecordSession, active: bool) -> Result<PathBuf, AppError> {
    if active {
        return Err(AppError::User("这段还在录制，先停下再处理".into()));
    }
    let path = session
        .file_path
        .as_ref()
        .ok_or_else(|| AppError::Internal("这段录像没有文件".into()))?;
    if !Path::new(path).is_absolute() {
        return Err(AppError::Path(format!("录像路径尚未定位：{path}")));
    }
    Ok(PathBuf::from(path))
}

/// 优雅停止该会话所属同组场次的本地回放，释放媒体读锁后再让写操作继续。
async fn stop_local_playback_for_session(state: &AppState, session_id: &str) {
    if let Ok(Some(session)) = state.db.get_session(session_id) {
        let group_id = session.group_id.unwrap_or_else(|| session.id.clone());
        state.local.stop_group(&group_id).await;
    }
}

fn notify_recovery_changes(app: &AppHandle) {
    crate::recorder::notify_recovery_changes(|event| {
        let _ = app.emit(event, ());
    });
}

pub(crate) fn manual_post_changes(
    session: &RecordSession,
    outcome: &crate::post::PostOutcome,
    mut emit: impl FnMut(&'static str, Option<&str>),
) {
    if outcome.state == crate::post::STATE_DONE {
        let group = session.group_id.as_deref().unwrap_or(&session.id);
        emit("recording://report-changed", Some(group));
        crate::recorder::notify_recovery_changes(|event| emit(event, None));
    } else {
        emit(EVENT_ROOMS_CHANGED, None);
    }
}

fn notify_manual_post(
    app: &AppHandle,
    state: &AppState,
    session: &RecordSession,
    outcome: &crate::post::PostOutcome,
) {
    manual_post_changes(session, outcome, |event, group| {
        let _ = app.emit(event, group);
    });
    if outcome.recovered_finalize {
        crate::cross_clip::schedule(&state.db, Some(&session.id));
        auto_merge::schedule(app, Some(session.id.clone()));
    }
}

/// 转封装成 mp4（只换容器，不重编码）。
#[tauri::command]
pub async fn session_remux(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<PostResult, AppError> {
    let _command = state.admit_media_command().await?;
    // 回放同场录像时也持有整组媒体读锁；先停本地回放，再拿写锁，避免误报“还有媒体任务”。
    stop_local_playback_for_session(&state, &session_id).await;
    // 和后处理重试/删除共用会话级写锁：两个不同 task id 的并发转封装
    // 会同时写 file_path，后完成的失败者还会把成功路径回滚成旧文件。
    let _media = state
        .db
        .session_media_lock(&session_id)?
        .try_write_owned()
        .map_err(|_| AppError::User("这场录像还有媒体任务，先结束任务再操作".into()))?;
    let session = session_file(&state, &session_id)?;
    let path = session_video(&session, session.status == "recording")?;
    // 任务由 post::run 统一登记到任务中心，命令层不再重复登记。
    tracing::info!(target: "omnirec_lib::commands", session_id = %session_id, file = %path.display(), "开始转封装");
    // 手动转封装与自动后处理走同一条 convert 实现：临时文件、ffprobe 校验、
    // 进度、取消、磁盘预检都一致；唯一区别是手动永远保留源封装。
    let settings = crate::settings::load(&state.db);
    let mut cfg = crate::post::PostConfig::from_settings(&settings);
    cfg.mode = crate::settings::POST_MODE_CONVERT.to_string();
    cfg.convert_format = "mp4".into();
    cfg.delete_source = false;
    // 每次手动转封装都用独立任务 ID：固定 `manual:{id}` 会在重试时
    // ON CONFLICT 覆写上一条失败历史，任务中心就看不到真实的重试轨迹。
    let task_id = format!("manual:{session_id}:{}", uuid::Uuid::new_v4());
    let outcome = crate::post::run_manual(
        &task_id,
        &session_id,
        &path,
        &cfg,
        &app,
        crate::post::ManualPost::Remux,
    )
    .await;
    drop(_media);
    notify_manual_post(&app, &state, &session, &outcome);
    if outcome.state != crate::post::STATE_DONE {
        let reason = outcome.error.unwrap_or_else(|| "转封装失败".to_string());
        return Err(if outcome.state == crate::post::STATE_CANCELLED {
            AppError::User(reason)
        } else {
            AppError::Ffmpeg(reason)
        });
    }
    tracing::info!(
        target: "omnirec_lib::commands",
        session_id = %session_id,
        out = %outcome.path.display(),
        source = %path.display(),
        "手动转封装完成并切换主文件"
    );
    Ok(PostResult {
        overlap_message: None,
        kind: "remux".into(),
        path: outcome.path.display().to_string(),
        size: outcome.size,
        duration_ms: None,
        video_width: outcome.video_width,
        video_height: outcome.video_height,
        mixed_dimensions: None,
        shortfall_ms: None,
        warning: None,
        message: Some("已转封装为 MP4，源封装已保留".into()),
    })
}

/// 烧录源选择：优先原始源封装；源被删后回落到当前主文件。
/// 烧录产物是派生版本，不会改写 file_path/source_path，因此这里不再判断 already_burned。
fn burn_source_path(session: &RecordSession) -> Result<PathBuf, &'static str> {
    session
        .source_path
        .as_deref()
        .filter(|_| !session.source_deleted)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| {
            session
                .file_path
                .as_deref()
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && path.is_file())
        })
        .ok_or("no_source")
}

/// 烧录用 JSONL：优先数据库登记的 danmaku_path，旧录像才回退到源文件同 stem。
/// 只接受非空文件，避免 0 字节占位直接进入烧录。
fn burn_jsonl_path(session: &RecordSession, source: &Path) -> Option<PathBuf> {
    session
        .danmaku_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|path| path.is_file() && std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0))
        .or_else(|| {
            let fallback = source.with_extension("jsonl");
            (fallback.is_file() && std::fs::metadata(&fallback).is_ok_and(|meta| meta.len() > 0))
                .then_some(fallback)
        })
}

/// 烧录预检：弹窗打开/参数变化时调用，返回目标文件、磁盘、libass 与阻塞原因。
#[tauri::command]
pub async fn session_burn_preflight(
    state: State<'_, AppState>,
    session_id: String,
    options: Option<BurnOptions>,
) -> Result<BurnPreflight, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let _command = state.admit_media_command().await?;
    let session = session_file(&state, &session_id)?;
    let settings = crate::settings::load(&state.db);
    let defaults = crate::settings::burn_options(&settings);
    let selected = options.unwrap_or_else(|| defaults.clone()).sanitized();
    // libass 探测要启动 ffmpeg 子进程；放 blocking 线程，不能卡住 Tauri runtime。
    let libass_ready = crate::ffmpeg::resolve_for_ass_async().await.is_some();
    let mut preflight = BurnPreflight {
        source_path: String::new(),
        target_path: String::new(),
        duration_ms: 0,
        width: None,
        height: None,
        source_size: 0,
        free_bytes: None,
        required_bytes: 0,
        estimated_ms: 0,
        libass_ready,
        has_video: false,
        audio_codec: None,
        audio_copy_ok: false,
        blocked_code: None,
        blocked_detail: None,
    };
    if session.status == "recording" {
        preflight.blocked_code = Some("recording".into());
        return Ok(preflight);
    }
    let source = match burn_source_path(&session) {
        Ok(path) => path,
        Err(code) => {
            preflight.blocked_code = Some(code.into());
            return Ok(preflight);
        }
    };
    preflight.source_path = source.display().to_string();
    preflight.target_path = crate::post::burn_target(&source)?.display().to_string();
    let source_size = std::fs::metadata(&source)
        .map(|meta| meta.len())
        .unwrap_or(0);
    preflight.source_size = source_size as i64;
    preflight.required_bytes = crate::post::burn_required_bytes(source_size);
    preflight.free_bytes = source
        .parent()
        .and_then(|parent| fs4::available_space(parent).ok());
    if burn_jsonl_path(&session, &source).is_none() {
        preflight.blocked_code = Some("no_jsonl".into());
        return Ok(preflight);
    }
    let info = match crate::post::probe_burn_source(&source).await {
        Ok(info) => info,
        Err(err) => {
            preflight.blocked_code = Some("probe_failed".into());
            preflight.blocked_detail = Some(crate::i18n::translate(&err));
            return Ok(preflight);
        }
    };
    preflight.duration_ms = info.duration_ms as i64;
    preflight.width = info.width;
    preflight.height = info.height;
    preflight.has_video = info.has_video;
    preflight.audio_codec = info.audio_codec.clone();
    // 无音轨时 copy 没有可复制的流，按可用处理；只有明确非 AAC 才拦截。
    preflight.audio_copy_ok = info
        .audio_codec
        .as_deref()
        .is_none_or(|codec| codec == "aac");
    preflight.estimated_ms = crate::post::burn_estimated_ms_for(
        info.duration_ms,
        &selected.preset,
        &selected.resolution,
        info.width,
        info.height,
    );
    if !info.has_video {
        preflight.blocked_code = Some("no_video".into());
    } else if !preflight.libass_ready {
        preflight.blocked_code = Some("no_libass".into());
    } else if selected.audio == "copy" && !preflight.audio_copy_ok {
        preflight.blocked_code = Some("audio_not_aac".into());
    } else if preflight
        .free_bytes
        .is_some_and(|free| free < preflight.required_bytes)
    {
        preflight.blocked_code = Some("low_disk".into());
    }
    Ok(preflight)
}

fn active_burns() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

struct BurnGuard(String);

impl Drop for BurnGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = active_burns().lock() {
            guard.remove(&self.0);
        }
    }
}

fn try_begin_burn(session_id: &str) -> Option<BurnGuard> {
    let mut guard = active_burns()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.insert(session_id.to_string()) {
        return None;
    }
    Some(BurnGuard(session_id.to_string()))
}

fn prepare_burn(state: &AppState, id: &str) -> Result<(BurnGuard, Option<PostResult>), AppError> {
    let guard = try_begin_burn(id)
        .ok_or_else(|| AppError::User("这段正在烧录，请等当前任务结束或先取消".into()))?;
    let recovered = state.db.recover_burn_output(id)?.map(|path| PostResult {
        overlap_message: None,
        kind: "burn".into(),
        size: std::fs::metadata(&path)
            .map(|meta| meta.len() as i64)
            .unwrap_or(0),
        path: path.display().to_string(),
        duration_ms: None,
        video_width: None,
        video_height: None,
        mixed_dimensions: None,
        shortfall_ms: None,
        warning: None,
        message: Some("已补登记上次生成的烧录版".into()),
    });
    Ok((guard, recovered))
}

/// 手动烧录弹幕：从源封装重新编码，生成独立的 `*.danmaku.mp4` 派生版本。
/// 主文件、源封装与后处理状态保持不变；失败/取消只写 burn_state。
#[allow(clippy::too_many_arguments)]
async fn run_burn_session(
    app: &tauri::AppHandle,
    state: &AppState,
    session: &RecordSession,
    source: &Path,
    selected: BurnOptions,
) -> Result<PostResult, AppError> {
    // 后端入口再预检一次：即使绕过 UI（直接 IPC / burnConfirm=false 旧路径），
    // 也不要把纯音频、缺 libass、非 AAC copy、低磁盘写成永久 failed 卡。
    if crate::ffmpeg::resolve_for_ass_async().await.is_none() {
        return Err(AppError::User(
            "当前 ffmpeg 缺少 ass/libass 滤镜，无法烧录".into(),
        ));
    }
    let info = crate::post::probe_burn_source(source)
        .await
        .map_err(|err| AppError::User(format!("读取源文件媒体信息失败：{err}")))?;
    if !info.has_video {
        return Err(AppError::User("源文件没有视频流，无法烧录".into()));
    }
    if selected.audio == "copy"
        && info
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec != "aac")
    {
        return Err(AppError::User(
            "源音频不是 AAC，不能直接复制；请改用 AAC 192k/128k 或移除音频".into(),
        ));
    }
    let source_size = std::fs::metadata(source)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let required = crate::post::burn_required_bytes(source_size);
    if source
        .parent()
        .and_then(|parent| fs4::available_space(parent).ok())
        .is_some_and(|free| free < required)
    {
        return Err(AppError::User("磁盘剩余空间不足，无法开始烧录".into()));
    }
    let settings = crate::settings::load(&state.db);
    let mut cfg = crate::post::PostConfig::from_settings(&settings);
    cfg.mode = crate::settings::POST_MODE_BURN.to_string();
    cfg.convert_format = "mp4".into();
    cfg.delete_source = false;
    cfg.burn = selected.clone();
    let task_id = format!("manual:burn:{}:{}", session.id, uuid::Uuid::new_v4());
    state
        .db
        .begin_session_burn(&session.id, &selected, &task_id)?;
    tracing::info!(
        target: "omnirec_lib::commands",
        session_id = %session.id,
        source = %source.display(),
        options = %selected.summary(),
        task = task_id,
        "开始弹幕烧录"
    );
    let outcome = crate::post::run(&task_id, &session.id, source, &cfg, Some(app)).await;
    if outcome.state != crate::post::STATE_DONE {
        let reason = outcome.error.unwrap_or_else(|| "弹幕烧录失败".to_string());
        // 烧录失败/取消不污染主文件与 post_state，只更新独立烧录状态。
        let _ = state
            .db
            .set_session_burn_state(&session.id, &outcome.state, Some(&reason));
        let _ = app.emit(EVENT_ROOMS_CHANGED, ());
        return Err(if outcome.state == crate::post::STATE_CANCELLED {
            AppError::User(reason)
        } else {
            AppError::Ffmpeg(reason)
        });
    }
    let burned = outcome.path;
    tracing::info!(
        target: "omnirec_lib::commands",
        session_id = %session.id,
        out = %burned.display(),
        source = %source.display(),
        "弹幕烧录完成，已生成派生版本"
    );
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    Ok(PostResult {
        overlap_message: None,
        kind: "burn".into(),
        path: burned.display().to_string(),
        size: outcome.size,
        duration_ms: None,
        video_width: outcome.video_width,
        video_height: outcome.video_height,
        mixed_dimensions: None,
        shortfall_ms: None,
        warning: None,
        message: Some(format!(
            "已按 {} 生成烧录版，主文件保持不变",
            selected.summary()
        )),
    })
}

/// 手动烧录弹幕：生成独立派生版本，用户手动切到「烧录版」才播放。
#[tauri::command]
pub async fn session_burn_danmaku(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    options: Option<BurnOptions>,
) -> Result<PostResult, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let _command = state.admit_media_command().await?;
    let _media = state.db.use_media(&session_id)?;
    let (_burn, recovered) = prepare_burn(&state, &session_id)?;
    if let Some(result) = recovered {
        let _ = app.emit(EVENT_ROOMS_CHANGED, ());
        return Ok(result);
    }
    let session = session_file(&state, &session_id)?;
    if session.status == "recording" {
        return Err(AppError::User("这段还在录制，先停下再烧录".into()));
    }
    if session.burn_state == "running" {
        return Err(AppError::User(
            "这段正在烧录，请等当前任务结束或先取消".into(),
        ));
    }
    let source = burn_source_path(&session)
        .map_err(|_| AppError::User("这段录像没有可烧录的源文件".into()))?;
    if burn_jsonl_path(&session, &source).is_none() {
        return Err(AppError::User("这段录像没有弹幕文件，无法烧录".into()));
    }
    let settings = crate::settings::load(&state.db);
    let selected = options
        .unwrap_or_else(|| crate::settings::burn_options(&settings))
        .sanitized();
    run_burn_session(&app, state.inner(), &session, &source, selected).await
}

/// 重试失败/取消的弹幕烧录；沿用上次参数，仍只生成派生版本。
#[tauri::command]
pub async fn session_burn_retry(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<PostResult, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let _command = state.admit_media_command().await?;
    let _media = state.db.use_media(&session_id)?;
    let (_burn, recovered) = prepare_burn(&state, &session_id)?;
    if let Some(result) = recovered {
        let _ = app.emit(EVENT_ROOMS_CHANGED, ());
        return Ok(result);
    }
    let session = session_file(&state, &session_id)?;
    if session.status == "recording" {
        return Err(AppError::User("这段还在录制，先停下再烧录".into()));
    }
    if !matches!(
        session.burn_state.as_str(),
        crate::post::STATE_FAILED | crate::post::STATE_CANCELLED
    ) {
        return Err(AppError::User("只有失败或已取消的烧录才能重试".into()));
    }
    let source = burn_source_path(&session)
        .map_err(|_| AppError::User("这段录像没有可烧录的源文件".into()))?;
    if burn_jsonl_path(&session, &source).is_none() {
        return Err(AppError::User("这段录像没有弹幕文件，无法烧录".into()));
    }
    let settings = crate::settings::load(&state.db);
    let selected = state
        .db
        .session_burn_options(&session_id)?
        .unwrap_or_else(|| crate::settings::burn_options(&settings))
        .sanitized();
    run_burn_session(&app, state.inner(), &session, &source, selected).await
}

/// 只有仍可能写入的 recording 行需要拦截；已经独立提交 capture_closed_at 的
/// 「采集已安全停止、收尾登记失败」行允许进入手动重试。
fn ensure_finalize_capture_closed(
    db: &crate::db::Db,
    session: &RecordSession,
) -> Result<(), AppError> {
    if session.status == "recording" && db.capture_closed_at(&session.id)?.is_none() {
        return Err(AppError::User("这段还在录制，先停下再重试收尾".into()));
    }
    Ok(())
}

/// 手动重试不能与仍在处理的收尾任务、同房收尾标记或启动恢复并发。
/// 调用前已经拿到清单 lease，因此这里只需检查同一场次/整个启动恢复是否仍在占用。
fn ensure_finalize_retry_not_concurrent(
    db: &crate::db::Db,
    jobs: &crate::jobs::Jobs,
    recorder: &crate::recorder::Recorder,
    session: &RecordSession,
    owner: &str,
) -> Result<(), AppError> {
    if owner != session.id {
        if let Some(owner_session) = db.get_session(owner)? {
            ensure_finalize_capture_closed(db, &owner_session)?;
        }
    }
    if recorder.is_finalizing(&session.room_id) {
        return Err(AppError::User(
            "这场录像还在收尾，请等当前收尾结束再重试".into(),
        ));
    }
    let mut group_ids: HashSet<String> = db.session_group_ids(&session.id)?.into_iter().collect();
    group_ids.insert(session.id.clone());
    group_ids.insert(owner.to_string());
    if owner != session.id {
        if let Ok(owner_group) = db.session_group_ids(owner) {
            group_ids.extend(owner_group);
        }
    }
    for task in jobs.running_records() {
        if !matches!(task.kind.as_str(), "finalize" | "post" | "remux" | "burn")
            || !matches!(task.state.as_str(), "running" | "queued")
        {
            continue;
        }
        match task.session_id.as_deref() {
            // 启动恢复的静默任务没有 session_id，覆盖整个恢复窗口。
            None if task.kind == "finalize" => {
                return Err(AppError::User(
                    "应用正在恢复上次录制，请稍候再重试收尾".into(),
                ))
            }
            None => {}
            Some(id) if group_ids.contains(id) => {
                return Err(AppError::User(
                    "这一场正在收尾，请等当前任务结束再重试".into(),
                ))
            }
            _ => {}
        }
    }
    Ok(())
}

/// 手动重试一次失败的录制收尾；只处理该场次留下的分割清单。
#[tauri::command]
pub async fn finalize_retry(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), AppError> {
    let _command = state.admit_media_command().await?;
    let session = state
        .db
        .get_session(&session_id)?
        .ok_or_else(|| AppError::User("这段录像不存在，可能已被清理".into()))?;
    // 先把「仍在采集」「没有可恢复清单」这类确定失败挡在任务创建之前，
    // 避免留下一条永远不会成功的 finalize 失败任务，变成常驻的「重试收尾」异常。
    ensure_finalize_capture_closed(&state.db, &session)?;
    let (owner, manifest) = state
        .db
        .split_manifest_owner(&session_id)?
        .ok_or_else(|| AppError::User("这段录像没有待恢复的收尾清单，可能已经收尾完成".into()))?;
    if !Path::new(&manifest).is_file() {
        return Err(AppError::User(
            "暂时无法读取收尾清单，请检查存储目录后重试".into(),
        ));
    }
    let lease = crate::recorder::acquire_finalize_retry(&manifest)?;
    // 拿到清单锁后再核对并发收尾/启动恢复，避免检查与建任务之间出现空窗。
    if let Err(err) = ensure_finalize_retry_not_concurrent(
        &state.db,
        &state.jobs,
        &state.recorder,
        &session,
        &owner,
    ) {
        drop(lease);
        return Err(err);
    }
    let room_id = Some(session.room_id.clone());
    let title = room_id
        .as_deref()
        .and_then(|id| state.db.get_room(id).ok().flatten())
        .map(|room| room.host_name)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "重试录制收尾".into());
    let job = state.jobs.begin_for(
        "finalize",
        title,
        Some("重新合并分片并执行后处理".into()),
        Some(session_id.clone()),
        room_id,
    );
    job.progress(5, "finalizing", Some("重新合并分片并执行后处理"));
    match crate::recorder::retry_finalize_with_lease(&state.db, &owner, lease).await {
        Ok(()) => {
            job.finish("done", Some("收尾完成"));
            if let Ok(Some(row)) = state.db.get_session(&owner) {
                let group = row.group_id.unwrap_or(row.id);
                let _ = app.emit("recording://report-changed", &group);
            }
            crate::cross_clip::schedule(&state.db, Some(&owner));
            auto_merge::schedule(&app, Some(owner));
            notify_recovery_changes(&app);
            Ok(())
        }
        Err(err) => {
            job.finish("failed", Some(&err.localized_message()));
            Err(err)
        }
    }
}

pub(crate) fn post_retry_source(
    db: &crate::db::Db,
    session: &RecordSession,
) -> Result<PathBuf, AppError> {
    if session.status == "recording" {
        return Err(AppError::User("这段还在录制，先停下再处理".into()));
    }
    let pending_output = db.has_pending_post_output(&session.id)?;
    if !matches!(
        session.post_state.as_str(),
        crate::post::STATE_FAILED | crate::post::STATE_CANCELLED
    ) && !pending_output
    {
        return Err(AppError::User("只有失败或已取消的后处理才能重试".into()));
    }
    if !pending_output && (session.reason.as_deref() == Some("empty") || session.file_size <= 0) {
        return Err(AppError::User("这段录像没有可重试的源文件".into()));
    }
    let source = session
        .source_path
        .clone()
        .or_else(|| session.file_path.clone())
        .ok_or_else(|| AppError::User("这段录像没有可处理的源文件".into()))?;
    let source_path = PathBuf::from(&source);
    if !pending_output && (!source_path.is_absolute() || !source_path.is_file()) {
        return Err(AppError::User("源封装文件已不存在，无法重试".into()));
    }
    Ok(source_path)
}

/// 重试一条失败/取消的后处理：仍按当前设置执行，成功的派生文件重新写库。
#[tauri::command]
pub async fn post_retry(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    expected: Option<crate::task_center::PostRetryTarget>,
) -> Result<PostResult, AppError> {
    let _command = state.admit_media_command().await?;
    stop_local_playback_for_session(&state, &session_id).await;
    // 手动重试与首次转封装的任务 id 不同，必须靠会话级写锁互斥；
    // 否则两个 FFmpeg 会同时改同一场录像的 file_path。
    let _media = state
        .db
        .session_media_lock(&session_id)?
        .try_write_owned()
        .map_err(|_| AppError::User("这场录像还有媒体任务，先结束任务再操作".into()))?;
    let session = session_file(&state, &session_id)?;
    if let Some(expected) = expected {
        expected.verify(&state.db, &session)?;
    }
    let source_path = post_retry_source(&state.db, &session)?;
    let settings = crate::settings::load(&state.db);
    let mut cfg = crate::post::PostConfig::from_settings(&settings);
    if matches!(
        session.post_mode.as_str(),
        crate::settings::POST_MODE_SOURCE
            | crate::settings::POST_MODE_CONVERT
            | crate::settings::POST_MODE_CUSTOM
    ) {
        cfg.mode = session.post_mode.clone();
    }
    let task_id = format!("manual:{session_id}:retry:{}", uuid::Uuid::new_v4());
    let outcome = crate::post::run_manual(
        &task_id,
        &session_id,
        &source_path,
        &cfg,
        &app,
        crate::post::ManualPost::Retry,
    )
    .await;
    if outcome.state != crate::post::STATE_DONE {
        // 失败/取消必须冒泡成错误：前端此前只按 Ok 提示成功，会把失败说成完成（文档 196-11）。
        notify_manual_post(&app, &state, &session, &outcome);
        let message = outcome.error.unwrap_or_else(|| "后处理未完成".to_string());
        return Err(if outcome.state == crate::post::STATE_CANCELLED {
            AppError::User(message)
        } else {
            AppError::Ffmpeg(message)
        });
    }
    if let Some(src) = outcome.delete_source.as_deref() {
        if let Err(err) = crate::post::trash_source(&state.db, &session_id, src).await {
            tracing::warn!(session_id = %session_id, file = %src.display(), %err, "后处理重试后清理源文件未完成");
        }
    }
    drop(_media);
    notify_manual_post(&app, &state, &session, &outcome);
    Ok(PostResult {
        overlap_message: None,
        kind: "post".into(),
        path: outcome.path.display().to_string(),
        size: outcome.size,
        duration_ms: None,
        video_width: outcome.video_width,
        video_height: outcome.video_height,
        mixed_dimensions: None,
        shortfall_ms: None,
        warning: None,
        message: None,
    })
}

/// 取消一条正在排队/执行的后处理。
#[tauri::command]
pub fn post_cancel(session_id: String, task_id: Option<String>) -> usize {
    if let Some(task_id) = task_id {
        return crate::post::cancel_task(&session_id, &task_id);
    }
    let post = crate::post::cancel_session(&session_id);
    let merge = crate::postprocess::cancel_merge(&session_id);
    post + merge
}

async fn remove_session_source(
    db: &crate::db::Db,
    id: &str,
    source: &Path,
    main: &Path,
) -> Result<crate::post::TrashOutcome, AppError> {
    verify_media_parent(source).await?;
    verify_media_parent(main).await?;
    if matches!(tokio::fs::symlink_metadata(source).await, Err(ref e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        verify_media_parent(source).await?;
        return Ok(crate::post::TrashOutcome::AlreadyMissing);
    }
    crate::post::validate_media(main)
        .await
        .map_err(|err| AppError::User(format!("主文件校验未通过，不能删除源封装：{err}")))?;
    crate::post::trash_source(db, id, source).await
}

/// 只删源封装母带：派生文件必须通过 ffprobe 校验，避免把唯一可播放文件删掉。
#[tauri::command]
pub async fn media_delete_source(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<crate::post::TrashOutcome, AppError> {
    let _command = state.admit_media_command().await?;
    // Source 变体回放持有会话读锁；先停掉它，再拿写锁移入回收站。
    state
        .local
        .stop_variant(&session_id, crate::local::PlaybackVariant::Source)
        .await;
    let _media = state
        .db
        .session_media_lock(&session_id)?
        .try_write_owned()
        .map_err(|_| AppError::User("这场录像还有媒体任务，先结束任务再删除".into()))?;
    let session = session_file(&state, &session_id)?;
    if session.status == "recording" {
        return Err(AppError::User("这段还在录制，先停下再删源".into()));
    }
    ensure_session_idle(&session)?;
    // 确认不是录制中、没有活跃任务后再改烧录登记状态；否则失败路径也会
    // 先动库，用户看到的状态与操作结果不一致。
    require_post_registered(&state.db, &session_id)?;
    state.db.recover_burn_output(&session_id)?;
    let Some(main) = session.file_path.as_deref() else {
        return Err(AppError::User("这段录像没有主文件".into()));
    };
    let Some(source) = session.source_path.as_deref() else {
        return Err(AppError::User("这段录像没有独立的源封装".into()));
    };
    if source == main {
        return Err(AppError::User("源封装就是当前主文件，不能只删源".into()));
    }
    let outcome =
        remove_session_source(&state.db, &session_id, Path::new(source), Path::new(main)).await?;
    tracing::info!(target: "omnirec_lib::commands", session_id = %session_id, source, ?outcome, "源封装移除完成");
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    Ok(outcome)
}

#[cfg(test)]
fn room_merge_candidate(session: &RecordSession) -> bool {
    if session.status == "recording" {
        return false;
    }
    if !matches!(session.status.as_str(), "failed" | "aborted") || session.file_size > 0 {
        return true;
    }
    let path = session
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let source = session
        .source_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    match (path, source) {
        (None, None) => false,
        (Some(p), s) if s.is_none() || s == Some(p) => {
            let p = Path::new(p);
            let empty_on_disk = p.is_absolute()
                && p.parent().is_some_and(Path::is_dir)
                && match std::fs::metadata(p) {
                    Ok(meta) => meta.is_file() && meta.len() == 0,
                    Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                }
                && p.with_extension("split.json")
                    .try_exists()
                    .is_ok_and(|exists| !exists)
                && crate::segment::confirmed_no_parts(p);
            !empty_on_disk
        }
        _ => true,
    }
}

#[cfg(test)]
fn list_room_merge_candidates(
    db: &crate::db::Db,
    room_id: &str,
) -> Result<Vec<RecordSession>, AppError> {
    // 合并要覆盖整个房间的历史，分页读完（list_sessions 单页上限 500）。
    let mut all_sessions = Vec::new();
    let mut offset = 0;
    loop {
        let page = db.list_sessions(Some(room_id), 500, offset)?;
        let count = page.len();
        all_sessions.extend(page);
        if count < 500 {
            break;
        }
        offset += count;
    }
    all_sessions.retain(|s| s.status != "recording" && s.reason.as_deref() != Some("merge"));
    all_sessions.retain(room_merge_candidate);
    Ok(all_sessions)
}

#[cfg(test)]
fn verify_locked_room_merge_snapshot(
    db: &crate::db::Db,
    room_id: &str,
    locked_ids: &[String],
) -> Result<Vec<RecordSession>, AppError> {
    let locked: std::collections::BTreeSet<&str> = locked_ids.iter().map(String::as_str).collect();
    let fresh = list_room_merge_candidates(db, room_id)?;
    let fresh_ids: std::collections::BTreeSet<&str> =
        fresh.iter().map(|session| session.id.as_str()).collect();
    if fresh_ids != locked {
        return Err(AppError::User("录像列表已变化，请刷新媒体库后重试".into()));
    }
    Ok(fresh)
}

#[tauri::command]
pub async fn media_overlap(
    state: State<'_, AppState>,
    previous_id: String,
    next_id: String,
    previous_variant: String,
    next_variant: String,
) -> Result<i64, AppError> {
    let _command = state.admit_media_command().await?;
    crate::cross_clip::skip(
        &state.db,
        &previous_id,
        &next_id,
        &previous_variant,
        &next_variant,
    )
    .await
}

#[tauri::command]
pub async fn recording_reports(
    state: State<'_, AppState>,
    session_ids: Vec<String>,
) -> Result<serde_json::Value, AppError> {
    use std::collections::HashMap;
    if session_ids.len() > 256 || session_ids.iter().any(|id| id.len() > 128) {
        return Err(AppError::User("请分批查询录像详情".into()));
    }
    let db = state.db.clone();
    let session_ids = deduplicate_session_ids(session_ids);
    tauri::async_runtime::spawn_blocking(move || {
        let keys = db.report_groups(&session_ids)?;
        let mut groups: HashMap<String, serde_json::Value> = HashMap::new();
        let mut reports = serde_json::Map::new();
        for (id, group) in keys {
            let report = match groups.entry(group.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let mut report = db.recording_report(&group)?;
                    if let Some(obj) = report.as_object_mut() {
                        db.annotate_delivery(&group, obj)?;
                    }
                    entry.insert(report)
                }
            };
            if !report.is_null() {
                reports.insert(id, report.clone());
            }
        }
        Ok(serde_json::Value::Object(reports))
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

#[tauri::command]
pub async fn media_clip_summary(
    state: State<'_, AppState>,
    group_id: String,
) -> Result<crate::cross_clip::Summary, AppError> {
    let _command = state.admit_media_command().await?;
    crate::cross_clip::summary(&state.db, &group_id).await
}

type LockedClips = (
    Vec<RecordSession>,
    Vec<tokio::sync::OwnedRwLockReadGuard<()>>,
);
fn selected_clips(state: &AppState, session_ids: Vec<String>) -> Result<LockedClips, AppError> {
    let session_ids = deduplicate_session_ids(session_ids);
    if session_ids.len() < 2 {
        return Err(AppError::User("至少选两段不同的录像才能合并".into()));
    }
    let mut sessions = Vec::new();
    let mut _media = Vec::with_capacity(session_ids.len());
    for id in &session_ids {
        _media.push(state.db.use_media(id)?);
        let session = session_file(state, id)?;
        if session.status == "recording" {
            return Err(AppError::User("有录像还在录制，先停下再合并".into()));
        }
        if session.reason.as_deref() == Some("merge") {
            return Err(AppError::User(
                "合并产物不能再参与合并，请选择原始录像".into(),
            ));
        }
        sessions.push(session);
    }
    ensure_merge_finalized(&state.db, &sessions)?;
    Ok((sessions, _media))
}
#[tauri::command]
pub async fn merge_preview(
    state: State<'_, AppState>,
    session_ids: Vec<String>,
) -> Result<crate::cross_clip::Preview, AppError> {
    let _command = state.admit_media_command().await?;
    let (rows, _media) = selected_clips(&state, session_ids)?;
    let plan = merge_plan(rows);
    if !plan.missing.is_empty() {
        return Err(missing_files_error(&plan.missing));
    }
    Ok(
        crate::cross_clip::prepare(&state.db, &plan.rows, &plan.files)
            .await?
            .preview,
    )
}

/// 合并选中的多段录像（按开录时间排序），跨房间也可以。
#[tauri::command]
pub async fn sessions_merge(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_ids: Vec<String>,
    token: Option<String>,
) -> Result<PostResult, AppError> {
    let _command = state.admit_media_command().await?;
    let (sessions, _media) = selected_clips(&state, session_ids)?;
    run_merge_confirmed(
        &state.db,
        &state.jobs,
        Path::new(&state.info.data_dir),
        sessions,
        Some(&app),
        None,
        token,
    )
    .await
}

/// A recovered file can already be playable while its group is still awaiting
/// registration. Require the whole group to finish before selecting its inputs.
fn ensure_merge_finalized(db: &crate::db::Db, sessions: &[RecordSession]) -> Result<(), AppError> {
    let pending = db.pending_finalize_groups()?;
    if let Some(row) = sessions
        .iter()
        .find(|s| pending.contains(s.group_id.as_ref().unwrap_or(&s.id)))
    {
        return Err(AppError::User(format!(
            "录像仍待恢复，请先完成收尾再合并：{}",
            row.file_path.as_deref().unwrap_or(&row.id)
        )));
    }
    Ok(())
}

mod merge_publication;

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingMerge {
    #[serde(default)]
    edit: Option<crate::cross_clip::Receipt>,
    sidecars: Vec<merge_publication::Sidecar>,
    result: PostResult,
    session: MergeRegistration,
    #[serde(default)]
    sha256: Option<String>,
}

// A merge receipt only needs the facts that cannot be recovered from its output.
// Playback state, burn history and other UI fields belong to the database row.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeRegistration {
    id: String,
    room_id: String,
    ended_at: i64,
    duration_ms: i64,
    danmaku_path: Option<String>,
    danmaku_count: i64,
    #[serde(default)]
    video_width: Option<u32>,
    #[serde(default)]
    video_height: Option<u32>,
    #[serde(default)]
    mixed_dimensions: Option<bool>,
}

async fn finish_merge_registration(
    db: &crate::db::Db,
    receipt: &Path,
    parent: &Path,
    mut pending: PendingMerge,
) -> Result<(PostResult, String), AppError> {
    let owned_receipt = receipt.to_owned();
    let parent = parent.to_owned();
    let mut pending = tokio::task::spawn_blocking(move || {
        merge_publication::publish(&owned_receipt, &parent, &mut pending)?;
        Ok::<_, AppError>(pending)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))??;
    let path = Path::new(&pending.result.path);
    // Receipts written before measured durations were stored used the input estimate.
    if pending.result.duration_ms.is_none() && pending.session.duration_ms > 0 {
        let info = crate::post::probe_burn_source(path).await.ok();
        let measured = info
            .as_ref()
            .and_then(|value| (value.duration_ms > 0).then_some(value.duration_ms))
            .ok_or_else(|| {
                AppError::Ffmpeg("无法核对旧登记单的成品时长，请检查 ffprobe 后重试".into())
            })?;
        let video_size = info.as_ref().and_then(|value| value.display_size());
        let duration =
            i64::try_from(measured).map_err(|_| AppError::Ffmpeg("成品时长超限".into()))?;
        if pending
            .result
            .message
            .as_deref()
            .is_some_and(|m| m.contains("比预期略短"))
        {
            let gap = (pending.session.duration_ms as u64).saturating_sub(measured);
            pending.result.shortfall_ms = (gap >= 3000).then_some(gap);
        }
        pending.result.duration_ms = Some(measured);
        pending.result.video_width = video_size.map(|(w, _)| w);
        pending.result.video_height = video_size.map(|(_, h)| h);
        pending.session.duration_ms = duration;
        pending.session.video_width = video_size.map(|(w, _)| w);
        pending.session.video_height = video_size.map(|(_, h)| h);
    }
    let session = merged_session(pending.session, &pending.result);
    if let Some(existing) = db.get_session(&session.id)? {
        if existing.duration_ms != session.duration_ms {
            db.update_merged_duration(&session)?;
        }
    } else {
        db.create_session(&session).map_err(|e| {
            AppError::User(format!(
                "成品已保存在 {}，登记失败：{e}。重新合并同一组片段可重试登记。",
                path.display()
            ))
        })?;
    }
    if pending.sidecars.iter().any(|s| s.ext == "chat.map.json") {
        crate::chat_archive::register(db, &session.id, path)?;
    }
    if let Some(edit) = &pending.edit {
        db.auto_manual_done(&edit.ids)?;
    }
    if let Err(err) = std::fs::remove_file(receipt) {
        tracing::warn!(
            file = %receipt.display(),
            %err,
            "成品已登记，清理登记单失败"
        );
    }
    Ok((pending.result, session.id))
}

const STALE_MERGE_RECEIPT_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// 启动时清理崩溃遗留的合并锁文件；正在进行的合并不可能在启动阶段存在。
pub(crate) fn cleanup_stale_merge_locks(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("lock") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .is_none_or(|modified| {
                now.duration_since(modified).unwrap_or_default() >= STALE_MERGE_RECEIPT_AGE
            });
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
    cleanup_stale_merge_receipts(dir, &[], None);
}

#[derive(Default)]
struct MergeMediaIndex {
    work_dirs: std::collections::HashMap<String, PathBuf>,
    file_names: std::collections::HashSet<String>,
}

impl MergeMediaIndex {
    fn build(dirs: &[PathBuf]) -> Self {
        let mut index = Self::default();
        let mut seen = std::collections::HashSet::new();
        for dir in dirs {
            if !seen.insert(crate::paths::path_key(dir)) || !dir.is_dir() {
                continue;
            }
            index.visit(dir);
        }
        index
    }

    fn visit(&mut self, dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if name.starts_with(".omnirec-merge-") && name.len() > ".omnirec-merge-".len() {
                    self.work_dirs.insert(name.to_string(), path);
                    continue;
                }
                self.visit(&path);
            } else if file_type.is_file() {
                self.file_names.insert(name.to_string());
            }
        }
    }
}

enum MergeReceiptShape {
    Encoding {
        work: String,
    },
    Ready {
        session_id: Option<String>,
        target: Option<String>,
    },
    Invalid,
}

fn parse_merge_receipt_shape(bytes: &[u8]) -> MergeReceiptShape {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return MergeReceiptShape::Invalid;
    };
    if let Some(work) = value.get("work").and_then(serde_json::Value::as_str) {
        return MergeReceiptShape::Encoding {
            work: work.to_string(),
        };
    }
    if let Some(session) = value.get("session") {
        let session_id = session
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let target = value
            .get("result")
            .and_then(|result| result.get("path"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        return MergeReceiptShape::Ready { session_id, target };
    }
    MergeReceiptShape::Invalid
}

fn ready_target_still_exists(
    target: Option<&str>,
    session_id: Option<&str>,
    index: &MergeMediaIndex,
) -> bool {
    let Some(target) = target else {
        return false;
    };
    let path = Path::new(target);
    if path.is_absolute() {
        if path.is_file() {
            return true;
        }
        if let Some(id) = session_id {
            if path.parent().is_some_and(|parent| {
                parent
                    .join(format!(".omnirec-merge-{id}"))
                    .join("out.mp4")
                    .is_file()
            }) {
                return true;
            }
        }
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| index.file_names.contains(name))
}

/// 清理无法恢复发布的废弃合并登记单：只删 `pending-merges/*.json`，
/// 有效且仍可发布/补登记的登记单必须保留。`modified_before` 为启动时间
/// 截止点时，新于或等于该时刻的当前进程登记单一律跳过，读取失败也保守跳过。
pub(crate) fn cleanup_stale_merge_receipts(
    dir: &Path,
    media_dirs: &[PathBuf],
    modified_before: Option<std::time::SystemTime>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let index = MergeMediaIndex::build(media_dirs);
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let modified = entry.metadata().ok().and_then(|meta| meta.modified().ok());
        if let Some(cutoff) = modified_before {
            match modified {
                Some(stamp) if stamp < cutoff => {}
                _ => continue,
            }
        }
        let age = modified
            .map(|stamp| now.duration_since(stamp).unwrap_or_default())
            .unwrap_or_default();
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let remove = match parse_merge_receipt_shape(&bytes) {
            MergeReceiptShape::Invalid => age >= STALE_MERGE_RECEIPT_AGE,
            MergeReceiptShape::Encoding { work } => {
                let work_name = format!(".omnirec-merge-{work}");
                match index.work_dirs.get(&work_name) {
                    Some(work_dir) => {
                        let publishable = work_dir.join("ready.json").is_file()
                            || work_dir.join("out.mp4").is_file();
                        !publishable && age >= STALE_MERGE_RECEIPT_AGE
                    }
                    // 没有媒体目录索引时宁可保留，避免误删处于其他目录的有效登记单。
                    None if media_dirs.is_empty() => false,
                    None => true,
                }
            }
            MergeReceiptShape::Ready { session_id, target } => {
                let target_exists =
                    ready_target_still_exists(target.as_deref(), session_id.as_deref(), &index);
                let staged = session_id
                    .as_deref()
                    .and_then(|id| index.work_dirs.get(&format!(".omnirec-merge-{id}")))
                    .is_some_and(|work_dir| work_dir.join("out.mp4").is_file());
                if target_exists || staged || media_dirs.is_empty() {
                    false
                } else if session_id.is_none() {
                    age >= STALE_MERGE_RECEIPT_AGE
                } else {
                    // 工作目录与目标文件都已失效，下一次也无法恢复发布。
                    true
                }
            }
        };
        if remove {
            if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        file = %path.display(),
                        %err,
                        "清理过期合并登记单失败"
                    );
                }
            } else {
                tracing::info!(file = %path.display(), "已清理无法恢复的废弃合并登记单");
            }
        }
    }
}

pub(crate) fn merge_lock_key(ids: &[&str]) -> Result<String, AppError> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    Ok(
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(
            serde_json::to_vec(&ids).map_err(|e| AppError::Internal(e.to_string()))?,
        )),
    )
}

#[cfg(test)]
async fn run_merge(
    db: &crate::db::Db,
    jobs: &std::sync::Arc<crate::jobs::Jobs>,
    data_dir: &Path,
    sessions: Vec<RecordSession>,
    app: Option<&AppHandle>,
) -> Result<PostResult, AppError> {
    run_merge_with_cancel(db, jobs, data_dir, sessions, app, None).await
}

fn is_merge_cancel_error(err: &AppError) -> bool {
    matches!(err, AppError::User(message) if message.contains("合并已取消"))
}

fn merge_cancel_requested(cancel: Option<&tokio::sync::watch::Receiver<bool>>) -> bool {
    cancel.is_some_and(|rx| *rx.borrow())
}

fn discard_merge_work(receipt: &Path, parent: &Path, work_id: &str) {
    if let Err(err) = merge_publication::discard(receipt, parent, work_id) {
        tracing::warn!(
            receipt = %receipt.display(),
            parent = %parent.display(),
            work_id,
            %err,
            "清理取消的合并暂存失败"
        );
    }
}

#[cfg(test)]
async fn run_merge_with_cancel(
    db: &crate::db::Db,
    jobs: &std::sync::Arc<crate::jobs::Jobs>,
    data_dir: &Path,
    sessions: Vec<RecordSession>,
    app: Option<&AppHandle>,
    external_cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<PostResult, AppError> {
    run_merge_confirmed(db, jobs, data_dir, sessions, app, external_cancel, None).await
}

pub(crate) async fn run_merge_confirmed(
    db: &crate::db::Db,
    jobs: &std::sync::Arc<crate::jobs::Jobs>,
    data_dir: &Path,
    sessions: Vec<RecordSession>,
    app: Option<&AppHandle>,
    external_cancel: Option<tokio::sync::watch::Receiver<bool>>,
    token: Option<String>,
) -> Result<PostResult, AppError> {
    run_merge_inner(
        db,
        jobs,
        data_dir,
        sessions,
        app,
        external_cancel,
        MergeRequest::Manual(token),
    )
    .await
}

pub(crate) enum MergeRequest {
    Manual(Option<String>),
    Automatic { group: String, version: String },
}

pub(crate) async fn run_merge_inner(
    db: &crate::db::Db,
    jobs: &std::sync::Arc<crate::jobs::Jobs>,
    data_dir: &Path,
    sessions: Vec<RecordSession>,
    app: Option<&AppHandle>,
    external_cancel: Option<tokio::sync::watch::Receiver<bool>>,
    request: MergeRequest,
) -> Result<PostResult, AppError> {
    if crate::process::shutting_down() {
        return Err(AppError::User("应用正在退出".into()));
    }
    if sessions.len() < 2 {
        return Err(AppError::User("至少需要两段录像才能合并".into()));
    }
    let ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
    let key = merge_lock_key(&ids)?;
    let dir = data_dir.join("pending-merges");
    std::fs::create_dir_all(&dir)?;
    let lock_path = dir.join(format!("{key}.lock"));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.try_lock()
        .map_err(|_| AppError::User("合并任务正忙，请稍后重试".into()))?;
    let receipt = dir.join(format!("{key}.json"));
    // 正在等锁时用户可能已经手动合并、撤销，或替换了原片。
    if let MergeRequest::Automatic { group, version } = &request {
        auto_merge::claim(db, group, version)?;
    }
    let plan = merge_plan(sessions);
    let room_id = plan.room_id.clone();
    let title = plan
        .files
        .first()
        .map(|p| file_label(p))
        .unwrap_or_else(|| room_id.clone().unwrap_or_default());
    let merge_cancel_id = format!("merge:{key}");
    let (_cancel_guard, cancel_rx) = match external_cancel {
        Some(rx) => (None, rx),
        None => {
            let (guard, rx) = crate::postprocess::register_merge_cancel(&merge_cancel_id);
            (Some(guard), rx)
        }
    };
    // jobs::begin 是既有兼容入口；这里必须用 begin_for 把 merge 取消标识作为
    // session_id 暴露给任务中心（前端按 sessionId 调 postCancel）。
    let _: fn(
        &std::sync::Arc<crate::jobs::Jobs>,
        &str,
        String,
        Option<String>,
    ) -> crate::jobs::JobGuard = crate::jobs::Jobs::begin;
    let job = jobs.begin_for("merge", title, None, Some(merge_cancel_id.clone()), room_id);
    let progress = postprocess::Progress {
        job: &job,
        app,
        session: &merge_cancel_id,
        clip_ms: &[],
        total_ms: 0,
        offset_ms: 0,
        stage: "merging",
        part: None,
    };
    job.progress(0, "preparing", None);
    let result = execute_merge_with_cancel(
        db,
        &receipt,
        plan,
        Some(progress),
        Some(cancel_rx.clone()),
        &request,
    )
    .await;
    // 登记成功后到达的取消请求不能把已保存的成片标成取消。
    let cancelled = result
        .as_ref()
        .is_err_and(|err| merge_cancel_requested(Some(&cancel_rx)) || is_merge_cancel_error(err));
    if cancelled {
        job.finish("cancelled", Some("合并已取消"));
    } else {
        match &result {
            Ok((merged, merged_session_id)) => {
                let mut messages = merge_task_message(merged);
                if matches!(request, MergeRequest::Automatic { .. }) {
                    append_merge_message(
                        &mut messages,
                        crate::i18n::text(
                            "已另存合并成片，原段已保留",
                            "Saved a separate merged copy. Original clips kept.",
                        ),
                    );
                }
                job.finish_merge_success(merged_session_id, messages.as_deref());
                if let Some(app) = app {
                    let _ = app.emit(auto_merge::CHANGED, ());
                    let _ = app.emit(crate::recorder::EVENT_MEDIA_CHANGED, ());
                }
            }
            Err(e) => job.finish("failed", Some(&e.localized_message())),
        }
    }
    // 不要在 drop(lock) 后立即 unlink 锁文件：Unix flock 绑定在 inode 上，
    // 并发任务可能在释放锁与删文件之间拿到旧 inode 的锁，删路径后第三个任务
    // 会建出新 inode 并发进入 execute_merge。旧锁统一由启动期单实例下的
    // cleanup_stale_merge_locks 清理。
    drop(lock);
    if cancelled {
        return Err(AppError::User("合并已取消".into()));
    }
    result.map(|(merged, _)| merged)
}

fn append_merge_message(message: &mut Option<String>, note: &str) {
    let note = note.trim();
    if note.is_empty() {
        return;
    }
    *message = Some(match message.take() {
        Some(existing) if !existing.trim().is_empty() => format!("{existing} · {note}"),
        _ => note.to_owned(),
    });
}

fn merge_task_message(merged: &PostResult) -> Option<String> {
    let messages = [
        merged.overlap_message.as_deref(),
        merged.message.as_deref(),
        merged.warning.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|message| !message.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    (!messages.is_empty()).then_some(messages)
}

fn apply_merged_chat(merged: &mut PostResult, chat: &postprocess::MergedChat, raw_saved: bool) {
    if raw_saved {
        append_merge_message(
            &mut merged.message,
            crate::i18n::text(
                "成片已独立保存原始弹幕",
                "Original chat saved with the merged recording",
            ),
        );
    }
    for note in &chat.notes {
        append_merge_message(&mut merged.message, note);
    }
    if !chat.warnings.is_empty() {
        let warning = chat.warnings.join("\n");
        tracing::warn!(%warning, "合并视频已完成，部分弹幕文件处理失败");
        merged.warning = Some(warning);
    }
}

#[cfg(test)]
async fn execute_merge(
    db: &crate::db::Db,
    receipt: &Path,
    plan: MergePlan,
    _app: Option<&AppHandle>,
) -> Result<PostResult, AppError> {
    execute_merge_with_cancel(db, receipt, plan, None, None, &MergeRequest::Manual(None))
        .await
        .map(|(merged, _)| merged)
}

async fn execute_merge_with_cancel(
    db: &crate::db::Db,
    receipt: &Path,
    plan: MergePlan,
    progress: Option<postprocess::Progress<'_>>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    request: &MergeRequest,
) -> Result<(PostResult, String), AppError> {
    if merge_cancel_requested(cancel.as_ref()) {
        return Err(AppError::User("合并已取消".into()));
    }
    if !plan.missing.is_empty() && !receipt.try_exists()? {
        return Err(missing_files_error(&plan.missing));
    }
    let parent = plan
        .output_dir
        .as_deref()
        .ok_or_else(|| missing_files_error(&plan.missing))?;
    let committing = || {
        if let Some(p) = progress {
            p.job.progress(99, "committing", None);
        }
    };
    let journal = merge_publication::load(receipt)?;
    if merge_cancel_requested(cancel.as_ref()) {
        let work_id = match &journal {
            merge_publication::Journal::Ready(pending) => pending.session.id.as_str(),
            merge_publication::Journal::Encoding { work } => work.as_str(),
        };
        discard_merge_work(receipt, parent, work_id);
        return Err(AppError::User("合并已取消".into()));
    }
    let mut work_id = match journal {
        merge_publication::Journal::Ready(pending) => {
            match merge_publication::resume(parent, &pending)? {
                merge_publication::Resume::Publish => {
                    committing();
                    return finish_merge_registration(db, receipt, parent, *pending).await;
                }
                merge_publication::Resume::Restart => {
                    merge_publication::discard(receipt, parent, &pending.session.id)?;
                    merge_publication::begin(receipt)?
                }
            }
        }
        merge_publication::Journal::Encoding { work } => work,
    };
    let mut dir = merge_publication::work_dir(parent, &work_id)?;
    if let Some(pending) = merge_publication::staged_checkpoint(&dir)? {
        let resumable = pending.session.id == work_id
            && merge_publication::resume(parent, &pending)? == merge_publication::Resume::Publish;
        if resumable {
            committing();
            return finish_merge_registration(db, receipt, parent, pending).await;
        }
        // ready.json 存在但成品与 out.mp4 都不在了：这次暂存已失效。
        // 不能直接报 Path 永久锁死同一组片段。
        tracing::warn!(
            path = %dir.display(),
            "合并暂存已失效，清理后重新合并"
        );
        merge_publication::discard(receipt, parent, &work_id)?;
        work_id = merge_publication::begin(receipt)?;
        dir = merge_publication::work_dir(parent, &work_id)?;
    }
    if !plan.missing.is_empty() {
        return Err(missing_files_error(&plan.missing));
    }
    if merge_cancel_requested(cancel.as_ref()) {
        discard_merge_work(receipt, parent, &work_id);
        return Err(AppError::User("合并已取消".into()));
    }
    let mut edit = crate::cross_clip::prepare(db, &plan.rows, &plan.files).await?;
    let authorization = match request {
        MergeRequest::Manual(token) => edit.confirm(token.as_deref()),
        // 后台指纹只用于比较输入是否变化，绝不作为转码授权。
        MergeRequest::Automatic { version, .. } => auto_merge::authorize(&edit.preview, version),
    };
    if let Err(err) = authorization {
        discard_merge_work(receipt, parent, &work_id);
        return Err(err);
    }
    let total_ms = edit.preview.duration_ms;
    let progress = progress.map(|p| postprocess::Progress { total_ms, ..p });
    let saved = {
        let dir = dir.clone();
        let token = edit.preview.token.clone();
        let removed = edit.removed.clone();
        tokio::task::spawn_blocking(move || merge_publication::resume_video(&dir, &token, &removed))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))??
    };
    let staged = dir.join("out.mp4");
    let (mut merged, prior_hash) = if let Some(saved) = saved {
        edit.ranges = saved.ranges;
        edit.removed = saved.removed;
        (saved.result, Some(saved.sha))
    } else {
        merge_publication::prepare(&dir)?;
        let result = match edit
            .render(
                &plan.rows,
                &plan.files,
                &staged,
                progress.as_ref(),
                cancel.clone(),
            )
            .await
        {
            Ok(merged) => merged,
            Err(err) => {
                // 此分支尚无可恢复的视频检查点，只清理本次未完成的暂存。
                discard_merge_work(receipt, parent, &work_id);
                if merge_cancel_requested(cancel.as_ref()) || is_merge_cancel_error(&err) {
                    return Err(AppError::User("合并已取消".into()));
                }
                return Err(err);
            }
        };
        (result, None)
    };
    if merge_cancel_requested(cancel.as_ref()) {
        discard_merge_work(receipt, parent, &work_id);
        return Err(AppError::User("合并已取消".into()));
    }
    if let Some(p) = progress {
        p.job.progress(99, "validating", None);
    }
    edit.ensure_current(&plan.rows, &plan.files).await?;
    let archives = plan
        .rows
        .iter()
        .map(|r| crate::chat_archive::locate(db, r))
        .collect::<Result<Vec<_>, _>>()?;
    let output_ms = merged
        .duration_ms
        .map(|n| n as i64)
        .unwrap_or(edit.preview.duration_ms);
    let room_id = plan.room_id.clone().unwrap_or_default();
    let auto_ass = crate::settings::load(db).record_danmaku_auto_ass
        && db
            .get_room(&room_id)?
            .is_none_or(|r| crate::danmaku::supports(&r));
    let pending = tokio::task::spawn_blocking(move || {
        let sha = match prior_hash {
            Some(sha) => sha,
            None => {
                let sha = crate::fsutil::file_sha256(&staged)?;
                let mut result = merged.clone();
                result.path = "out.mp4".into();
                merge_publication::save_video(
                    &dir,
                    &merge_publication::VideoCheckpoint {
                        token: edit.preview.token.clone(),
                        removed: edit.removed.clone(),
                        ranges: edit.ranges.clone(),
                        sha: sha.clone(),
                        result,
                    },
                )?;
                sha
            }
        };
        let mut chat = crate::chat_archive::merge::merge(
            &archives,
            &plan.rows,
            &edit.durations,
            &edit.removed,
            &staged,
            output_ms,
        )?;
        if auto_ass {
            merge_ass(&mut chat, &staged);
        }
        let raw_saved = staged.with_extension("chat.raw.jsonl").is_file();
        apply_merged_chat(&mut merged, &chat, raw_saved);
        let mut session = merge_registration(work_id, &room_id, &merged, chat.path.as_deref());
        session.danmaku_path = chat.path.as_ref().map(|_| "out.jsonl".to_owned());
        merged.path = "out.mp4".into();
        let pending = PendingMerge {
            edit: Some(edit.receipt(&plan.rows)),
            sidecars: merge_publication::sidecars(&staged)?,
            result: merged,
            session,
            sha256: Some(sha),
        };
        merge_publication::checkpoint(&dir, &pending)?;
        Ok::<_, AppError>(pending)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))??;
    if merge_cancel_requested(cancel.as_ref()) {
        discard_merge_work(receipt, parent, &pending.session.id);
        return Err(AppError::User("合并已取消".into()));
    }
    if let MergeRequest::Automatic { group, .. } = request {
        let bytes = pending
            .sidecars
            .iter()
            .fold(pending.result.size.max(0) as u64, |sum, file| {
                sum.saturating_add(file.size)
            });
        if let Err(err) = auto_merge::before_publish(db, parent, bytes).and_then(|()| {
            if db.auto_eligible(group)? {
                Ok(())
            } else {
                Err(AppError::User(
                    crate::i18n::text(
                        "原片已变化，已停止自动合并",
                        "Originals changed. Automatic merge stopped.",
                    )
                    .into(),
                ))
            }
        }) {
            discard_merge_work(receipt, parent, &pending.session.id);
            return Err(err);
        }
    }
    committing();
    finish_merge_registration(db, receipt, parent, pending).await
}

/// 把合并产物登记成一条普通录像，媒体库才能挂上弹幕轨、继续导出/删除。
fn merge_registration(
    id: String,
    room_id: &str,
    merged: &PostResult,
    danmaku: Option<&std::path::Path>,
) -> MergeRegistration {
    let (video_width, video_height) = merged
        .video_width
        .zip(merged.video_height)
        .filter(|&(w, h)| w > 0 && h > 0)
        .unzip();
    MergeRegistration {
        id,
        room_id: room_id.to_string(),
        ended_at: now_ts(),
        duration_ms: i64::try_from(merged.duration_ms.unwrap_or(0)).unwrap_or(i64::MAX),
        danmaku_path: danmaku.map(|path| path.to_string_lossy().into_owned()),
        danmaku_count: danmaku.map(count_lines).unwrap_or(0),
        video_width,
        video_height,
        mixed_dimensions: merged.mixed_dimensions,
    }
}

fn merged_session(registration: MergeRegistration, merged: &PostResult) -> RecordSession {
    let (video_width, video_height) = registration
        .video_width
        .zip(registration.video_height)
        .or_else(|| merged.video_width.zip(merged.video_height))
        .filter(|&(w, h)| w > 0 && h > 0)
        .unzip();
    RecordSession {
        id: registration.id,
        room_id: registration.room_id,
        started_at: registration.ended_at - registration.duration_ms / 1000,
        ended_at: Some(registration.ended_at),
        status: "finished".into(),
        media_kind: omnirec_ipc::MediaKind::Merge,
        reason: Some("merge".into()),
        file_path: Some(merged.path.clone()),
        file_size: merged.size,
        duration_ms: registration.duration_ms,
        quality: None,
        video_width,
        video_height,
        output_mixed_dimensions: registration.mixed_dimensions.or(merged.mixed_dimensions),
        quality_history: Vec::new(),
        line: None,
        error: None,
        danmaku_path: registration.danmaku_path,
        danmaku_count: registration.danmaku_count,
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
    }
}

fn count_lines(path: &std::path::Path) -> i64 {
    std::fs::File::open(path)
        .map(std::io::BufReader::new)
        .map(|reader| {
            std::io::BufRead::lines(reader)
                .filter(|line| line.as_ref().is_ok_and(|line| !line.trim().is_empty()))
                .count() as i64
        })
        .unwrap_or(0)
}

/// Preserve the validated video even if a recorded chat track is unavailable.
fn merge_ass(chat: &mut postprocess::MergedChat, video: &Path) {
    if let Some(track) = &chat.path {
        let canvas = crate::post::probe_display_size_sync(video)
            .map(|(width, height)| postprocess::AssCanvas::new(width, height))
            .unwrap_or_default();
        if let Err(e) = postprocess::write_danmaku_ass_if_missing_for_canvas(track, canvas) {
            chat.warnings.push(e.to_string());
        }
    }
}

struct MergePlan {
    rows: Vec<RecordSession>,
    output_dir: Option<PathBuf>,
    files: Vec<PathBuf>,
    #[cfg(test)]
    danmaku: Vec<postprocess::DanmakuSource>,
    #[cfg(test)]
    total_ms: i64,
    room_id: Option<String>,
    /// 数据库有记录、但磁盘上找不到的片段；调用方必须报错，不能静默少合一段。
    missing: Vec<String>,
}

/// 不同组按最早开录时间排序，同组按片号排序；与勾选顺序无关。
/// 视频、弹幕、时长必须来自同一批片段，否则少一段视频就会让后续弹幕错位。
/// 缺文件的片段不再静默跳过：记进 `missing`，由调用方中止整次合并。
fn merge_plan(mut sessions: Vec<RecordSession>) -> MergePlan {
    // Keep groups chronological and use the durable clip number within a group,
    // even when the wall clock went backwards during recording.
    let mut starts = std::collections::HashMap::new();
    for s in &sessions {
        let group = s.group_id.as_ref().unwrap_or(&s.id);
        let first = starts.entry(group.clone()).or_insert(s.started_at);
        *first = (*first).min(s.started_at);
    }
    sessions.sort_by(|a, b| {
        let ga = a.group_id.as_ref().unwrap_or(&a.id);
        let gb = b.group_id.as_ref().unwrap_or(&b.id);
        (starts[ga], ga, a.clip_index, a.started_at, &a.id).cmp(&(
            starts[gb],
            gb,
            b.clip_index,
            b.started_at,
            &b.id,
        ))
    });
    let room_id = sessions.first().map(|session| session.room_id.clone());
    let output_dir = sessions
        .first()
        .and_then(|s| s.file_path.as_deref())
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .and_then(Path::parent)
        .map(Path::to_owned);
    #[cfg(test)]
    let total_ms: i64 = sessions
        .iter()
        .map(|session| session.duration_ms.max(0))
        .sum();
    #[cfg(test)]
    let danmaku = sessions
        .iter()
        .map(|session| postprocess::DanmakuSource {
            jsonl: session.danmaku_path.as_ref().map(PathBuf::from),
            duration_ms: session.duration_ms.max(0),
        })
        .collect();
    let mut missing = Vec::new();
    let mut files = Vec::new();
    let mut sources = Vec::with_capacity(sessions.len());
    let mut all_sources_ready = true;
    let rows = sessions.clone();
    for session in sessions {
        let source_candidate = session
            .source_path
            .as_deref()
            .filter(|_| !session.source_deleted)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .filter(|path| {
                path.is_absolute()
                    && path
                        .metadata()
                        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
            });
        match source_candidate {
            Some(path) => sources.push(path),
            None => all_sources_ready = false,
        }
        match session.file_path {
            Some(path)
                if Path::new(&path).is_absolute()
                    && Path::new(&path)
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.len() > 0) =>
            {
                files.push(PathBuf::from(path))
            }
            Some(path) => missing.push(path),
            None => missing.push(format!("{}（无文件路径）", session.id)),
        }
    }
    // 主文件混用封装（如某段已转 mp4、另一段仍是 flv）时，若所有会话都还保留完好的
    // 原始 source_path 且封装统一，优先直接同封装合并，省去后续无损 remux 中间步骤。
    if missing.is_empty()
        && postprocess::containers_are_mixed(&files)
        && all_sources_ready
        && sources.len() == files.len()
        && !postprocess::containers_are_mixed(&sources)
    {
        files = sources;
    }
    MergePlan {
        rows,
        output_dir,
        files,
        #[cfg(test)]
        danmaku,
        #[cfg(test)]
        total_ms,
        room_id,
        missing,
    }
}

/// 缺段时给用户一句能定位的提示，并阻止“少合一段也算成功”。
fn missing_files_error(missing: &[String]) -> AppError {
    let shown: Vec<&str> = missing.iter().take(5).map(String::as_str).collect();
    let more = missing.len().saturating_sub(shown.len());
    let suffix = if more > 0 {
        format!(" 等 {} 段", missing.len())
    } else {
        String::new()
    };
    AppError::User(format!(
        "有 {} 段录像文件不存在、为空或无法读取，已停止合并：{}{suffix}",
        missing.len(),
        shown.join("、")
    ))
}

/// 只有所有源都探测成功才使用容器时长，避免一段失败后偏移半新半旧。
#[cfg(test)]
fn actual_total_ms(durations: &[Option<i64>]) -> Option<i64> {
    if durations.is_empty() || durations.iter().any(Option::is_none) {
        return None;
    }
    Some(durations.iter().map(|value| value.unwrap_or(0)).sum())
}

#[cfg(test)]
fn retime_danmaku_sources(
    mut sources: Vec<postprocess::DanmakuSource>,
    durations: &[Option<i64>],
) -> Vec<postprocess::DanmakuSource> {
    if sources.len() != durations.len() || durations.iter().any(Option::is_none) {
        return sources;
    }
    for (source, duration) in sources.iter_mut().zip(durations) {
        source.duration_ms = duration.unwrap_or(source.duration_ms);
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, started_at: i64, file: PathBuf) -> RecordSession {
        RecordSession {
            id: id.into(),
            room_id: "room".into(),
            started_at,
            ended_at: Some(started_at + 60),
            status: "finished".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: Some("stopped".into()),
            file_path: Some(file.display().to_string()),
            file_size: 1,
            duration_ms: 60_000,
            quality: None,
            video_width: None,
            video_height: None,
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
        }
    }

    #[tokio::test]
    async fn stale_merge_checkpoint_restarts_instead_of_locking_the_group() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let first = session("a", 1, dir.path().join("a.mp4"));
        let second = session("b", 2, dir.path().join("b.mp4"));
        let plan = merge_plan(vec![first.clone(), second.clone()]);
        let work_id = uuid::Uuid::new_v4().to_string();
        let work = merge_publication::work_dir(dir.path(), &work_id).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let receipt = dir.path().join("pending.json");
        let pending = PendingMerge {
            edit: None,
            sidecars: Vec::new(),
            result: PostResult {
                overlap_message: None,
                kind: "merge".into(),
                path: "out.mp4".into(),
                size: 10,
                duration_ms: Some(120_000),
                video_width: None,
                video_height: None,
                mixed_dimensions: None,
                shortfall_ms: None,
                warning: None,
                message: None,
            },
            session: MergeRegistration {
                id: work_id.clone(),
                room_id: "room".into(),
                ended_at: 2,
                duration_ms: 120_000,
                danmaku_path: None,
                danmaku_count: 0,
                video_width: None,
                video_height: None,
                mixed_dimensions: None,
            },
            sha256: None,
        };
        std::fs::write(
            &receipt,
            serde_json::to_vec(&merge_publication::Journal::Ready(Box::new(pending))).unwrap(),
        )
        .unwrap();

        // No out.mp4 and no destination: this used to return Path(dir) forever.
        let err = execute_merge(&db, &receipt, plan, None).await.unwrap_err();
        assert!(
            matches!(err, AppError::User(_)),
            "应重新进入缺文件校验而不是永久 Path 错误：{err}"
        );
        assert!(!work.exists(), "失效工作目录应被清理");
        assert!(
            matches!(
                merge_publication::load(&receipt).unwrap(),
                merge_publication::Journal::Encoding { .. }
            ),
            "登记单应重开为新的 Encoding，允许下次重新合并"
        );
    }

    #[tokio::test]
    async fn merge_lock_distinguishes_selections_with_equal_prefixes() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let jobs = crate::jobs::Jobs::new();
        let records = |id: &str| {
            vec![
                session("alpha", 1, dir.path().join("missing-a.mp4")),
                session(id, 2, dir.path().join("missing-b.mp4")),
            ]
        };
        // Both sorted ID lists hash to the Base64URL prefix "B7".
        let dir_pending = dir.path().join("pending-merges");
        std::fs::create_dir_all(&dir_pending).unwrap();
        let lock_path = dir_pending.join(format!(
            "{}.lock",
            merge_lock_key(&["alpha", "56"]).unwrap()
        ));
        let held = std::fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        held.try_lock().unwrap();
        let same = run_merge(&db, &jobs, dir.path(), records("56"), None)
            .await
            .unwrap_err();
        assert!(same.to_string().contains("正忙"));
        let other = run_merge(&db, &jobs, dir.path(), records("94"), None)
            .await
            .unwrap_err();
        assert!(other.to_string().contains("录像文件不存在"), "{other}");
    }

    #[test]
    fn room_merge_skips_only_empty_attempts() {
        let mut row = session("empty", 10, PathBuf::new());
        row.file_size = 0;
        row.file_path = None;
        for status in ["failed", "aborted"] {
            row.status = status.into();
            assert!(!room_merge_candidate(&row));
            assert_eq!(merge_plan(vec![row.clone()]).missing.len(), 1);
        }
        row.source_path = Some("master.flv".into());
        assert!(room_merge_candidate(&row));
        // 0 字节失败尝试：父目录在线、成品不存在或为 0 字节、且无遗留分片时跳过整房合并。
        let dir = tempfile::tempdir().unwrap();
        let placeholder = dir.path().join("zero.flv");
        std::fs::write(&placeholder, []).unwrap();
        let mut zero_attempt = session("zero", 11, placeholder.clone());
        zero_attempt.status = "failed".into();
        zero_attempt.file_size = 0;
        zero_attempt.source_path = zero_attempt.file_path.clone();
        assert!(!room_merge_candidate(&zero_attempt));
        std::fs::remove_file(&placeholder).unwrap();
        assert!(!room_merge_candidate(&zero_attempt));
        // 若仍有待恢复分片，不能跳过。
        std::fs::write(crate::segment::part_name(&placeholder, 0), b"ts").unwrap();
        assert!(room_merge_candidate(&zero_attempt));
        // 父目录离线（卷未挂载）时不能静默跳过。
        let mut offline = session(
            "offline",
            12,
            dir.path().join("missing-vol").join("zero.flv"),
        );
        offline.status = "failed".into();
        offline.file_size = 0;
        offline.source_path = offline.file_path.clone();
        assert!(room_merge_candidate(&offline));
        row.source_path = None;
        row.status = "finished".into();
        assert!(room_merge_candidate(&row));
        assert_eq!(merge_plan(vec![row]).missing.len(), 1);
    }

    #[test]
    fn room_merge_snapshot_rejects_newly_finished_clip_after_initial_read() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test("INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES ('room','bilibili','1','test','a','t',0,0)").unwrap();
        let clip_a = dir.path().join("a.flv");
        let clip_b = dir.path().join("b.flv");
        std::fs::write(&clip_a, b"aaa").unwrap();
        std::fs::write(&clip_b, b"bbb").unwrap();
        db.create_session(&session("a", 10, clip_a)).unwrap();
        let initial: Vec<String> = list_room_merge_candidates(&db, "room")
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(initial, vec!["a"]);
        assert_eq!(
            verify_locked_room_merge_snapshot(&db, "room", &initial)
                .unwrap()
                .len(),
            1
        );
        // 模拟初读与加锁之间新增完成片段 b：不能静默少合并，必须拒绝并提示刷新（R-03）。
        db.create_session(&session("b", 20, clip_b)).unwrap();
        let err = verify_locked_room_merge_snapshot(&db, "room", &initial).unwrap_err();
        assert!(err.to_string().contains("刷新媒体库"), "{err}");
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg 和 ffprobe"]
    async fn merge_61_clips_retries_registration() {
        use std::path::PathBuf;
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test("INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES ('r','bilibili','1','test','a','t',0,0)").unwrap();
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let original = dir.join("original.mp4");
        assert!(tokio::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=160x120:rate=10",
                "-t",
                "1",
                "-c:v",
                "libx264"
            ])
            .arg(&original)
            .status()
            .await
            .unwrap()
            .success());
        let mut sessions = Vec::new();
        for i in 0..61 {
            let file = dir.join(format!("clip{i}.mp4"));
            std::fs::copy(&original, &file).unwrap();
            let mut rec = session(&format!("c{i}"), 100 - i, file);
            rec.room_id = "r".into();
            rec.duration_ms = 1000;
            rec.group_id = Some("c0".into());
            rec.clip_index = i as _;
            if i == 0 {
                db.create_session(&rec).unwrap();
            } else {
                db.create_clip(&rec, "c0", i, Some("duration")).unwrap();
            }
            sessions.push(rec);
        }
        assert_eq!(db.media_group_items("c0").unwrap().len(), 61);
        let jobs = crate::jobs::Jobs::new();
        let mut incomplete = sessions.clone();
        incomplete[30].file_path = None;
        assert!(run_merge(&db, &jobs, &dir, incomplete, None).await.is_err());
        db.exec_batch_for_test("CREATE TRIGGER refuse BEFORE INSERT ON media_file BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(run_merge(&db, &jobs, &dir, sessions.clone(), None)
            .await
            .is_err());
        assert_eq!(db.retention_rows().unwrap().len(), 1);
        let produced = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("合并-")
            })
            .unwrap();
        let modified = produced.metadata().unwrap().modified().unwrap();
        db.exec_batch_for_test("DROP TRIGGER refuse; CREATE TRIGGER refuse BEFORE UPDATE OF last_session_id ON room BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(run_merge(&db, &jobs, &dir, sessions.clone(), None)
            .await
            .is_err());
        assert_eq!(db.retention_rows().unwrap().len(), 1);
        db.exec_batch_for_test("DROP TRIGGER refuse;").unwrap();
        // Missing inputs prove the retry only registers the existing file.
        std::fs::remove_file(dir.join("clip0.mp4")).unwrap();
        let out = run_merge(&db, &jobs, &dir, sessions, None).await.unwrap();
        assert_eq!(Path::new(&out.path), produced);
        assert_eq!(modified, produced.metadata().unwrap().modified().unwrap());
        let probe = tokio::process::Command::new(crate::ffmpeg::probe_binary().unwrap())
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-count_frames",
                "-show_entries",
                "stream=nb_read_frames:format=duration",
                "-of",
                "json",
            ])
            .arg(PathBuf::from(&out.path))
            .output()
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        assert_eq!(json["streams"][0]["nb_read_frames"], "610");
        assert!(
            (json["format"]["duration"]
                .as_str()
                .unwrap()
                .parse::<f64>()
                .unwrap()
                - 61.0)
                .abs()
                < 0.1
        );
        assert_eq!(db.retention_rows().unwrap().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn pending_manifest_blocks_merge_and_file_deletion_of_any_clip_in_its_group() {
        let db = fixture_db();
        let first = session("first", 1, PathBuf::from("first.mp4"));
        let mut second = session("second", 2, PathBuf::from("second.mp4"));
        second.group_id = Some(first.id.clone());
        db.create_session(&first).unwrap();
        db.create_clip(&second, &first.id, 1, None).unwrap();
        db.set_split_manifest(&first.id, Some("pending.split.json"))
            .unwrap();
        assert!(ensure_merge_finalized(&db, std::slice::from_ref(&second)).is_err());
        assert!(require_recording_files_removable(&db, &second.id).is_err());
        db.set_split_manifest(&first.id, None).unwrap();
        require_recording_files_removable(&db, &second.id).unwrap();
        ensure_merge_finalized(&db, &[second]).unwrap();
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg 和 ffprobe"]
    async fn room_merge_rejects_incomplete_inputs_and_preserves_both_clips() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let jobs = crate::jobs::Jobs::new();
        let mut clips = Vec::new();
        let mut frames = Vec::new();
        async fn decoded_frames(path: &Path) -> Vec<String> {
            let output = crate::process::background_async(crate::ffmpeg::binary())
                .args(["-v", "error", "-i"])
                .arg(path)
                .args(["-f", "framemd5", "-"])
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(|l| l.rsplit(',').next().unwrap().trim().to_owned())
                .collect()
        }
        for (index, color) in ["red", "blue"].into_iter().enumerate() {
            let file = dir.path().join(format!("{color}.mp4"));
            assert!(crate::process::background_async(crate::ffmpeg::binary())
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={color}:size=160x120:rate=10"),
                    "-t",
                    "1",
                    "-c:v",
                    "libx264"
                ])
                .arg(&file)
                .status()
                .await
                .unwrap()
                .success());
            frames.extend(decoded_frames(&file).await);
            clips.push(session(color, (index * 2) as i64, file));
        }
        assert_eq!(frames.len(), 20);
        assert_ne!(frames[0], frames[10]);
        let placeholder = dir.path().join("empty.mp4");
        let mut empty = session("empty", 1, placeholder.clone());
        empty.file_size = 0;
        empty.status = "aborted".into();
        clips.insert(1, empty);
        let candidates = || {
            clips
                .iter()
                .filter(|c| room_merge_candidate(c))
                .cloned()
                .collect()
        };
        std::fs::write(&placeholder, []).unwrap();
        let part = crate::segment::part_name(&placeholder, 0);
        std::fs::write(&part, b"pending").unwrap();
        assert!(run_merge(&db, &jobs, dir.path(), candidates(), None)
            .await
            .is_err());
        std::fs::write(&placeholder, b"invalid container").unwrap();
        assert!(run_merge(&db, &jobs, dir.path(), candidates(), None)
            .await
            .is_err());
        assert!(db.list_sessions(Some("room"), 50, 0).unwrap().is_empty());
        assert!(!dir.path().read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("合并-")));
        std::fs::remove_file(part).unwrap();
        std::fs::write(&placeholder, []).unwrap();
        let merged = run_merge(&db, &jobs, dir.path(), candidates(), None)
            .await
            .unwrap();
        let out = Path::new(&merged.path);
        assert_eq!(decoded_frames(out).await, frames);
        assert_eq!(crate::post::media_duration_ms(out).await, Some(2000));
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg 和 ffprobe"]
    async fn flv_merge_measures_output_and_repairs_legacy_receipt() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let jobs = crate::jobs::Jobs::new();
        let mut clips = Vec::new();
        for (i, (color, seconds)) in [("red", "200"), ("blue", "5")].into_iter().enumerate() {
            // 合并取消走全局登记表，按 session id 建键；并行跑其它合并用例时不能共用 red/blue。
            let session_id = format!("flv-merge-{color}");
            let file = dir.path().join(format!("{color}.flv"));
            let status = crate::process::background_async(crate::ffmpeg::binary())
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color={color}:s=80x60:r=5"),
                    "-t",
                    seconds,
                    "-c:v",
                    "libx264",
                    "-bf",
                    "0",
                ])
                .arg(&file)
                .status()
                .await
                .unwrap();
            assert!(status.success());
            if i == 1 {
                let mut bytes = std::fs::read(&file).unwrap();
                let key = b"duration\0";
                let pos = bytes.windows(key.len()).position(|p| p == key).unwrap() + key.len();
                bytes[pos..pos + 8].copy_from_slice(&8.5_f64.to_be_bytes());
                // Only damage the final FLV previous-tag size.
                *bytes.last_mut().unwrap() ^= 1;
                std::fs::write(&file, bytes).unwrap();
            }
            clips.push(session(&session_id, i as i64, file));
        }
        db.exec_batch_for_test("CREATE TRIGGER refuse BEFORE INSERT ON media_file BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(run_merge(&db, &jobs, dir.path(), clips.clone(), None)
            .await
            .is_err());
        let receipt = std::fs::read_dir(dir.path().join("pending-merges"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(old["result"]["durationMs"], 205_000);
        assert_eq!(old["result"]["shortfallMs"], 3500);
        assert!(old["session"].get("burnState").is_none());
        old["result"].as_object_mut().unwrap().remove("durationMs");
        old["result"].as_object_mut().unwrap().remove("shortfallMs");
        old["session"]["durationMs"] = 208_500.into();
        let legacy = serde_json::to_vec(&old).unwrap();
        std::fs::write(&receipt, &legacy).unwrap();
        db.exec_batch_for_test("DROP TRIGGER refuse;").unwrap();
        let result = run_merge(&db, &jobs, dir.path(), clips.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            (result.duration_ms, result.shortfall_ms),
            (Some(205_000), Some(3500))
        );
        // Simulate an older app having committed the row but failed to remove its receipt.
        db.exec_batch_for_test("UPDATE record_session SET duration_ms=208500 WHERE reason='merge'")
            .unwrap();
        std::fs::write(&receipt, &legacy).unwrap();
        let replay = run_merge(&db, &jobs, dir.path(), clips, None)
            .await
            .unwrap();
        assert_eq!(replay.path, result.path);
        let rows = db.list_sessions(Some("room"), 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].duration_ms, 205_000);
    }

    #[tokio::test]
    async fn merge_receipt_reuses_staged_artifacts_after_write_failure_and_dir_rename() {
        use super::merge_publication;
        let db = fixture_db();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("staging-root");
        std::fs::create_dir(&root).unwrap();
        let work_id = uuid::Uuid::new_v4().to_string();
        let dir = merge_publication::work_dir(&root, &work_id).unwrap();
        let staged = merge_publication::prepare(&dir).unwrap();
        std::fs::write(&staged, b"already validated video").unwrap();
        std::fs::write(staged.with_extension("jsonl"), b"{\"t\":1}\n").unwrap();
        let receipt = root.join("pending.json");
        let mut pending = PendingMerge {
            edit: None,
            result: PostResult {
                overlap_message: None,
                kind: "merge".into(),
                path: "out.mp4".into(),
                size: staged.metadata().unwrap().len() as i64,
                duration_ms: Some(1_000),
                video_width: None,
                video_height: None,
                mixed_dimensions: None,
                shortfall_ms: None,
                message: None,
                warning: None,
            },
            session: MergeRegistration {
                id: work_id,
                room_id: "room".into(),
                ended_at: 1,
                duration_ms: 1_000,
                danmaku_path: Some("out.jsonl".into()),
                danmaku_count: 1,
                video_width: None,
                video_height: None,
                mixed_dimensions: None,
            },
            sidecars: merge_publication::sidecars(&staged).unwrap(),
            sha256: Some(crate::fsutil::file_sha256(&staged).unwrap()),
        };
        merge_publication::checkpoint(&dir, &pending).unwrap();
        std::fs::create_dir(&receipt).unwrap(); // The journal's rename is refused.
        assert!(merge_publication::publish(&receipt, &root, &mut pending).is_err());
        assert!(staged.exists());
        assert!(!root.join(&pending.result.path).exists());
        std::fs::remove_dir(&receipt).unwrap();
        db.exec_batch_for_test("CREATE TRIGGER fail BEFORE INSERT ON media_file BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        let recovered = merge_publication::staged_checkpoint(&dir).unwrap().unwrap();
        assert!(finish_merge_registration(&db, &receipt, &root, recovered)
            .await
            .is_err());
        let moved = tmp.path().join("renamed-staging-root");
        std::fs::rename(&root, &moved).unwrap();
        let receipt = moved.join("pending.json");
        let read_pending = || match merge_publication::load(&receipt).unwrap() {
            merge_publication::Journal::Ready(pending) => *pending,
            _ => panic!("expected ready receipt"),
        };
        let recovered = read_pending();
        assert!(Path::new(&recovered.result.path).is_relative());
        db.exec_batch_for_test("DROP TRIGGER fail").unwrap();
        let output = moved.join(&recovered.result.path);
        let journal = std::fs::read(&receipt).unwrap();
        for path in [output.clone(), output.with_extension("jsonl")] {
            let original = std::fs::read(&path).unwrap();
            let modified = path.metadata().unwrap().modified().unwrap();
            let corrupt = vec![0; original.len()];
            std::fs::write(&path, &corrupt).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            let error = finish_merge_registration(&db, &receipt, &moved, read_pending())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("内容已改变"));
            assert!(db.list_sessions(Some("room"), 10, 0).unwrap().is_empty());
            assert_eq!(std::fs::read(&receipt).unwrap(), journal);
            assert_eq!(std::fs::read(&path).unwrap(), corrupt);
            std::fs::write(path, original).unwrap();
        }
        let mut legacy = read_pending();
        legacy.sha256 = None;
        let err = finish_merge_registration(&db, &receipt, &moved, legacy)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("缺少内容校验值"));
        assert_eq!(std::fs::read(&receipt).unwrap(), journal);
        let (out, merged_session_id) =
            finish_merge_registration(&db, &receipt, &moved, read_pending())
                .await
                .unwrap();
        assert_eq!(
            merged_session_id,
            db.list_sessions(Some("room"), 10, 0).unwrap()[0].id
        );
        assert_eq!(
            std::fs::read(&out.path).unwrap(),
            b"already validated video"
        );
        let items = db.list_sessions(Some("room"), 10, 0).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].file_path.as_ref(), Some(&out.path));
        assert_eq!(
            Path::new(items[0].danmaku_path.as_ref().unwrap()),
            Path::new(&out.path).with_extension("jsonl")
        );
        assert_eq!(items[0].danmaku_count, 1);
        assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires FFmpeg and ffprobe"]
    async fn merge_of_locked_chat_keeps_video_and_other_tracks_with_warning() {
        use std::os::windows::fs::OpenOptionsExt;
        let db = fixture_db();
        let temp = tempfile::tempdir().unwrap();
        let jobs = crate::jobs::Jobs::new();
        let mut clips = Vec::new();
        for i in 0..2 {
            let path = temp.path().join(format!("clip-{i}.flv"));
            let status = crate::process::background_async(crate::ffmpeg::binary())
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=blue:s=96x64:r=10:d=1",
                    "-c:v",
                    "libx264",
                    "-bf",
                    "0",
                ])
                .arg(&path)
                .status()
                .await
                .unwrap();
            assert!(status.success());
            let track = path.with_extension("jsonl");
            std::fs::write(&track, format!("{{\"t\":100,\"c\":\"{i}\"}}\n")).unwrap();
            let mut clip = session(&format!("clip{i}"), 100 + i, path);
            clip.danmaku_path = Some(track.display().to_string());
            clip.danmaku_count = 1;
            db.create_session(&clip).unwrap();
            clips.push(clip);
        }
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(clips[0].danmaku_path.as_ref().unwrap())
            .unwrap();
        let merged = run_merge(&db, &jobs, temp.path(), clips.clone(), None)
            .await
            .unwrap();
        assert!(merged.warning.as_ref().unwrap().contains("clip-0.jsonl"));
        let result_track = Path::new(&merged.path).with_extension("jsonl");
        let line: serde_json::Value =
            serde_json::from_slice(&std::fs::read(result_track).unwrap()).unwrap();
        assert_eq!(line["c"], "1");
        assert!(line["t"].as_i64().unwrap() >= 1_000);
        assert!(
            crate::post::media_duration_ms(Path::new(&merged.path))
                .await
                .unwrap()
                >= 1_900
        );
        drop(exclusive);
        let complete = run_merge(&db, &jobs, temp.path(), clips, None)
            .await
            .unwrap();
        assert!(complete.warning.is_none());
        assert_eq!(
            count_lines(&Path::new(&complete.path).with_extension("jsonl")),
            2
        );
    }

    #[test]
    fn stale_merge_receipt_cleanup_honors_cutoff_and_historical_absolute_targets() {
        let root = tempfile::tempdir().unwrap();
        let pending = root.path().join("pending-merges");
        let media = root.path().join("media");
        let historical = root.path().join("historical-media");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&historical).unwrap();

        let cutoff = std::time::SystemTime::now();
        let newer = cutoff + std::time::Duration::from_secs(60 * 60);
        let older = cutoff - std::time::Duration::from_secs(60 * 60);
        let write_receipt =
            |name: &str, value: serde_json::Value, modified: std::time::SystemTime| {
                let path = pending.join(name);
                std::fs::write(&path, value.to_string()).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                path
            };

        let new_encoding = write_receipt(
            "new-encoding.json",
            serde_json::json!({"work": uuid::Uuid::new_v4().to_string()}),
            newer,
        );
        let new_unrecoverable = write_receipt(
            "new-unrecoverable.json",
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path":"gone-new.mp4","size":1},
                "session": {"id": uuid::Uuid::new_v4().to_string(), "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            }),
            newer,
        );
        let old_unrecoverable = write_receipt(
            "old-unrecoverable.json",
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path":"gone-old.mp4","size":1},
                "session": {"id": uuid::Uuid::new_v4().to_string(), "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            }),
            older,
        );

        // 成品位于曾使用的历史媒体目录（不在当前 media_dirs 索引内），绝对路径仍存在。
        let absolute_target = historical.join("merge-published.mp4");
        std::fs::write(&absolute_target, b"published").unwrap();
        let historical_absolute = write_receipt(
            "historical-absolute.json",
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path": absolute_target.display().to_string(), "size":9},
                "session": {"id": uuid::Uuid::new_v4().to_string(), "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            }),
            older,
        );

        // 绝对路径成品已不在，但同目录下的暂存工作目录 out.mp4 仍可发布。
        let historical_id = uuid::Uuid::new_v4().to_string();
        let historical_work = historical.join(format!(".omnirec-merge-{historical_id}"));
        std::fs::create_dir_all(&historical_work).unwrap();
        std::fs::write(historical_work.join("out.mp4"), b"staged").unwrap();
        let historical_staged = write_receipt(
            "historical-staged.json",
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path": historical.join("merge-not-published.mp4").display().to_string(), "size":6},
                "session": {"id": historical_id, "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            }),
            older,
        );

        cleanup_stale_merge_receipts(&pending, std::slice::from_ref(&media), Some(cutoff));

        assert!(
            new_encoding.exists(),
            "cutoff 之后的新 Encoding 登记单必须跳过"
        );
        assert!(new_unrecoverable.exists(), "cutoff 之后的新登记单必须跳过");
        assert!(
            !old_unrecoverable.exists(),
            "cutoff 之前不可恢复的废弃登记单应清理"
        );
        assert!(
            historical_absolute.exists(),
            "位于历史媒体目录但绝对路径成品仍存在的登记单必须保留"
        );
        assert!(
            historical_staged.exists(),
            "绝对路径父目录下仍有 .omnirec-merge-*/out.mp4 的登记单必须保留"
        );
    }

    #[test]
    fn stale_merge_receipts_clean_only_unrecoverable_entries() {
        let root = tempfile::tempdir().unwrap();
        let pending = root.path().join("pending-merges");
        let media = root.path().join("media");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        let staged_id = uuid::Uuid::new_v4().to_string();
        let staged_work = media.join(format!(".omnirec-merge-{staged_id}"));
        std::fs::create_dir_all(&staged_work).unwrap();
        std::fs::write(staged_work.join("out.mp4"), b"staged").unwrap();
        std::fs::write(
            pending.join("staged.json"),
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path":"merge-1.mp4","size":6},
                "session": {"id": staged_id, "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            })
            .to_string(),
        )
        .unwrap();

        let target_id = uuid::Uuid::new_v4().to_string();
        std::fs::write(media.join("merge-existing.mp4"), b"published").unwrap();
        std::fs::write(
            pending.join("target-exists.json"),
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path":"merge-existing.mp4","size":9},
                "session": {"id": target_id, "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            })
            .to_string(),
        )
        .unwrap();

        let gone_id = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            pending.join("unrecoverable.json"),
            serde_json::json!({
                "sidecars": [],
                "result": {"kind":"merge","path":"merge-gone.mp4","size":1},
                "session": {"id": gone_id, "durationMs": 1, "endedAt": 1, "roomId": "r"},
                "sha256": "x"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            pending.join("encoding-orphan.json"),
            serde_json::json!({"work": uuid::Uuid::new_v4().to_string()}).to_string(),
        )
        .unwrap();
        let corrupt = pending.join("corrupt.json");
        std::fs::write(&corrupt, b"{bad").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&corrupt)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let user_file = pending.join("keep.txt");
        std::fs::write(&user_file, b"user").unwrap();

        cleanup_stale_merge_receipts(&pending, std::slice::from_ref(&media), None);

        assert!(
            pending.join("staged.json").exists(),
            "仍可发布的暂存登记单不能删"
        );
        assert!(
            pending.join("target-exists.json").exists(),
            "目标成品仍在的登记单不能删"
        );
        assert!(!pending.join("unrecoverable.json").exists());
        assert!(!pending.join("encoding-orphan.json").exists());
        assert!(!corrupt.exists());
        assert!(
            staged_work.join("out.mp4").exists(),
            "清理登记单不碰暂存文件或用户文件"
        );
        assert_eq!(std::fs::read(&user_file).unwrap(), b"user");
    }

    #[tokio::test]
    async fn missing_source_stays_recoverable_across_manual_and_post_cleanup() {
        let db = fixture_db();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.flv");
        let held = root.path().join("held.flv");
        let main = root.path().join("converted.mp4");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&main, b"invalid main").unwrap();
        let mut clip = session("clip", 1, main.clone());
        clip.source_path = Some(source.display().to_string());
        clip.post_mode = "convert".into();
        db.create_clip(&clip, "clip", 0, None).unwrap();
        let source_state = || {
            db.media_files("clip")
                .unwrap()
                .into_iter()
                .find(|file| file.role == "source")
                .unwrap()
                .state
        };
        std::fs::rename(&source, &held).unwrap();
        assert_eq!(
            remove_session_source(&db, "clip", &source, &main)
                .await
                .unwrap(),
            crate::post::TrashOutcome::AlreadyMissing
        );
        // 模拟主文件校验期间源文件被移走，及自动清理/后处理重试的同一入口。
        assert_eq!(
            crate::post::trash_source(&db, "clip", &source)
                .await
                .unwrap(),
            crate::post::TrashOutcome::AlreadyMissing
        );
        assert!(!db.get_session("clip").unwrap().unwrap().source_deleted);
        assert_eq!(source_state(), "missing");
        assert!(!db.media_group_items("clip").unwrap()[0].has_source);
        std::fs::rename(&held, &source).unwrap();
        assert_eq!(source_state(), "present");
        assert!(db.media_group_items("clip").unwrap()[0].has_source);
        assert!(remove_session_source(&db, "clip", &source, &main)
            .await
            .is_err());
        assert_eq!(std::fs::read(source).unwrap(), b"original");
    }

    #[test]
    fn recording_reveal_falls_back_only_within_the_requested_scope() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let mut last = session("b", 2, file("b.mp4"));
        last.source_path = Some(file("b.flv").display().to_string());
        last.burn_path = Some(file("b.burn.mp4").display().to_string());
        db.create_session(&session("a", 1, file("a.mp4"))).unwrap();
        db.create_clip(&last, "a", 1, None).unwrap();
        for name in ["a.mp4", "b.mp4", "b.flv", "b.burn.mp4"] {
            std::fs::write(file(name), b"test").unwrap();
        }
        let target = || recording_target(&db, "b", true).unwrap();
        assert_eq!(target(), RevealTarget::File(file("b.mp4")));
        std::fs::remove_file(file("b.mp4")).unwrap();
        assert_eq!(target(), RevealTarget::File(file("b.flv")));
        db.set_source_deleted("b", true).unwrap();
        assert_eq!(target(), RevealTarget::File(file("b.burn.mp4")));
        std::fs::remove_file(file("b.burn.mp4")).unwrap();
        assert!(recording_target(&db, "b", false).is_err());
        assert_eq!(target(), RevealTarget::File(file("a.mp4")));
        std::fs::remove_file(file("a.mp4")).unwrap();
        assert_eq!(target(), RevealTarget::Directory(dir.path().to_owned()));
        dir.close().unwrap();
        assert!(recording_target(&db, "b", true).is_err());
    }

    #[test]
    fn missing_recording_requires_an_unchanged_group_and_preserves_sidecars() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("a.mp4");
        let mut first = session("a", 1, main.clone());
        let chat = main.with_extension("jsonl");
        std::fs::write(&chat, "chat").unwrap();
        first.danmaku_path = Some(chat.display().to_string());
        db.create_session(&first).unwrap();
        let mut last = session("b", 2, dir.path().join("b.mp4"));
        let source = dir.path().join("b.flv");
        let burn = dir.path().join("b.burn.mp4");
        last.source_path = Some(source.display().to_string());
        last.burn_path = Some(burn.display().to_string());
        db.create_clip(&last, "a", 1, None).unwrap();
        let ids = ["a".to_string(), "b".to_string()];
        let forget = |expected: &[String]| {
            forget_missing_recording(&db, "a", &db.group_sessions("a").unwrap(), expected)
        };
        assert!(forget(&ids[..1]).is_err());
        assert!(forget(&["a".into(), "a".into()]).is_err());
        let mut unresolved = db.group_sessions("a").unwrap();
        unresolved[1].source_path = Some("relative.flv".into());
        assert!(forget_missing_recording(&db, "a", &unresolved, &ids).is_err());
        for path in [main, source, burn] {
            std::fs::write(&path, "restored").unwrap();
            assert!(forget(&ids).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"restored");
            std::fs::remove_file(&path).unwrap();
        }
        assert_eq!(db.group_sessions("a").unwrap().len(), 2);
        db.exec_batch_for_test("CREATE TRIGGER fail_remove BEFORE DELETE ON record_session WHEN OLD.id='b' BEGIN SELECT RAISE(ABORT,'rollback'); END;").unwrap();
        assert!(forget(&ids).is_err());
        assert_eq!(db.group_sessions("a").unwrap().len(), 2);
        db.exec_batch_for_test("DROP TRIGGER fail_remove").unwrap();
        forget(&ids).unwrap();
        assert!(db.group_sessions("a").unwrap().is_empty());
        assert!(db
            .get_room("room")
            .unwrap()
            .unwrap()
            .last_session_id
            .is_none());
        assert_eq!(std::fs::read(chat).unwrap(), b"chat");
    }

    #[test]
    fn missing_recording_protects_pending_work_and_allows_a_missing_first_row() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let clip = session("b", 2, dir.path().join("b.mp4"));
        db.create_clip(&clip, "a", 1, None).unwrap();
        let forget =
            || forget_missing_recording(&db, "a", &db.group_sessions("a").unwrap(), &["b".into()]);
        for change in [
            "status='recording'",
            "burn_state='running'",
            "burn_receipt='{}'",
            "post_state='committing'",
            "split_manifest='pending'",
        ] {
            db.exec_batch_for_test(&format!("UPDATE record_session SET {change}"))
                .unwrap();
            assert!(forget().is_err(), "{change}");
            db.exec_batch_for_test("UPDATE record_session SET status='finished', burn_state='none', burn_receipt=NULL, post_state='done', split_manifest=NULL").unwrap();
        }
        db.exec_batch_for_test("INSERT INTO post_output_receipt VALUES ('b','{}')")
            .unwrap();
        assert!(forget().is_err());
        db.exec_batch_for_test("DELETE FROM post_output_receipt")
            .unwrap();
        assert!(db
            .delete_recording_group_atomic("room", "a", &["b".into()])
            .is_err());
        forget().unwrap();
        assert!(db.get_session("b").unwrap().is_none());
    }

    fn fixture_db() -> crate::db::Db {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test("INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES ('room','bilibili','1','test','','',1,1)").unwrap();
        db
    }

    fn filtered_room(title: &str, include: Option<&str>, exclude: Option<&str>) -> RoomRecord {
        RoomRecord {
            soop_start_source: None,
            id: "room".into(),
            platform: "bilibili".into(),
            room_key: "100".into(),
            canonical_url: "https://live.bilibili.com/100".into(),
            title: title.into(),
            host_name: "主播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1),
            online: None,
            auto_record: true,
            monitor_paused: false,
            record_qn: 0,
            view_qn: 0,
            record_line: None,
            last_checked_at: None,
            last_session_id: None,
            last_session_started_at: None,
            last_session_duration_ms: 0,
            last_session_status: None,
            last_session_reason: None,
            last_session_file_size: 0,
            last_session_quality: None,
            last_session_video_width: None,
            last_session_video_height: None,
            last_session_specs_mixed: false,
            note: String::new(),
            tags: String::new(),
            title_include: include.map(str::to_string),
            title_exclude: exclude.map(str::to_string),
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: 1,
            updated_at: 1,
            platform_uid: None,
            batch_follow: false,
            internal_room_id: None,
            removed_at: None,
        }
    }

    fn douyin_import_item(
        room_id: &str,
        internal_room_id: &str,
        title: &str,
        started_at: Option<i64>,
        started_at_source: Option<&str>,
    ) -> ImportRoomInput {
        ImportRoomInput {
            platform: Some("douyin".into()),
            uid: "uid-dy".into(),
            room_id: room_id.into(),
            short_id: Some(room_id.into()),
            uname: "抖音主播".into(),
            title: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at,
            started_at_source: started_at_source.map(str::to_string),
            online: Some(10),
            video_loop: None,
            internal_room_id: Some(internal_room_id.into()),
        }
    }

    #[test]
    fn room_add_restoration_respects_stored_title_filters() {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, title, host_name,
                               is_live, auto_record, created_at, updated_at, title_include, title_exclude)
             VALUES ('rm', 'bilibili', '100', 'https://live.bilibili.com/100', '录播回放', '主播',
                     1, 1, 1, 1, '新番', '录播');",
        )
        .unwrap();
        db.delete_room("rm").unwrap();
        let existing = db.find_room("bilibili", "100").unwrap().unwrap();
        assert_eq!(existing.title_include.as_deref(), Some("新番"));
        assert!(existing.removed_at.is_some());
        let info = |name: &str| RoomInfo {
            room_name: name.into(),
            host_name: "主播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(2),
            online: None,
            stable_id: None,
            extra: serde_json::Value::Null,
        };
        let mut draft = existing.clone();
        draft.id = "new-id".into();
        draft.auto_record = true;
        draft.monitor_paused = false;
        draft.removed_at = None;

        let mismatch = db.insert_room(&draft, &info("录播回放")).unwrap();
        assert_eq!(mismatch.removed_at, None, "重加必须恢复软删房间");
        assert_eq!(mismatch.title_include.as_deref(), Some("新番"));
        assert_eq!(mismatch.title_exclude.as_deref(), Some("录播"));
        assert!(
            !room_auto_start_on_add(&mismatch, Some("录播回放")),
            "不满足标题包含规则时重加不得自动开录"
        );
        assert!(
            room_auto_start_on_add(&mismatch, None),
            "可信标题未知时不能用库中历史标题直接否决，应留给 start_checked 补查一次"
        );
        let excluded = db.insert_room(&draft, &info("新番 录播")).unwrap();
        assert!(
            !room_auto_start_on_add(&excluded, Some("新番 录播")),
            "命中标题排除规则时重加不得自动开录"
        );
        let matched = db.insert_room(&draft, &info("新番 第1集")).unwrap();
        assert!(
            room_auto_start_on_add(&matched, Some("新番 第1集")),
            "标题满足原保存规则时才允许自动开录"
        );
    }

    #[test]
    fn room_rule_save_flags_only_effective_keyword_changes_and_keeps_old_rules_on_failure() {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, title, host_name,
                               is_live, auto_record, created_at, updated_at, note, tags,
                               title_include, title_exclude)
             VALUES ('rules', 'bilibili', '100', 'https://live.bilibili.com/100', '标题', '主播',
                     1, 1, 1, 1, '旧备注', '旧标签', 'LPL，决赛', '重播');",
        )
        .unwrap();
        // 备注、标签、通知、切分覆盖及等价关键词写法都不算有效变化。
        assert!(!save_room_rules(
            &db,
            "rules",
            "新备注",
            "新标签",
            Some(" 决赛 , lpl , lpl "),
            Some("重播，重播"),
            Some(0),
            Some(128),
            Some(true),
            Some(false),
        )
        .unwrap());
        let room = db.get_room("rules").unwrap().unwrap();
        assert_eq!(room.note, "新备注");
        assert_eq!(room.tags, "新标签");
        assert_eq!(room.title_include.as_deref(), Some(" 决赛 , lpl , lpl "));
        // 任一栏的有效词集合真正变化才返回 true。
        assert!(save_room_rules(
            &db,
            "rules",
            "新备注",
            "新标签",
            Some("决赛"),
            Some("重播"),
            None,
            None,
            None,
            None,
        )
        .unwrap());
        assert!(save_room_rules(
            &db,
            "rules",
            "新备注",
            "新标签",
            Some("决赛"),
            Some("重播,录播"),
            None,
            None,
            None,
            None,
        )
        .unwrap());
        // 写库失败：旧规则保持不变，也不会报告保存成功。
        db.exec_batch_for_test(
            "CREATE TRIGGER reject_rules_update BEFORE UPDATE ON room
             BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
        )
        .unwrap();
        assert!(save_room_rules(
            &db,
            "rules",
            "失败备注",
            "失败标签",
            Some("新番"),
            Some("重播"),
            None,
            None,
            None,
            None,
        )
        .is_err());
        let room = db.get_room("rules").unwrap().unwrap();
        assert_eq!(room.note, "新备注");
        assert_eq!(room.title_include.as_deref(), Some("决赛"));
        assert_eq!(room.title_exclude.as_deref(), Some("重播,录播"));
    }

    #[test]
    fn douyin_restored_import_observes_fresh_source_and_forgets_old_evidence() {
        use crate::monitor::evidence::{self, Verdict};
        use crate::platform::douyin::START_SOURCE_START;
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, title, host_name,
                               is_live, auto_record, created_at, updated_at, title_include, title_exclude)
             VALUES ('dy-import-restore', 'douyin', '938611933111',
                     'https://live.douyin.com/938611933111', '录播回放', '主播',
                     1, 1, 1, 1, '新番', '录播');",
        )
        .unwrap();
        db.delete_room("dy-import-restore").unwrap();
        // 旧场证据（旧标题、更晚的待核实时间、旧观测序号）不得接续到重加房间。
        evidence::forget("dy-import-restore");
        evidence::seed_scene(
            "dy-import-restore",
            "douyin",
            Some(100),
            Some(START_SOURCE_START),
            Some("旧标题"),
        );
        assert_eq!(
            evidence::observe_parts("dy-import-restore", 99, true, Some(200)),
            Verdict::Live
        );
        assert!(evidence::has_pending_scene("dy-import-restore"));

        let item = douyin_import_item(
            "938611933111",
            "7708331906513767187",
            "新番 第1集",
            Some(300),
            Some(START_SOURCE_START),
        );
        let settings = crate::settings::load(&db);
        let outcome = import_rooms_batch(&db, vec![item], true, true, &settings, 1).unwrap();
        assert_eq!((outcome.added, outcome.restored), (1, 1));
        assert_eq!(outcome.started.len(), 1);
        let room = &outcome.started[0];
        assert_eq!(room.id, "dy-import-restore");
        assert_eq!(room.removed_at, None);
        assert_eq!(room.title_include.as_deref(), Some("新番"));
        assert_eq!(room.title_exclude.as_deref(), Some("录播"));
        assert!(
            !evidence::has_pending_scene(&room.id),
            "恢复重加前必须先清掉旧场待核实证据"
        );
        assert_eq!(
            crate::monitor::evidence::committed_title(&room.id).as_deref(),
            Some("新番 第1集"),
            "必须保留本次响应的真实标题"
        );
        assert_eq!(
            evidence::session_started_source(&room.id, Some(300)),
            Some(START_SOURCE_START),
            "必须保留本次响应的 start_time 来源，start_inner 才能拿到"
        );
        assert_eq!(evidence::session_started_source(&room.id, Some(200)), None);
        assert_eq!(
            crate::monitor::evidence::committed_title("dy-import-restore").as_deref(),
            Some("新番 第1集"),
            "旧证据不能覆盖重加后的标题"
        );
        evidence::forget(&room.id);
    }

    #[test]
    fn douyin_import_does_not_fabricate_start_source_and_fresh_query_is_narrow() {
        use crate::monitor::evidence;
        use crate::platform::douyin::{START_SOURCE_CREATE, START_SOURCE_START};
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        let settings = crate::settings::load(&db);

        let missing = douyin_import_item(
            "938611933112",
            "7708331906513767188",
            "未知来源",
            Some(310),
            None,
        );
        let batch = import_rooms_batch(&db, vec![missing], true, true, &settings, 1).unwrap();
        let missing_room = batch.started.first().expect("缺省来源仍按在播导入");
        assert_eq!(
            evidence::session_started_source(&missing_room.id, Some(310)),
            None,
            "没来源的导入不能伪造成 start_time"
        );
        let trusted = crate::monitor::evidence::committed_title(&missing_room.id);
        assert!(
            douyin_start_needs_fresh_query(missing_room, trusted.as_deref()),
            "确需立即开录又缺可靠来源的抖音房间需要一次新鲜查询"
        );
        let mut gated = missing_room.clone();
        gated.title_include = Some("新番".into());
        assert!(
            !douyin_start_needs_fresh_query(&gated, None),
            "关键词生效且标题未知时应交给 start_checked 的唯一一次标题补查，不重复查询"
        );
        assert!(
            douyin_start_needs_fresh_query(&gated, Some("未知来源")),
            "可信标题已知时缺少来源仍需为开录补一次新鲜房态"
        );
        let mut not_auto = missing_room.clone();
        not_auto.auto_record = false;
        assert!(!douyin_start_needs_fresh_query(
            &not_auto,
            trusted.as_deref()
        ));
        evidence::forget(&missing_room.id);

        let created = douyin_import_item(
            "938611933113",
            "7708331906513767189",
            "只有创建时间",
            Some(320),
            Some(START_SOURCE_CREATE),
        );
        let batch = import_rooms_batch(&db, vec![created], true, true, &settings, 1).unwrap();
        let created_room = batch
            .started
            .first()
            .expect("create_time 可展示并如实记录来源");
        assert_eq!(
            evidence::session_started_source(&created_room.id, Some(320)),
            Some(START_SOURCE_CREATE),
            "create_time 保留真实来源，不得升级为 start_time"
        );
        assert!(douyin_start_needs_fresh_query(
            created_room,
            crate::monitor::evidence::committed_title(&created_room.id).as_deref()
        ));
        evidence::forget(&created_room.id);

        let started = douyin_import_item(
            "938611933114",
            "7708331906513767190",
            "真实开播",
            Some(330),
            Some(START_SOURCE_START),
        );
        let batch = import_rooms_batch(&db, vec![started], true, true, &settings, 1).unwrap();
        let started_room = batch.started.first().expect("start_time 可直接开录");
        assert_eq!(
            evidence::session_started_source(&started_room.id, Some(330)),
            Some(START_SOURCE_START)
        );
        assert!(
            !douyin_start_needs_fresh_query(
                started_room,
                crate::monitor::evidence::committed_title(&started_room.id).as_deref()
            ),
            "已有真实 start_time 来源时不得再发多余的新鲜查询"
        );
        evidence::forget(&started_room.id);

        // 旧调用方缺失来源字段时，整理出的 RoomInfo 不能伪造 start_time 标记。
        let legacy = ImportRoomInput {
            started_at_source: None,
            ..douyin_import_item(
                "938611933115",
                "7708331906513767191",
                "旧调用",
                Some(340),
                None,
            )
        };
        let info = import_room_info(&legacy, "douyin", "uid-dy", "抖音主播");
        assert_eq!(crate::platform::douyin::start_source_of(&info.extra), None);
        assert_eq!(
            crate::scene::reliable_info_start("douyin", &info),
            None,
            "缺来源时即使带展示时间也不能当作可靠 start_time"
        );
    }

    #[test]
    fn douyin_fresh_query_keeps_title_refetch_shared_and_checks_source_after_exclude_only() {
        use crate::monitor::evidence;
        use crate::platform::douyin::START_SOURCE_START;
        let mut room = filtered_room("旧标题", None, Some("重播"));
        room.id = "dy-286-refetch".into();
        room.platform = "douyin".into();
        room.room_key = "286286".into();
        room.canonical_url = "https://live.douyin.com/286286".into();
        room.is_live = true;
        room.started_at = Some(500);
        evidence::forget(&room.id);
        // 仅排除、缺标题且本场补查尚未结束：由 start_checked 的唯一一次标题补查取得新鲜房态与来源。
        assert!(!douyin_start_needs_fresh_query(&room, None));
        // 包含词缺标题必然等待标题，不额外发起新鲜房态查询。
        let mut include = room.clone();
        include.title_include = Some("决赛".into());
        assert!(!douyin_start_needs_fresh_query(&include, None));
        // 无关键词不触发标题补查，开录前仍须核实来源。
        let mut plain = room.clone();
        plain.title_exclude = None;
        assert!(douyin_start_needs_fresh_query(&plain, None));
        // 仅排除且本场补查已结束、标题仍为空时会按缺失标题放行，因此必须补一次
        // 新鲜房态核实抖音开播时间来源，不能因放宽排除词省掉。
        let permit = evidence::begin_title_refetch(&room.id).expect("占用本场唯一补查");
        assert!(evidence::complete_title_refetch(&room.id, permit));
        assert!(douyin_start_needs_fresh_query(&room, None));
        // 新鲜响应已给出可靠 start_time 来源时不再重复查房。
        let info = RoomInfo {
            host_name: "主播".into(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(500),
            online: None,
            stable_id: Some("286286".into()),
            extra: crate::platform::douyin::with_start_source(
                serde_json::json!({"roomId": "286286"}),
                Some(START_SOURCE_START),
            ),
        };
        assert_eq!(evidence::observe(&room, &info), evidence::Verdict::Live);
        assert!(!douyin_start_needs_fresh_query(&room, None));
        evidence::forget(&room.id);
    }

    #[test]
    fn douyin_import_restore_known_mismatch_skips_but_unknown_title_keeps_refetch() {
        use crate::monitor::evidence;
        use crate::platform::douyin::START_SOURCE_START;
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        let seed = |id: &str, key: &str| {
            db.exec_batch_for_test(&format!(
                "INSERT INTO room (id, platform, room_key, canonical_url, title, host_name,
                                   is_live, auto_record, created_at, updated_at, title_include, title_exclude)
                 VALUES ('{id}', 'douyin', '{key}', 'https://live.douyin.com/{key}',
                         '录播回放', '主播', 1, 1, 1, 1, '新番', '录播');"
            ))
            .unwrap();
            db.delete_room(id).unwrap();
        };
        let settings = crate::settings::load(&db);
        seed("dy-known-mismatch", "938611933121");
        let known = douyin_import_item(
            "938611933121",
            "7708331906513767201",
            "录播回放",
            Some(400),
            Some(START_SOURCE_START),
        );
        let outcome = import_rooms_batch(&db, vec![known], true, true, &settings, 1).unwrap();
        assert_eq!(outcome.restored, 1);
        assert!(
            outcome.started.is_empty(),
            "本次响应真实标题已知不符合规则时必须正常跳过"
        );
        assert_eq!(
            crate::monitor::evidence::committed_title("dy-known-mismatch").as_deref(),
            Some("录播回放"),
            "即使不自动开录，也要保留本次新鲜响应标题"
        );
        evidence::forget("dy-known-mismatch");

        seed("dy-unknown-title", "938611933122");
        let unknown = douyin_import_item(
            "938611933122",
            "7708331906513767202",
            "",
            Some(410),
            Some(START_SOURCE_START),
        );
        let outcome = import_rooms_batch(&db, vec![unknown], true, true, &settings, 1).unwrap();
        let room = outcome
            .started
            .first()
            .expect("可信标题未知时不能拿库中历史标题否决补查机会");
        assert_eq!(room.title, "录播回放", "库中历史标题仅用于展示沿用");
        assert_eq!(
            crate::monitor::evidence::committed_title(&room.id),
            None,
            "历史回填标题不算本场可信标题"
        );
        assert!(
            evidence::committed_title_state(&room.id) == Some(None),
            "场景已初始化但本场标题未知，留给 start_checked 补查一次"
        );
        assert!(room_auto_start_on_add(room, None));
        assert!(
            !douyin_start_needs_fresh_query(room, None),
            "标题补查会走同一次新鲜查询，不额外重复请求"
        );
        evidence::forget(&room.id);
    }

    #[test]
    fn douyin_fresh_start_observation_updates_evidence_and_db() {
        use crate::monitor::evidence;
        use crate::platform::douyin::START_SOURCE_START;
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        let item = douyin_import_item(
            "938611933131",
            "7708331906513767211",
            "旧标题",
            Some(500),
            None,
        );
        let settings = crate::settings::load(&db);
        let outcome = import_rooms_batch(&db, vec![item], true, true, &settings, 1).unwrap();
        let room = outcome.started.first().expect("导入在播房间").clone();
        let info = RoomInfo {
            host_name: "抖音主播".into(),
            room_name: "新鲜标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(500),
            online: Some(12),
            stable_id: Some("938611933131".into()),
            extra: crate::platform::douyin::with_start_source(
                serde_json::json!({
                    "roomId": "7708331906513767211",
                    "uid": "uid-dy",
                    "shortId": "938611933131",
                    "liveStatus": 1,
                }),
                Some(START_SOURCE_START),
            ),
        };
        let epoch = crate::monitor::room_epoch(&room.id);
        assert_eq!(evidence::observe(&room, &info), evidence::Verdict::Live);
        let current = crate::monitor::commit_refreshed_observation(&room, &info, &db, epoch)
            .unwrap()
            .expect("新鲜响应应写回当前房间");
        assert_eq!(current.title, "新鲜标题");
        assert_eq!(
            crate::monitor::evidence::committed_title(&room.id).as_deref(),
            Some("新鲜标题")
        );
        assert_eq!(
            evidence::session_started_source(&room.id, Some(500)),
            Some(START_SOURCE_START)
        );
        assert!(!evidence::has_pending_scene(&room.id));
        assert_eq!(
            db.get_room(&room.id).unwrap().unwrap().title,
            "新鲜标题",
            "开录前重读库必须拿到本次新鲜响应资料"
        );
        evidence::forget(&room.id);
    }

    #[tokio::test]
    async fn room_remove_purges_recorder_and_broker_state_after_soft_delete() {
        let db = std::sync::Arc::new(crate::db::Db::open(Path::new(":memory:")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm', 'bilibili', '100', 'https://live.bilibili.com/100', '主播', '房间', 1, 1);",
        )
        .unwrap();
        let recorder = crate::recorder::Recorder::new(db.clone(), PathBuf::from("/tmp"), None);
        let broker = crate::broker::StreamBroker::new();
        let target = room_broker_target(&db, "rm").unwrap();
        assert_eq!(
            target,
            Some(("bilibili".to_string(), "100".to_string())),
            "必须在软删前读到平台与房间键"
        );
        assert_eq!(recorder.mark_room_removed("rm").await.unwrap(), 0);
        assert!(db.room_removed("rm").unwrap());
        // 模拟 stop/close 阶段又写入了房间状态，最后一步清理必须清干净。
        recorder.set_error("rm", "stop failed");
        assert!(recorder.last_error("rm").is_some());
        purge_removed_room(&recorder, &broker, "rm", target.as_ref());
        assert!(recorder.last_error("rm").is_none());
        assert_eq!(room_broker_target(&db, "missing").unwrap(), None);
        assert!(
            room_auto_start_on_add(&filtered_room("任意标题", None, None), None),
            "辅助构造器保持基本自动开录条件"
        );
    }

    #[tokio::test]
    async fn legacy_volume_relocation_requires_unique_existing_files() {
        let db = fixture_db();
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let nested = root.join("old");
        std::fs::create_dir_all(&nested).unwrap();
        let rel = PathBuf::from("old").join("clip.mp4");
        db.create_session(&session("r", 1, rel.clone())).unwrap();
        let file = root.join("clip.mp4");
        let ambiguous = root.join(&rel);
        std::fs::write(&file, b"media").unwrap();
        std::fs::write(&ambiguous, b"other").unwrap();
        let previous = root.with_file_name("old");
        db.locate_legacy_media(&root, Some(&previous)).unwrap();
        let rec = db.get_session("r").unwrap().unwrap();
        assert_eq!(Path::new(rec.file_path.as_ref().unwrap()), rel);
        assert!(delete_recording_files(&db, &rec).await.is_err());
        std::fs::remove_file(ambiguous).unwrap();
        db.locate_legacy_media(&root, Some(&previous)).unwrap();
        let rec = db.get_session("r").unwrap().unwrap();
        assert_eq!(session_video(&rec, false).unwrap(), file);
        assert_eq!(merge_plan(vec![rec.clone()]).files, vec![file.clone()]);
        assert_eq!(Path::new(&db.media_files("r").unwrap()[0].path), file);
        delete_recording_files(&db, &rec).await.unwrap();
        assert!(!file.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn deletion_retries_after_main_or_source_volume_returns() {
        let db = fixture_db();
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        for dir in ["main", "source"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for clip in 0..2 {
            let name = format!("c{clip}");
            let main = root.join("main").join(format!("{name}.mp4"));
            let source = root.join("source").join(format!("{name}.flv"));
            std::fs::write(&main, b"main").unwrap();
            std::fs::write(&source, b"source").unwrap();
            let mut s = session(&name, 1, main);
            s.source_path = Some(source.display().to_string());
            if clip == 0 {
                db.create_session(&s).unwrap();
            } else {
                db.create_clip(&s, "c0", clip, None).unwrap();
            }
        }
        let group = db.group_sessions("c0").unwrap();
        assert_eq!(group.len(), 2);
        for volume in ["main", "source"] {
            let mounted = root.join(volume);
            let offline = root.join("offline");
            std::fs::rename(&mounted, &offline).unwrap();
            for rec in &group {
                assert!(delete_recording_files(&db, rec).await.is_err());
            }
            std::fs::rename(&offline, &mounted).unwrap();
            assert_eq!(db.group_sessions("c0").unwrap().len(), 2);
            for rec in &group {
                assert!(Path::new(rec.file_path.as_ref().unwrap()).exists());
                assert!(Path::new(rec.source_path.as_ref().unwrap()).exists());
            }
        }
        for rec in group {
            delete_recording_files(&db, &rec).await.unwrap();
            db.delete_session(&rec.id).unwrap();
        }
        assert!(db.group_sessions("c0").unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn pending_pid_defers_group_across_two_startups() {
        let db = fixture_db();
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let path = root.join("active.mp4");
        let mut active = session("r", 1, path.clone());
        active.status = "recording".into();
        db.create_session(&active).unwrap();
        let file = root.join("clip.mp4");
        std::fs::write(&file, b"finished").unwrap();
        db.create_clip(&session("clip", 1, file.clone()), "r", 1, None)
            .unwrap();
        let marker = path.with_extension("ffmpeg.pid");
        std::fs::write(&marker, "unknown").unwrap();
        let part = path.with_extension("part0000.omnirec-ts");
        std::fs::write(&part, b"still writing").unwrap();
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .unwrap();
        for _ in 0..2 {
            let pending = crate::recorder::reap_orphans(&db).unwrap();
            assert!(pending.contains("r") && pending.contains("clip"));
            assert_eq!(db.close_orphan_sessions(&pending).unwrap(), 0);
            assert!(db.room_has_unclosed_recording("room", None).unwrap());
            assert!(db
                .room_has_unclosed_recording("room", Some("other"))
                .unwrap());
            assert!(!db.room_has_unclosed_recording("room", Some("r")).unwrap());
            assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 0);
            assert_eq!(crate::recorder::recover_parts(&db, &pending).await, (0, 0));
            assert!(marker.exists() && file.exists() && part.exists());
        }
        std::fs::remove_file(marker).unwrap();
        let pending = crate::recorder::reap_orphans(&db).unwrap();
        assert!(pending.is_empty());
        assert_eq!(db.close_orphan_sessions(&pending).unwrap(), 1);
        assert!(!db.room_has_unclosed_recording("room", None).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn canonical_reference_promotes_bilibili_short_id() {
        let reference = RoomRef {
            platform: "bilibili".into(),
            room_key: "6".into(),
            canonical_url: "https://live.bilibili.com/6".into(),
            input: "6".into(),
        };
        let info = RoomInfo {
            host_name: "主播".into(),
            room_name: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            stable_id: Some("7734200".into()),
            extra: serde_json::Value::Null,
        };
        let canonical = canonical_reference(&reference, &info);
        assert_eq!(canonical.room_key, "7734200");
        assert_eq!(canonical.canonical_url, "https://live.bilibili.com/7734200");

        // 没有稳定 ID 的平台保持原键。
        let mut no_stable = info;
        no_stable.stable_id = None;
        let unchanged = canonical_reference(&reference, &no_stable);
        assert_eq!(unchanged.room_key, "6");
    }

    #[test]
    fn external_url_validation_rejects_bad_schemes_and_control_chars() {
        assert_eq!(
            validate_external_url("  https://live.bilibili.com/6?from=app  ").unwrap(),
            "https://live.bilibili.com/6?from=app"
        );
        assert_eq!(
            validate_external_url("http://example.com/path").unwrap(),
            "http://example.com/path"
        );
        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "https://live.bilibili.com/6\nopen /Applications/Calculator.app",
            "https://live.bilibili.com/6\r\n",
            "http://example.com/\0bad",
            "ftp://example.com/a",
        ] {
            assert!(
                validate_external_url(bad).is_err(),
                "expected invalid url to fail: {bad:?}"
            );
        }
    }

    #[test]
    fn canonical_reference_promotes_huya_alias_to_numeric_room() {
        let reference = RoomRef {
            platform: "huya".into(),
            room_key: "lpl".into(),
            canonical_url: "https://www.huya.com/lpl".into(),
            input: "https://www.huya.com/lpl".into(),
        };
        let info = RoomInfo {
            host_name: "虎牙英雄联盟赛事".into(),
            room_name: "S16".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            stable_id: Some("660000".into()),
            extra: serde_json::Value::Null,
        };
        let canonical = canonical_reference(&reference, &info);
        assert_eq!(canonical.room_key, "660000");
        assert_eq!(canonical.canonical_url, "https://www.huya.com/660000");
    }

    #[test]
    fn canonical_reference_promotes_douyu_alias_to_numeric_room() {
        let reference = RoomRef {
            platform: "douyu".into(),
            room_key: "yyfyyf".into(),
            canonical_url: "https://www.douyu.com/yyfyyf".into(),
            input: "https://www.douyu.com/yyfyyf".into(),
        };
        let info = RoomInfo {
            host_name: "主播".into(),
            room_name: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            stable_id: Some("9999".into()),
            extra: serde_json::Value::Null,
        };
        let canonical = canonical_reference(&reference, &info);
        assert_eq!(canonical.room_key, "9999");
        assert_eq!(
            canonical.canonical_url, "https://www.douyu.com/9999",
            "别名房间归一后，导入数字 room_id 才能命中同一行"
        );
    }

    #[test]
    fn merge_order_follows_start_time_and_reports_missing() {
        let dir = std::env::temp_dir().join(format!("omnirec-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mp4");
        let b = dir.join("b.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let missing = dir.join("gone.mp4");
        // 乱序传入，缺失文件在中间。
        let plan = merge_plan(vec![
            session("2", 200, b.clone()),
            session("3", 300, missing.clone()),
            session("1", 100, a.clone()),
        ]);
        assert_eq!(plan.files, vec![a, b]);
        assert_eq!(plan.missing, vec![missing.display().to_string()]);
        // 缺段不能静默成功；调用方会用它中止合并。
        assert!(matches!(
            missing_files_error(&plan.missing),
            AppError::User(message) if message.contains("3 段") || message.contains("1 段")
        ));
        assert_eq!(plan.total_ms, 180_000);
        assert_eq!(plan.danmaku.len(), 3);
        assert_eq!(plan.room_id.as_deref(), Some("room"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_primary_containers_prefer_uniform_source_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a_mp4 = dir.path().join("a.mp4");
        let b_flv = dir.path().join("b.flv");
        let a_flv = dir.path().join("a-source.flv");
        let b_source = dir.path().join("b-source.flv");
        for file in [&a_mp4, &b_flv, &a_flv, &b_source] {
            std::fs::write(file, b"media").unwrap();
        }
        let mut first = session("1", 100, a_mp4.clone());
        first.source_path = Some(a_flv.display().to_string());
        let mut second = session("2", 200, b_flv.clone());
        second.source_path = Some(b_source.display().to_string());
        let plan = merge_plan(vec![second.clone(), first.clone()]);
        assert_eq!(plan.files, vec![a_flv.clone(), b_source.clone()]);

        // 任一会话缺少现存源文件时保留主文件，由 postprocess 混合封装无损 remux。
        let mut missing_source = second;
        missing_source.source_path = None;
        let plan = merge_plan(vec![missing_source, first]);
        assert_eq!(plan.files, vec![a_mp4, b_flv]);
    }

    #[tokio::test]
    async fn canceled_run_merge_returns_user_cancel_and_leaves_no_running_job() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let jobs = crate::jobs::Jobs::new();
        let sessions = vec![
            session("a", 1, dir.path().join("a.mp4")),
            session("b", 2, dir.path().join("b.mp4")),
        ];
        let (_tx, rx) = tokio::sync::watch::channel(true);
        let err = run_merge_with_cancel(&db, &jobs, dir.path(), sessions, None, Some(rx))
            .await
            .unwrap_err();
        assert!(
            matches!(err, AppError::User(ref message) if message.contains("取消")),
            "{err:?}"
        );
        assert!(jobs.list().is_empty(), "取消后任务必须结束并移出运行表");
        let pending = dir.path().join("pending-merges");
        assert!(
            !pending.exists()
                || std::fs::read_dir(&pending)
                    .unwrap()
                    .flatten()
                    .all(|entry| entry.path().extension().is_some_and(|ext| ext != "json")),
            "取消路径不应留下登记单"
        );
    }

    #[tokio::test]
    async fn failed_run_merge_cleans_cancel_registry_entry() {
        let db = fixture_db();
        let dir = tempfile::tempdir().unwrap();
        let jobs = crate::jobs::Jobs::new();
        let sessions = vec![
            session("alpha", 1, dir.path().join("missing-a.mp4")),
            session("56", 2, dir.path().join("missing-b.mp4")),
        ];
        let key = merge_lock_key(&["alpha", "56"]).unwrap();
        let err = run_merge(&db, &jobs, dir.path(), sessions, None)
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::User(_)), "{err:?}");
        assert_eq!(
            crate::postprocess::cancel_merge(&format!("merge:{key}")),
            0,
            "合并结束后取消登记必须由 RAII 守卫移除"
        );
    }

    #[test]
    fn merge_order_uses_clip_index_even_after_clock_rollback() {
        let dir = std::env::temp_dir().join(format!("omnirec-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mp4");
        let b = dir.join("b.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let mut first = session("1", 100, a.clone());
        first.group_id = Some("group".into());
        let mut second = session("2", 90, b.clone());
        second.group_id = first.group_id.clone();
        second.clip_index = 1;
        let plan = merge_plan(vec![second, first]);
        assert_eq!(plan.files, vec![a, b]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recording_deletion_preserves_other_sessions_named_like_segments() {
        for retention in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = fixture_db();
            let first = crate::filename::reserve_unique_path(&dir.path().join("show.ts")).unwrap();
            db.create_session(&session("first", 1, first.clone()))
                .unwrap();
            let part = PathBuf::from(crate::segment::part_name(&first, 2));
            std::fs::write(&part, b"private segment").unwrap();
            let next = dir.path().join("show.part0002.ts");
            assert_eq!(crate::filename::reserve_unique_path(&next).unwrap(), next);
            std::fs::write(&next, b"another recording").unwrap();
            db.create_session(&session("next", now_ts(), next.clone()))
                .unwrap();
            if retention {
                db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
                    .unwrap();
                assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 1);
            } else {
                delete_recording_files(&db, &db.get_session("first").unwrap().unwrap())
                    .await
                    .unwrap();
                db.delete_session("first").unwrap();
            }
            assert!(!part.exists() && !first.exists());
            assert_eq!(std::fs::read(&next).unwrap(), b"another recording");
            assert_eq!(
                db.get_session("next")
                    .unwrap()
                    .unwrap()
                    .file_path
                    .as_deref(),
                next.to_str()
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn locked_main_video_keeps_edited_sidecars_for_delete_and_retention_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        for retention in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = fixture_db();
            let main = dir.path().join("show.ts");
            let files = [
                main.clone(),
                main.with_extension("jsonl"),
                main.with_extension("ass"),
                main.with_extension("danmaku.profile.json"),
            ];
            for file in &files {
                std::fs::write(file, file.as_os_str().as_encoded_bytes()).unwrap();
            }
            let row = session("show", 1, main.clone());
            db.create_session(&row).unwrap();
            db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
                .unwrap();
            let handle = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&main)
                .unwrap();
            if retention {
                assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 0);
            } else {
                assert!(delete_recording_files(&db, &row).await.is_err());
            }
            assert!(db.get_session("show").unwrap().is_some());
            for file in &files {
                assert_eq!(
                    std::fs::read(file).unwrap(),
                    file.as_os_str().as_encoded_bytes()
                );
            }
            drop(handle);
            if retention {
                assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 1);
            } else {
                delete_recording_files(&db, &row).await.unwrap();
                db.delete_session("show").unwrap();
            }
            assert!(files.iter().all(|p| !p.exists()));
            assert!(db.get_session("show").unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn deleting_burned_session_preserves_other_recordings_with_the_derived_stem() {
        for (retention, status) in [
            (false, "recording"),
            (false, "finished"),
            (true, "recording"),
            (true, "finished"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let database = dir.path().join("fixture.db");
            let db = crate::db::Db::open(&database).unwrap();
            db.exec_batch_for_test("INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES ('room','bilibili','1','https://live.bilibili.com/1','test','test',0,0)").unwrap();
            let source = dir.path().join("show.flv");
            std::fs::write(&source, b"source").unwrap();
            let burn = crate::post::burn_target(&source).unwrap();
            std::fs::write(&burn, b"burned").unwrap();
            db.create_session(&session("a", 1, source)).unwrap();
            db.finish_session_burn("a", burn.to_str().unwrap()).unwrap();

            let other = dir.path().join("show.danmaku.flv");
            // New recordings cannot reserve the ambiguous name. Existing libraries can contain it.
            assert_ne!(crate::filename::reserve_unique_path(&other).unwrap(), other);
            let mut recording = session("b", now_ts(), other.clone());
            recording.status = status.into();
            recording.danmaku_path = Some(other.with_extension("jsonl").display().to_string());
            db.create_session(&recording).unwrap();
            let owned_by_b = [
                other.clone(),
                other.with_extension("jsonl"),
                other.with_extension("danmaku.profile.json"),
                other.with_extension("ass"),
                other.with_extension("split.json"),
                PathBuf::from(crate::segment::part_name(&other, 0)),
            ];
            for file in &owned_by_b {
                std::fs::write(file, b"belongs to B").unwrap();
            }
            if retention {
                db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
                    .unwrap();
                assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 1);
            } else {
                let owner = db.get_session("a").unwrap().unwrap();
                delete_recording_files(&db, &owner).await.unwrap();
                db.delete_session("a").unwrap();
            }
            assert!(!burn.exists());
            drop(db);
            let db = crate::db::Db::open(&database).unwrap();
            assert!(db.get_session("a").unwrap().is_none());
            let other_row = db.get_session("b").unwrap().unwrap();
            assert_eq!(other_row.status, status);
            assert_eq!(other_row.danmaku_path, recording.danmaku_path);
            for file in owned_by_b {
                assert_eq!(std::fs::read(file).unwrap(), b"belongs to B");
            }
        }
    }

    #[test]
    fn burn_publication_skips_dangling_links_and_releases_the_recording_name_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture_db();
        let src = dir.path().join("show.ts");
        let first = src.with_extension("danmaku.mp4");
        let missing = dir.path().join("missing");
        #[cfg(windows)]
        if let Err(err) = std::os::windows::fs::symlink_file(&missing, &first) {
            if err.raw_os_error() == Some(1314) {
                return; // This host does not grant the required Windows privilege.
            }
            panic!("{err}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&missing, &first).unwrap();
        std::fs::write(&src, b"source").unwrap();
        db.create_session(&session("show", 1, src.clone())).unwrap();
        db.begin_session_burn("show", &Default::default(), "attempt")
            .unwrap();
        let staged = dir.path().join("encoded");
        std::fs::write(&staged, b"burned").unwrap();
        let another_room = dir.path().join("another.flv");
        let worker = std::thread::spawn(move || {
            crate::filename::reserve_unique_path(&another_room).unwrap()
        });
        let target = db
            .publish_burn_output("show", "attempt", &src, &staged)
            .unwrap();
        assert_eq!(target, dir.path().join("show.danmaku.1.mp4"));
        assert_eq!(std::fs::read(&target).unwrap(), b"burned");
        assert_eq!(std::fs::read_link(first).unwrap(), missing);
        assert!(worker.join().unwrap().is_file());
    }

    #[test]
    fn published_burn_survives_failed_registration_and_restart_without_reencoding() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("fixture.db");
        let db = crate::db::Db::open(&database).unwrap();
        db.exec_batch_for_test("INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES ('room','bilibili','1','https://live.bilibili.com/1','test','test',0,0)").unwrap();
        let source = dir.path().join("show.flv");
        std::fs::write(&source, b"source").unwrap();
        db.create_session(&session("burn-id", 1, source.clone()))
            .unwrap();
        let prior = dir.path().join("show.danmaku.mp4");
        std::fs::write(&prior, b"prior").unwrap();
        db.finish_session_burn("burn-id", prior.to_str().unwrap())
            .unwrap();
        let options = BurnOptions {
            crf: 28,
            ..Default::default()
        };
        db.begin_session_burn("burn-id", &options, "this-attempt")
            .unwrap();
        db.exec_batch_for_test(
            "CREATE TRIGGER deny_burn BEFORE UPDATE OF burn_path ON record_session
            BEGIN SELECT RAISE(ABORT,'injected registration failure'); END;",
        )
        .unwrap();
        let staged = dir.path().join("staged.mp4");
        std::fs::write(&staged, b"complete new version").unwrap();
        let target = crate::post::burn_target(&source).unwrap();
        assert!(db
            .publish_burn_output("burn-id", "this-attempt", &source, &staged)
            .unwrap_err()
            .to_string()
            .contains("injected registration failure"));
        assert_eq!(std::fs::read(&target).unwrap(), b"complete new version");
        assert_eq!(
            db.get_session("burn-id")
                .unwrap()
                .unwrap()
                .burn_path
                .as_deref(),
            prior.to_str()
        );
        db.set_session_burn_state("burn-id", "failed", Some("injected"))
            .unwrap();
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .unwrap();
        assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 0);
        assert!(db
            .begin_session_burn("burn-id", &Default::default(), "another-attempt")
            .is_err());
        drop(db);
        let db = crate::db::Db::open(&database).unwrap();
        db.exec_batch_for_test("DROP TRIGGER deny_burn").unwrap();
        db.recover_published_burns().unwrap();
        db.recover_interrupted_burns().unwrap();
        assert_eq!(
            db.get_session("burn-id")
                .unwrap()
                .unwrap()
                .burn_path
                .as_deref(),
            target.to_str()
        );
        assert_eq!(db.session_burn_options("burn-id").unwrap().unwrap().crf, 28);
        let files = db.media_files("burn-id").unwrap();
        assert!(files
            .iter()
            .any(|f| f.path == prior.to_string_lossy() && f.role == "derived"));
        assert!(files
            .iter()
            .any(|f| f.path == target.to_string_lossy() && f.role == "burn"));
        assert!(db.recover_burn_output("burn-id").unwrap().is_none());
        assert_eq!(std::fs::read(prior).unwrap(), b"prior");
    }

    #[test]
    fn deleting_and_using_a_split_group_exclude_one_another_in_both_orders() {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test("INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
              VALUES ('room','bilibili','1','https://live.bilibili.com/1','test','test',0,0)").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("show.flv");
        std::fs::write(&path, b"source").unwrap();
        db.create_session(&session("owner", 1, path.clone()))
            .unwrap();
        db.create_clip(
            &session("child", 2, dir.path().join("clip.flv")),
            "owner",
            1,
            None,
        )
        .unwrap();
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .unwrap();
        let usage = db.use_media("child").unwrap();
        assert!(db.media_group_lock("owner").try_write_owned().is_err());
        assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 0);
        assert!(path.exists());
        drop(usage);
        let deleting = db
            .session_media_lock("child")
            .unwrap()
            .try_write_owned()
            .unwrap();
        assert!(db.use_media("owner").is_err());
        assert!(db.use_media("child").is_err());
        db.delete_session("child").unwrap();
        drop(deleting);
        assert!(db.use_media("child").is_err());
        assert!(db.use_media("owner").is_ok());
    }
    #[test]
    fn session_burn_options_roundtrip_and_sanitize() {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-burn-opts', 'bilibili', '12', 'https://live.bilibili.com/12', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('s-burn-opts', 'rm-burn-opts', 0, 'finished', '/tmp/old.flv', 1, 1000);",
        )
        .unwrap();
        let options = BurnOptions {
            resolution: "2160p".into(),
            crf: 23,
            preset: "slow".into(),
            audio: "aac128".into(),
        };
        db.begin_session_burn("s-burn-opts", &options, "attempt")
            .unwrap();
        assert_eq!(
            db.session_burn_options("s-burn-opts").unwrap(),
            Some(options)
        );

        db.exec_batch_for_test(
            "UPDATE record_session SET burn_options = '{\"resolution\":\"8k\",\"crf\":99,\"preset\":\"ultra\",\"audio\":\"flac\"}' WHERE id = 's-burn-opts';",
        )
        .unwrap();
        assert_eq!(
            db.session_burn_options("s-burn-opts").unwrap(),
            Some(BurnOptions {
                crf: 28,
                ..BurnOptions::default()
            })
        );
    }

    #[tokio::test]
    async fn deleting_a_burned_recording_clears_original_stem_sidecars() {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        let dir =
            std::env::temp_dir().join(format!("omnirec-burn-sidecars-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("旧录像.danmaku.mp4");
        let source = dir.join("旧录像.flv");
        let jsonl = dir.join("旧录像.jsonl");
        let ass = dir.join("旧录像.ass");
        let profile = dir.join("旧录像.danmaku.profile.json");
        for path in [&main, &source, &jsonl, &ass, &profile] {
            std::fs::write(path, b"x").unwrap();
        }
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-burn-del', 'bilibili', '11', 'https://live.bilibili.com/11', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, danmaku_path, source_path, post_mode, post_state, source_deleted)
             VALUES ('s-burn-del', 'rm-burn-del', 0, 'finished', '{}', 1, 1000, '{}', '{}', 'burn', 'done', 1);",
            main.display(),
            jsonl.display(),
            source.display()
        ))
        .unwrap();
        let session = db.get_session("s-burn-del").unwrap().unwrap();

        delete_recording_files(&db, &session).await.unwrap();

        assert!(!main.exists(), "烧录主文件应删除");
        assert!(!jsonl.exists(), "原始 JSONL 应删除");
        assert!(!ass.exists(), "原始 ASS 应删除");
        assert!(!profile.exists(), "原始 Profile 快照应删除");
        assert!(source.exists(), "已标记删除的源文件不应被再次处理");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn danmaku_replay_streams_only_the_requested_window() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-danmaku-window-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.jsonl");
        let lines = [
            r#"{"t":0,"k":"chat","c":"a"}"#,
            "not json",
            r#"{"t":1500,"k":"gift","c":"b","u":"u"}"#,
            r#"{"t":3000,"k":"chat","c":"c"}"#,
        ];
        std::fs::write(
            &path,
            lines.join(
                "
",
            ) + "
",
        )
        .unwrap();
        let window = crate::replay_index::read(&path, Some(1000), Some(2500)).unwrap();
        assert_eq!(window.len(), 1, "只返回窗口内的弹幕");
        assert_eq!(window[0].content, "b");
        assert_eq!(window[0].offset_ms, 1500);
        assert_eq!(window[0].kind, "gift");
        let all = crate::replay_index::read(&path, None, None).unwrap();
        assert_eq!(all.len(), 3, "坏行跳过，其余全部返回");
        assert_eq!(
            all.iter().map(|m| m.offset_ms).collect::<Vec<_>>(),
            vec![0, 1500, 3000]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retimes_danmaku_offsets_to_actual_container_durations() {
        let source = |duration_ms| postprocess::DanmakuSource {
            jsonl: None,
            duration_ms,
        };
        let sources = vec![source(60_000), source(60_000)];
        let durations = vec![Some(60_384), Some(62_100)];
        let retimed = retime_danmaku_sources(sources, &durations);
        assert_eq!(retimed[0].duration_ms, 60_384);
        assert_eq!(retimed[1].duration_ms, 62_100);
        assert_eq!(actual_total_ms(&durations), Some(122_484));
    }

    #[test]
    fn merge_duration_falls_back_when_one_probe_fails() {
        let source = |duration_ms| postprocess::DanmakuSource {
            jsonl: None,
            duration_ms,
        };
        let sources = vec![source(60_000), source(60_000)];
        let durations = vec![Some(61_000), None];
        let retimed = retime_danmaku_sources(sources, &durations);
        assert_eq!(retimed[0].duration_ms, 60_000);
        assert_eq!(retimed[1].duration_ms, 60_000);
        assert_eq!(actual_total_ms(&durations), None);
    }

    #[test]
    fn import_room_info_keeps_started_at() {
        let item = ImportRoomInput {
            platform: None,
            uid: "42".into(),
            room_id: " 7734200 ".into(),
            short_id: Some("6".into()),
            uname: "主播".into(),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1_792_050_615),
            started_at_source: None,
            online: Some(10),
            video_loop: None,
            internal_room_id: None,
        };
        let info = import_room_info(&item, "bilibili", "42", "主播");
        assert_eq!(info.started_at, Some(1_792_050_615));
        assert_eq!(info.stable_id.as_deref(), Some("7734200"));
        assert_eq!(info.extra["liveStatus"], 1);
        assert_eq!(info.extra["roomId"], "7734200");
    }

    #[test]
    fn import_with_empty_uid_keeps_both_rooms_and_stores_null_uid() {
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        let make = |uid: &str, room_id: &str| ImportRoomInput {
            platform: None,
            uid: uid.into(),
            room_id: room_id.into(),
            short_id: None,
            uname: format!("主播{room_id}"),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            started_at_source: None,
            online: None,
            video_loop: None,
            internal_room_id: None,
        };
        let settings = crate::settings::load(&db);
        let outcome = import_rooms_batch(
            &db,
            vec![make("", "1001"), make("   ", "1002")],
            true,
            false,
            &settings,
            1,
        )
        .unwrap();
        assert_eq!(
            (outcome.added, outcome.existing),
            (2, 0),
            "{outcome_added:?}",
            outcome_added = outcome.added
        );
        let rooms = db.list_rooms().unwrap();
        assert_eq!(rooms.len(), 2, "两个无 UID 但房号不同的房间必须独立保留");
        let keys: std::collections::BTreeSet<_> =
            rooms.iter().map(|room| room.room_key.clone()).collect();
        assert_eq!(
            keys.into_iter().collect::<Vec<_>>(),
            vec!["1001".to_string(), "1002".to_string()]
        );
        assert!(
            rooms.iter().all(|room| room.platform_uid.is_none()),
            "空 UID 必须存为 NULL，不能写入空字符串"
        );
    }

    #[test]
    fn douyu_import_keeps_video_loop_without_a_uid() {
        let item = ImportRoomInput {
            platform: Some("douyu".into()),
            uid: String::new(),
            room_id: "9999".into(),
            short_id: None,
            uname: "主播".into(),
            title: "轮播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            started_at_source: None,
            online: Some(0),
            video_loop: Some(true),
            internal_room_id: None,
        };
        let info = import_room_info(&item, "douyu", "", "主播");
        assert_eq!(info.extra["roomId"], "9999");
        assert_eq!(info.extra["liveStatus"], 0);
        assert_eq!(
            info.extra["videoLoop"], true,
            "轮播标记必须写进 extra，刷新后不能再当直播"
        );
        assert!(info.extra.get("uid").is_none(), "斗鱼没有账号 UID");
    }

    #[test]
    fn map_huya_error_translates_905_and_login_failures() {
        let expired = map_huya_error(crate::platform::PlatformError::Upstream {
            code: 905,
            message: "虎牙关注列表请求失败（bcode=905）".into(),
        });
        assert!(
            matches!(expired, AppError::User(ref msg) if msg == "虎牙登录已失效，请重新扫码登录"),
            "905 必须转为用户可理解的重新登录提示，实际：{expired:?}"
        );

        let missing_uid = map_huya_error(crate::platform::PlatformError::Upstream {
            code: -1,
            message: "虎牙登录态缺少 udb_uid，请重新扫码登录".into(),
        });
        assert!(
            matches!(missing_uid, AppError::User(ref msg) if msg.contains("udb_uid")),
            "-1 登录错误保留具体提示，实际：{missing_uid:?}"
        );

        let network = map_huya_error(crate::platform::PlatformError::Network("timeout".into()));
        assert!(
            !matches!(network, AppError::User(_)),
            "网络错误不该被误翻译成登录失效：{network:?}"
        );
    }

    #[test]
    fn map_bilibili_error_translates_auth_and_22115() {
        let expired = map_bilibili_error(crate::platform::PlatformError::Upstream {
            code: -101,
            message: "账号未登录".into(),
        });
        assert!(
            matches!(expired, AppError::User(ref msg) if msg == "B 站登录已失效，请重新扫码登录"),
            "实际：{expired:?}"
        );

        let expired_by_flag = map_bilibili_error(crate::platform::PlatformError::Upstream {
            code: 500,
            message: "登录态失效".into(),
        });
        assert!(
            matches!(expired_by_flag, AppError::User(ref msg) if msg == "B 站登录已失效，请重新扫码登录"),
            "实际：{expired_by_flag:?}"
        );

        let privacy = map_bilibili_error(crate::platform::PlatformError::Upstream {
            code: 22115,
            message: "failed".into(),
        });
        assert!(
            matches!(
                privacy,
                AppError::User(ref msg)
                    if msg == "B 站关注列表受隐私或登录态限制，请确认已登录本人账号后重试"
            ),
            "实际：{privacy:?}"
        );

        let network = map_bilibili_error(crate::platform::PlatformError::Network("timeout".into()));
        assert!(
            !matches!(network, AppError::User(_)),
            "网络错误不该被误翻译成登录失效：{network:?}"
        );
    }

    #[test]
    fn map_douyin_error_translates_auth_expiry() {
        for code in [8, 20003, 401, 403] {
            let err = map_douyin_error(crate::platform::PlatformError::Upstream {
                code,
                message: "failed".into(),
            });
            assert!(
                matches!(err, AppError::User(ref msg) if msg == "抖音登录已失效，请重新粘贴 Cookie"),
                "code {code} 实际：{err:?}"
            );
        }
        let blocked = map_douyin_error(crate::platform::PlatformError::Upstream {
            code: 10011,
            message: "blocked".into(),
        });
        assert!(
            !matches!(blocked, AppError::User(_)),
            "风控错误不该被误翻译成登录失效：{blocked:?}"
        );
    }

    #[test]
    fn require_platform_login_rejects_expired_credentials() {
        for (platform, expected) in [
            ("bilibili", "B 站登录已失效，请重新扫码登录"),
            ("douyu", "斗鱼登录已失效，请重新扫码登录"),
            ("huya", "虎牙登录已失效，请重新扫码登录"),
            ("douyin", "抖音登录已失效，请重新粘贴 Cookie"),
        ] {
            assert!(
                check_platform_login(platform, true).is_ok(),
                "已登录平台 {platform} 应放行"
            );
            let err = check_platform_login(platform, false).expect_err("未登录必须被前置拦截");
            assert!(
                matches!(err, AppError::User(ref msg) if msg == expected),
                "平台 {platform} 实际：{err:?}"
            );
        }
    }

    #[test]
    fn apply_huya_import_confirmations_demotes_replays_to_offline() {
        let huya_item = |room_id: &str, is_live: bool| ImportRoomInput {
            platform: Some("huya".into()),
            uid: format!("uid-{room_id}"),
            room_id: room_id.into(),
            short_id: Some(format!("alias-{room_id}")),
            uname: "虎牙主播".into(),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live,
            started_at: is_live.then_some(1_700_000_000),
            started_at_source: None,
            online: is_live.then_some(100),
            video_loop: Some(false),
            internal_room_id: None,
        };
        let mut items = vec![
            huya_item("660000", true),
            huya_item("660000", true),
            huya_item("770000", true),
            huya_item("880000", true),
            ImportRoomInput {
                platform: Some("bilibili".into()),
                uid: "bili".into(),
                room_id: "123".into(),
                short_id: None,
                uname: "B 站主播".into(),
                title: "标题".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(1_600_000_000),
                started_at_source: None,
                online: Some(10),
                video_loop: None,
                internal_room_id: None,
            },
        ];

        let targets = collect_huya_live_confirm_targets(&items);
        assert_eq!(targets.len(), 3, "按房间号去重且只收集虎牙在播项");
        assert_eq!(targets[0].room_id.as_deref(), Some("660000"));

        let outcome = crate::platform::huya_follow::ConfirmLiveOutcome {
            reviewed: vec![
                LiveStatus {
                    uid: "uid-660000".into(),
                    room_id: Some("660000".into()),
                    short_id: Some("alias-660000".into()),
                    uname: "虎牙主播".into(),
                    title: "标题".into(),
                    avatar_url: None,
                    cover_url: None,
                    area_name: None,
                    is_live: false,
                    video_loop: false,
                    started_at: None,
                    online: None,
                },
                LiveStatus {
                    uid: "uid-770000".into(),
                    room_id: Some("770000".into()),
                    short_id: Some("alias-770000".into()),
                    uname: "虎牙主播".into(),
                    title: "标题".into(),
                    avatar_url: None,
                    cover_url: None,
                    area_name: None,
                    is_live: true,
                    video_loop: false,
                    started_at: Some(1_793_000_000),
                    online: Some(99_999),
                },
            ],
            unreviewed: vec![LiveStatus {
                uid: "uid-880000".into(),
                room_id: Some("880000".into()),
                short_id: Some("alias-880000".into()),
                uname: "虎牙主播".into(),
                title: "标题".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                video_loop: false,
                started_at: Some(1_700_000_000),
                online: Some(5),
            }],
        };
        let pending = apply_huya_import_confirmations(&mut items, &outcome);
        assert_eq!(
            pending,
            vec!["880000".to_string()],
            "未复核项按具体房间号返回"
        );
        let mut combined_pending = pending.clone();
        extend_pending_follow(
            &mut combined_pending,
            vec![
                "880000".to_string(),
                "soop_uncertain".to_string(),
                "".into(),
            ],
        );
        assert_eq!(
            combined_pending,
            vec!["880000".to_string(), "soop_uncertain".to_string()],
            "混合批次中 SOOP 待确认项应追加保留虎牙项并去重"
        );

        for replay in &items[..2] {
            assert!(!replay.is_live, "重播必须改判为未开播");
            assert_eq!(replay.started_at, None);
            assert_eq!(replay.online, None);
        }
        assert!(items[2].is_live, "真直播保持开播");
        assert_eq!(items[2].started_at, Some(1_793_000_000));
        assert_eq!(items[2].online, Some(99_999));
        assert!(!items[3].is_live, "未复核项不能按在播登记");
        assert_eq!(items[3].started_at, None);
        assert_eq!(items[3].online, None);
        assert!(items[4].is_live, "其他平台项不受影响");
        assert_eq!(items[4].started_at, Some(1_600_000_000));
        assert_eq!(items[4].online, Some(10));

        // 未复核项登记后不得进入 outcome.started（即使开启自动录制）。
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        let settings = crate::settings::load(&db);
        items.truncate(4);
        let batch = import_rooms_batch(&db, items, true, true, &settings, 1).unwrap();
        let started_keys: Vec<&str> = batch
            .started
            .iter()
            .map(|room| room.room_key.as_str())
            .collect();
        assert_eq!(
            started_keys,
            vec!["770000"],
            "只启动已确认在播项，重播与未复核项排除"
        );
        // 两条 660000 是同一房间，按稳定房号去重后只新增一行、另一条计为已存在。
        assert_eq!(batch.added, 3);
        assert_eq!(batch.existing, 1);
    }

    #[test]
    fn merged_session_registers_danmaku_and_media_track() {
        let dir = std::env::temp_dir().join(format!("omnirec-merge-reg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, title, host_name, created_at, updated_at) \
             VALUES ('room-merge', 'bilibili', '6', 'https://live.bilibili.com/6', '标题', '主播', 1, 1)",
        )
        .unwrap();
        let video = dir.join("merged.mp4");
        std::fs::write(&video, b"merged-video").unwrap();
        let jsonl = dir.join("merged.jsonl");
        std::fs::write(
            &jsonl,
            "{\"t\":1000,\"k\":\"chat\",\"u\":\"甲\",\"c\":\"一\",\"col\":16777215}\n\n\
             {\"t\":2500,\"k\":\"chat\",\"u\":\"乙\",\"c\":\"二\",\"col\":16777215}\n\
             {\"t\":3000,\"k\":\"chat\",\"u\":\"丙\",\"c\":\"三\",\"col\":16777215}\n",
        )
        .unwrap();
        let merged = PostResult {
            overlap_message: None,
            kind: "merge".into(),
            path: video.display().to_string(),
            size: 12,
            duration_ms: Some(125_000),
            video_width: Some(1920),
            video_height: Some(1080),
            mixed_dimensions: Some(true),
            shortfall_ms: None,
            warning: None,
            message: Some("合并 2 段".into()),
        };

        let registration = merge_registration(
            uuid::Uuid::new_v4().to_string(),
            "room-merge",
            &merged,
            Some(&jsonl),
        );
        db.create_session(&merged_session(registration, &merged))
            .unwrap();

        let (items, total) = db
            .media_list(&MediaFilter {
                room_id: Some("room-merge".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(total, 1);
        let item = &items[0];
        assert_eq!(item.danmaku_count, 3);
        assert_eq!(
            item.danmaku_path.as_deref(),
            Some(jsonl.to_str().unwrap()),
            "媒体库条目必须能拿到弹幕轨路径"
        );
        let session = db.get_session(&item.id).unwrap().unwrap();
        assert_eq!(item.media_kind, omnirec_ipc::MediaKind::Merge);
        assert_eq!(item.video_width, Some(1920));
        assert_eq!(item.video_height, Some(1080));
        assert_eq!(item.output_mixed_dimensions, Some(true));
        assert_eq!(session.media_kind, omnirec_ipc::MediaKind::Merge);
        assert_eq!(session.quality, None);
        assert_eq!(session.video_width, Some(1920));
        assert_eq!(session.video_height, Some(1080));
        assert_eq!(session.output_mixed_dimensions, Some(true));
        assert_eq!(session.reason.as_deref(), Some("merge"));
        let legacy: MergeRegistration = serde_json::from_str(
            r#"{"id":"old","roomId":"r","endedAt":10,"durationMs":1000,"danmakuPath":null,"danmakuCount":0}"#,
        )
        .unwrap();
        assert_eq!(legacy.video_width, None);
        assert_eq!(legacy.video_height, None);
        assert_eq!(legacy.mixed_dimensions, None);
        assert_eq!(session.status, "finished");
        assert_eq!(session.post_mode, "source");
        assert_eq!(session.post_state, "done");
        assert_eq!(session.duration_ms, 125_000);
        assert_eq!(session.danmaku_count, 3);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_chat_notes_join_message_while_warnings_stay_separate() {
        let mut merged = PostResult {
            overlap_message: Some("已跳过重复内容约 1.00 秒".into()),
            kind: "merge".into(),
            path: "out.mp4".into(),
            size: 1,
            duration_ms: Some(1_000),
            video_width: None,
            video_height: None,
            mixed_dimensions: None,
            shortfall_ms: None,
            warning: None,
            message: Some("共 2 段".into()),
        };
        let raw_note = "成片已独立保存原始弹幕";
        let raw_note_en = "Original chat saved with the merged recording";
        let chat = postprocess::MergedChat {
            path: None,
            notes: vec![
                "6 条弹幕因时间待确认，仅保留在原始记录中，可导出。".into(),
                "2 条弹幕因无对应画面，仅保留在原始记录中，可导出。".into(),
            ],
            warnings: Vec::new(),
        };
        apply_merged_chat(&mut merged, &chat, true);
        assert!(merged.warning.is_none());
        let message = merged.message.as_deref().unwrap();
        assert!(message.contains("共 2 段"), "{message}");
        assert!(
            message.contains(raw_note) || message.contains(raw_note_en),
            "{message}"
        );
        assert!(message.contains("6 条弹幕因时间待确认"), "{message}");
        assert!(message.contains("2 条弹幕因无对应画面"), "{message}");
        let task = merge_task_message(&merged).unwrap();
        assert!(task.contains("已跳过重复内容约 1.00 秒"), "{task}");
        assert!(task.contains("6 条弹幕因时间待确认"), "{task}");
        assert!(task.contains("2 条弹幕因无对应画面"), "{task}");

        let mut warned = PostResult {
            overlap_message: None,
            kind: "merge".into(),
            path: "out.mp4".into(),
            size: 1,
            duration_ms: Some(1_000),
            video_width: None,
            video_height: None,
            mixed_dimensions: None,
            shortfall_ms: None,
            warning: None,
            message: Some("共 2 段".into()),
        };
        let chat = postprocess::MergedChat {
            path: None,
            notes: vec!["1 条弹幕因时间待确认，仅保留在原始记录中，可导出。".into()],
            warnings: vec!["/tmp/out.ass (cannot write)".into()],
        };
        apply_merged_chat(&mut warned, &chat, false);
        assert_eq!(
            warned.warning.as_deref(),
            Some("/tmp/out.ass (cannot write)")
        );
        let message = warned.message.as_deref().unwrap();
        assert!(message.contains("共 2 段"), "{message}");
        assert!(message.contains("1 条弹幕因时间待确认"), "{message}");
        assert!(!message.contains("cannot write"), "{message}");
        let task = merge_task_message(&warned).unwrap();
        assert!(task.contains("1 条弹幕因时间待确认"), "{task}");
        assert!(task.contains("cannot write"), "{task}");

        let mut empty = PostResult {
            overlap_message: None,
            kind: "merge".into(),
            path: "out.mp4".into(),
            size: 1,
            duration_ms: Some(1_000),
            video_width: None,
            video_height: None,
            mixed_dimensions: None,
            shortfall_ms: None,
            warning: None,
            message: Some("共 2 段".into()),
        };
        let chat = postprocess::MergedChat {
            path: None,
            notes: Vec::new(),
            warnings: Vec::new(),
        };
        apply_merged_chat(&mut empty, &chat, false);
        assert_eq!(empty.message.as_deref(), Some("共 2 段"));
        assert!(empty.warning.is_none());
        assert_eq!(merge_task_message(&empty).as_deref(), Some("共 2 段"));
    }

    #[test]
    #[ignore = "五万行 CSV 验收"]
    fn csv_export_reports_truncated_total() {
        let db = fixture_db();
        db.exec_batch_for_test("WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<50001) INSERT INTO task_event(task_id,kind,stage,state,at) SELECT 'event','record','record','done',x FROM n").unwrap();
        let f = std::env::temp_dir().join(format!("{}.csv", uuid::Uuid::new_v4()));
        let res =
            write_task_events_csv(&db, f.display().to_string(), None, None, None, None).unwrap();
        let csv = std::fs::read_to_string(&f).unwrap();
        assert!(csv.starts_with('\u{feff}'));
        assert_eq!(csv.lines().count(), 50001);
        assert_eq!((res.written, res.total), (50000, 50001));
        std::fs::remove_file(f).unwrap();
    }

    #[test]
    fn csv_export_retries_with_the_current_query_when_fts_disappears() {
        let folder = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&folder.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO task_event (task_id, kind, stage, state, message, at)
             VALUES ('phase:a', 'post', 'thumbnail', 'failed', 'alpha only', 10),
                    ('phase:b', 'post', 'thumbnail', 'failed', 'beta current', 11),
                    ('phase:c', 'post', 'thumbnail', 'done', 'beta completed', 12);
             DROP TABLE task_event_fts;",
        )
        .unwrap();
        let target = folder.path().join("events.csv");
        let result = write_task_events_csv(
            &db,
            target.to_str().unwrap().into(),
            Some("beta".into()),
            Some(true),
            None,
            None,
        )
        .unwrap();
        assert_eq!((result.written, result.total), (1, 1));
        let csv = std::fs::read_to_string(target).unwrap();
        assert_eq!(csv.lines().count(), 2);
        assert!(csv.contains("beta current"));
        assert!(!csv.contains("alpha only") && !csv.contains("beta completed"));
    }

    #[test]
    fn csv_export_validates_target_and_localizes_burn_messages_in_english() {
        let folder = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&folder.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO task_event (task_id, kind, stage, state, message, at)
             VALUES ('burn:s1', 'burn', 'burn', 'failed', '磁盘空间不足', 100);",
        )
        .unwrap();

        // 1. 相对路径拒绝
        assert!(
            write_task_events_csv(&db, "relative.csv".into(), None, None, None, None).is_err(),
            "相对路径必须被拒绝"
        );
        // 2. 非 .csv 扩展名拒绝
        let non_csv = folder.path().join("overwrite.txt");
        assert!(
            write_task_events_csv(
                &db,
                non_csv.to_str().unwrap().into(),
                None,
                None,
                None,
                None
            )
            .is_err(),
            "非 .csv 扩展名必须被拒绝"
        );
        assert!(!non_csv.exists());

        // 3. 符号链接目标拒绝（不覆写链接指向的真实文件）
        #[cfg(unix)]
        {
            let victim = folder.path().join("victim.txt");
            std::fs::write(&victim, "keep-me").unwrap();
            let link = folder.path().join("sneaky.csv");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            assert!(
                write_task_events_csv(&db, link.to_str().unwrap().into(), None, None, None, None)
                    .is_err(),
                "符号链接目标必须被拒绝"
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");
        }

        // 4. 英文导出本地化烧录消息，同时保留中文导出原文
        let en_csv = folder.path().join("events_en.csv");
        let res = write_task_events_csv(
            &db,
            en_csv.to_str().unwrap().into(),
            None,
            None,
            None,
            Some("en-US".into()),
        )
        .unwrap();
        assert_eq!(res.written, 1);
        let en_content = std::fs::read_to_string(&en_csv).unwrap();
        assert!(
            en_content.contains("Insufficient disk space"),
            "英文导出应本地化烧录错误消息，实际：{en_content}"
        );
        assert!(!en_content.contains("磁盘空间不足"));

        let zh_csv = folder.path().join("events_zh.csv");
        write_task_events_csv(
            &db,
            zh_csv.to_str().unwrap().into(),
            None,
            None,
            None,
            Some("zh-CN".into()),
        )
        .unwrap();
        let zh_content = std::fs::read_to_string(&zh_csv).unwrap();
        assert!(zh_content.contains("磁盘空间不足"));
    }

    #[test]
    fn csv_export_headers_and_columns_stay_stable_in_chinese_and_english() {
        let folder = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r1','bilibili','100','https://live.bilibili.com/100','主播','直播间',1,1);
             INSERT INTO record_session (id,room_id,started_at,ended_at,status,file_path,file_size,post_mode,post_state)
             VALUES ('s1','r1',1,2,'finished','/tmp/a.flv',10,'custom','failed');
             INSERT INTO task_history (id,kind,title,state,session_id,room_id,started_at,finished_at)
             VALUES ('manual:s1:retry:1','post','转码','failed','s1','r1',3,4);
             INSERT INTO task_event (task_id,run_id,kind,stage,state,percent,message,at)
             VALUES ('manual:s1:retry:1','session:s1','post','post','failed',40,'自定义转码失败',100);",
        )
        .unwrap();
        for (lang, expected_header, expected_stage, expected_state, expected_message) in [
            (
                "zh-CN",
                "时间,平台,房间号,主播,直播间标题,阶段,状态,进度,消息,任务,场次",
                "后处理",
                "失败",
                "自定义转码失败",
            ),
            (
                "en-US",
                "Time,Platform,Room,Streamer,Title,Stage,State,Progress,Message,Task,Run",
                "Post",
                "Failed",
                "自定义转码失败",
            ),
        ] {
            let target = folder.path().join(format!("events_{lang}.csv"));
            let exported = write_task_events_csv(
                &db,
                target.to_str().unwrap().into(),
                None,
                None,
                None,
                Some(lang.into()),
            )
            .unwrap();
            assert_eq!((exported.written, exported.total), (1, 1));
            let content = std::fs::read_to_string(&target).unwrap();
            let lines: Vec<&str> = content.lines().collect();
            assert_eq!(lines.len(), 2, "{lang}: {content}");
            assert_eq!(lines[0], format!("\u{feff}{expected_header}"));
            let columns: Vec<&str> = lines[1].split(',').collect();
            assert_eq!(columns.len(), 11, "{lang}: {lines:?}");
            assert_eq!(columns[1], "\"bilibili\"");
            assert_eq!(columns[2], "\"100\"");
            assert_eq!(columns[3], "\"主播\"");
            assert_eq!(columns[4], "\"直播间\"");
            assert_eq!(columns[5], format!("\"{expected_stage}\""));
            assert_eq!(columns[6], format!("\"{expected_state}\""));
            assert_eq!(columns[7], "40");
            assert_eq!(columns[8], format!("\"{expected_message}\""));
            assert_eq!(columns[9], "\"manual:s1:retry:1\"");
            assert_eq!(columns[10], "\"session:s1\"");
        }
    }

    #[test]
    fn csv_export_localizes_checking_media_and_internal_repair_stages() {
        let folder = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r1','bilibili','100','https://live.bilibili.com/100','主播','直播间',1,1);
             INSERT INTO record_session (id,room_id,started_at,ended_at,status,file_path,file_size,post_mode,post_state)
             VALUES ('s1','r1',1,2,'finished','/tmp/a.flv',10,'custom','failed');
             INSERT INTO task_event (task_id,run_id,kind,stage,state,percent,message,at)
             VALUES ('phase:check','session:s1','record','checking_media','failed',40,'中性正文甲',100),
                    ('phase:repair','session:s1','record','internal_repair','done',100,'中性正文乙',200);",
        )
        .unwrap();

        for (lang, check_label, repair_label, check_query, repair_query) in [
            ("zh-CN", "检查录像", "录像修复", "检查录像", "录像修复"),
            (
                "en-US",
                "Checking recording",
                "Recording repair",
                "Checking recording",
                "Recording repair",
            ),
        ] {
            let all_path = folder.path().join(format!("all_{lang}.csv"));
            let all = write_task_events_csv(
                &db,
                all_path.to_str().unwrap().into(),
                None,
                None,
                None,
                Some(lang.into()),
            )
            .unwrap();
            assert_eq!((all.written, all.total), (2, 2), "{lang}");
            let content = std::fs::read_to_string(&all_path).unwrap();
            assert!(
                content.contains(&format!("\"{check_label}\"")),
                "{lang}: {content}"
            );
            assert!(
                content.contains(&format!("\"{repair_label}\"")),
                "{lang}: {content}"
            );
            assert!(!content.contains("\"checking_media\""));
            assert!(!content.contains("\"internal_repair\""));

            // 正文不含阶段词时，按中英文阶段名检索并导出仍命中对应行。
            for (query, expected_stage, expected_task, expected_message) in [
                (check_query, check_label, "phase:check", "中性正文甲"),
                (repair_query, repair_label, "phase:repair", "中性正文乙"),
            ] {
                let target =
                    folder
                        .path()
                        .join(format!("{}_{}.csv", expected_task.replace(':', "_"), lang));
                let exported = write_task_events_csv(
                    &db,
                    target.to_str().unwrap().into(),
                    Some(query.into()),
                    None,
                    Some("bilibili".into()),
                    Some(lang.into()),
                )
                .unwrap();
                assert_eq!((exported.written, exported.total), (1, 1), "{lang}/{query}");
                let csv = std::fs::read_to_string(&target).unwrap();
                let lines: Vec<&str> = csv.lines().collect();
                assert_eq!(lines.len(), 2, "{lang}/{query}: {csv}");
                let columns: Vec<&str> = lines[1].split(',').collect();
                assert_eq!(columns.len(), 11);
                assert_eq!(columns[5], format!("\"{expected_stage}\""));
                assert_eq!(columns[8], format!("\"{expected_message}\""));
                assert_eq!(columns[9], format!("\"{expected_task}\""));
            }
        }
    }

    #[test]
    fn csv_export_uses_readable_labels_and_blocks_formulas() {
        assert_eq!(csv_stage(None, "merging"), "合并");
        assert_eq!(csv_stage(None, "postprocessing"), "后处理");
        assert_eq!(csv_state(None, "running"), "运行中");
        assert_eq!(csv_state(None, "queued"), "排队中");
        assert_eq!(csv_stage(None, "unknown"), "unknown");
        assert_eq!(csv_stage(Some("en-US"), "merging"), "Merging");
        assert_eq!(
            csv_stage(Some("en-US"), "postprocessing"),
            "Post-processing"
        );
        assert_eq!(csv_stage(Some("en-US"), "thumbnail"), "Cover");
        assert_eq!(csv_state(Some("en-US"), "running"), "Running");
        assert_eq!(csv_state(Some("en-US"), "partial"), "Partially completed");
        assert_eq!(
            csv_header(None),
            "时间,平台,房间号,主播,直播间标题,阶段,状态,进度,消息,任务,场次"
        );
        assert_eq!(
            csv_header(Some("en-US")),
            "Time,Platform,Room,Streamer,Title,Stage,State,Progress,Message,Task,Run"
        );

        assert_eq!(csv_cell("=1+1"), "\"'=1+1\"");
        assert_eq!(csv_cell("  @cmd"), "\"'  @cmd\"");
        assert_eq!(csv_cell("-2+3"), "\"'-2+3\"");
        assert_eq!(csv_cell("正常标题"), "\"正常标题\"");
        assert_eq!(csv_cell("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn room_split_rule_rejects_below_minimum_and_out_of_range_values() {
        assert_eq!(validate_room_split_rule(None, None).unwrap(), (None, None));
        assert_eq!(
            validate_room_split_rule(Some(0), Some(0)).unwrap(),
            (Some(0), Some(0))
        );
        assert_eq!(
            validate_room_split_rule(Some(60), Some(64)).unwrap(),
            (Some(60), Some(64))
        );
        assert_eq!(
            validate_room_split_rule(Some(86_400), Some(1_048_576)).unwrap(),
            (Some(86_400), Some(1_048_576))
        );
        for (duration, size) in [
            (Some(-1), None),
            (Some(10), None),
            (Some(59), None),
            (Some(86_401), None),
            (None, Some(-1)),
            (None, Some(10)),
            (None, Some(63)),
            (None, Some(1_048_577)),
        ] {
            let err = validate_room_split_rule(duration, size).unwrap_err();
            assert!(
                matches!(err, AppError::User(_)),
                "{duration:?}/{size:?}: {err:?}"
            );
        }
    }

    #[test]
    fn deduplicate_session_ids_and_windows_shell_path_normalization() {
        assert_eq!(
            deduplicate_session_ids(vec!["a".into(), "a".into()]),
            vec!["a".to_string()]
        );
        assert_eq!(
            deduplicate_session_ids(vec!["b".into(), "a".into(), "b".into(), "c".into()]),
            vec!["b".to_string(), "a".to_string(), "c".to_string()]
        );

        assert_eq!(
            normalize_windows_shell_path(r"\\?\C:\Temp\a, b (1).mp4"),
            r"C:\Temp\a, b (1).mp4"
        );
        assert_eq!(
            normalize_windows_shell_path(r"\\?\UNC\nas\share\live, 2.mp4"),
            r"\\nas\share\live, 2.mp4"
        );
        assert_eq!(
            normalize_windows_shell_path("C:/Temp/live, 3.mp4"),
            r"C:\Temp\live, 3.mp4"
        );
    }

    #[test]
    fn finalize_retry_allows_only_safely_closed_recording_rows() {
        let db = fixture_db();
        db.exec_batch_for_test(
            "INSERT INTO record_session(id,room_id,started_at,status,capture_closed_at)
             VALUES ('open','room',10,'recording',NULL),('closed','room',20,'recording',1700);",
        )
        .unwrap();
        let open = db.get_session("open").unwrap().unwrap();
        let err = ensure_finalize_capture_closed(&db, &open).unwrap_err();
        assert!(err.to_string().contains("还在录制"));
        let closed = db.get_session("closed").unwrap().unwrap();
        ensure_finalize_capture_closed(&db, &closed).unwrap();
        assert_eq!(db.capture_closed_at("closed").unwrap(), Some(1700));
        assert_eq!(db.capture_closed_at("open").unwrap(), None);

        // 旧版本没有 capture_closed_at 的终态行保持原有可重试行为。
        let finished = session("done", 30, PathBuf::from("/tmp/done.mp4"));
        db.create_session(&finished).unwrap();
        ensure_finalize_capture_closed(&db, &finished).unwrap();
    }

    #[test]
    fn finalize_retry_rejects_concurrent_finalize_and_startup_recovery() {
        let db = fixture_db();
        let target = session("s1", 100, PathBuf::from("/tmp/s1.mp4"));
        db.create_session(&target).unwrap();
        let jobs = crate::jobs::Jobs::new();
        jobs.attach_db(std::sync::Arc::new(
            crate::db::Db::open(Path::new(":memory:")).unwrap(),
        ));
        let recorder = crate::recorder::Recorder::new(
            std::sync::Arc::new(crate::db::Db::open(Path::new(":memory:")).unwrap()),
            PathBuf::from("/tmp"),
            None,
        );

        // 启动恢复的静默 finalize 任务阻塞所有手动重试。
        let recovery = jobs.begin_silent("finalize", "恢复上次录制", None);
        let err =
            ensure_finalize_retry_not_concurrent(&db, &jobs, &recorder, &target, "s1").unwrap_err();
        assert!(err.to_string().contains("恢复"));
        drop(recovery);

        // 同一场仍在收尾的 finalize 任务阻塞重试。
        let running = jobs.begin_for(
            "finalize",
            "收尾",
            None,
            Some("s1".into()),
            Some("room".into()),
        );
        let err =
            ensure_finalize_retry_not_concurrent(&db, &jobs, &recorder, &target, "s1").unwrap_err();
        assert!(err.to_string().contains("收尾"));
        drop(running);

        // 其他场次的收尾不阻塞本场。
        let other = jobs.begin_for(
            "finalize",
            "收尾",
            None,
            Some("other".into()),
            Some("room".into()),
        );
        ensure_finalize_retry_not_concurrent(&db, &jobs, &recorder, &target, "s1").unwrap();
        drop(other);
    }

    #[test]
    fn line_infos_recording_preview_uses_saved_prefs_and_watch_query_stays_independent() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup, StreamPlan};
        let candidate = |name: &str, codec: Codec, format: StreamFormat| StreamCandidate {
            id: format!("{name}-{codec:?}-{format:?}"),
            name: name.into(),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(2_000),
            url: Some(format!("http://127.0.0.1:9/{name}")),
            headers: Default::default(),
            attrs: [
                ("qn".to_string(), "250".to_string()),
                ("label".to_string(), "超清".to_string()),
            ]
            .into_iter()
            .collect(),
        };
        let qualities = vec![
            QualityInfo {
                qn: 10_000,
                label: "原画".into(),
                hint: None,
                available: true,
                codec: Some("h264".into()),
                ..Default::default()
            },
            QualityInfo {
                qn: 250,
                label: "超清".into(),
                hint: None,
                available: true,
                codec: Some("h264".into()),
                ..Default::default()
            },
        ];
        let plan = StreamPlan {
            qualities: qualities.clone(),
            groups: vec![
                StreamGroup {
                    name: "线路A".into(),
                    priority: 0,
                    candidates: vec![
                        candidate("h264-flv", Codec::H264, StreamFormat::Flv),
                        candidate("h265-hls", Codec::H265, StreamFormat::Hls),
                        candidate("h264-hls", Codec::H264, StreamFormat::Hls),
                    ],
                },
                StreamGroup {
                    name: "仅AV1".into(),
                    priority: 1,
                    candidates: vec![candidate("av1", Codec::Av1, StreamFormat::Hls)],
                },
            ],
        };
        let prefs = crate::recorder::StreamPrefs {
            qn: 250,
            codec: Some(Codec::H265),
            format: Some(StreamFormat::Hls),
        };
        // 录制预览不受观看设备能力影响，即使设备明确不支持 HEVC 也按录制偏好选择。
        let recording = line_infos(
            "bilibili",
            &plan,
            Some(prefs),
            250,
            &ViewCodecSupport {
                h264: Some(true),
                h265: Some(false),
                av1: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(recording[0].quality, "h265-hls");
        assert_eq!(recording[0].codec.as_deref(), Some("h265"));
        assert_eq!(recording[0].source_format.as_deref(), Some("hls"));
        assert_eq!(recording[0].unavailable_reason, None);
        assert_eq!(recording[1].quality, "—");
        assert_eq!(recording[1].codec, None);
        assert_eq!(recording[1].source_format, None);
        assert_eq!(recording[1].unavailable_reason.as_deref(), Some("av1_only"));

        // 观看预览调用同一选流函数，展示纯平台名并附带实际编码与封装。
        let watch = line_infos("bilibili", &plan, None, 250, &ViewCodecSupport::default());
        assert_eq!(watch[0].quality, "超清");
        assert_eq!(watch[0].codec.as_deref(), Some("h264"));
        assert!(matches!(
            watch[0].source_format.as_deref(),
            Some("flv" | "hls")
        ));
        assert_eq!(watch[0].unavailable_reason, None);

        // 设置字符串映射到与正式录制一致的偏好。
        let db = fixture_db();
        let mut settings = crate::settings::load(&db);
        settings.record_codec = "h265".into();
        settings.record_source_format = "ts".into();
        assert_eq!(
            crate::recorder::StreamPrefs::from_settings(&settings, 250),
            crate::recorder::StreamPrefs {
                qn: 250,
                codec: Some(Codec::H265),
                format: Some(StreamFormat::HttpTs),
            }
        );
    }

    #[test]
    fn line_infos_watch_preview_uses_selection_pick_and_device_support() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup, StreamPlan};
        let candidate =
            |label: &str, name: &str, codec: Codec, format: StreamFormat, url: Option<&str>| {
                StreamCandidate {
                    id: format!("{name}-{codec:?}-{format:?}"),
                    name: name.into(),
                    weight: 1.0,
                    format,
                    codec: Some(codec),
                    width: None,
                    height: None,
                    fps: None,
                    bitrate_kbps: Some(2_000),
                    url: url.map(str::to_string),
                    headers: Default::default(),
                    attrs: [
                        ("qn".to_string(), "250".to_string()),
                        ("label".to_string(), label.to_string()),
                    ]
                    .into_iter()
                    .collect(),
                }
            };
        let qualities = vec![QualityInfo {
            qn: 250,
            label: "1080P 蓝光".into(),
            hint: Some("H.264 · AV1".into()),
            available: true,
            codec: Some("av1".into()),
            codecs: vec!["av1".into(), "h264".into()],
            ..Default::default()
        }];
        let plan = StreamPlan {
            qualities,
            groups: vec![
                StreamGroup {
                    name: "线路 A 原名".into(),
                    priority: 0,
                    candidates: vec![
                        candidate(
                            "1080P 蓝光",
                            "1080P 蓝光 · HLS · AV1",
                            Codec::Av1,
                            StreamFormat::Hls,
                            Some("http://127.0.0.1:9/a-av1"),
                        ),
                        candidate(
                            "1080P 蓝光",
                            "1080P 蓝光 · FLV · H.264",
                            Codec::H264,
                            StreamFormat::Flv,
                            Some("http://127.0.0.1:9/a-h264"),
                        ),
                    ],
                },
                StreamGroup {
                    name: "仅AV1".into(),
                    priority: 1,
                    candidates: vec![candidate(
                        "1080P 蓝光",
                        "1080P 蓝光 · HLS · AV1",
                        Codec::Av1,
                        StreamFormat::Hls,
                        Some("http://127.0.0.1:9/b-av1"),
                    )],
                },
                StreamGroup {
                    name: "无地址".into(),
                    priority: 2,
                    candidates: vec![candidate(
                        "1080P 蓝光",
                        "1080P 蓝光 · FLV · H.264",
                        Codec::H264,
                        StreamFormat::Flv,
                        None,
                    )],
                },
            ],
        };
        let support = ViewCodecSupport {
            h264: Some(true),
            h265: None,
            av1: Some(false),
            ..Default::default()
        };
        let lines = line_infos("bilibili", &plan, None, 250, &support);

        assert_eq!(lines[0].name, "线路 A 原名");
        assert_eq!(lines[0].quality, "1080P 蓝光");
        assert_eq!(lines[0].codec.as_deref(), Some("h264"));
        assert_eq!(lines[0].source_format.as_deref(), Some("flv"));
        assert_eq!(lines[0].unavailable_reason, None);

        assert_eq!(lines[1].name, "仅AV1");
        assert_eq!(lines[1].quality, "—");
        assert_eq!(lines[1].codec, None);
        assert_eq!(lines[1].source_format, None);
        assert_eq!(
            lines[1].unavailable_reason.as_deref(),
            Some("unsupported_codec")
        );

        assert_eq!(lines[2].name, "无地址");
        assert_eq!(lines[2].quality, "—");
        assert_eq!(lines[2].codec, None);
        assert_eq!(lines[2].source_format, None);
        assert_eq!(lines[2].unavailable_reason.as_deref(), Some("unavailable"));
    }

    #[test]
    fn ipc_contract_quality_info_defaults_and_old_payload_are_compatible() {
        let default = QualityInfo::default();
        assert_eq!(default.qn, 0);
        assert!(default.label.is_empty());
        assert_eq!(default.hint, None);
        assert!(!default.available);
        assert_eq!(default.codec, None);
        assert_eq!(default.short_label, None);
        assert!(default.codecs.is_empty());
        assert_eq!(default.unavailable_reason, None);
        assert_eq!(default.rank_kbps, None);

        let old: QualityInfo = serde_json::from_value(serde_json::json!({
            "qn": 10000,
            "label": "1080P 高码率（高帧率）",
            "hint": "H.264 · 3000 kbps",
            "available": true,
            "codec": "h264"
        }))
        .expect("旧 QualityInfo 负载应可反序列化");
        assert_eq!(old.qn, 10_000);
        assert_eq!(old.label, "1080P 高码率（高帧率）");
        assert_eq!(old.hint.as_deref(), Some("H.264 · 3000 kbps"));
        assert!(old.available);
        assert_eq!(old.codec.as_deref(), Some("h264"));
        assert_eq!(old.short_label, None);
        assert!(old.codecs.is_empty());
        assert_eq!(old.unavailable_reason, None);
        assert_eq!(old.rank_kbps, None);
    }

    #[test]
    fn ipc_contract_quality_info_accepts_new_camel_case_fields() {
        let quality: QualityInfo = serde_json::from_value(serde_json::json!({
            "qn": 25000,
            "label": "2K 原画（高帧率）",
            "hint": null,
            "available": false,
            "codec": null,
            "shortLabel": "2K 原画",
            "codecs": ["h265", "h264"],
            "unavailableReason": "permission",
            "rankKbps": 25000
        }))
        .expect("新 QualityInfo 字段应可反序列化");
        assert_eq!(quality.short_label.as_deref(), Some("2K 原画"));
        assert_eq!(quality.codecs, vec!["h265".to_string(), "h264".into()]);
        assert_eq!(quality.unavailable_reason.as_deref(), Some("permission"));
        assert_eq!(quality.rank_kbps, Some(25_000));

        let serialized = serde_json::to_value(&quality).unwrap();
        assert_eq!(serialized["shortLabel"], "2K 原画");
        assert_eq!(serialized["codecs"][1], "h264");
        assert_eq!(serialized["unavailableReason"], "permission");
        assert_eq!(serialized["rankKbps"], 25_000);
    }

    #[test]
    fn ipc_contract_view_slot_info_defaults_new_fields_and_accepts_camel_case() {
        let old: ViewSlotInfo = serde_json::from_value(serde_json::json!({
            "slot": 1,
            "roomId": "room-1",
            "status": "playing",
            "url": "http://127.0.0.1/stream.flv",
            "requestedQn": 25000,
            "actualQn": 10000,
            "quality": "1080P 高码率（高帧率）",
            "line": "线路1",
            "preferredLine": null,
            "error": null,
            "retryAt": null
        }))
        .expect("旧 ViewSlotInfo 负载应可反序列化");
        assert_eq!(old.slot, 1);
        assert_eq!(old.room_id, "room-1");
        assert_eq!(old.requested_qn, 25_000);
        assert_eq!(old.actual_qn, 10_000);
        assert_eq!(old.error_code, None);
        assert_eq!(old.waiting_reason, None);
        assert_eq!(old.view_generation, None);
        assert_eq!(old.source_generation, None);
        assert_eq!(old.actual_label, None);
        assert_eq!(old.target_label, None);
        assert_eq!(old.quality_relation, None);
        assert_eq!(old.quality_reason, None);
        assert_eq!(old.actual_codec, None);
        assert_eq!(old.actual_format, None);

        let fresh: ViewSlotInfo = serde_json::from_value(serde_json::json!({
            "slot": 0,
            "roomId": "room-2",
            "status": "playing",
            "url": null,
            "requestedQn": 25000,
            "actualQn": 10000,
            "quality": null,
            "line": null,
            "preferredLine": null,
            "error": null,
            "retryAt": null,
            "viewGeneration": "42",
            "sourceGeneration": "gen-7",
            "actualLabel": "1080P 高码率（高帧率）",
            "targetLabel": "2K 原画（高帧率）",
            "qualityRelation": "lower",
            "qualityReason": "unsupported_codec",
            "actualCodec": "h264",
            "actualFormat": "flv"
        }))
        .expect("新 ViewSlotInfo 字段应可反序列化");
        assert_eq!(fresh.view_generation.as_deref(), Some("42"));
        assert_eq!(fresh.source_generation.as_deref(), Some("gen-7"));
        assert_eq!(
            fresh.actual_label.as_deref(),
            Some("1080P 高码率（高帧率）")
        );
        assert_eq!(fresh.target_label.as_deref(), Some("2K 原画（高帧率）"));
        assert_eq!(fresh.quality_relation.as_deref(), Some("lower"));
        assert_eq!(fresh.quality_reason.as_deref(), Some("unsupported_codec"));
        assert_eq!(fresh.actual_codec.as_deref(), Some("h264"));
        assert_eq!(fresh.actual_format.as_deref(), Some("flv"));

        let serialized = serde_json::to_value(&fresh).unwrap();
        assert_eq!(serialized["viewGeneration"], "42");
        assert_eq!(serialized["sourceGeneration"], "gen-7");
        assert_eq!(serialized["actualLabel"], "1080P 高码率（高帧率）");
        assert_eq!(serialized["targetLabel"], "2K 原画（高帧率）");
        assert_eq!(serialized["qualityRelation"], "lower");
        assert_eq!(serialized["qualityReason"], "unsupported_codec");
        assert_eq!(serialized["actualCodec"], "h264");
        assert_eq!(serialized["actualFormat"], "flv");
    }

    #[test]
    fn ipc_contract_view_codec_support_is_tri_state_and_defaults_unknown() {
        let default = ViewCodecSupport::default();
        assert_eq!(
            (default.h264, default.h265, default.av1),
            (None, None, None)
        );

        let empty: ViewCodecSupport =
            serde_json::from_value(serde_json::json!({})).expect("空能力负载应反序列化为未知");
        assert_eq!((empty.h264, empty.h265, empty.av1), (None, None, None));

        let partial: ViewCodecSupport =
            serde_json::from_value(serde_json::json!({"h264": true, "av1": false}))
                .expect("部分能力负载应可反序列化");
        assert_eq!(partial.h264, Some(true));
        assert_eq!(partial.h265, None);
        assert_eq!(partial.av1, Some(false));
        assert_eq!(
            serde_json::to_value(&partial).unwrap(),
            serde_json::json!({"h264": true, "h265": null, "av1": false})
        );

        let explicit_null: ViewCodecSupport =
            serde_json::from_value(serde_json::json!({"h265": null})).unwrap();
        assert_eq!(
            (explicit_null.h264, explicit_null.h265, explicit_null.av1),
            (None, None, None)
        );
    }
}

// ---- 代理 ----

/// 只用草稿地址与平台测试代理连通性，不写配置、健康或通知，也不触发直连兜底。
#[tauri::command]
pub async fn proxy_test(
    draft: omnirec_ipc::ProxyDraft,
) -> Result<Vec<omnirec_ipc::ProxyTestResult>, AppError> {
    crate::proxy::manager()
        .test(draft)
        .await
        .map_err(AppError::User)
}

/// 当前生效配置的脱敏运行快照。
#[tauri::command]
pub fn proxy_runtime() -> omnirec_ipc::ProxyRuntime {
    crate::proxy::manager().runtime()
}

/// 仅复验当前生效端点或后端登记的相关目标；不传任意 URL。
#[tauri::command]
pub async fn proxy_recheck(
    platform: Option<String>,
    target_id: Option<String>,
) -> Result<omnirec_ipc::ProxyRuntime, AppError> {
    crate::proxy::manager()
        .recheck(platform, target_id)
        .await
        .map_err(AppError::User)
}

/// 领取当前待发的代理双路故障汇总通知；没有则返回 None。
#[tauri::command]
pub fn proxy_claim_notice() -> Option<omnirec_ipc::AppNotice> {
    crate::proxy::manager().claim_notice()
}

// ---- 设置 ----

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Result<Settings, AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let settings = crate::settings::load_strict(&db)?;
        crate::settings::sync_proxy_after_reread(&db);
        Ok(settings)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

#[tauri::command]
pub fn danmaku_profile_get(state: State<'_, AppState>) -> Result<Option<DanmakuProfile>, AppError> {
    Ok(crate::settings::stored_danmaku_profile(&state.db))
}

#[tauri::command]
pub fn danmaku_profile_save(
    state: State<'_, AppState>,
    profile: DanmakuProfile,
) -> Result<DanmakuProfile, AppError> {
    crate::settings::save_danmaku_profile(&state.db, &profile)
}

/// 保存设置；返回规范化后的值（目录会被创建）。
/// 文件名模板预览：用一份固定的示例房间渲染，保证与真正落盘时同一套逻辑。
#[tauri::command]
pub fn filename_preview(
    state: State<'_, AppState>,
    template: String,
    strip_emoji: bool,
    group_dirs: bool,
    ext: Option<String>,
    language: Option<String>,
) -> FilenamePreview {
    let template = template.trim().to_string();
    if let Err(error) = crate::filename::validate(&template) {
        return FilenamePreview {
            name: String::new(),
            path: String::new(),
            valid: false,
            error: Some(error),
        };
    }

    // 示例主播/标题跟随界面语言，方便英文界面确认英文名会原样保留；
    // 平台目录仍用实际落盘的中文平台名，避免预览与真实路径不一致。
    let english = language
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase().starts_with("en"))
        .unwrap_or_else(crate::i18n::is_english);
    let (host, title, area) = if english {
        (
            "Example Streamer",
            "[Example] Live Stream Title 🎮",
            "Example Category",
        )
    } else {
        ("示例主播", "【示例】直播标题 🎮", "示例分区")
    };
    let parts = crate::filename::NameParts {
        platform_id: "bilibili",
        platform: "哔哩哔哩",
        host,
        title,
        area,
        room_key: "123456",
        qn: 10000,
    };
    let naming = crate::recorder::Naming {
        template,
        strip_emoji,
        group_dirs,
    };
    // 扩展名跟随当前后处理设置：保留源封装时用 flv 作代表，转封装/自定义用各自目标格式。
    let ext = ext
        .as_deref()
        .map(str::trim)
        .map(|value| value.trim_start_matches('.'))
        .filter(|value| !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("flv");
    let path =
        crate::recorder::session_path(&state.recorder.media_root(), &parts, now_ts(), ext, &naming);
    FilenamePreview {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default(),
        path: path.display().to_string(),
        valid: true,
        error: None,
    }
}

#[tauri::command]
pub(crate) fn ui_language_set(app: AppHandle, language: String) {
    crate::i18n::set_effective(&language);
    crate::tray::refresh(&app);
}

#[tauri::command]
pub(crate) fn settings_preferences(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    patch: crate::settings::Preferences,
) -> Result<Settings, AppError> {
    let saved = crate::settings::save_preferences(&state.db, patch)?;
    // 语言可能在本次保存里改了：先切后端文案，再刷新托盘。
    crate::i18n::set_preference(&saved.language);
    crate::tray::refresh(&app);
    Ok(saved)
}

#[tauri::command]
pub async fn settings_update(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
    changed_keys: Option<Vec<String>>,
    proxy_revision: Option<u32>,
) -> Result<crate::settings::SavedSettings, AppError> {
    let db = state.db.clone();
    let cache_dir = PathBuf::from(&state.info.cache_dir);
    let receipt = match tokio::task::spawn_blocking(move || {
        crate::settings::save_versioned(
            &db,
            &settings,
            &cache_dir,
            changed_keys.as_deref(),
            proxy_revision,
        )
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
    {
        Ok(saved) => saved,
        Err(err) => {
            tracing::warn!(target: "omnirec_lib::settings", error = %err, "设置保存被拒绝");
            return Err(err);
        }
    };
    let saved = &receipt.settings;
    if saved.monitor_interval_sec == 0 {
        state.recorder.cancel_all_scene_starts();
    }
    crate::i18n::set_preference(&saved.language);
    // save 已在 spawn_blocking 里完成 ffmpeg -version 校验，这里直接同步结果，
    // 不在 Tokio 工作线程上再同步起一次子进程（F-59）。
    crate::settings::apply_validated(saved, &state.recorder);
    let log_dir = saved.log_dir.clone();
    let log_retention_days = saved.log_retention_days;
    let log_apply = tokio::task::spawn_blocking(move || {
        let res = crate::logging::apply_settings(&log_dir, log_retention_days);
        crate::logging::cleanup(log_retention_days);
        res
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?;
    if let Err(reason) = log_apply {
        tracing::warn!(error = %reason, "日志目录切换失败，已回落到默认目录");
        let pair = crate::logging::take_fallback();
        let body = match pair {
            Some((from, to)) if crate::i18n::is_english() => format!(
                "{from} is not writable. Logs have been redirected to {to}; the setting keeps the original path."
            ),
            Some((from, to)) => format!("{from} 不可写，日志已改写到 {to}；设置里仍保留原路径"),
            None if crate::i18n::is_english() => {
                "The log folder could not be changed; details are in the log.".to_string()
            }
            None => reason,
        };
        if let Err(err) = app
            .notification()
            .builder()
            .title(crate::i18n::text(
                "OmniRec 日志目录已切换",
                "OmniRec log folder changed",
            ))
            .body(body)
            .show()
        {
            tracing::warn!(%err, "系统通知发送失败");
        }
    }
    tracing::info!(
        target: "omnirec_lib::settings",
        log_dir = %saved.log_dir,
        log_retention_days = saved.log_retention_days,
        "设置已保存"
    );
    // 托盘菜单文案跟随界面语言。
    crate::tray::refresh(&app);
    Ok(receipt)
}

// ---- 日志 ----

#[tauri::command]
pub fn logs_status(state: State<'_, AppState>) -> Result<LogStatus, AppError> {
    let settings = crate::settings::load(&state.db);
    let mut status = crate::logging::status();
    status.configured = settings.log_dir;
    status.retention_days = settings.log_retention_days;
    Ok(status)
}

/// 只打开「当前实际生效」的日志目录，不接受前端传路径，避免变成任意目录打开器。
#[tauri::command]
pub fn logs_open() -> Result<(), AppError> {
    let dir = std::path::PathBuf::from(crate::logging::status().dir);
    std::fs::create_dir_all(&dir).map_err(|err| {
        tracing::warn!(target: "omnirec_lib::commands", dir = %dir.display(), error = %err, "创建日志目录失败");
        open_directory_error("日志目录", "log directory", err)
    })?;
    tracing::info!(target: "omnirec_lib::commands", dir = %dir.display(), "打开日志目录");
    open_directory(&dir, "日志目录", "log directory")
}

/// 前端未捕获错误兜底。截断到 4 KiB，避免把整块 React 树塞进日志。
#[tauri::command]
pub fn ui_log(level: String, message: String, context: Option<String>) -> Result<(), AppError> {
    let clean = |value: &str| {
        let bounded: String = value
            .chars()
            .take(4096)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        crate::logging::redact_url_secrets(&bounded)
    };
    let message = clean(&message);
    let context = clean(context.as_deref().unwrap_or_default());
    match level.as_str() {
        "error" => {
            tracing::error!(target: "omnirec_lib::ui", context = %context, message = %message, "界面错误")
        }
        "warn" => {
            tracing::warn!(target: "omnirec_lib::ui", context = %context, message = %message, "界面警告")
        }
        "debug" => {
            tracing::debug!(target: "omnirec_lib::ui", context = %context, message = %message, "界面调试")
        }
        _ => {
            tracing::info!(target: "omnirec_lib::ui", context = %context, message = %message, "界面日志")
        }
    }
    Ok(())
}

fn validate_external_url(raw: &str) -> Result<String, AppError> {
    if raw.chars().any(|c| c.is_control()) {
        return Err(AppError::User("链接包含非法控制字符".into()));
    }
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| AppError::User("只支持有效的 http/https 链接".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(AppError::User("只支持 http/https 链接".into()));
    }
    Ok(parsed.into())
}

/// 打开直播间网页：只允许 http/https，避免把任意协议交给系统。
#[tauri::command]
pub fn open_url(url: String) -> Result<(), AppError> {
    let safe_url = validate_external_url(&url)?;
    #[cfg(target_os = "windows")]
    std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", &safe_url])
        .status()
        .map_err(|err| AppError::Internal(format!("无法打开链接：{err}")))?;
    #[cfg(target_os = "macos")]
    std::process::Command::new("open")
        .arg(&safe_url)
        .status()
        .map_err(|err| AppError::Internal(format!("无法打开链接：{err}")))?;
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    std::process::Command::new("xdg-open")
        .arg(&safe_url)
        .status()
        .map_err(|err| AppError::Internal(format!("无法打开链接：{err}")))?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn available_space(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(unix)]
fn available_space(path: &std::path::Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
    (ok == 0).then_some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

fn open_directory_error(
    label_zh: &'static str,
    label_en: &'static str,
    err: std::io::Error,
) -> AppError {
    let label = crate::i18n::text(label_zh, label_en);
    if crate::i18n::is_english() {
        AppError::Internal(format!("Failed to open {label}: {err}"))
    } else {
        AppError::Internal(format!("无法打开{label}：{err}"))
    }
}

#[cfg(target_os = "macos")]
fn open_directory(
    path: &std::path::Path,
    label_zh: &'static str,
    label_en: &'static str,
) -> Result<(), AppError> {
    std::process::Command::new("open")
        .arg(path)
        .status()
        .map_err(|err| open_directory_error(label_zh, label_en, err))?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn open_directory(
    path: &std::path::Path,
    label_zh: &'static str,
    label_en: &'static str,
) -> Result<(), AppError> {
    let normalized = normalize_windows_shell_path(&path.to_string_lossy());
    std::process::Command::new("explorer")
        .arg(normalized)
        .status()
        .map_err(|err| open_directory_error(label_zh, label_en, err))?;
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn open_directory(
    path: &std::path::Path,
    label_zh: &'static str,
    label_en: &'static str,
) -> Result<(), AppError> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .status()
        .map_err(|err| open_directory_error(label_zh, label_en, err))?;
    Ok(())
}

// ---- 观看页布局（分屏树与比例，JSON 原文存 app_setting） ----

#[tauri::command]
pub fn layout_get(state: State<'_, AppState>) -> Result<Option<String>, AppError> {
    state.db.get_setting("view.layout")
}

/// 前端只做结构校验；后端按原文存取，方便以后加字段不迁移。
#[tauri::command]
pub fn layout_set(state: State<'_, AppState>, layout: String) -> Result<(), AppError> {
    if layout.len() > 64 * 1024 {
        tracing::warn!(target: "omnirec_lib::commands", bytes = layout.len(), "观看布局被拒绝：数据过大");
        return Err(AppError::User("布局数据过大".into()));
    }
    tracing::debug!(target: "omnirec_lib::commands", bytes = layout.len(), "保存观看布局");
    state.db.set_setting("view.layout", &layout)
}

// ---- 账号与登录（M7.2） ----

#[tauri::command]
pub async fn credentials_list(state: State<'_, AppState>) -> Result<Vec<CredentialInfo>, AppError> {
    crate::account::list(&state.db)
}

/// 保存粘贴的 Cookie。B 站会先打 nav 接口验证并回填昵称，
/// 所以这里可能因「Cookie 失效」失败，而不是静默存一份用不了的凭据。
#[tauri::command]
pub async fn credential_save(
    app: AppHandle,
    state: State<'_, AppState>,
    platform: String,
    cookie: String,
) -> Result<CredentialInfo, AppError> {
    tracing::debug!(target: "omnirec_lib::commands", platform = %platform, "保存平台登录凭据");
    let info = crate::account::save_cookie(&state.db, &platform, &cookie).await?;
    crate::account::emit_account_refresh(&app);
    state.broker.clear_platform_groups(&platform);
    state
        .recorder
        .recheck_all_quality(&app, state.broker.clone(), &platform, "credential_saved");
    Ok(info)
}

#[tauri::command]
pub async fn credential_delete(
    app: AppHandle,
    state: State<'_, AppState>,
    platform: String,
) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", platform = %platform, "删除平台登录凭据");
    crate::account::delete(&state.db, &platform)?;
    crate::account::emit_account_refresh(&app);
    state.broker.clear_platform_groups(&platform);
    Ok(())
}

#[tauri::command]
pub async fn bilibili_qr_start() -> Result<QrTicket, AppError> {
    crate::account::bilibili_qr_start().await
}

#[tauri::command]
pub fn bilibili_qr_cancel(qrcode_key: String) {
    crate::account::bilibili_qr_cancel(&qrcode_key);
}

#[tauri::command]
pub async fn bilibili_qr_poll(
    app: AppHandle,
    state: State<'_, AppState>,
    qrcode_key: String,
) -> Result<QrPoll, AppError> {
    let poll = crate::account::bilibili_qr_poll(&state.db, &qrcode_key).await?;
    if poll.state == "confirmed" {
        crate::account::emit_account_refresh(&app);
        state.broker.clear_platform_groups("bilibili");
        state
            .recorder
            .recheck_all_quality(&app, state.broker.clone(), "bilibili", "qr_confirmed");
    }
    Ok(poll)
}

/// 设置页「立即检查」：跑一次完整续期链路并把结果落库。
#[tauri::command]
pub async fn bilibili_refresh_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<RefreshStatus, AppError> {
    crate::account::refresh_now(&state.db, &app).await
}

#[tauri::command]
pub async fn douyu_qr_start() -> Result<QrTicket, AppError> {
    crate::douyu_auth::qr_start().await
}

#[tauri::command]
pub async fn douyu_qr_poll(
    app: AppHandle,
    state: State<'_, AppState>,
    qrcode_key: String,
) -> Result<QrPoll, AppError> {
    let poll = crate::douyu_auth::qr_poll(&state.db, &app, &qrcode_key).await?;
    if poll.state == "confirmed" {
        state.broker.clear_platform_groups("douyu");
        state.recorder.recheck_all_quality(
            &app,
            state.broker.clone(),
            "douyu",
            "douyu_qr_confirmed",
        );
    }
    Ok(poll)
}

#[tauri::command]
pub fn douyu_qr_cancel(qrcode_key: String) {
    crate::douyu_auth::qr_cancel(&qrcode_key);
}

#[tauri::command]
pub async fn douyu_refresh_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<RefreshStatus, AppError> {
    crate::douyu_auth::refresh_now(&state.db, &app).await
}

/// 手动检查抖音登录态：先轮换 Cookie，再复验身份。
#[tauri::command]
pub async fn douyin_refresh_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<RefreshStatus, AppError> {
    crate::douyin_auth::refresh_now(&state.db, &app).await
}

#[tauri::command]
pub async fn huya_qr_start() -> Result<QrTicket, AppError> {
    crate::huya_auth::qr_start().await
}

#[tauri::command]
pub fn huya_qr_cancel(qrcode_key: String) {
    crate::huya_auth::qr_cancel(&qrcode_key);
}

#[tauri::command]
pub async fn huya_qr_poll(
    app: AppHandle,
    state: State<'_, AppState>,
    qrcode_key: String,
) -> Result<QrPoll, AppError> {
    let poll = crate::huya_auth::qr_poll(&state.db, &app, &qrcode_key).await?;
    // 与 B 站/斗鱼扫码确认保持一致：确认后清一次取流缓存并重检画质。
    // 只重检虎牙，避免扫虎牙码影响其他平台正在录制的进程。
    if poll.state == "confirmed" {
        state.broker.clear_platform_groups("huya");
        state
            .recorder
            .recheck_all_quality(&app, state.broker.clone(), "huya", "huya_qr_confirmed");
    }
    Ok(poll)
}

#[tauri::command]
pub async fn huya_refresh_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<RefreshStatus, AppError> {
    crate::huya_auth::refresh_now(&state.db, &app).await
}

// ---- 媒体库 ----

/// 媒体库列表：筛选/排序/分页在 SQL 里做，返回本页 + 总数。
///
/// 顺手把缺缩略图的录像排进后台队列；生成完通过 EVENT_THUMB 回推，
/// 前端按 sessionId 换封面，不用为了等封面把列表卡住。
// 筛选参数与前端查询一一对应，拆结构体会改变 IPC 参数形状。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn media_list(
    app: AppHandle,
    state: State<'_, AppState>,
    query: Option<String>,
    platform: Option<String>,
    room_id: Option<String>,
    days: Option<i64>,
    only_danmaku: Option<bool>,
    sort: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<MediaPage, AppError> {
    let filter = MediaFilter {
        query,
        platform,
        room_id,
        days,
        only_danmaku: only_danmaku.unwrap_or(false),
        sort: sort.unwrap_or_else(|| "recent".into()),
        limit: limit.unwrap_or(60) as usize,
        offset: offset.unwrap_or(0) as usize,
    };
    let db = state.db.clone();
    let (mut items, total, platform_counts) = tokio::task::spawn_blocking(move || {
        let (items, total) = db.media_list(&filter)?;
        let platform_counts = db.media_platform_counts(&filter)?;
        Ok::<_, AppError>((items, total, platform_counts))
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))??;
    let mut pending = Vec::new();
    for item in &mut items {
        crate::i18n::localize_task_message(&mut item.burn_error);
        item.thumbnail_url = state.thumbs.url_for(&item.id);
        // 还在录的文件不抽帧：ffmpeg 边写边读会拿到半张图。
        if item.thumbnail_url.is_none() && item.has_file && item.status != "recording" {
            pending.push((item.id.clone(), item.path.clone(), item.duration_ms));
        }
    }
    tracing::debug!(target: "omnirec_lib::commands", total, page = items.len(), thumbs_queued = pending.len(), "媒体库列表");
    state.thumbs.ensure(app, pending);
    Ok(MediaPage {
        items,
        total,
        platform_counts,
    })
}

/// 取一整场直播的全部片段：媒体库分页可能只拿到其中几段，前端点“+N”时补齐。
#[tauri::command]
pub async fn media_group_clips(
    app: AppHandle,
    state: State<'_, AppState>,
    group_id: String,
) -> Result<Vec<MediaItem>, AppError> {
    let db = state.db.clone();
    let gid = group_id.clone();
    let mut items = tokio::task::spawn_blocking(move || db.media_group_items(&gid))
        .await
        .map_err(|err| AppError::Internal(err.to_string()))??;
    let mut pending = Vec::new();
    for item in &mut items {
        crate::i18n::localize_task_message(&mut item.burn_error);
        item.thumbnail_url = state.thumbs.url_for(&item.id);
        if item.thumbnail_url.is_none() && item.has_file && item.status != "recording" {
            pending.push((item.id.clone(), item.path.clone(), item.duration_ms));
        }
    }
    tracing::debug!(target: "omnirec_lib::commands", group_id = %group_id, clips = items.len(), "补齐整场片段");
    state.thumbs.ensure(app, pending);
    Ok(items)
}

/// 把这条录像的弹幕 JSONL 导出成 ASS 字幕，返回产物路径。
#[tauri::command]
pub async fn session_export_danmaku(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<PostResult, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let _command = state.admit_media_command().await?;
    let _media = state.db.use_media(&session_id)?;
    let session = session_file(&state, &session_id)?;
    let path = session
        .danmaku_path
        .clone()
        .filter(|path| Path::new(path).is_absolute() && Path::new(path).is_file())
        .ok_or_else(|| AppError::User("这段录像没有弹幕文件".into()))?;
    let job = state.jobs.begin_for(
        "danmaku",
        file_label(&PathBuf::from(&path)),
        None,
        Some(session_id.clone()),
        Some(session.room_id.clone()),
    );
    tracing::info!(target: "omnirec_lib::commands", session_id = %session_id, file = %path, "导出弹幕为 ASS");
    // ASS 画布按录像实际显示尺寸生成；4:3/竖屏不再套 16:9，避免滚动弹幕
    // 没滚完就消失、SC 卡片正文溢出。探测失败时退回 1280×720。
    let video = session
        .file_path
        .as_deref()
        .filter(|path| Path::new(path).is_file())
        .or_else(|| {
            session
                .source_path
                .as_deref()
                .filter(|_| !session.source_deleted)
        });
    let canvas = match video {
        Some(video) if Path::new(video).is_absolute() && Path::new(video).is_file() => {
            crate::post::probe_burn_source(Path::new(video))
                .await
                .ok()
                .and_then(|info| match (info.width, info.height) {
                    (Some(width), Some(height)) => Some(postprocess::AssCanvas::new(width, height)),
                    _ => None,
                })
                .unwrap_or_default()
        }
        _ => postprocess::AssCanvas::default(),
    };
    let track = PathBuf::from(path);
    // 大 JSONL 的解析/落盘不能占住 Tokio worker；同时让任务中心拿到真实
    // room/session 归属，失败也写 failed 而不是靠 Drop 默认 done。
    let result =
        tokio::task::spawn_blocking(move || postprocess::danmaku_to_ass_for_canvas(&track, canvas))
            .await
            .map_err(|err| AppError::Internal(format!("导出 ASS 任务失败：{err}")))
            .and_then(|result| result);
    match result {
        Ok(result) => {
            job.finish("done", None);
            Ok(result)
        }
        Err(err) => {
            job.finish("failed", Some(&err.localized_message()));
            Err(err)
        }
    }
}

/// 读取一段录像的弹幕 JSONL，供媒体库按视频进度回放。
///
/// 只返回播放位置附近的窗口（前端按时间推进换窗），避免长录像把整轨复制到 webview。
#[tauri::command]
pub async fn media_danmaku(
    state: State<'_, AppState>,
    session_id: String,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    variant: Option<String>,
) -> Result<Vec<DanmakuMessage>, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let session = session_file(&state, &session_id)?;
    let variant = crate::local::PlaybackVariant::parse(variant.as_deref(), None);
    let duration = state
        .local
        .playback_duration(&session_id, variant)
        .unwrap_or(session.duration_ms);
    let path = session
        .danmaku_path
        .filter(|path| Path::new(path).is_absolute() && Path::new(path).is_file())
        .ok_or_else(|| AppError::User("这段录像没有弹幕文件".into()))?;
    let track = PathBuf::from(&path);
    let messages = tokio::task::spawn_blocking(move || {
        crate::replay_index::read_playable(&track, from_ms, to_ms, duration)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))??;
    tracing::debug!(target: "omnirec_lib::commands", session_id = %session_id, count = messages.len(), from_ms, to_ms, "读取录像弹幕窗口");
    Ok(messages)
}

#[tauri::command]
pub fn media_begin_danmaku_search() -> u64 {
    crate::replay_index::search::new_request()
}

#[tauri::command]
pub fn media_end_danmaku_search(request: u64) {
    crate::replay_index::search::close(request);
}

/// 只检索库内可回放的时间轨。分组不受媒体库筛选和分页影响。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn media_search_danmaku(
    state: State<'_, AppState>,
    request: u64,
    group_id: String,
    session_id: Option<String>,
    query: String,
    offset: usize,
    limit: usize,
    variant: Option<String>,
) -> Result<omnirec_ipc::ReplayChatPage, AppError> {
    let db = state.db.clone();
    let local = state.local.clone();
    let variant = crate::local::PlaybackVariant::parse(variant.as_deref(), None);
    tokio::task::spawn_blocking(move || {
        let cancelled = || omnirec_ipc::ReplayChatPage {
            hits: vec![],
            total: 0,
            failed_clips: 0,
        };
        if !crate::replay_index::search::active(request) {
            return Ok(cancelled());
        }
        let clips = db.media_group_items(&group_id)?;
        let mut selected = clips
            .into_iter()
            .filter(|clip| session_id.as_ref().is_none_or(|id| *id == clip.id))
            .peekable();
        if selected.peek().is_some() && selected.clone().all(|clip| clip.platform == "soop") {
            return Err(crate::danmaku::unsupported());
        }
        let tracks = selected
            .filter(|clip| clip.platform != "soop")
            .filter_map(|clip| {
                crate::replay_index::search::Track::from_clip(clip, variant, |id, target| {
                    local.playback_duration(id, target)
                })
            })
            .collect::<Vec<_>>();
        match crate::replay_index::search::page(&tracks, &query, offset, limit, request) {
            Ok(result) => Ok(result),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(cancelled()),
            Err(err) => Err(AppError::Internal(err.to_string())),
        }
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

async fn verify_media_parent(path: &Path) -> Result<(), AppError> {
    let parent = path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| AppError::Path(format!("录像路径尚未定位：{}", path.display())))?;
    let _entries = tokio::fs::read_dir(parent)
        .await
        .map_err(|e| AppError::from_io(e, parent))?;
    Ok(())
}

async fn delete_recording_files(
    db: &crate::db::Db,
    session: &RecordSession,
) -> Result<(), AppError> {
    let files = crate::retention::owned_files(db, session)?;
    tokio::task::spawn_blocking(move || crate::retention::remove_owned_files(&files))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))??;
    Ok(())
}

fn require_recording_files_removable(db: &crate::db::Db, id: &str) -> Result<(), AppError> {
    require_post_registered(db, id)?;
    if db.split_manifest_for(id)?.is_some() {
        return Err(AppError::User(
            crate::i18n::text(
                "这场录像有待恢复的分片，请先重试收尾",
                "This recording has segments waiting to be recovered. Retry finalization first.",
            )
            .into(),
        ));
    }
    Ok(())
}

/// 主文件优先，已明确移入回收站的源路径即使被重新占用也不能用于定位。
fn recording_paths(session: &RecordSession) -> impl Iterator<Item = &Path> {
    [
        session.file_path.as_deref(),
        session
            .source_path
            .as_deref()
            .filter(|_| !session.source_deleted),
        session.burn_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|path| !path.is_empty())
    .map(Path::new)
}

fn check_group_members(
    sessions: &[RecordSession],
    expected_ids: &[String],
) -> Result<(), AppError> {
    let ids: HashSet<&str> = expected_ids.iter().map(String::as_str).collect();
    if sessions.is_empty()
        || ids.len() != expected_ids.len()
        || ids.len() != sessions.len()
        || sessions
            .iter()
            .any(|s| !ids.contains(s.id.as_str()) || s.room_id != sessions[0].room_id)
    {
        return Err(AppError::User(
            crate::i18n::text(
                "这场录像的片段已变化。请刷新后重新确认。",
                "The clips in this recording have changed. Refresh and confirm again.",
            )
            .into(),
        ));
    }
    Ok(())
}

/// 仅移除失效记录。与永久删除分开，确认时文件归位也不能升级为删除文件。
fn forget_missing_recording(
    db: &crate::db::Db,
    group_id: &str,
    sessions: &[RecordSession],
    expected_ids: &[String],
) -> Result<(), AppError> {
    check_group_members(sessions, expected_ids)?;
    for session in sessions {
        ensure_session_idle(session)?;
        for path in recording_paths(session) {
            if !path.is_absolute() {
                return Err(AppError::User(crate::i18n::text(
                    "无法确认录像路径，已保留整场记录。请检查录制文件夹。",
                    "The video path could not be verified. The recording was kept. Check the recording folder.",
                ).into()));
            }
            match path.try_exists() {
                Ok(false) => {}
                Ok(true) => {
                    return Err(AppError::User(
                        crate::i18n::text(
                            "已找到录像文件，已保留整场记录。请刷新后查看。",
                            "A video file was found. The recording was kept. Refresh to view it.",
                        )
                        .into(),
                    ))
                }
                Err(err) => return Err(AppError::from_io(err, path)),
            }
        }
    }
    db.forget_missing_group(&sessions[0].room_id, group_id, expected_ids)
}

/// 删除一整场直播（同一 group 下的所有片段）。
#[tauri::command]
pub async fn media_delete_group(
    app: AppHandle,
    state: State<'_, AppState>,
    group_id: String,
    delete_file: bool,
    expected_ids: Vec<String>,
) -> Result<u32, AppError> {
    let _command = state.admit_media_command().await?;
    // 单纯移除记录不应中断其他入口的回放；读锁被占用时保留记录。
    if !delete_file {
        let _media = state
            .db
            .media_group_lock(&group_id)
            .try_write_owned()
            .map_err(|_| AppError::User("这场录像还有媒体任务，先结束任务再删除".into()))?;
        let db = state.db.clone();
        let ids = tokio::task::spawn_blocking(move || {
            let sessions = db.group_sessions(&group_id)?;
            forget_missing_recording(&db, &group_id, &sessions, &expected_ids)?;
            Ok::<_, AppError>(expected_ids)
        })
        .await
        .map_err(|err| AppError::Internal(err.to_string()))??;
        for id in &ids {
            state.thumbs.remove(id);
        }
        let _ = app.emit(EVENT_ROOMS_CHANGED, ());
        let _ = app.emit(crate::recorder::EVENT_MEDIA_CHANGED, ());
        return Ok(ids.len() as u32);
    }
    // 先停整场回放，释放 Active 持有的读锁，再拿整场写锁。
    for session in state.db.group_sessions(&group_id)? {
        state.local.stop(&session.id).await;
    }
    let _media = state
        .db
        .media_group_lock(&group_id)
        .try_write_owned()
        .map_err(|_| AppError::User("这场录像还有媒体任务，先结束任务再删除".into()))?;
    let mut sessions = state.db.group_sessions(&group_id)?;
    check_group_members(&sessions, &expected_ids)?;
    if sessions.iter().any(|session| session.status == "recording") {
        return Err(AppError::User("这场直播还在录制，先停下再删除".into()));
    }
    if let Some(busy) = sessions
        .iter()
        .find(|session| session.burn_state == "running" || crate::post::session_active(&session.id))
    {
        return Err(AppError::User(format!(
            "片段 {} 还有烧录或后处理在运行，先取消再删除",
            busy.id
        )));
    }
    // 确认整场均非录制中且无活跃后处理后再补登记烧录，避免被拒绝的删除请求改动库状态。
    for session in &sessions {
        require_recording_files_removable(&state.db, &session.id)?;
    }
    for session in &sessions {
        state.db.recover_burn_output(&session.id)?;
    }
    sessions = state.db.group_sessions(&group_id)?;
    check_group_members(&sessions, &expected_ids)?;

    let mut removed = 0u32;
    // 一个片段删失败不能把后面的片段卡住：先尽力删完，最后再把第一个错误
    // 返回给界面。视频文件删失败的片段保留数据库行，用户重试时还能再删一次；
    // 文件已经不在的片段则照常清理数据库，避免留下永远点不掉的幽灵录像。
    let mut first_error: Option<AppError> = None;
    for session in &sessions {
        if let Err(err) = delete_recording_files(&state.db, session).await {
            first_error.get_or_insert(err);
            continue;
        }
        state.thumbs.remove(&session.id);
        if let Err(err) = state.db.delete_session(&session.id) {
            tracing::warn!(target: "omnirec_lib::commands", session_id = %session.id, error = %err, "删除录像记录失败");
            if first_error.is_none() {
                first_error = Some(err);
            }
            continue;
        }
        removed += 1;
    }

    tracing::info!(target: "omnirec_lib::commands", group_id = %group_id, clips = removed, total = sessions.len(), delete_file, "删除整场录像");
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    match first_error {
        Some(err) => Err(err),
        None => Ok(removed),
    }
}

#[derive(Debug, PartialEq)]
enum RevealTarget {
    File(PathBuf),
    Directory(PathBuf),
}

fn recording_target(
    db: &crate::db::Db,
    session_id: &str,
    allow_folder: bool,
) -> Result<RevealTarget, AppError> {
    let session = db
        .get_session(session_id)?
        .ok_or_else(|| AppError::User("录像不存在".into()))?;
    let existing = |s: &RecordSession| {
        recording_paths(s)
            .find(|p| p.is_absolute() && p.is_file())
            .map(Path::to_owned)
    };
    if let Some(path) = existing(&session) {
        return Ok(RevealTarget::File(path));
    }
    // 只有监控页“打开录制文件夹”允许跨段定位或仅打开目录。
    if allow_folder {
        let group = session.group_id.as_deref().unwrap_or(session_id);
        let clips = db.group_sessions(group)?;
        let siblings = clips
            .iter()
            .rev()
            .filter(|s| s.id != session.id && s.room_id == session.room_id);
        if let Some(path) = siblings.clone().find_map(existing) {
            return Ok(RevealTarget::File(path));
        }
        if let Some(dir) = std::iter::once(&session)
            .chain(siblings)
            .flat_map(recording_paths)
            .filter_map(Path::parent)
            .find(|p| p.is_absolute() && p.is_dir())
        {
            return Ok(RevealTarget::Directory(dir.to_owned()));
        }
        return Err(AppError::User(crate::i18n::text(
            "找不到录制文件夹。请检查存储设备是否已连接，或将文件夹放回原位置。",
            "Recording folder not found. Reconnect the drive or restore the folder to its original location.",
        ).into()));
    }
    Err(AppError::User("录像文件已不存在".into()))
}

/// 在系统文件管理器里定位文件。
#[tauri::command]
pub async fn media_reveal(
    state: State<'_, AppState>,
    session_id: String,
    allow_folder: Option<bool>,
) -> Result<(), AppError> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        match recording_target(&db, &session_id, allow_folder.unwrap_or(false))? {
            RevealTarget::File(path) => reveal_in_file_manager(&path),
            RevealTarget::Directory(dir) => open_directory(&dir, "录制文件夹", "recording folder"),
        }
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

/// 在文件管理器里定位源封装母带（转封装后主文件已经是派生文件）。
#[tauri::command]
pub async fn media_reveal_source(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), AppError> {
    let session = state
        .db
        .get_session(&session_id)?
        .ok_or_else(|| AppError::User("录像不存在".into()))?;
    let path = session
        .source_path
        .filter(|p| Path::new(p).is_absolute() && Path::new(p).is_file())
        .ok_or_else(|| AppError::User("源封装文件已不存在".into()))?;
    tracing::debug!(target: "omnirec_lib::commands", session_id = %session_id, file = %path, "在文件管理器中定位源封装");
    reveal_in_file_manager(std::path::Path::new(&path))
}

/// 在文件管理器里定位这条录像登记过的任意文件（派生文件也适用）。
#[tauri::command]
pub async fn media_reveal_file(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> Result<(), AppError> {
    let registered = state.db.media_files(&session_id)?;
    let target = registered
        .iter()
        .find(|file| file.path == path && file.state != "deleted")
        .ok_or_else(|| AppError::User("文件未登记在这条录像下".into()))?;
    if !Path::new(&target.path).is_absolute() || !Path::new(&target.path).is_file() {
        return Err(AppError::User("文件已不存在".into()));
    }
    tracing::debug!(target: "omnirec_lib::commands", session_id = %session_id, file = %target.path, "在文件管理器中定位媒体文件");
    reveal_in_file_manager(std::path::Path::new(&target.path))
}

#[tauri::command]
pub async fn media_play(
    state: State<'_, AppState>,
    session_id: String,
    position_ms: Option<i64>,
    variant: Option<String>,
    source: Option<bool>,
    resume_variant: Option<bool>,
) -> Result<Playback, AppError> {
    let variant = crate::local::PlaybackVariant::parse(variant.as_deref(), source);
    tracing::info!(target: "omnirec_lib::commands", session_id = %session_id, position_ms = ?position_ms, variant = ?variant, "本地回放");
    state
        .local
        .open(
            &state.db,
            &session_id,
            position_ms,
            variant,
            resume_variant.unwrap_or(false),
        )
        .await
}

/// 停止一条回放；只影响这一条，其余各格继续放。
#[tauri::command]
pub async fn media_stop(state: State<'_, AppState>, session_id: String) -> Result<(), AppError> {
    tracing::debug!(target: "omnirec_lib::commands", session_id = %session_id, "停止本地回放");
    state.local.stop(&session_id).await;
    Ok(())
}

/// 只停一个播放版本；切换主文件/源封装/烧录版时不能把刚打开的新版本一起停掉。
#[tauri::command]
pub async fn media_stop_variant(
    state: State<'_, AppState>,
    session_id: String,
    variant: String,
) -> Result<(), AppError> {
    let variant = crate::local::PlaybackVariant::parse(Some(&variant), None);
    tracing::debug!(target: "omnirec_lib::commands", session_id = %session_id, variant = ?variant, "停止本地回放版本");
    state.local.stop_variant(&session_id, variant).await;
    Ok(())
}

#[cfg(target_os = "macos")]
fn reveal_in_file_manager(path: &std::path::Path) -> Result<(), AppError> {
    std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .status()
        .map_err(|err| AppError::Internal(format!("无法打开 Finder：{err}")))?;
    Ok(())
}

/// 去掉 Windows 扩展路径前缀并统一为反斜杠，供 `ILCreateFromPathW` 正确解析 PIDL。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn normalize_windows_shell_path(raw: &str) -> String {
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.to_string()
    };
    stripped.replace('/', "\\")
}

/// 合并请求去重并保序，拒绝重复传同一 session_id 触发自身合并。
fn deduplicate_session_ids(session_ids: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(session_ids.len());
    session_ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

#[cfg(target_os = "windows")]
fn reveal_in_file_manager(path: &std::path::Path) -> Result<(), AppError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let normalized = normalize_windows_shell_path(&canonical.to_string_lossy());
    let wide: Vec<u16> = OsStr::new(&normalized)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // 使用独立 STA 线程调用 SHOpenFolderAndSelectItems：
    // 1. 绕过 explorer.exe /select, 遇到含逗号/空格文件名时的参数拆分缺陷；
    // 2. 保证 COM 单元始终为 STA，不受 Tokio/Tauri 线程模型影响。
    std::thread::spawn(move || -> Result<(), AppError> {
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        struct PidlGuard(*mut ITEMIDLIST);
        impl Drop for PidlGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { ILFree(self.0) };
                }
            }
        }

        let hr_co = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        let _com = ComGuard(hr_co >= 0);
        let pidl = unsafe { ILCreateFromPathW(wide.as_ptr()) };
        if pidl.is_null() {
            return Err(AppError::Internal(format!(
                "无法在资源管理器中定位目标路径：{normalized}"
            )));
        }
        let _pidl = PidlGuard(pidl);
        let hr = unsafe { SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0) };
        if hr < 0 {
            return Err(AppError::Internal(format!(
                "无法打开资源管理器：0x{:08x}",
                hr as u32
            )));
        }
        Ok(())
    })
    .join()
    .map_err(|_| AppError::Internal("打开资源管理器线程异常中断".into()))?
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn reveal_in_file_manager(path: &std::path::Path) -> Result<(), AppError> {
    let dir = path.parent().unwrap_or(path);
    std::process::Command::new("xdg-open")
        .arg(dir)
        .status()
        .map_err(|err| AppError::Internal(format!("无法打开文件管理器：{err}")))?;
    Ok(())
}

// ---- 任务中心 ----

/// 任务中心全链路快照：把录制、收尾、后处理、历史场次聚合成 Run。
#[tauri::command]
pub async fn task_center(
    state: State<'_, AppState>,
    history: Option<usize>,
) -> Result<TaskCenter, AppError> {
    // 运行期安装/切换 ffmpeg 后，任务中心的告警要立刻消失，不能等重启。
    let db = state.db.clone();
    let recorder = state.recorder.clone();
    let jobs = state.jobs.clone();
    let monitor_status = state.monitor_status.clone();
    let monitor_stats = state.monitor_stats.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let ffmpeg_path = crate::ffmpeg::path_string();
        let mut center = crate::task_center::build(
            &db,
            &recorder,
            &jobs,
            &monitor_status,
            ffmpeg_path.as_deref(),
            history.unwrap_or(100),
        )?;
        crate::task_center::apply_monitor_stats(&mut center, &monitor_stats);
        Ok(center)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

/// 任务中心详情的时间线：只读当前 Run，避免首屏把上千场事件全部拉进内存。
/// session:group 会展开为同组所有片段的 session 事件；按 (at, id) 游标向更早翻页。
#[tauri::command]
pub async fn task_run_events(
    state: State<'_, AppState>,
    run_id: String,
    before_at: Option<i64>,
    before_id: Option<i64>,
    after_id: Option<i64>,
    limit: Option<usize>,
) -> Result<omnirec_ipc::TaskEventPage, AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut event_run_ids = vec![run_id.clone()];
        if let Some(group_id) = run_id.strip_prefix("session:") {
            for member in db.session_group_ids(group_id)? {
                let alias = format!("session:{member}");
                if !event_run_ids.contains(&alias) {
                    event_run_ids.push(alias);
                }
            }
        }
        let before = before_at.zip(before_id);
        let limit = limit.unwrap_or(200);
        let mut page = match after_id {
            Some(id) => db.task_event_after(&event_run_ids, id, limit)?,
            None => db.task_event_page(&event_run_ids, before, limit)?,
        };
        for event in &mut page.events {
            crate::i18n::localize_task_message(&mut event.message);
        }
        Ok(page)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

/// 跨 Run 检索阶段事件，供任务页搜索；结果带房间信息，不受历史窗口限制。
#[tauri::command]
pub async fn task_event_search(
    state: State<'_, AppState>,
    query: Option<String>,
    only_failed: Option<bool>,
    platform: Option<String>,
    limit: Option<usize>,
) -> Result<TaskEventSearch, AppError> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut result = db.task_event_search(
            query.as_deref().unwrap_or_default(),
            only_failed.unwrap_or(false),
            platform.as_deref(),
            limit.unwrap_or(200),
        )?;
        for hit in &mut result.hits {
            crate::i18n::localize_task_message(&mut hit.message);
        }
        Ok(result)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

/// 导出的是给人看的 CSV，阶段/状态不能再写内部枚举。
/// 与跨 Run 检索共用 labels：两处各写一套映射迟早会漂移。
fn csv_stage(lang: Option<&str>, stage: &str) -> String {
    crate::labels::stage_label_for(lang, stage)
}

fn csv_state(lang: Option<&str>, state: &str) -> String {
    crate::labels::state_label_for(lang, state)
}

fn csv_header(lang: Option<&str>) -> &'static str {
    if crate::labels::is_english(lang) {
        "Time,Platform,Room,Streamer,Title,Stage,State,Progress,Message,Task,Run"
    } else {
        "时间,平台,房间号,主播,直播间标题,阶段,状态,进度,消息,任务,场次"
    }
}

/// RFC 4180 引号转义 + Excel 公式注入防护。
///
/// 以 = + - @ 或制表/回车开头的单元格会被 Excel 当成公式执行；标题、主播名、
/// 错误消息都来自平台，必须在写文件前统一加前导单引号变成纯文本。
fn csv_cell(value: &str) -> String {
    let unsafe_prefix = value
        .trim_start_matches([' ', '\t'])
        .chars()
        .next()
        .is_some_and(|ch| matches!(ch, '=' | '+' | '-' | '@' | '\t' | '\r' | '\n'));
    let value = if unsafe_prefix {
        format!("'{value}")
    } else {
        value.to_string()
    };
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// 把当前检索条件下的阶段事件导出为 CSV，返回写入条数。
#[tauri::command]
pub async fn task_events_export(
    state: State<'_, AppState>,
    path: String,
    query: Option<String>,
    only_failed: Option<bool>,
    platform: Option<String>,
    lang: Option<String>,
) -> Result<omnirec_ipc::TaskEventExport, AppError> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        write_task_events_csv(&db, path, query, only_failed, platform, lang)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
}

fn write_task_events_csv(
    db: &crate::db::Db,
    path: String,
    query: Option<String>,
    only_failed: Option<bool>,
    platform: Option<String>,
    lang: Option<String>,
) -> Result<omnirec_ipc::TaskEventExport, AppError> {
    use std::io::{BufWriter, Write};

    let target = PathBuf::from(path.trim());
    if target.as_os_str().is_empty() {
        return Err(AppError::User("导出路径为空".into()));
    }
    if !target.is_absolute() {
        return Err(AppError::User("导出路径必须是绝对路径".into()));
    }
    if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(AppError::User("导出路径不能是符号链接".into()));
    }
    if target.is_dir() {
        return Err(AppError::User(
            "导出路径是一个目录，请选择 .csv 文件".into(),
        ));
    }
    if !target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
    {
        return Err(AppError::User("导出文件必须使用 .csv 扩展名".into()));
    }
    let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(AppError::User("导出路径缺少父目录".into()));
    };
    if !parent.exists() {
        return Err(AppError::User(format!(
            "导出目录不存在：{}",
            parent.display()
        )));
    }
    if !parent.is_dir() {
        return Err(AppError::User("导出目录不是有效文件夹".into()));
    }
    let result = db.task_event_search(
        query.as_deref().unwrap_or_default(),
        only_failed.unwrap_or(false),
        platform.as_deref(),
        50_000,
    )?;
    let tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| AppError::User(format!("无法创建导出文件：{err}")))?;
    let mut file = BufWriter::new(tmp);
    // 带 BOM，Excel 直接打开不会把中文表头显示成乱码。
    file.write_all("\u{feff}".as_bytes())
        .map_err(|err| AppError::User(format!("写入导出文件失败：{err}")))?;
    writeln!(file, "{}", csv_header(lang.as_deref()))
        .map_err(|err| AppError::User(format!("写入导出文件失败：{err}")))?;
    for hit in &result.hits {
        let time = crate::clock::format_local_opt(hit.at, "%Y-%m-%d %H:%M:%S")
            .unwrap_or_else(|| hit.at.to_string());
        let mut message = hit.message.clone();
        let english = match lang.as_deref() {
            Some(value) if !value.trim().is_empty() => crate::labels::is_english(Some(value)),
            _ => crate::i18n::is_english(),
        };
        if let Some(value) = &mut message {
            *value = crate::i18n::localize_task_message_for(value, english);
        }
        writeln!(
            file,
            "{},{},{},{},{},{},{},{},{},{},{}",
            csv_cell(&time),
            csv_cell(hit.platform.as_deref().unwrap_or_default()),
            csv_cell(
                hit.room_key
                    .as_deref()
                    .or(hit.room_id.as_deref())
                    .unwrap_or_default()
            ),
            csv_cell(hit.host_name.as_deref().unwrap_or_default()),
            csv_cell(hit.room_title.as_deref().unwrap_or_default()),
            csv_cell(&csv_stage(lang.as_deref(), &hit.stage)),
            csv_cell(&csv_state(lang.as_deref(), &hit.state)),
            hit.percent,
            csv_cell(message.as_deref().unwrap_or_default()),
            csv_cell(&hit.task_id),
            csv_cell(hit.run_id.as_deref().unwrap_or_default()),
        )
        .map_err(|err| AppError::User(format!("写入导出文件失败：{err}")))?;
    }
    file.flush()
        .map_err(|err| AppError::User(format!("写入导出文件失败：{err}")))?;
    let tmp = file
        .into_inner()
        .map_err(|err| AppError::User(format!("写入导出文件失败：{}", err.error())))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| AppError::User(format!("写入导出文件失败：{err}")))?;
    if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(AppError::User("导出路径不能是符号链接".into()));
    }
    tmp.persist(&target)
        .map_err(|err| AppError::User(format!("无法保存导出文件：{}", err.error)))?;
    if result.total > result.hits.len() as i64 {
        tracing::warn!(
            path = %target.display(),
            written = result.hits.len(),
            total = result.total,
            "任务事件导出达到上限，只写入最近的事件"
        );
    }
    tracing::info!(path = %target.display(), count = result.hits.len(), total = result.total, "任务事件已导出");
    Ok(omnirec_ipc::TaskEventExport {
        written: result.hits.len() as i64,
        total: result.total,
    })
}

/// 一条录像登记过的全部文件（主文件、源封装、历史派生）。
#[tauri::command]
pub fn media_files(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<MediaFile>, AppError> {
    state.db.media_files(&session_id)
}

/// 当前平台的回收站能力与位置。
#[tauri::command]
pub fn trash_info() -> TrashInfo {
    crate::post::trash_info()
}

/// 在文件管理器里打开回收站；Linux 先确保目录存在（可能还没删过东西）。
#[tauri::command]
pub fn trash_open() -> Result<(), AppError> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg("shell:RecycleBinFolder")
            .spawn()
            .map_err(|err| AppError::Internal(format!("打开回收站失败：{err}")))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let dir = crate::post::trash_dir()
            .ok_or_else(|| AppError::User("当前系统没有可打开的回收站目录".into()))?;
        std::fs::create_dir_all(&dir).ok();
        // macOS 的 ~/.Trash 是隐藏目录，用 open -R 只会定位到用户主目录里的隐藏项；
        // 直接 open 才会让访达打开「废纸篓」窗口。
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg(&dir)
                .spawn()
                .map_err(|err| AppError::Internal(format!("打开回收站失败：{err}")))?;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            reveal_in_file_manager(&dir)
        }
    }
}

// ---- 关闭与退出 ----

/// 当前还没结束的录制与后处理任务，前端在退出提示里逐条列出。
#[tauri::command]
pub fn active_tasks(state: State<'_, AppState>) -> Vec<ActiveTask> {
    crate::lifecycle::active_tasks(&state)
}

/// 用户确认「现在就退出」；只有任务清空后前端才会走到这里。
#[tauri::command]
pub fn close_quit_now(app: AppHandle, state: State<'_, AppState>) -> Result<(), AppError> {
    tracing::info!(target: "omnirec_lib::commands", "用户确认立即退出");
    if crate::lifecycle::commit_idle_quit(&state, || true) {
        crate::lifecycle::quit_now(&app);
        return Ok(());
    }
    let tasks = crate::lifecycle::active_tasks(&state);
    crate::lifecycle::warn_before_quit(&app, &tasks);
    Err(AppError::User("仍有未完成任务，请稍候再试".into()))
}

/// 用户勾了「任务完成后自动退出」。
#[tauri::command]
pub fn close_arm_quit(app: AppHandle) {
    tracing::info!(target: "omnirec_lib::commands", "用户选择任务完成后自动退出");
    crate::lifecycle::arm_auto_quit(&app);
}

/// 撤销「任务完成后自动退出」，应用继续留着。
#[tauri::command]
pub fn close_cancel_quit() {
    tracing::info!(target: "omnirec_lib::commands", "用户取消任务完成后自动退出");
    crate::lifecycle::cancel_auto_quit();
}
