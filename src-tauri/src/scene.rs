//! 房态证据的来源标记与场次判定：监控、录制复核与平台适配层共用。
//!
//! 展示值可以沿用库中旧标题/旧开播时间，但只有本次有效在播响应里带回的
//! 可靠数据才能作为换场依据。隐藏标记只存来源，不改变前端序列化字段。

use serde_json::{Map, Value};

use crate::platform::RoomInfo;

/// 标题是否来自本次平台响应（false 表示由库中旧标题回填展示）。
const TITLE_SOURCE_FIELD: &str = "_omnirecTitleFromResponse";
/// 开播时间是否来自本次平台响应（false 表示沿用库中/历史值）。
const START_SOURCE_FIELD: &str = "_omnirecStartFromResponse";

fn set_extra_flag(extra: &mut Value, key: &str, value: bool) {
    if let Value::Object(map) = extra {
        map.insert(key.to_string(), Value::Bool(value));
        return;
    }
    let old = std::mem::replace(extra, Value::Null);
    let mut map = Map::new();
    map.insert(key.to_string(), Value::Bool(value));
    if !old.is_null() {
        map.insert("value".to_string(), old);
    }
    *extra = Value::Object(map);
}

fn extra_flag(extra: &Value, key: &str) -> Option<bool> {
    let map = extra.as_object()?;
    map.get(key).and_then(Value::as_bool).or_else(|| {
        map.get("value")
            .and_then(Value::as_object)
            .and_then(|inner| inner.get(key))
            .and_then(Value::as_bool)
    })
}

pub(crate) fn mark_title_from_response(extra: &mut Value, from_response: bool) {
    set_extra_flag(extra, TITLE_SOURCE_FIELD, from_response);
}

pub(crate) fn mark_started_at_from_response(extra: &mut Value, from_response: bool) {
    set_extra_flag(extra, START_SOURCE_FIELD, from_response);
}

pub(crate) fn title_from_response(info: &RoomInfo) -> bool {
    extra_flag(&info.extra, TITLE_SOURCE_FIELD).unwrap_or(true)
}

pub(crate) fn started_at_from_response(info: &RoomInfo) -> bool {
    extra_flag(&info.extra, START_SOURCE_FIELD).unwrap_or(true)
}

pub(crate) fn normalize_unix_seconds(value: i64) -> i64 {
    if value >= 100_000_000_000 || value <= -100_000_000_000 {
        value / 1000
    } else {
        value
    }
}

pub(crate) fn usable_start_seconds(value: i64) -> Option<i64> {
    if value <= 0 {
        return None;
    }
    let seconds = normalize_unix_seconds(value);
    (seconds > 0).then_some(seconds)
}

fn is_placeholder_title(title: &str) -> bool {
    matches!(
        title,
        "-" | "--" | "—" | "null" | "undefined" | "N/A" | "n/a"
    )
}

/// 本次响应确实带回、可用于本场关键词判断的有效标题。
pub(crate) fn usable_title(info: &RoomInfo) -> Option<String> {
    if !info.is_live || !title_from_response(info) {
        return None;
    }
    let title = info.room_name.trim();
    if title.is_empty() || is_placeholder_title(title) {
        return None;
    }
    Some(title.to_string())
}

pub(crate) fn reliable_source_for(platform: &str, info: &RoomInfo) -> Option<&'static str> {
    if platform == "douyin" {
        crate::platform::douyin::start_source_of(&info.extra)
    } else {
        None
    }
}

/// 只接受本场在播响应里的可靠开播时间；抖音必须明确是 start_time 来源。
pub(crate) fn reliable_start_seconds(
    platform: &str,
    started_at: Option<i64>,
    source: Option<&str>,
    from_response: bool,
) -> Option<i64> {
    if !from_response {
        return None;
    }
    if platform == "douyin" && source != Some(crate::platform::douyin::START_SOURCE_START) {
        return None;
    }
    started_at.and_then(usable_start_seconds)
}

pub(crate) fn reliable_info_start(platform: &str, info: &RoomInfo) -> Option<i64> {
    if !info.is_live {
        return None;
    }
    reliable_start_seconds(
        platform,
        info.started_at,
        reliable_source_for(platform, info),
        started_at_from_response(info),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SceneVerdict {
    Same,
    Offline,
    NewScene,
    /// 带回了明确属于更早场次的可靠时间：迟到旧包，不能用于换场或覆盖新场。
    Stale,
}

/// 统一场次判定：缺可靠时间按缺失处理，只认新时间更晚；较早时间不触发换场。
pub(crate) fn verdict(
    platform: &str,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    info: &RoomInfo,
) -> SceneVerdict {
    if !info.is_live {
        return SceneVerdict::Offline;
    }
    let old = if platform == "douyin"
        && live_started_source != Some(crate::platform::douyin::START_SOURCE_START)
    {
        None
    } else {
        live_started_at.and_then(usable_start_seconds)
    };
    let new = reliable_info_start(platform, info);
    match (old, new) {
        (Some(old), Some(new)) if new > old => SceneVerdict::NewScene,
        (Some(old), Some(new)) if new < old => SceneVerdict::Stale,
        _ => SceneVerdict::Same,
    }
}
