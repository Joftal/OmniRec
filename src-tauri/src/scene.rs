//! 房态证据的来源标记与场次判定：监控、录制复核与平台适配层共用。
//!
//! 展示值可以沿用库中旧标题/旧开播时间，但只有本次有效在播响应里带回的
//! 可靠数据才能作为换场依据。隐藏标记只存来源，不改变前端序列化字段。

use serde_json::{Map, Value};

use crate::platform::RoomInfo;

/// 标题是否来自本次平台响应（false 表示由库中旧标题回填展示）。
const TITLE_SOURCE_FIELD: &str = "_omnirecTitleFromResponse";
/// 单房在播响应的原始标题字段存在且字符串明确为空白。
const TITLE_EXPLICIT_EMPTY_FIELD: &str = "_omnirecTitleExplicitEmpty";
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

/// 只由单房适配器在原始标题字段确实存在且为字符串、去空白后为空时标记。
/// 批量/关注列表、历史回填、字段缺失、null、占位或来源不明的结果必须保持 false。
pub(crate) fn mark_title_explicit_empty(extra: &mut Value, explicit_empty: bool) {
    set_extra_flag(extra, TITLE_EXPLICIT_EMPTY_FIELD, explicit_empty);
}

pub(crate) fn mark_started_at_from_response(extra: &mut Value, from_response: bool) {
    set_extra_flag(extra, START_SOURCE_FIELD, from_response);
}

pub(crate) fn title_from_response(info: &RoomInfo) -> bool {
    extra_flag(&info.extra, TITLE_SOURCE_FIELD).unwrap_or(true)
}

/// 本次单房在播响应是否明确给出了空标题（字段存在且字符串为空白）。
///
/// 字段缺失、null/非字符串、占位标题、历史/展示回填以及列表结果都没有
/// 明确空标题证据，返回 false；这些情况由上层按未知标题处理。
pub(crate) fn explicit_empty_title(info: &RoomInfo) -> bool {
    info.is_live && extra_flag(&info.extra, TITLE_EXPLICIT_EMPTY_FIELD).unwrap_or(false)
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
    // SOOP broadcast transitions are tracked by number in monitor::evidence.
    if platform == "soop" {
        return SceneVerdict::Same;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn room_info(title: &str, live: bool, extra: Value) -> RoomInfo {
        RoomInfo {
            host_name: "主播".into(),
            room_name: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: live,
            started_at: None,
            online: None,
            stable_id: Some("1".into()),
            extra,
        }
    }

    #[test]
    fn usable_title_keeps_old_interface_and_rejects_placeholders_and_history() {
        let mut fresh = room_info(" 今晚决赛 ", true, json!({}));
        assert_eq!(usable_title(&fresh).as_deref(), Some("今晚决赛"));
        // 真实响应与旧库同名仍是本场标题。
        mark_title_from_response(&mut fresh.extra, true);
        assert_eq!(usable_title(&fresh).as_deref(), Some("今晚决赛"));

        for placeholder in ["-", "--", "—", "null", "undefined", "N/A", "n/a", "   "] {
            let info = room_info(placeholder, true, json!({}));
            assert!(usable_title(&info).is_none(), "{placeholder}");
            assert!(
                !explicit_empty_title(&info),
                "{placeholder} 是未知而非明确空"
            );
        }

        let mut history = room_info("昨日重播", true, json!({}));
        mark_title_from_response(&mut history.extra, false);
        assert!(usable_title(&history).is_none());
        assert!(!explicit_empty_title(&history));

        let offline = room_info("今晚决赛", false, json!({}));
        assert!(usable_title(&offline).is_none());
    }

    #[test]
    fn explicit_empty_title_requires_live_single_room_marker_only() {
        let mut blank = room_info("", true, json!({}));
        assert!(
            !explicit_empty_title(&blank),
            "未标记来源的空串（列表/缺字段默认值）只能是未知"
        );
        mark_title_from_response(&mut blank.extra, false);
        mark_title_explicit_empty(&mut blank.extra, true);
        assert!(
            explicit_empty_title(&blank),
            "单房在播原始字符串明确为空时允许来源标记为展示回填"
        );
        assert!(usable_title(&blank).is_none());

        let whitespace = room_info(" \t\n ", true, {
            let mut extra = json!({});
            mark_title_explicit_empty(&mut extra, true);
            extra
        });
        assert!(explicit_empty_title(&whitespace));

        let offline = room_info("", false, {
            let mut extra = json!({});
            mark_title_explicit_empty(&mut extra, true);
            extra
        });
        assert!(!explicit_empty_title(&offline), "离线不是有效在播观测");

        let list = room_info("", true, {
            let mut extra = json!({});
            mark_title_from_response(&mut extra, false);
            extra
        });
        assert!(!explicit_empty_title(&list), "列表空值不能反推明确空标题");
    }
}
