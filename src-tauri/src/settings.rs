//! 全局设置：持久化在 app_setting 表，启动时读一次并应用到各子系统。
//!
//! v1 只有一个作用域（全局）。docs/19 §4.4 规划的四级覆盖要等
//! 「同一房间不同会话不同画质」真正出现时再落地，现在拆表只会增加复杂度。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use omnirec_ipc::{
    BurnOptions, DanmakuProfile, ProxyDraft, Settings, BURN_AUDIOS, BURN_CRF_MAX, BURN_CRF_MIN,
    BURN_PRESETS, BURN_RESOLUTIONS,
};

use crate::db::Db;
use crate::error::AppError;
use crate::recorder::Recorder;
use crate::state::default_media_root;

const KEY_RECORD_QN: &str = "record.default_qn";
const KEY_VIEW_QN: &str = "view.default_qn";
const KEY_RECORD_SOURCE_FORMAT: &str = "record.source_format";
const KEY_RECORD_CODEC: &str = "record.codec";
const KEY_SPLIT_ON_TITLE: &str = "record.split_on_title";
const KEY_SPLIT_MAX_DURATION: &str = "record.split_max_duration_sec";
const KEY_SPLIT_MAX_SIZE_MB: &str = "record.split_max_size_mb";
/// 同场连播（本地回放，默认关闭）。
const KEY_AUTO_PLAY_SAME_GROUP: &str = "playback.auto_play_same_group";
/// 跨画质自动无损合并（默认关闭）。
pub(crate) const KEY_AUTO_MERGE_QUALITY: &str = "record.auto_merge_quality";
pub(crate) const KEY_MEDIA_ROOT: &str = "media.root";
/// 手动指定的 ffmpeg；空串表示自动检测（PATH + 平台常见安装位置）。
pub const KEY_FFMPEG_PATH: &str = "ffmpeg.path";
const KEY_NOTIFY: &str = "ui.notify";
/// 播放/录制异常（取流失败、磁盘写满）是否通知。
pub const KEY_NOTIFY_ERROR: &str = "ui.notify_error";
/// 登录失效是否通知。
pub const KEY_NOTIFY_AUTH: &str = "ui.notify_auth";
const KEY_LANGUAGE: &str = "ui.language";
const KEY_THEME: &str = "ui.theme";
/// 保留策略：多少天后自动删除；0 表示不按天删。
pub const KEY_RETENTION_DAYS: &str = "media.retention_days";
/// 保留策略：媒体库总容量上限（GB）；0 表示不按容量删。
pub const KEY_MAX_TOTAL_GB: &str = "media.max_total_gb";
/// 文件后处理模式：source | convert | custom。
pub const KEY_POST_MODE: &str = "post.mode";
/// convert 的目标封装。
pub const KEY_POST_CONVERT_FORMAT: &str = "post.convert_format";
/// convert 成功后是否把源封装移入回收站。
pub const KEY_POST_DELETE_SOURCE: &str = "post.delete_source";
/// custom 模式的 ffmpeg 参数模板。
pub const KEY_POST_CUSTOM_COMMAND: &str = "post.custom_command";
/// custom 模式的输出扩展名。
pub const KEY_POST_CUSTOM_OUTPUT_EXT: &str = "post.custom_output_ext";
/// custom 模式的超时秒数。
pub const KEY_POST_CUSTOM_TIMEOUT: &str = "post.custom_timeout_sec";
/// 弹幕烧录默认参数。
const KEY_BURN_RESOLUTION: &str = "burn.resolution";
const KEY_BURN_CRF: &str = "burn.crf";
const KEY_BURN_PRESET: &str = "burn.preset";
const KEY_BURN_AUDIO: &str = "burn.audio";
const KEY_BURN_CONFIRM: &str = "burn.confirm";

pub const POST_MODE_SOURCE: &str = "source";
pub const POST_MODE_CONVERT: &str = "convert";
pub const POST_MODE_CUSTOM: &str = "custom";
/// 手动弹幕烧录：不是设置页的默认后处理模式，只由「烧录弹幕」按钮触发。
pub const POST_MODE_BURN: &str = "burn";
pub const POST_CONVERT_FORMATS: [&str; 3] = ["mp4", "mkv", "ts"];
pub const POST_CUSTOM_TIMEOUT_MIN: u32 = 10;
pub const POST_CUSTOM_TIMEOUT_MAX: u32 = 86_400;
/// 关闭主窗口的行为：tray（最小化到托盘）| quit（退出程序）。
pub const KEY_CLOSE_ACTION: &str = "app.close_action";
/// 阻止系统空闲休眠。
pub const KEY_PREVENT_SLEEP: &str = "app.prevent_sleep";
/// 监控检测间隔（秒）；0 = 关闭自动检测。
pub const KEY_MONITOR_INTERVAL: &str = "monitor.interval_sec";
/// 失败时是否自动加大间隔。
pub const KEY_MONITOR_BACKOFF: &str = "monitor.backoff_enabled";
/// 自动回退的间隔上限（秒）。
pub const KEY_MONITOR_BACKOFF_CAP: &str = "monitor.backoff_cap_sec";
/// 录制文件名模板。
pub const KEY_FILENAME_TEMPLATE: &str = "media.filename_template";
/// 去掉文件名里的 emoji 与特殊符号。
pub const KEY_STRIP_EMOJI: &str = "media.strip_emoji";
/// 按「平台/主播」建子目录。
pub const KEY_GROUP_DIRS: &str = "media.group_dirs";
/// 日志目录；空串表示使用平台默认目录。
pub const KEY_LOG_DIR: &str = "log.dir";
/// 日志保留天数；0 = 不按天清理（当天日志仍按 16 MiB 续段，不设总量上限）。
pub const KEY_LOG_RETENTION_DAYS: &str = "log.retention_days";
const KEY_RECORD_DANMAKU: &str = "record.danmaku";
const KEY_RECORD_DANMAKU_AUTO_ASS: &str = "record.danmaku_auto_ass";
const KEY_RECORD_DANMAKU_GIFT: &str = "record.danmaku_gift";
const KEY_RECORD_DANMAKU_SUPER_CHAT: &str = "record.danmaku_super_chat";
const KEY_RECORD_DANMAKU_GUARD: &str = "record.danmaku_guard";
/// 全局弹幕外观默认值；录制开始时另行快照到旁挂文件。
pub const KEY_DANMAKU_PROFILE: &str = "danmaku.profile";

/// 关闭行为的两种取值，前端也按这两个字符串渲染。
pub const CLOSE_TRAY: &str = "tray";
pub const CLOSE_QUIT: &str = "quit";

pub const MAX_RETENTION_DAYS: u32 = 3650;
pub const MAX_TOTAL_GB: u32 = 100_000;
pub const MAX_LOG_RETENTION_DAYS: u32 = 3650;
/// 最高可用画质：B 站会请求 4K/HDR 档，其它平台映射到各自的最高档。
pub const RECORD_QN_HIGHEST: u32 = 40_000;
/// 分割下限：太短的片段没有观看价值，也会让媒体库被碎片塞满。
pub const MIN_SPLIT_DURATION_SEC: u32 = 60;
pub const MIN_SPLIT_SIZE_MB: u32 = 64;
pub const MAX_SPLIT_DURATION_SEC: u32 = 86_400;
pub const MAX_SPLIT_SIZE_MB: u32 = 1_048_576;
/// 监控间隔上限：一天。再大就没有「监控」的意义了。
pub const MAX_MONITOR_INTERVAL: u32 = 86_400;
/// 监控间隔下限（0 仍表示关闭自动检测）。
///
/// 以前没有下限，1 秒也能填；房间一多，监控会一直追着平台打，
/// 状态还没回来就到了下一拍。下限只约束「填了值」的情况，
/// 不用并发上限去偷偷拉长别人的间隔。
pub const MIN_MONITOR_INTERVAL: u32 = 5;
/// 回退上限的取值范围。
pub const MIN_BACKOFF_CAP: u32 = 60;
pub const MAX_BACKOFF_CAP: u32 = 3_600;

/// 首次启动的默认值（生产路径用 load；测试构造完整设置时用）。
#[cfg(test)]
pub fn defaults() -> Settings {
    let mut settings = base_defaults();
    settings.media_root = default_media_root().display().to_string();
    settings
}

/// 除媒体目录以外的默认值；load 用它避免每 2 秒轮询时重复探测/创建默认目录（文档 200-21）。
fn base_defaults() -> Settings {
    Settings {
        default_record_qn: RECORD_QN_HIGHEST,
        default_view_qn: 0,
        record_source_format: "auto".into(),
        record_codec: "auto".into(),
        split_on_title: false,
        split_max_duration_sec: 0,
        split_max_size_mb: 0,
        auto_play_same_group: false,
        auto_merge_quality: false,
        media_root: String::new(),
        ffmpeg_path: String::new(),
        notify_enabled: true,
        notify_error: true,
        notify_auth: true,
        language: "system".into(),
        theme: "light".into(),
        retention_days: 0,
        max_total_gb: 0,
        post_mode: POST_MODE_SOURCE.into(),
        post_convert_format: "mp4".into(),
        post_delete_source: false,
        post_custom_command: "-i {input} -c copy {output}".into(),
        post_custom_output_ext: "mp4".into(),
        post_custom_timeout_sec: 600,
        burn_resolution: "source".into(),
        burn_crf: 20,
        burn_preset: "medium".into(),
        burn_audio: "aac192".into(),
        burn_confirm: true,
        close_action: CLOSE_TRAY.into(),
        prevent_sleep: false,
        monitor_interval_sec: 30,
        monitor_backoff_enabled: true,
        monitor_backoff_cap_sec: 120,
        media_filename_template: crate::filename::DEFAULT_TEMPLATE.into(),
        media_strip_emoji: false,
        media_group_dirs: true,
        log_dir: String::new(),
        log_retention_days: 7,
        record_danmaku: true,
        record_danmaku_auto_ass: false,
        record_danmaku_gift: true,
        record_danmaku_super_chat: true,
        record_danmaku_guard: true,
        proxy_enabled: false,
        proxy_url: String::new(),
        proxy_platforms: Vec::new(),
    }
}

/// 设置里的布尔值统一是 `true`/`false`，同时容忍手工写入的 `1`/`0`。
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// 读取库里保存的全局弹幕外观；没有或损坏时返回 None。
pub fn stored_danmaku_profile(db: &Db) -> Option<DanmakuProfile> {
    db.get_setting(KEY_DANMAKU_PROFILE)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<DanmakuProfile>(&raw).ok())
        .map(|profile| profile.sanitized())
}

/// 读取全局弹幕外观；缺失/损坏时回落到默认值，并夹紧越界字段。
pub fn load_danmaku_profile(db: &Db) -> DanmakuProfile {
    stored_danmaku_profile(db).unwrap_or_default()
}

/// 保存全局弹幕外观；返回夹紧后的值。
pub fn save_danmaku_profile(db: &Db, profile: &DanmakuProfile) -> Result<DanmakuProfile, AppError> {
    let profile = profile.sanitized();
    let raw = serde_json::to_string(&profile)
        .map_err(|err| AppError::Internal(format!("弹幕外观序列化失败：{err}")))?;
    db.set_setting(KEY_DANMAKU_PROFILE, &raw)?;
    Ok(profile)
}

/// 当前全局默认烧录参数。
pub fn burn_options(settings: &Settings) -> BurnOptions {
    BurnOptions {
        resolution: settings.burn_resolution.clone(),
        crf: settings.burn_crf,
        preset: settings.burn_preset.clone(),
        audio: settings.burn_audio.clone(),
    }
    .sanitized()
}

fn theme_mode(value: Option<&str>) -> &'static str {
    match value {
        Some("dark") => "dark",
        Some("system") => "system",
        _ => "light",
    }
}

/// 建窗时只读主题单键，和完整设置使用同一白名单。
pub(crate) fn startup_theme(db: &Db) -> &'static str {
    theme_mode(db.get_setting(KEY_THEME).ok().flatten().as_deref())
}

/// 仅读取关窗动作单键，不触发 media_root 的磁盘 canonicalize（供 GUI 主线程关窗回调调用）。
pub fn close_action(db: &Db) -> String {
    db.get_setting(KEY_CLOSE_ACTION)
        .ok()
        .flatten()
        .filter(|v| v == CLOSE_TRAY || v == CLOSE_QUIT)
        .unwrap_or_else(|| CLOSE_TRAY.to_string())
}

/// 后台宽松读取：缺失或损坏的普通项回落到默认值；读库失败时代理保留保守范围，
/// 不能伪装成关闭，避免后续逻辑把默认值当成有效配置。
pub fn load(db: &Db) -> Settings {
    // 全部设置一次读出，避免逐键查询时被并发保存切成两半（文档 200-19）。
    match db.all_settings() {
        Ok(stored) => settings_from_stored(&stored),
        Err(_) => {
            let mut settings = base_defaults();
            settings.media_root = default_media_root().display().to_string();
            let proxy = crate::proxy::config::storage_error_config();
            settings.proxy_enabled = proxy.enabled;
            settings.proxy_url = proxy.url;
            settings.proxy_platforms = proxy.platforms;
            settings
        }
    }
}

/// 设置页严格读取：读库失败返回安全错误，绝不展示假关闭的默认设置。
pub(crate) fn load_strict(db: &Db) -> Result<Settings, AppError> {
    match db.all_settings() {
        Ok(stored) => Ok(settings_from_stored(&stored)),
        Err(err) => {
            tracing::warn!(error = %err, "读取设置失败");
            Err(AppError::User("读取设置失败，请稍后重试".into()))
        }
    }
}

fn settings_from_stored(stored: &std::collections::HashMap<String, String>) -> Settings {
    let mut settings = base_defaults();
    let read = |key: &str| stored.get(key).cloned();

    if let Some(value) = read(KEY_RECORD_QN).and_then(|v| v.parse::<u32>().ok()) {
        settings.default_record_qn = normalize_record_qn(value);
    }
    if let Some(value) = read(KEY_VIEW_QN).and_then(|v| v.parse::<u32>().ok()) {
        settings.default_view_qn = normalize_view_qn(value);
    }
    if let Some(value) = read(KEY_RECORD_SOURCE_FORMAT)
        .filter(|v| matches!(v.as_str(), "auto" | "flv" | "hls" | "ts"))
    {
        settings.record_source_format = value;
    }
    if let Some(value) =
        read(KEY_RECORD_CODEC).filter(|v| matches!(v.as_str(), "auto" | "h264" | "h265"))
    {
        settings.record_codec = value;
    }
    if let Some(value) = read(KEY_SPLIT_ON_TITLE).and_then(|v| parse_bool(&v)) {
        settings.split_on_title = value;
    }
    if let Some(value) = read(KEY_SPLIT_MAX_DURATION).and_then(|v| v.parse::<u32>().ok()) {
        settings.split_max_duration_sec = sanitize_split_duration(value);
    }
    if let Some(value) = read(KEY_SPLIT_MAX_SIZE_MB).and_then(|v| v.parse::<u32>().ok()) {
        settings.split_max_size_mb = sanitize_split_size(value);
    }
    if let Some(value) = read(KEY_AUTO_PLAY_SAME_GROUP).and_then(|v| parse_bool(&v)) {
        settings.auto_play_same_group = value;
    }
    if let Some(value) = read(KEY_AUTO_MERGE_QUALITY).and_then(|v| parse_bool(&v)) {
        settings.auto_merge_quality = value;
    }
    if let Some(value) = read(KEY_MEDIA_ROOT).filter(|v| !v.trim().is_empty()) {
        settings.media_root = absolute_media_root(&value);
    }
    if let Some(value) = read(KEY_FFMPEG_PATH).filter(|v| !v.trim().is_empty()) {
        settings.ffmpeg_path = value;
    }
    if let Some(value) = read(KEY_NOTIFY).and_then(|v| parse_bool(&v)) {
        settings.notify_enabled = value;
    }
    if let Some(value) = read(KEY_NOTIFY_ERROR).and_then(|v| parse_bool(&v)) {
        settings.notify_error = value;
    }
    if let Some(value) = read(KEY_NOTIFY_AUTH).and_then(|v| parse_bool(&v)) {
        settings.notify_auth = value;
    }
    if let Some(value) =
        read(KEY_LANGUAGE).filter(|v| matches!(v.as_str(), "zh-CN" | "en-US" | "system"))
    {
        settings.language = value;
    }
    settings.theme = theme_mode(stored.get(KEY_THEME).map(String::as_str)).into();
    if let Some(value) = read(KEY_RETENTION_DAYS).and_then(|v| v.parse::<u32>().ok()) {
        settings.retention_days = value.min(MAX_RETENTION_DAYS);
    }
    if let Some(value) = read(KEY_MAX_TOTAL_GB).and_then(|v| v.parse::<u32>().ok()) {
        settings.max_total_gb = value.min(MAX_TOTAL_GB);
    }
    if let Some(value) = read(KEY_POST_MODE).filter(|v| {
        matches!(
            v.as_str(),
            POST_MODE_SOURCE | POST_MODE_CONVERT | POST_MODE_CUSTOM
        )
    }) {
        settings.post_mode = value;
    }
    if let Some(value) =
        read(KEY_POST_CONVERT_FORMAT).filter(|v| POST_CONVERT_FORMATS.contains(&v.as_str()))
    {
        settings.post_convert_format = value;
    }
    if let Some(value) = read(KEY_POST_DELETE_SOURCE).and_then(|v| parse_bool(&v)) {
        settings.post_delete_source = value;
    }
    if let Some(value) = read(KEY_POST_CUSTOM_COMMAND).filter(|v| !v.trim().is_empty()) {
        settings.post_custom_command = value;
    }
    if let Some(value) = read(KEY_POST_CUSTOM_OUTPUT_EXT) {
        settings.post_custom_output_ext = sanitize_output_ext(&value);
    }
    if let Some(value) = read(KEY_POST_CUSTOM_TIMEOUT).and_then(|v| v.parse::<u32>().ok()) {
        settings.post_custom_timeout_sec =
            value.clamp(POST_CUSTOM_TIMEOUT_MIN, POST_CUSTOM_TIMEOUT_MAX);
    }
    if let Some(value) =
        read(KEY_BURN_RESOLUTION).filter(|v| BURN_RESOLUTIONS.contains(&v.as_str()))
    {
        settings.burn_resolution = value;
    }
    if let Some(value) = read(KEY_BURN_CRF).and_then(|v| v.parse::<u32>().ok()) {
        settings.burn_crf = value.clamp(BURN_CRF_MIN, BURN_CRF_MAX);
    }
    if let Some(value) = read(KEY_BURN_PRESET).filter(|v| BURN_PRESETS.contains(&v.as_str())) {
        settings.burn_preset = value;
    }
    if let Some(value) = read(KEY_BURN_AUDIO).filter(|v| BURN_AUDIOS.contains(&v.as_str())) {
        settings.burn_audio = value;
    }
    if let Some(value) = read(KEY_BURN_CONFIRM).and_then(|v| parse_bool(&v)) {
        settings.burn_confirm = value;
    }
    if let Some(value) = read(KEY_CLOSE_ACTION).filter(|v| v == CLOSE_TRAY || v == CLOSE_QUIT) {
        settings.close_action = value;
    }
    if let Some(value) = read(KEY_PREVENT_SLEEP).and_then(|v| parse_bool(&v)) {
        settings.prevent_sleep = value;
    }
    if let Some(value) = read(KEY_MONITOR_INTERVAL).and_then(|v| v.parse::<u32>().ok()) {
        settings.monitor_interval_sec = sanitize_monitor_interval(value);
    }
    if let Some(value) = read(KEY_MONITOR_BACKOFF).and_then(|v| parse_bool(&v)) {
        settings.monitor_backoff_enabled = value;
    }
    if let Some(value) = read(KEY_MONITOR_BACKOFF_CAP).and_then(|v| v.parse::<u32>().ok()) {
        settings.monitor_backoff_cap_sec = value.clamp(MIN_BACKOFF_CAP, MAX_BACKOFF_CAP);
    }
    if let Some(value) = read(KEY_FILENAME_TEMPLATE) {
        let value = value.trim().to_string();
        // 旧版本或手改库可能留下坏模板，读的时候校验一次，坏了回落到默认值。
        if crate::filename::validate(&value).is_ok() {
            settings.media_filename_template = value;
        }
    }
    if let Some(value) = read(KEY_STRIP_EMOJI).and_then(|v| parse_bool(&v)) {
        settings.media_strip_emoji = value;
    }
    if let Some(value) = read(KEY_GROUP_DIRS).and_then(|v| parse_bool(&v)) {
        settings.media_group_dirs = value;
    }
    if let Some(value) = read(KEY_LOG_DIR).filter(|v| !v.trim().is_empty()) {
        settings.log_dir = value;
    }
    if let Some(value) = read(KEY_LOG_RETENTION_DAYS).and_then(|v| v.parse::<u32>().ok()) {
        settings.log_retention_days = value.min(MAX_LOG_RETENTION_DAYS);
    }
    if let Some(value) = read(KEY_RECORD_DANMAKU).and_then(|v| parse_bool(&v)) {
        settings.record_danmaku = value;
    }
    if let Some(value) = read(KEY_RECORD_DANMAKU_AUTO_ASS).and_then(|v| parse_bool(&v)) {
        settings.record_danmaku_auto_ass = value;
    }
    if let Some(value) = read(KEY_RECORD_DANMAKU_GIFT).and_then(|v| parse_bool(&v)) {
        settings.record_danmaku_gift = value;
    }
    if let Some(value) = read(KEY_RECORD_DANMAKU_SUPER_CHAT).and_then(|v| parse_bool(&v)) {
        settings.record_danmaku_super_chat = value;
    }
    if let Some(value) = read(KEY_RECORD_DANMAKU_GUARD).and_then(|v| parse_bool(&v)) {
        settings.record_danmaku_guard = value;
    }
    if settings.media_root.trim().is_empty() {
        // 只有库中从未保存过媒体目录时才探测默认值；已保存的目录不再触碰文件系统。
        settings.media_root = default_media_root().display().to_string();
    }
    // 代理三键单独判定，避免和普通设置的默认回落混在一起；损坏原文不会进入 Settings。
    let proxy = crate::proxy::config::from_stored(stored);
    settings.proxy_enabled = proxy.enabled;
    settings.proxy_url = proxy.url;
    settings.proxy_platforms = proxy.platforms;
    settings
}

/// 旧版本可能把媒体目录存成相对路径；读回时按默认媒体目录的父目录解析，
/// 保证运行期拿到的是绝对路径。目录暂时不可达时也保留绝对形式，不退回相对值。
fn absolute_media_root(raw: &str) -> String {
    let path = PathBuf::from(raw.trim());
    let absolute = if path.is_absolute() {
        path
    } else {
        let base = default_media_root()
            .parent()
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        base.join(path)
    };
    let resolved = absolute.canonicalize().unwrap_or(absolute);
    crate::paths::strip_windows_verbatim(&resolved)
        .display()
        .to_string()
}

/// 媒体目录基本校验：必须是绝对路径，已存在时必须是目录。
fn validate_media_root(path: &Path) -> Result<(), AppError> {
    if !path.is_absolute() {
        return Err(AppError::User(format!(
            "媒体目录必须是绝对路径，请填写完整路径：{}",
            path.display()
        )));
    }
    if path.exists() && !path.is_dir() {
        return Err(AppError::User(format!("{} 不是目录", path.display())));
    }
    Ok(())
}

/// 在创建任何目录前先完成词法/已存在前缀级别的重叠校验，避免拒绝时残留空目录。
fn validate_media_root_location(path: &Path, cache: &Path) -> Result<(), AppError> {
    validate_media_root(path)?;
    validate_reserved_dir(path, cache)?;
    Ok(())
}

fn validate_reserved_dir(media: &Path, reserved: &Path) -> Result<(), AppError> {
    if crate::paths::overlap(media, reserved) {
        return Err(AppError::User(format!(
            "媒体目录与程序运行目录 {} 重叠，请选择独立的录像目录",
            reserved.display()
        )));
    }
    Ok(())
}

/// 只把媒体目录写回设置：启动时目录不可用、回落默认目录后用（H2）。
/// 不走 save()，因为这里已经知道目录能建出来，校验只会重复一次 IO。
pub fn persist_media_root(db: &Db, path: &str) -> Result<(), AppError> {
    let _guard = lock_settings_write();
    db.set_setting(KEY_MEDIA_ROOT, path)
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Preferences {
    close_action: Option<String>,
    prevent_sleep: Option<bool>,
    theme: Option<String>,
    language: Option<String>,
}

pub(crate) fn save_preferences(db: &Db, patch: Preferences) -> Result<Settings, AppError> {
    let mut values = Vec::new();
    for (key, value, allowed) in [
        (
            KEY_CLOSE_ACTION,
            patch.close_action,
            &[CLOSE_QUIT, CLOSE_TRAY][..],
        ),
        (KEY_THEME, patch.theme, &["light", "dark", "system"][..]),
        (
            KEY_LANGUAGE,
            patch.language,
            &["zh-CN", "en-US", "system"][..],
        ),
    ] {
        if let Some(value) = value {
            if !allowed.contains(&value.as_str()) {
                return Err(AppError::User(format!("无效的设置值：{key}")));
            }
            values.push((key, value));
        }
    }
    if let Some(enabled) = patch.prevent_sleep {
        values.push((KEY_PREVENT_SLEEP, enabled.to_string()));
    }
    let _guard = lock_settings_write();
    db.set_settings(&values)?;
    Ok(load(db))
}

static SETTINGS_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_settings_write() -> std::sync::MutexGuard<'static, ()> {
    SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_proxy_write() -> std::sync::MutexGuard<'static, ()> {
    crate::proxy::config::WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 启动首次读库失败后等待有效重读；成功发布有效配置后清除。
static PROXY_STORAGE_REREAD_PENDING: AtomicBool = AtomicBool::new(false);

/// 记录最近一次发布的代理配置；仅 storage 错误需要后续严格重读解除。
pub(crate) fn note_proxy_config_applied(config: &crate::proxy::config::ProxyConfig) {
    PROXY_STORAGE_REREAD_PENDING.store(config.is_storage_error(), Ordering::SeqCst);
}

fn proxy_storage_reread_pending() -> bool {
    PROXY_STORAGE_REREAD_PENDING.load(Ordering::SeqCst)
        || crate::proxy::manager().runtime().error.as_deref() == Some("storage")
}

/// 启动时首次 storage 错误后的成功重读：在 WRITE_LOCK 内重新读取最新配置并同步发布。
/// 仍读不到库或运行时已有有效配置时不覆盖；正常配置路径不会触发多余 apply。
pub(crate) fn sync_proxy_after_reread(db: &Db) {
    if !proxy_storage_reread_pending() {
        return;
    }
    let _guard = lock_proxy_write();
    if !proxy_storage_reread_pending() {
        return;
    }
    let config = crate::proxy::config::load(db);
    if config.is_storage_error() {
        // 读库仍失败：保留现有保守范围或已生效的有效运行时配置。
        return;
    }
    crate::proxy::manager().apply(config.clone());
    note_proxy_config_applied(&config);
}

/// 代理字段并发冲突时返回的错误码；前端据此保留草稿并重新读取生效配置。
pub const PROXY_CONFLICT_CODE: &str = "proxy_conflict";

fn proxy_conflict_error() -> AppError {
    AppError::Platform {
        code: PROXY_CONFLICT_CODE,
        message: "代理设置已被其他操作修改，请重新核对后再保存".into(),
    }
}

/// 把前端变更字段名（camelCase、snake_case 或存储键）统一成 snake_case。
fn normalize_changed_key(raw: &str) -> String {
    match raw {
        "network.proxy_enabled" => return "proxy_enabled".into(),
        "network.proxy_url" => return "proxy_url".into(),
        "network.proxy_platforms" => return "proxy_platforms".into(),
        _ => {}
    }
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.trim().chars() {
        if ch == '-' || ch == ' ' {
            out.push('_');
        } else if ch.is_ascii_uppercase() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// 用 serde_json 同类型合并 changedKeys 里的普通偏好；未列出的字段保留库中最新值。
/// 代理三键由调用方单独处理，不在此处合并。
fn merge_changed_settings(
    latest: &Settings,
    input: &Settings,
    changed: &HashSet<String>,
) -> Result<Settings, AppError> {
    fn json_kind(value: &serde_json::Value) -> u8 {
        match value {
            serde_json::Value::Null => 0,
            serde_json::Value::Bool(_) => 1,
            serde_json::Value::Number(_) => 2,
            serde_json::Value::String(_) => 3,
            serde_json::Value::Array(_) => 4,
            serde_json::Value::Object(_) => 5,
        }
    }
    let mut base = serde_json::to_value(latest)
        .map_err(|err| AppError::Internal(format!("设置序列化失败：{err}")))?;
    let patch = serde_json::to_value(input)
        .map_err(|err| AppError::Internal(format!("设置序列化失败：{err}")))?;
    let (Some(base_obj), Some(patch_obj)) = (base.as_object_mut(), patch.as_object()) else {
        return Err(AppError::Internal("设置序列化结果不是对象".into()));
    };
    for (key, value) in patch_obj {
        let normalized = normalize_changed_key(key);
        if matches!(
            normalized.as_str(),
            "proxy_enabled" | "proxy_url" | "proxy_platforms"
        ) {
            continue;
        }
        if !changed.contains(&normalized) {
            continue;
        }
        let Some(existing) = base_obj.get(key) else {
            continue;
        };
        if json_kind(existing) != json_kind(value) {
            continue;
        }
        base_obj.insert(key.clone(), value.clone());
    }
    serde_json::from_value(base)
        .map_err(|err| AppError::Internal(format!("设置反序列化失败：{err}")))
}

fn validate_proxy_save(
    enabled: bool,
    url: &str,
    platforms: &[String],
) -> Result<crate::proxy::config::ProxyConfig, AppError> {
    if enabled {
        crate::proxy::config::validate(&ProxyDraft {
            url: url.to_string(),
            platforms: platforms.to_vec(),
        })
        .map_err(AppError::User)
    } else {
        // 关闭时只允许空地址或合法地址；非法非空地址明确拒绝，不落库也不静默改成空串。
        let normalized_url = if url.is_empty() {
            String::new()
        } else {
            crate::proxy::config::normalize(url).map_err(AppError::User)?
        };
        let normalized_platforms =
            crate::proxy::config::normalize_platforms(platforms).map_err(AppError::User)?;
        Ok(crate::proxy::config::ProxyConfig {
            enabled: false,
            url: normalized_url,
            platforms: normalized_platforms,
            error: None,
        })
    }
}

struct ProxySavePlan {
    config: crate::proxy::config::ProxyConfig,
    values: [(&'static str, String); 3],
    raw_changed: bool,
    effective_changed: bool,
    /// 仅换端点、关闭总开关或全部取消选择时为 true，可在同一事务内清空全部暂停记录。
    clear_all_blocks: bool,
}

/// 校验并规范化设置（含创建目录与 ffmpeg 单次校验），不写库。
fn prepare_save(settings: &mut Settings, cache: &Path) -> Result<(), AppError> {
    settings.default_record_qn = normalize_record_qn(settings.default_record_qn);
    settings.default_view_qn = normalize_view_qn(settings.default_view_qn);
    if !matches!(
        settings.record_source_format.as_str(),
        "auto" | "flv" | "hls" | "ts"
    ) {
        settings.record_source_format = "auto".into();
    }
    if !matches!(settings.record_codec.as_str(), "auto" | "h264" | "h265") {
        settings.record_codec = "auto".into();
    }
    settings.split_max_duration_sec = sanitize_split_duration(settings.split_max_duration_sec);
    settings.split_max_size_mb = sanitize_split_size(settings.split_max_size_mb);
    if !matches!(settings.language.as_str(), "zh-CN" | "en-US" | "system") {
        settings.language = "system".into();
    }
    if !matches!(settings.theme.as_str(), "light" | "dark" | "system") {
        settings.theme = "light".into();
    }
    if !matches!(settings.close_action.as_str(), CLOSE_TRAY | CLOSE_QUIT) {
        settings.close_action = CLOSE_TRAY.into();
    }
    settings.retention_days = settings.retention_days.min(MAX_RETENTION_DAYS);
    settings.max_total_gb = settings.max_total_gb.min(MAX_TOTAL_GB);
    if !matches!(
        settings.post_mode.as_str(),
        POST_MODE_SOURCE | POST_MODE_CONVERT | POST_MODE_CUSTOM
    ) {
        settings.post_mode = POST_MODE_SOURCE.into();
    }
    if !POST_CONVERT_FORMATS.contains(&settings.post_convert_format.as_str()) {
        settings.post_convert_format = "mp4".into();
    }
    settings.post_custom_command = settings.post_custom_command.trim().to_string();
    settings.post_custom_output_ext = sanitize_output_ext(&settings.post_custom_output_ext);
    settings.post_custom_timeout_sec = settings
        .post_custom_timeout_sec
        .clamp(POST_CUSTOM_TIMEOUT_MIN, POST_CUSTOM_TIMEOUT_MAX);
    if !BURN_RESOLUTIONS.contains(&settings.burn_resolution.as_str()) {
        settings.burn_resolution = "source".into();
    }
    settings.burn_crf = settings.burn_crf.clamp(BURN_CRF_MIN, BURN_CRF_MAX);
    if !BURN_PRESETS.contains(&settings.burn_preset.as_str()) {
        settings.burn_preset = "medium".into();
    }
    if !BURN_AUDIOS.contains(&settings.burn_audio.as_str()) {
        settings.burn_audio = "aac192".into();
    }
    if settings.post_mode == POST_MODE_CUSTOM {
        crate::post::validate_custom_command(&settings.post_custom_command)
            .map_err(|reason| AppError::User(format!("自定义后处理命令不可用：{reason}")))?;
    }
    settings.monitor_interval_sec = sanitize_monitor_interval(settings.monitor_interval_sec);
    settings.monitor_backoff_cap_sec = settings
        .monitor_backoff_cap_sec
        .clamp(MIN_BACKOFF_CAP, MAX_BACKOFF_CAP);
    settings.media_filename_template = settings.media_filename_template.trim().to_string();
    crate::filename::validate(&settings.media_filename_template)
        .map_err(|reason| AppError::User(format!("文件名模板不可用：{reason}")))?;
    settings.log_retention_days = settings.log_retention_days.min(MAX_LOG_RETENTION_DAYS);
    settings.log_dir = settings.log_dir.trim().to_string();
    if !settings.log_dir.is_empty() {
        settings.log_dir = validate_log_dir(&settings.log_dir)?;
    }
    let media_root = settings.media_root.trim();
    if media_root.is_empty() {
        return Err(AppError::User("媒体目录不能为空".into()));
    }
    let path = PathBuf::from(media_root);
    // 相对 media_root 会把目录拼两次，合并直接失败；同时所有保留区检查都必须在
    // create_dir_all 之前完成，拒绝请求时不能残留新建的空目录。
    validate_media_root_location(&path, cache)?;
    if !path.exists() {
        std::fs::create_dir_all(&path).map_err(|err| AppError::from_io(err, &path))?;
    }
    let path = path
        .canonicalize()
        .map_err(|err| AppError::from_io(err, &path))?;
    validate_reserved_dir(&path, cache)?;
    validate_media_root(&path)?;
    if matches!(
        crate::paths::probe_writable(&path),
        crate::paths::WriteProbe::Unavailable
    ) {
        let display = crate::paths::strip_windows_verbatim(&path);
        return Err(AppError::User(format!(
            "媒体目录不可写，请检查目录权限：{}",
            display.display()
        )));
    }
    settings.media_root = crate::paths::strip_windows_verbatim(&path)
        .display()
        .to_string();
    settings.ffmpeg_path = settings.ffmpeg_path.trim().to_string();
    if !settings.ffmpeg_path.is_empty() {
        // 在保存时真正跑一次 -version：路径错了立刻报给用户，
        // 不要等到开录才在后台日志里发现。
        let ffmpeg = crate::ffmpeg::validate_selection(&settings.ffmpeg_path)
            .map_err(|reason| AppError::User(format!("ffmpeg 路径不可用：{reason}")))?;
        settings.ffmpeg_path = crate::paths::strip_windows_verbatim(&ffmpeg)
            .display()
            .to_string();
    }

    Ok(())
}

fn save_values(settings: &Settings) -> Vec<(&'static str, String)> {
    vec![
        (KEY_RECORD_QN, settings.default_record_qn.to_string()),
        (KEY_VIEW_QN, settings.default_view_qn.to_string()),
        (
            KEY_RECORD_SOURCE_FORMAT,
            settings.record_source_format.clone(),
        ),
        (KEY_RECORD_CODEC, settings.record_codec.clone()),
        (KEY_SPLIT_ON_TITLE, settings.split_on_title.to_string()),
        (
            KEY_SPLIT_MAX_DURATION,
            settings.split_max_duration_sec.to_string(),
        ),
        (
            KEY_SPLIT_MAX_SIZE_MB,
            settings.split_max_size_mb.to_string(),
        ),
        (
            KEY_AUTO_PLAY_SAME_GROUP,
            settings.auto_play_same_group.to_string(),
        ),
        (
            KEY_AUTO_MERGE_QUALITY,
            settings.auto_merge_quality.to_string(),
        ),
        (KEY_MEDIA_ROOT, settings.media_root.clone()),
        (KEY_FFMPEG_PATH, settings.ffmpeg_path.clone()),
        (KEY_NOTIFY, settings.notify_enabled.to_string()),
        (KEY_NOTIFY_ERROR, settings.notify_error.to_string()),
        (KEY_NOTIFY_AUTH, settings.notify_auth.to_string()),
        (KEY_LANGUAGE, settings.language.clone()),
        (KEY_THEME, settings.theme.clone()),
        (KEY_CLOSE_ACTION, settings.close_action.clone()),
        (KEY_PREVENT_SLEEP, settings.prevent_sleep.to_string()),
        (KEY_RETENTION_DAYS, settings.retention_days.to_string()),
        (KEY_MAX_TOTAL_GB, settings.max_total_gb.to_string()),
        (KEY_POST_MODE, settings.post_mode.clone()),
        (
            KEY_POST_CONVERT_FORMAT,
            settings.post_convert_format.clone(),
        ),
        (
            KEY_POST_DELETE_SOURCE,
            settings.post_delete_source.to_string(),
        ),
        (
            KEY_POST_CUSTOM_COMMAND,
            settings.post_custom_command.clone(),
        ),
        (
            KEY_POST_CUSTOM_OUTPUT_EXT,
            settings.post_custom_output_ext.clone(),
        ),
        (
            KEY_POST_CUSTOM_TIMEOUT,
            settings.post_custom_timeout_sec.to_string(),
        ),
        (KEY_BURN_RESOLUTION, settings.burn_resolution.clone()),
        (KEY_BURN_CRF, settings.burn_crf.to_string()),
        (KEY_BURN_PRESET, settings.burn_preset.clone()),
        (KEY_BURN_AUDIO, settings.burn_audio.clone()),
        (KEY_BURN_CONFIRM, settings.burn_confirm.to_string()),
        (
            KEY_MONITOR_INTERVAL,
            settings.monitor_interval_sec.to_string(),
        ),
        (
            KEY_MONITOR_BACKOFF,
            settings.monitor_backoff_enabled.to_string(),
        ),
        (
            KEY_MONITOR_BACKOFF_CAP,
            settings.monitor_backoff_cap_sec.to_string(),
        ),
        (
            KEY_FILENAME_TEMPLATE,
            settings.media_filename_template.clone(),
        ),
        (KEY_STRIP_EMOJI, settings.media_strip_emoji.to_string()),
        (KEY_GROUP_DIRS, settings.media_group_dirs.to_string()),
        (KEY_LOG_DIR, settings.log_dir.clone()),
        (
            KEY_LOG_RETENTION_DAYS,
            settings.log_retention_days.to_string(),
        ),
        (KEY_RECORD_DANMAKU, settings.record_danmaku.to_string()),
        (
            KEY_RECORD_DANMAKU_AUTO_ASS,
            settings.record_danmaku_auto_ass.to_string(),
        ),
        (
            KEY_RECORD_DANMAKU_GIFT,
            settings.record_danmaku_gift.to_string(),
        ),
        (
            KEY_RECORD_DANMAKU_SUPER_CHAT,
            settings.record_danmaku_super_chat.to_string(),
        ),
        (
            KEY_RECORD_DANMAKU_GUARD,
            settings.record_danmaku_guard.to_string(),
        ),
    ]
}

#[derive(serde::Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SavedSettings {
    pub settings: Settings,
    pub proxy_revision: Option<u32>,
}

/// 校验并落库；返回纠正过的值（例如数值越界被夹到合法区间），前端据此回填输入框。
///
/// `changed_keys` 存在时只把列出的字段覆盖到库中最新设置上，未列出的字段保留最新值；
/// 代理三键只在确有代理改动时写入。`proxy_revision` 是调用方看到的生效配置版本，
/// 代理字段有实质变化但版本已过期时返回 `proxy_conflict`，不覆盖并发保存的结果。
pub fn save_versioned(
    db: &Db,
    input: &Settings,
    cache: &Path,
    changed_keys: Option<&[String]>,
    proxy_revision: Option<u32>,
) -> Result<SavedSettings, AppError> {
    use crate::proxy::config::{KEY_PROXY_ENABLED, KEY_PROXY_PLATFORMS, KEY_PROXY_URL};

    let _settings_guard = lock_settings_write();
    // 先确认整份设置可读；读取失败直接中止，禁止用默认值覆盖库中已有设置。
    let stored = db.all_settings()?;
    let current_proxy = crate::proxy::config::from_stored(&stored);
    let latest = settings_from_stored(&stored);
    let changed_set = changed_keys.map(|keys| {
        keys.iter()
            .map(|key| normalize_changed_key(key))
            .collect::<HashSet<_>>()
    });
    let mut merged = match &changed_set {
        Some(changed) => merge_changed_settings(&latest, input, changed)?,
        None => input.clone(),
    };
    let proxy_key_changed = changed_set.as_ref().is_some_and(|changed| {
        changed.contains("proxy_enabled")
            || changed.contains("proxy_url")
            || changed.contains("proxy_platforms")
    });
    let proxy_touched = match &changed_set {
        Some(_) => proxy_key_changed,
        None => {
            input.proxy_enabled != latest.proxy_enabled
                || input.proxy_url != latest.proxy_url
                || input.proxy_platforms != latest.proxy_platforms
        }
    };

    let mut proxy_plan: Option<ProxySavePlan> = None;
    if proxy_touched {
        // 未变更的代理字段取库中最新值，避免旧快照覆盖别处刚保存的地址或勾选。
        let (enabled, url, platforms) = match &changed_set {
            Some(changed) => (
                if changed.contains("proxy_enabled") {
                    input.proxy_enabled
                } else {
                    latest.proxy_enabled
                },
                if changed.contains("proxy_url") {
                    input.proxy_url.clone()
                } else {
                    latest.proxy_url.clone()
                },
                if changed.contains("proxy_platforms") {
                    input.proxy_platforms.clone()
                } else {
                    latest.proxy_platforms.clone()
                },
            ),
            None => (
                input.proxy_enabled,
                input.proxy_url.clone(),
                input.proxy_platforms.clone(),
            ),
        };
        let new_config = validate_proxy_save(enabled, &url, &platforms)?;
        let platform_json = serde_json::to_string(&new_config.platforms)
            .map_err(|err| AppError::Internal(format!("代理平台序列化失败：{err}")))?;
        let values = [
            (KEY_PROXY_ENABLED, new_config.enabled.to_string()),
            (KEY_PROXY_URL, new_config.url.clone()),
            (KEY_PROXY_PLATFORMS, platform_json),
        ];
        let raw_changed = values
            .iter()
            .any(|(key, value)| stored.get(*key) != Some(value));
        let effective_changed = current_proxy.error.is_some() || current_proxy != new_config;
        if effective_changed {
            if let Some(base) = proxy_revision {
                if base != crate::proxy::manager().runtime().config_revision {
                    return Err(proxy_conflict_error());
                }
            }
        }
        // 仅换端点、关闭总开关或清空全部选择时清空全部暂停记录；部分取消保留同端点限制。
        let clear_all_blocks = raw_changed
            && (current_proxy.url != new_config.url
                || (current_proxy.enabled && !new_config.enabled)
                || new_config.platforms.is_empty());
        merged.proxy_enabled = new_config.enabled;
        merged.proxy_url = new_config.url.clone();
        merged.proxy_platforms = new_config.platforms.clone();
        proxy_plan = Some(ProxySavePlan {
            config: new_config,
            values,
            raw_changed,
            effective_changed,
            clear_all_blocks,
        });
    } else {
        merged.proxy_enabled = latest.proxy_enabled;
        merged.proxy_url = latest.proxy_url.clone();
        merged.proxy_platforms = latest.proxy_platforms.clone();
    }

    prepare_save(&mut merged, cache)?;
    let mut values = save_values(&merged);
    if let Some(plan) = &proxy_plan {
        if plan.raw_changed {
            for (key, value) in &plan.values {
                values.push((*key, value.clone()));
            }
        }
    }
    let proxy_revision = if let Some(plan) = &proxy_plan {
        // 与代理暂停记录持久化共用写锁：事务提交和快照发布之间不允许穿插旧记录。
        let _proxy_guard = lock_proxy_write();
        if plan.effective_changed {
            if let Some(base) = proxy_revision {
                if base != crate::proxy::manager().runtime().config_revision {
                    return Err(proxy_conflict_error());
                }
            }
        }
        db.set_settings_with_proxy_reset(&values, plan.clear_all_blocks)?;
        // 提交成功后才同步发布；写入失败不会走到这里，旧快照继续生效。
        crate::proxy::manager().apply(plan.config.clone());
        note_proxy_config_applied(&plan.config);
        // 在同一把写锁内绑定撤销版本，避免 IPC 回包前被下一次保存覆盖。
        Some(crate::proxy::manager().runtime().config_revision)
    } else {
        // 只改普通偏好：不触碰代理三键、暂停记录与生效版本。
        db.set_settings(&values)?;
        None
    };
    // 阈值调小后立刻生效，不用等下次录制收尾。
    crate::retention::enforce_with_thumbnails(db, Some(&cache.join("thumbs")));
    crate::retention::enforce_tasks(db);
    Ok(SavedSettings {
        settings: merged,
        proxy_revision,
    })
}

#[cfg(test)]
pub fn save_update(
    db: &Db,
    input: &Settings,
    cache: &Path,
    changed_keys: Option<&[String]>,
    proxy_revision: Option<u32>,
) -> Result<Settings, AppError> {
    save_versioned(db, input, cache, changed_keys, proxy_revision).map(|receipt| receipt.settings)
}

#[cfg(test)]
pub fn save(db: &Db, input: &Settings, cache: &Path) -> Result<Settings, AppError> {
    save_update(db, input, cache, None, None)
}

/// 把设置里的 ffmpeg 路径灌给全局解析器；空串恢复自动检测。
/// 启动阶段要在后处理恢复开始前单独调用一次，不能等 Recorder 建好。
pub fn apply_ffmpeg_path(raw: &str) {
    let raw = raw.trim();
    let path = (!raw.is_empty()).then(|| PathBuf::from(raw));
    crate::ffmpeg::set_configured_path(path);
}

fn apply_validated_ffmpeg_path(raw: &str) {
    let raw = raw.trim();
    let path = (!raw.is_empty()).then(|| PathBuf::from(raw));
    crate::ffmpeg::set_validated_configured_path(path);
}

fn apply_runtime(settings: &Settings, recorder: &Recorder) {
    recorder.set_media_root(PathBuf::from(&settings.media_root));
    recorder.set_naming(
        settings.media_filename_template.clone(),
        settings.media_strip_emoji,
        settings.media_group_dirs,
    );
    tracing::debug!(
        media_root = %settings.media_root,
        prevent_sleep = settings.prevent_sleep,
        "应用运行时设置"
    );
    // 电源断言由后台同步任务按「开关 + 当前是否在录制/观看」计算；
    // 这里不能直接按开关置位，否则空闲挂着也会阻止系统休眠。
}

/// 应用到运行时对象：目录立即生效，语言由前端负责。
pub fn apply(settings: &Settings, recorder: &Recorder) {
    apply_ffmpeg_path(&settings.ffmpeg_path);
    apply_runtime(settings, recorder);
}

/// 保存设置后的运行时应用：`ffmpeg_path` 已经在 `save` 中通过
/// `validate_selection` 验证，直接同步已验证路径，避免异步工作线程再跑一次
/// 同步子进程（F-59）。只能用于刚刚由 `save` 校验过的设置。
pub fn apply_validated(settings: &Settings, recorder: &Recorder) {
    apply_validated_ffmpeg_path(&settings.ffmpeg_path);
    apply_runtime(settings, recorder);
}

/// 校验日志目录：必须是绝对路径、不能是根目录、不能塞进 macOS .app 包内，
/// 并实际探一次可写（创建后立刻删掉探测文件）。
fn validate_log_dir(raw: &str) -> Result<String, AppError> {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(AppError::User("日志目录必须是绝对路径".into()));
    }
    if path.parent().is_none() {
        return Err(AppError::User("日志目录不能是磁盘根目录".into()));
    }
    #[cfg(target_os = "macos")]
    if path.to_string_lossy().contains(".app/Contents") {
        return Err(AppError::User(
            "不能把日志写进 .app 包内，请选择包外的目录".into(),
        ));
    }
    if path.exists() && !path.is_dir() {
        return Err(AppError::User(format!("{} 不是目录", path.display())));
    }
    std::fs::create_dir_all(&path).map_err(|err| AppError::from_io(err, &path))?;
    // create_dir_all 之前只能用字面路径挡 .app；这里再用真实路径挡一次符号链接与 .. 绕过。
    let resolved = path
        .canonicalize()
        .map_err(|err| AppError::from_io(err, &path))?;
    if resolved.parent().is_none() {
        return Err(AppError::User("日志目录不能是磁盘根目录".into()));
    }
    #[cfg(target_os = "macos")]
    if resolved.to_string_lossy().contains(".app/Contents") {
        return Err(AppError::User(
            "不能把日志写进 .app 包内，请选择包外的目录".into(),
        ));
    }
    // create_new 不会跟随已存在的符号链接；带纳秒后缀避免覆盖用户同名文件。
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe = path.join(format!(
        ".omnirec-write-test-{}-{stamp}",
        std::process::id()
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|err| AppError::from_io(err, &path))?;
    drop(file);
    let _ = std::fs::remove_file(&probe);
    #[cfg(windows)]
    {
        let normalized = crate::commands::normalize_windows_shell_path(
            &crate::paths::strip_windows_verbatim(&path).to_string_lossy(),
        );
        Ok(normalized)
    }
    #[cfg(not(windows))]
    Ok(crate::paths::strip_windows_verbatim(&path)
        .display()
        .to_string())
}

/// 全局录制档位只有「最高可用」：具体档位由每个房间的画质菜单决定。
/// 旧版本存过 10000/250 等全局值，加载和保存时统一迁移到 40000。
fn normalize_record_qn(_qn: u32) -> u32 {
    RECORD_QN_HIGHEST
}

/// 全局观看档位只保留「自动」与「最高可用」，避免把 B 站专有 qn 发给其它平台。
fn normalize_view_qn(qn: u32) -> u32 {
    if qn == RECORD_QN_HIGHEST {
        RECORD_QN_HIGHEST
    } else {
        0
    }
}

/// 监控间隔：0 = 关闭自动检测；否则夹在 5 秒..24 小时。
fn sanitize_monitor_interval(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        value.clamp(MIN_MONITOR_INTERVAL, MAX_MONITOR_INTERVAL)
    }
}

/// 分割时长：0 = 关闭；否则夹在 60 秒..24 小时。
fn sanitize_split_duration(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        value.clamp(MIN_SPLIT_DURATION_SEC, MAX_SPLIT_DURATION_SEC)
    }
}

/// 自定义后处理的输出扩展名：只留字母数字，避免写出路径或奇怪后缀。
pub fn sanitize_output_ext(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    // Media published under these extensions could be mistaken for a recorder
    // sidecar as soon as a split track, manifest, profile or PID marker is written.
    if matches!(cleaned.as_str(), "" | "jsonl" | "ass" | "json" | "pid") {
        "mp4".into()
    } else {
        cleaned
    }
}

/// 分割体积：0 = 关闭；否则夹在 64 MiB..1 TiB。
fn sanitize_split_size(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        value.clamp(MIN_SPLIT_SIZE_MB, MAX_SPLIT_SIZE_MB)
    }
}

/// 房间录制画质：0 表示跟随全局；显式档位直接用房间自己的值。
pub fn effective_record_qn(global: u32, room: u32) -> u32 {
    if room == 0 {
        global
    } else {
        room
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_qn_is_restricted_to_auto_or_highest() {
        assert_eq!(normalize_record_qn(0), 40_000, "录制全局档位只有最高可用");
        assert_eq!(normalize_record_qn(250), 40_000, "旧全局档位迁移到最高");
        assert_eq!(normalize_view_qn(0), 0, "观看 0 仍表示自动");
        assert_eq!(normalize_view_qn(250), 0, "观看全局档位只允许自动/最高");
        assert_eq!(normalize_view_qn(40_000), 40_000);
    }

    #[test]
    fn split_limits_are_sanitized() {
        assert_eq!(sanitize_split_duration(0), 0, "0 是不限，不能被夹成 60");
        assert_eq!(sanitize_split_duration(1), MIN_SPLIT_DURATION_SEC);
        assert_eq!(sanitize_split_duration(86_399), 86_399);
        assert_eq!(sanitize_split_duration(u32::MAX), MAX_SPLIT_DURATION_SEC);
        assert_eq!(sanitize_split_size(0), 0, "0 是不限，不能变成最小体积");
        assert_eq!(sanitize_split_size(1), MIN_SPLIT_SIZE_MB);
        assert_eq!(sanitize_split_size(1_024), 1_024);
        assert_eq!(sanitize_split_size(u32::MAX), MAX_SPLIT_SIZE_MB);
    }

    #[test]
    fn room_qn_follows_global_only_when_zero() {
        assert_eq!(effective_record_qn(40_000, 0), 40_000);
        assert_eq!(effective_record_qn(40_000, 150), 150);
        assert_eq!(effective_record_qn(400, 0), 400);
        assert_eq!(effective_record_qn(0, 0), 0);
    }

    #[test]
    fn validate_log_dir_rejects_relative_and_root() {
        assert!(validate_log_dir("relative/logs").is_err());
        assert!(validate_log_dir("/").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn apply_validated_skips_second_ffmpeg_probe_and_syncs_path() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = crate::ffmpeg::CONFIG_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("probe.log");
        let script = dir.path().join("ffmpeg");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"-version\" ]; then echo 'ffmpeg version 9.9'; fi\n",
                log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let probes = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let validated =
            crate::ffmpeg::validate_selection(&script.to_string_lossy()).expect("校验假 ffmpeg");
        assert_eq!(probes(), 1);
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let media = dir.path().join("media");
        let recorder = crate::recorder::Recorder::new(db, media.clone(), None);
        let mut settings = defaults();
        settings.media_root = media.display().to_string();
        settings.ffmpeg_path = validated.display().to_string();
        apply_validated(&settings, &recorder);
        assert_eq!(crate::ffmpeg::configured_path(), Some(validated));
        assert_eq!(probes(), 1, "apply_validated 不得再次同步探测 ffmpeg");
        assert_eq!(recorder.media_root(), media);
        settings.ffmpeg_path.clear();
        apply_validated(&settings, &recorder);
        assert_eq!(crate::ffmpeg::configured_path(), None);
        assert_eq!(probes(), 1);
        crate::ffmpeg::set_validated_configured_path(None);
    }

    #[test]
    fn validate_log_dir_accepts_a_writable_directory() {
        let dir = std::env::temp_dir().join(format!("omnirec-logs-{}", uuid::Uuid::new_v4()));
        let accepted = validate_log_dir(&dir.display().to_string()).expect("可写目录应当通过");
        assert_eq!(accepted, dir.display().to_string());
        assert!(dir.is_dir());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".omnirec-write-test")
            })
            .collect();
        assert!(leftovers.is_empty(), "探测文件必须清理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_log_dir_rejects_root_aliases() {
        assert!(
            validate_log_dir("/tmp/../..").is_err(),
            ".. 不能绕过根目录限制"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let dir = std::env::temp_dir().join(format!("omnirec-logs-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let link = dir.join("root-link");
            symlink("/", &link).unwrap();
            assert!(validate_log_dir(&link.display().to_string()).is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn validate_log_dir_rejects_app_bundle_paths() {
        let dir = std::env::temp_dir().join(format!("omnirec-logs-{}", uuid::Uuid::new_v4()));
        let inside = dir.join("Foo.app").join("Contents").join("logs");
        assert!(validate_log_dir(&inside.display().to_string()).is_err());
        assert!(!dir.exists(), "被拒绝的 .app 路径不应被创建");
    }

    #[test]
    fn danmaku_defaults_to_on_for_missing_keys() {
        let dir = std::env::temp_dir().join(format!("omnirec-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");

        let loaded = load(&db);
        assert!(loaded.record_danmaku, "旧库缺少弹幕键时应保持现状（开启）");
        assert!(
            !loaded.record_danmaku_auto_ass,
            "旧库缺少自动 ASS 键时默认关闭"
        );
        assert!(loaded.record_danmaku_gift);
        assert!(loaded.record_danmaku_super_chat);
        assert!(loaded.record_danmaku_guard);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_group_playback_and_auto_merge_default_off_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("settings-298.db")).unwrap();
        let cache = dir.path().join("cache");
        let media = dir.path().join("media");

        let loaded = load(&db);
        assert!(!loaded.auto_play_same_group, "旧库缺少同场连播键时默认关闭");
        assert!(!loaded.auto_merge_quality, "旧库缺少自动合并键时默认关闭");

        // 非布尔值按关闭回落；兼容手工写入的 1/0。
        db.set_setting(KEY_AUTO_PLAY_SAME_GROUP, "broken").unwrap();
        db.set_setting(KEY_AUTO_MERGE_QUALITY, "1").unwrap();
        let loaded = load(&db);
        assert!(!loaded.auto_play_same_group);
        assert!(loaded.auto_merge_quality);

        let saved = save(
            &db,
            &Settings {
                media_root: media.display().to_string(),
                auto_play_same_group: true,
                auto_merge_quality: true,
                ..defaults()
            },
            &cache,
        )
        .expect("save settings");
        assert!(saved.auto_play_same_group);
        assert!(saved.auto_merge_quality);
        assert_eq!(
            db.get_setting(KEY_AUTO_PLAY_SAME_GROUP).unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            db.get_setting(KEY_AUTO_MERGE_QUALITY).unwrap().as_deref(),
            Some("true")
        );
        let loaded = load(&db);
        assert!(loaded.auto_play_same_group);
        assert!(loaded.auto_merge_quality);

        // 关闭后也必须完整落库，且部分字段更新不能覆盖另一开关的最新值。
        let mut stale = loaded;
        stale.auto_play_same_group = false;
        stale.auto_merge_quality = false;
        let saved = save_update(
            &db,
            &stale,
            &cache,
            Some(&changed(&["autoPlaySameGroup"])),
            None,
        )
        .unwrap();
        assert!(!saved.auto_play_same_group);
        assert!(
            saved.auto_merge_quality,
            "未列出的自动合并字段保留库中最新值"
        );
        let loaded = load(&db);
        assert!(!loaded.auto_play_same_group);
        assert!(loaded.auto_merge_quality);
        assert_eq!(
            db.get_setting(KEY_AUTO_PLAY_SAME_GROUP).unwrap().as_deref(),
            Some("false")
        );
    }

    #[test]
    fn burn_settings_clamp_and_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-burn-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");
        let media = dir.join("media");
        let saved = save(
            &db,
            &Settings {
                media_root: media.display().to_string(),
                burn_resolution: "8k".into(),
                burn_crf: 99,
                burn_preset: "ultra".into(),
                burn_audio: "flac".into(),
                burn_confirm: false,
                ..defaults()
            },
            &dir.join("test-cache"),
        )
        .expect("save settings");
        assert_eq!(saved.burn_resolution, "source");
        assert_eq!(saved.burn_crf, BURN_CRF_MAX);
        assert_eq!(saved.burn_preset, "medium");
        assert_eq!(saved.burn_audio, "aac192");
        assert!(!saved.burn_confirm);

        let loaded = load(&db);
        assert_eq!(loaded.burn_resolution, "source");
        assert_eq!(loaded.burn_crf, BURN_CRF_MAX);
        assert_eq!(loaded.burn_preset, "medium");
        assert_eq!(loaded.burn_audio, "aac192");
        assert!(!loaded.burn_confirm);
        assert_eq!(
            burn_options(&loaded).summary(),
            "跟随源 · CRF28 · 均衡 · AAC192k"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn monitor_interval_floor_keeps_zero_as_disabled() {
        let dir = std::env::temp_dir().join(format!("omnirec-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");
        let media = dir.join("media");

        let saved = save(
            &db,
            &Settings {
                monitor_interval_sec: 3,
                media_root: media.display().to_string(),
                ..defaults()
            },
            &dir.join("test-cache"),
        )
        .expect("save settings");
        assert_eq!(saved.monitor_interval_sec, MIN_MONITOR_INTERVAL);

        let saved = save(
            &db,
            &Settings {
                monitor_interval_sec: 0,
                media_root: media.display().to_string(),
                ..defaults()
            },
            &dir.join("test-cache"),
        )
        .expect("save settings");
        assert_eq!(saved.monitor_interval_sec, 0, "0 仍然表示关闭自动检测");

        let saved = save(
            &db,
            &Settings {
                monitor_interval_sec: MAX_MONITOR_INTERVAL + 1,
                media_root: media.display().to_string(),
                ..defaults()
            },
            &dir.join("test-cache"),
        )
        .expect("save settings");
        assert_eq!(saved.monitor_interval_sec, MAX_MONITOR_INTERVAL);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_clamps_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("omnirec-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");
        let media = dir.join("media");

        let saved = save(
            &db,
            &Settings {
                default_record_qn: 12345,
                default_view_qn: 0,
                record_source_format: "hls".into(),
                record_codec: "h265".into(),
                split_on_title: true,
                split_max_duration_sec: 30,
                split_max_size_mb: 10,
                media_root: media.display().to_string(),
                notify_enabled: false,
                notify_error: false,
                notify_auth: false,
                language: "fr-FR".into(),
                theme: "neon".into(),
                retention_days: 9_999,
                max_total_gb: 500_000,
                post_mode: POST_MODE_CONVERT.into(),
                post_convert_format: "mkv".into(),
                post_delete_source: true,
                post_custom_output_ext: ".MKV".into(),
                close_action: CLOSE_QUIT.into(),
                prevent_sleep: true,
                record_danmaku: false,
                record_danmaku_auto_ass: true,
                record_danmaku_gift: false,
                record_danmaku_super_chat: true,
                record_danmaku_guard: false,
                ..defaults()
            },
            &dir.join("test-cache"),
        )
        .expect("save settings");

        assert_eq!(saved.default_record_qn, 40_000);
        assert_eq!(saved.record_source_format, "hls");
        assert_eq!(saved.record_codec, "h265");
        assert!(saved.split_on_title);
        assert_eq!(saved.split_max_duration_sec, MIN_SPLIT_DURATION_SEC);
        assert_eq!(saved.split_max_size_mb, MIN_SPLIT_SIZE_MB);
        assert_eq!(saved.language, "system", "未知语言回落到跟随系统");
        assert_eq!(saved.theme, "light", "未知主题回落到浅色");
        assert_eq!(
            saved.retention_days, MAX_RETENTION_DAYS,
            "保留天数被夹到上限"
        );
        assert_eq!(saved.max_total_gb, MAX_TOTAL_GB, "容量上限被夹到上限");
        assert_eq!(saved.post_mode, POST_MODE_CONVERT);
        assert_eq!(saved.post_convert_format, "mkv");
        assert!(saved.post_delete_source, "删除源开关应原样保存");
        assert_eq!(saved.post_custom_output_ext, "mkv", "扩展名点号应被清掉");
        assert!(media.is_dir(), "保存时应把媒体目录建出来");

        let loaded = load(&db);
        assert_eq!(loaded.default_record_qn, 40_000);
        assert_eq!(loaded.record_source_format, "hls");
        assert_eq!(loaded.record_codec, "h265");
        assert!(loaded.split_on_title);
        assert_eq!(loaded.split_max_duration_sec, MIN_SPLIT_DURATION_SEC);
        assert_eq!(loaded.split_max_size_mb, MIN_SPLIT_SIZE_MB);
        assert!(!loaded.notify_enabled);
        assert!(!loaded.notify_error, "异常通知开关应原样保存");
        assert!(!loaded.notify_auth, "登录失效通知开关应原样保存");
        assert_eq!(loaded.language, "system");
        assert_eq!(loaded.theme, "light");
        assert_eq!(loaded.retention_days, MAX_RETENTION_DAYS);
        assert_eq!(loaded.max_total_gb, MAX_TOTAL_GB);
        assert_eq!(loaded.post_mode, POST_MODE_CONVERT);
        assert_eq!(loaded.post_convert_format, "mkv");
        assert!(loaded.post_delete_source);
        assert_eq!(loaded.post_custom_output_ext, "mkv");
        assert_eq!(loaded.close_action, CLOSE_QUIT, "关闭行为应落库并回读");
        assert!(loaded.prevent_sleep, "防休眠开关应落库并回读");
        assert!(!loaded.record_danmaku, "弹幕总开关应原样保存");
        assert!(
            loaded.record_danmaku_auto_ass,
            "自动导出 ASS 开关应原样保存"
        );
        assert!(!loaded.record_danmaku_gift);
        assert!(loaded.record_danmaku_super_chat);
        assert!(!loaded.record_danmaku_guard);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_resolves_a_legacy_relative_media_root() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.set_setting(KEY_MEDIA_ROOT, "legacy-recording-dir")
            .expect("写入设置失败");
        let settings = load(&db);
        let expected = default_media_root()
            .parent()
            .expect("默认媒体目录应有父目录")
            .join("legacy-recording-dir");
        assert_eq!(Path::new(&settings.media_root), expected);
        assert!(Path::new(&settings.media_root).is_absolute());
    }

    #[test]
    fn absolute_media_root_strips_windows_verbatim_prefix() {
        let stripped = absolute_media_root(r"\\?\D:\OmniRec\Recording");
        assert!(
            !stripped.starts_with(r"\\?\"),
            "媒体目录不应保留 Windows 逐字路径前缀：{stripped}"
        );
    }

    #[test]
    fn save_rejects_relative_media_root() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        let mut input = defaults();
        input.media_root = "Recordings".into();
        let err =
            save(&db, &input, &dir.path().join("test-cache")).expect_err("相对媒体目录必须被拒绝");
        assert!(
            matches!(err, AppError::User(_)),
            "应返回友好的用户错误：{err:?}"
        );
        assert!(!dir.path().join("Recordings").exists());
        assert!(validate_media_root(Path::new("Recordings")).is_err());
    }

    #[test]
    fn reserved_cache_location_rejection_creates_no_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let media = cache.join("clips");
        assert!(
            validate_media_root_location(&media, &cache).is_err(),
            "与缓存目录重叠的媒体路径必须预先拒绝"
        );
        assert!(!media.exists(), "被拒绝的保留区路径不能提前建出空目录");
        assert!(!cache.exists());
    }

    #[test]
    fn log_directory_output_is_normalized_on_windows() {
        let raw = r"\\?\C:\OmniRec\logs/./sub";
        let normalized = crate::commands::normalize_windows_shell_path(raw);
        assert!(normalized.contains('\\'));
        assert!(!normalized.starts_with(r"\\?\"));
        #[cfg(windows)]
        {
            let dir = std::env::temp_dir().join(format!("omnirec-logs-{}", uuid::Uuid::new_v4()));
            let accepted = validate_log_dir(&dir.display().to_string()).unwrap();
            assert!(
                !accepted.contains('/'),
                "Windows 日志路径应统一为反斜杠：{accepted}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn save_rejects_empty_media_root() {
        let dir = std::env::temp_dir().join(format!("omnirec-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");
        let mut input = defaults();
        input.media_root = "   ".into();
        assert!(save(&db, &input, &dir.join("test-cache")).is_err());
        let cache = dir.join("test-cache");
        std::fs::create_dir(&cache).unwrap();
        input.media_root = cache.join("videos").display().to_string();
        assert!(save(&db, &input, &cache).is_err());
        assert!(!cache.join("videos").exists());
        input.media_root = dir
            .join("outside/../test-cache/new/deep")
            .display()
            .to_string();
        assert!(save(&db, &input, &cache).is_err());
        assert!(!cache.join("new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_accepts_numeric_booleans() {
        let dir = std::env::temp_dir().join(format!("omnirec-bool-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");
        db.set_setting(KEY_SPLIT_ON_TITLE, "1").expect("设置");
        db.set_setting(KEY_POST_DELETE_SOURCE, "0").expect("设置");
        let loaded = load(&db);
        assert!(loaded.split_on_title);
        assert!(!loaded.post_delete_source);
    }

    #[test]
    fn custom_mode_rejects_shell_syntax() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = Db::open(&dir.join("test.db")).expect("open db");
        let mut input = defaults();
        input.media_root = dir.join("media").display().to_string();
        input.post_mode = POST_MODE_CUSTOM.into();
        input.post_custom_command = "-i {input} | cat > {output}".into();
        assert!(
            save(&db, &input, &dir.join("test-cache")).is_err(),
            "管道必须被拒绝"
        );
        input.post_custom_command = "-i {input} -c copy {output}".into();
        assert!(save(&db, &input, &dir.join("test-cache")).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn danmaku_profile_roundtrips_and_clamps() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        let profile = DanmakuProfile {
            opacity: 2.0,
            font_scale: 0.1,
            speed: 9.0,
            area: 0.6,
            font_family: "comic".into(),
            outline: "none".into(),
            sc_mode: "bad".into(),
            sc_side: "middle".into(),
            ..DanmakuProfile::default()
        };
        let saved = save_danmaku_profile(&db, &profile).unwrap();
        assert_eq!(saved.opacity, 1.0);
        assert_eq!(saved.font_scale, 0.75);
        assert_eq!(saved.speed, 2.0);
        assert_eq!(saved.area, 0.5);
        assert_eq!(saved.font_family, "sans");
        assert_eq!(saved.outline, "heavy");
        assert_eq!(saved.sc_mode, "card");
        assert_eq!(saved.sc_side, "left");
        let loaded = load_danmaku_profile(&db);
        assert_eq!(loaded.font_scale, 0.75);
        assert_eq!(loaded.sc_mode, "card");
    }

    #[test]
    fn preferences_ignore_unrelated_invalid_tool_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        db.set_setting(KEY_FFMPEG_PATH, "missing-tool.exe").unwrap();
        let patch =
            serde_json::from_value(serde_json::json!({"closeAction":"quit","preventSleep":true}))
                .unwrap();
        let saved = save_preferences(&db, patch).unwrap();
        assert_eq!(saved.close_action, CLOSE_QUIT);
        assert!(saved.prevent_sleep);
        assert_eq!(
            db.get_setting(KEY_FFMPEG_PATH).unwrap().as_deref(),
            Some("missing-tool.exe")
        );
        assert!(validate_media_root_location(
            &dir.path().join("cache").join("clips"),
            &dir.path().join("cache")
        )
        .is_err());
        assert!(validate_media_root_location(
            &dir.path().join("Recording"),
            &dir.path().join("cache")
        )
        .is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn save_rejects_unwritable_media_root() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        let cache = dir.path().join("cache");
        let ro = dir.path().join("readonly-media");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

        let mut s = load(&db);
        s.media_root = ro.display().to_string();
        let err = save(&db, &s, &cache).unwrap_err();
        let _ = std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755));
        assert!(err.to_string().contains("媒体目录不可写"));
    }

    #[cfg(windows)]
    #[test]
    fn save_accepts_windows_readonly_attribute_media_root() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_READONLY,
        };
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        let cache = dir.path().join("cache");
        let videos = dir.path().join("VideosLike");
        std::fs::create_dir_all(&videos).unwrap();
        let wide: Vec<u16> = videos.as_os_str().encode_wide().chain(Some(0)).collect();
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        assert_ne!(attrs, u32::MAX);
        assert_ne!(
            unsafe { SetFileAttributesW(wide.as_ptr(), attrs | FILE_ATTRIBUTE_READONLY) },
            0
        );
        let mut s = load(&db);
        s.media_root = videos.display().to_string();
        let res = save(&db, &s, &cache);
        unsafe {
            SetFileAttributesW(wide.as_ptr(), attrs);
        }
        assert!(
            res.is_ok(),
            "带只读属性的 Windows 标准文件夹应允许保存：{res:?}"
        );
    }

    #[test]
    fn startup_theme_matches_settings_and_never_passes_through_unknown_values() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("theme.db")).unwrap();
        assert_eq!(startup_theme(&db), "light");
        for value in ["dark", "system", "light", "invalid"] {
            db.set_setting(KEY_THEME, value).unwrap();
            assert_eq!(startup_theme(&db), load(&db).theme);
            assert_eq!(
                startup_theme(&db),
                if value == "invalid" { "light" } else { value }
            );
        }
    }

    #[test]
    fn close_action_reads_single_key_directly() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("close_action.db")).unwrap();
        assert_eq!(close_action(&db), CLOSE_TRAY);
        db.set_setting(KEY_CLOSE_ACTION, CLOSE_QUIT).unwrap();
        assert_eq!(close_action(&db), CLOSE_QUIT);
        db.set_setting(KEY_CLOSE_ACTION, "invalid").unwrap();
        assert_eq!(close_action(&db), CLOSE_TRAY);
    }

    fn proxy_test_env(tag: &str) -> (tempfile::TempDir, Db, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join(format!("{tag}.db"))).unwrap();
        let cache = dir.path().join("cache");
        let media = dir.path().join("media");
        save(
            &db,
            &Settings {
                media_root: media.display().to_string(),
                ..defaults()
            },
            &cache,
        )
        .unwrap();
        (dir, db, cache)
    }

    fn changed(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| (*key).to_string()).collect()
    }

    static PROXY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_proxy_tests() -> std::sync::MutexGuard<'static, ()> {
        PROXY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn merge_changed_keys_keeps_latest_and_proxy_only_updates_when_changed() {
        let _test = lock_proxy_tests();
        let (_dir, db, cache) = proxy_test_env("settings-merge");
        let patch: Preferences =
            serde_json::from_value(serde_json::json!({"theme":"dark"})).unwrap();
        save_preferences(&db, patch).unwrap();

        let mut stale = load(&db);
        stale.theme = "light".into();
        stale.language = "en-US".into();
        stale.record_codec = "h265".into();
        let saved = save_update(
            &db,
            &stale,
            &cache,
            Some(&changed(&["language", "recordCodec"])),
            None,
        )
        .unwrap();
        assert_eq!(saved.theme, "dark", "未列出的并发偏好保留最新值");
        assert_eq!(saved.language, "en-US");
        assert_eq!(saved.record_codec, "h265");
        assert_eq!(load(&db).theme, "dark");

        let mut draft = load(&db);
        draft.proxy_enabled = true;
        draft.proxy_url = "HTTP://127.0.0.1:7890/".into();
        draft.proxy_platforms = vec!["douyu".into(), "bilibili".into()];
        let saved = save_update(
            &db,
            &draft,
            &cache,
            Some(&changed(&["proxyEnabled", "proxyUrl", "proxyPlatforms"])),
            None,
        )
        .unwrap();
        assert!(saved.proxy_enabled);
        assert_eq!(saved.proxy_url, "http://127.0.0.1:7890");
        assert_eq!(saved.proxy_platforms, vec!["bilibili", "douyu"]);

        db.set_proxy_blocks("keep").unwrap();
        let mut stale = load(&db);
        stale.theme = "system".into();
        stale.proxy_enabled = false;
        stale.proxy_url = "http://127.0.0.1:9999".into();
        stale.proxy_platforms = vec![];
        let saved = save_update(&db, &stale, &cache, Some(&changed(&["theme"])), None).unwrap();
        assert!(saved.proxy_enabled, "无关偏好不得覆盖代理三键");
        assert_eq!(saved.proxy_url, "http://127.0.0.1:7890");
        assert_eq!(saved.proxy_platforms, vec!["bilibili", "douyu"]);
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some("keep"));
    }

    #[test]
    fn proxy_block_reset_only_clears_all_on_endpoint_disable_or_empty_scope() {
        use crate::proxy::config::KEY_PROXY_URL;
        let _test = lock_proxy_tests();
        let (_dir, db, cache) = proxy_test_env("settings-block-scope");
        let mut s = load(&db);
        s.proxy_enabled = true;
        s.proxy_url = "http://127.0.0.1:7890".into();
        s.proxy_platforms = vec!["bilibili".into(), "douyu".into()];
        save_update(
            &db,
            &s,
            &cache,
            Some(&changed(&["proxyEnabled", "proxyUrl", "proxyPlatforms"])),
            None,
        )
        .unwrap();

        db.set_proxy_blocks("keep").unwrap();
        let mut s = load(&db);
        s.proxy_platforms = vec!["bilibili".into()];
        save_update(&db, &s, &cache, Some(&changed(&["proxyPlatforms"])), None).unwrap();
        assert_eq!(
            db.proxy_blocks().unwrap().as_deref(),
            Some("keep"),
            "部分取消不能清空全部暂停记录"
        );

        let mut s = load(&db);
        s.proxy_url = "http://127.0.0.1:7891".into();
        save_update(&db, &s, &cache, Some(&changed(&["proxyUrl"])), None).unwrap();
        assert_eq!(db.proxy_blocks().unwrap(), None, "换端点清空全部记录");
        assert_eq!(
            db.get_setting(KEY_PROXY_URL).unwrap().as_deref(),
            Some("http://127.0.0.1:7891")
        );

        db.set_proxy_blocks("keep2").unwrap();
        let mut s = load(&db);
        s.proxy_enabled = false;
        save_update(&db, &s, &cache, Some(&changed(&["proxyEnabled"])), None).unwrap();
        assert_eq!(db.proxy_blocks().unwrap(), None, "关总开关清空全部记录");

        let mut s = load(&db);
        s.proxy_enabled = true;
        save_update(&db, &s, &cache, Some(&changed(&["proxyEnabled"])), None).unwrap();
        db.set_proxy_blocks("keep3").unwrap();
        let mut s = load(&db);
        s.proxy_platforms = vec![];
        save_update(&db, &s, &cache, Some(&changed(&["proxyPlatforms"])), None).unwrap();
        assert_eq!(db.proxy_blocks().unwrap(), None, "全部取消选择清空全部记录");
    }

    #[test]
    fn disabled_invalid_non_empty_url_is_rejected_without_replacing_stored_value() {
        use crate::proxy::config::{KEY_PROXY_ENABLED, KEY_PROXY_PLATFORMS, KEY_PROXY_URL};
        let _test = lock_proxy_tests();
        let (_dir, db, cache) = proxy_test_env("settings-disabled-url");
        db.set_setting(KEY_PROXY_ENABLED, "false").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://127.0.0.1:7890")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["bilibili"]"#)
            .unwrap();
        db.set_proxy_blocks("keep").unwrap();

        let mut draft = load(&db);
        assert!(!draft.proxy_enabled);
        assert_eq!(draft.proxy_url, "http://127.0.0.1:7890");
        draft.proxy_url = "http://user:secret@proxy.example.com:0".into();
        draft.theme = "dark".into();
        let err = save_update(
            &db,
            &draft,
            &cache,
            Some(&changed(&["proxyUrl", "theme"])),
            None,
        )
        .unwrap_err();
        assert!(matches!(&err, AppError::User(_)));
        assert!(!err.to_string().contains("secret"), "错误不得回显原文");
        assert_eq!(
            db.get_setting(KEY_PROXY_URL).unwrap().as_deref(),
            Some("http://127.0.0.1:7890"),
            "非法地址不得落库或覆盖原地址"
        );
        assert_eq!(db.get_setting(KEY_THEME).unwrap().as_deref(), Some("light"));
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some("keep"));

        let mut draft = load(&db);
        draft.proxy_url = String::new();
        save_update(&db, &draft, &cache, Some(&changed(&["proxyUrl"])), None).unwrap();
        assert_eq!(db.get_setting(KEY_PROXY_URL).unwrap().as_deref(), Some(""));
    }

    #[test]
    fn save_aborts_when_settings_table_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("settings-read-fail.db")).unwrap();
        db.set_setting(KEY_THEME, "dark").unwrap();
        db.set_proxy_blocks("keep").unwrap();
        db.exec_batch_for_test("ALTER TABLE app_setting RENAME TO app_setting_offline;")
            .unwrap();
        let cache = dir.path().join("cache");
        let media = dir.path().join("media");
        let result = save_update(
            &db,
            &Settings {
                media_root: media.display().to_string(),
                ..defaults()
            },
            &cache,
            None,
            None,
        );
        assert!(result.is_err(), "读取失败必须中止保存");
        db.exec_batch_for_test("ALTER TABLE app_setting_offline RENAME TO app_setting;")
            .unwrap();
        assert_eq!(db.get_setting(KEY_THEME).unwrap().as_deref(), Some("dark"));
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some("keep"));
    }

    #[test]
    fn undo_uses_committed_revision_and_cannot_overwrite_a_later_platform_selection() {
        let _test = lock_proxy_tests();
        let (_dir, db, cache) = proxy_test_env("settings-undo-version");
        let mut settings = load(&db);
        settings.proxy_enabled = true;
        settings.proxy_url = "http://127.0.0.1:7890".into();
        settings.proxy_platforms = vec!["huya".into()];
        let first = save_versioned(
            &db,
            &settings,
            &cache,
            Some(&changed(&["proxyEnabled", "proxyUrl", "proxyPlatforms"])),
            None,
        )
        .unwrap();
        assert_eq!(
            first.proxy_revision,
            Some(crate::proxy::manager().runtime().config_revision)
        );
        let keys = changed(&["proxyPlatforms"]);
        settings.proxy_platforms.push("douyu".into());
        let second =
            save_versioned(&db, &settings, &cache, Some(&keys), first.proxy_revision).unwrap();
        assert_ne!(first.proxy_revision, second.proxy_revision);
        let err = save_versioned(
            &db,
            &first.settings,
            &cache,
            Some(&keys),
            first.proxy_revision,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AppError::Platform {
                code: PROXY_CONFLICT_CODE,
                ..
            }
        ));
        assert_eq!(load(&db).proxy_platforms, second.settings.proxy_platforms);
        let restored = save_versioned(
            &db,
            &first.settings,
            &cache,
            Some(&keys),
            second.proxy_revision,
        )
        .unwrap();
        assert_eq!(
            restored.settings.proxy_platforms,
            first.settings.proxy_platforms
        );
        let json = serde_json::to_value(restored).unwrap();
        assert!(json["proxyRevision"].is_number());
        assert_eq!(
            json["settings"]["proxyPlatforms"],
            serde_json::json!(["huya"])
        );
    }

    #[test]
    fn proxy_revision_conflict_rejects_stale_change_and_keeps_old_state() {
        use crate::proxy::config::KEY_PROXY_URL;
        let _test = lock_proxy_tests();
        let (_dir, db, cache) = proxy_test_env("settings-proxy-conflict");
        let mut s = load(&db);
        s.proxy_enabled = true;
        s.proxy_url = "http://127.0.0.1:7890".into();
        s.proxy_platforms = vec!["bilibili".into()];
        save_update(
            &db,
            &s,
            &cache,
            Some(&changed(&["proxyEnabled", "proxyUrl", "proxyPlatforms"])),
            None,
        )
        .unwrap();
        db.set_proxy_blocks("keep").unwrap();

        let mut stale = load(&db);
        stale.proxy_url = "http://127.0.0.1:7891".into();
        stale.theme = "dark".into();
        let err = save_update(
            &db,
            &stale,
            &cache,
            Some(&changed(&["proxyUrl", "theme"])),
            Some(u32::MAX),
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            AppError::Platform { code, .. } if *code == PROXY_CONFLICT_CODE
        ));
        assert_eq!(
            db.get_setting(KEY_PROXY_URL).unwrap().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some("keep"));
        assert_eq!(db.get_setting(KEY_THEME).unwrap().as_deref(), Some("light"));
    }

    #[test]
    fn strict_load_rejects_db_failure_and_background_load_keeps_conservative_proxy() {
        use crate::proxy::config::{KEY_PROXY_ENABLED, KEY_PROXY_PLATFORMS, KEY_PROXY_URL};
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("settings-strict.db")).unwrap();
        db.set_setting(KEY_PROXY_ENABLED, "true").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://127.0.0.1:7890")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["bilibili"]"#)
            .unwrap();
        db.exec_batch_for_test("ALTER TABLE app_setting RENAME TO app_setting_offline;")
            .unwrap();

        let err = load_strict(&db).expect_err("读库失败不能返回默认设置");
        let message = err.to_string();
        assert!(message.contains("读取设置失败"));
        assert!(!message.contains("app_setting"), "错误不能泄漏底层细节");
        assert!(!message.contains("no such table"));

        let background = load(&db);
        assert!(background.proxy_enabled, "后台读取失败不能伪装成关闭");
        assert_eq!(background.proxy_url, "");
        assert_eq!(
            background.proxy_platforms,
            crate::proxy::config::known_platforms()
        );

        db.exec_batch_for_test("ALTER TABLE app_setting_offline RENAME TO app_setting;")
            .unwrap();
        let loaded = load_strict(&db).expect("恢复后可读");
        assert!(loaded.proxy_enabled);
        assert_eq!(loaded.proxy_url, "http://127.0.0.1:7890");
        assert_eq!(loaded.proxy_platforms, vec!["bilibili"]);
    }

    #[test]
    fn startup_storage_reread_applies_valid_config_and_keeps_effective_runtime() {
        use crate::proxy::config::{KEY_PROXY_ENABLED, KEY_PROXY_PLATFORMS, KEY_PROXY_URL};
        let _test = lock_proxy_tests();
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("settings-reread.db")).unwrap();
        db.set_setting(KEY_PROXY_ENABLED, "true").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://127.0.0.1:7890")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["bilibili"]"#)
            .unwrap();
        db.set_proxy_blocks("keep").unwrap();

        // 模拟启动时首次读库失败。
        db.exec_batch_for_test("ALTER TABLE app_setting RENAME TO app_setting_offline;")
            .unwrap();
        let storage = crate::proxy::config::load(&db);
        assert!(storage.is_storage_error());
        crate::proxy::manager().apply(storage.clone());
        note_proxy_config_applied(&storage);

        // 仍然读不到：保留保守范围，不伪装关闭。
        sync_proxy_after_reread(&db);
        let runtime = crate::proxy::manager().runtime();
        assert_eq!(runtime.error.as_deref(), Some("storage"));
        assert!(runtime.enabled);
        assert_eq!(runtime.platforms, crate::proxy::config::known_platforms());

        // 成功重读：同步发布有效配置并清除 storage 错误。
        db.exec_batch_for_test("ALTER TABLE app_setting_offline RENAME TO app_setting;")
            .unwrap();
        sync_proxy_after_reread(&db);
        let runtime = crate::proxy::manager().runtime();
        assert_eq!(runtime.error, None);
        assert!(runtime.enabled);
        assert_eq!(runtime.platforms, vec!["bilibili"]);
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some("keep"));
        assert!(!PROXY_STORAGE_REREAD_PENDING.load(Ordering::SeqCst));

        // 运行时已有有效配置时，后续重读失败不得用 storage 覆盖。
        PROXY_STORAGE_REREAD_PENDING.store(true, Ordering::SeqCst);
        db.exec_batch_for_test("ALTER TABLE app_setting RENAME TO app_setting_offline;")
            .unwrap();
        sync_proxy_after_reread(&db);
        let runtime = crate::proxy::manager().runtime();
        assert_eq!(runtime.error, None);
        assert!(runtime.enabled);
        assert_eq!(runtime.platforms, vec!["bilibili"]);
        db.exec_batch_for_test("ALTER TABLE app_setting_offline RENAME TO app_setting;")
            .unwrap();
        sync_proxy_after_reread(&db);
        assert!(!PROXY_STORAGE_REREAD_PENDING.load(Ordering::SeqCst));
    }
}
