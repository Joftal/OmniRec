//! 抖音房间 JSON 解析辅助函数。
//!
//! 旧的 `aweme/v1/web/follow/feed/` 批量请求已被 `webcast/web/feed/follow`
//! 在播关注流取代；这里保留关注列表与在播流共用的纯 JSON 解析工具。

use serde_json::Value;

use omnirec_ipc::LiveStatus;

pub(crate) fn parse_room(raw: &Value) -> Option<LiveStatus> {
    let room_id = text(raw, &["id_str", "id", "room_id"]).or_else(|| {
        raw.get("room")
            .and_then(|room| text(room, &["id_str", "id"]))
    })?;
    if room_id.is_empty() {
        return None;
    }
    // status=2 代表直播中（4=已结束）；无 status 时回退 room_status，
    // 而 room_status 语义相反：0=在播，2=离线。不能混用同一个 == 2 判断。
    let is_live = if let Some(status) = raw.get("status").and_then(Value::as_i64) {
        status == 2
    } else if let Some(room_status) = raw.get("room_status").and_then(Value::as_i64) {
        room_status == 0
    } else {
        false
    };
    let owner = raw.get("owner");
    let owner_name = owner
        .and_then(|owner| text(owner, &["nickname", "name"]))
        .unwrap_or_default();
    let title = text(raw, &["title", "room_name"]).unwrap_or_default();
    let avatar_url = owner
        .and_then(|owner| first_url(owner.get("avatar_thumb")))
        .or_else(|| owner.and_then(|owner| first_url(owner.get("avatar_medium"))));
    let cover_url = first_url(raw.get("cover"));
    let online = raw.get("user_count").and_then(Value::as_u64).or_else(|| {
        raw.get("user_count_str")
            .and_then(Value::as_str)
            .and_then(parse_count)
    });
    let started_at = if is_live {
        raw.get("start_time")
            .and_then(Value::as_i64)
            .or_else(|| raw.get("create_time").and_then(Value::as_i64))
            .map(epoch_seconds)
            .filter(|value| *value > 0)
    } else {
        None
    };
    Some(LiveStatus {
        // 批量映射用内部 room_id，和监控里的 room_key 完全一致。
        uid: room_id.clone(),
        room_id: Some(room_id),
        // 优先取 web_rid 并过滤 "0" 等无效占位值，避免 short_id="0" 遮蔽真实直播间号。
        short_id: owner.and_then(|owner| non_zero_text(owner, &["web_rid", "short_id"])),
        uname: if owner_name.trim().is_empty() {
            "抖音主播".to_string()
        } else {
            owner_name
        },
        title,
        avatar_url,
        cover_url,
        area_name: None,
        is_live,
        video_loop: false,
        started_at,
        online,
    })
}

pub(crate) fn non_zero_text(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(field) = value.get(key) else {
            continue;
        };
        let text = match field {
            Value::String(text) => text.trim().to_string(),
            Value::Number(number) => number.to_string(),
            _ => continue,
        };
        if !text.is_empty() && text != "0" {
            return Some(text);
        }
    }
    None
}

pub(crate) fn text(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(field) = value.get(key) else {
            continue;
        };
        let text = match field {
            Value::String(text) => text.trim().to_string(),
            Value::Number(number) => number.to_string(),
            _ => continue,
        };
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

pub(crate) fn first_url(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(text) => non_empty(text.clone()),
        Value::Array(items) => items.iter().find_map(|item| first_url(Some(item))),
        Value::Object(map) => map
            .get("url_list")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find_map(|item| first_url(Some(item))))
            .or_else(|| map.get("url").and_then(|url| first_url(Some(url)))),
        _ => None,
    }
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// start_time/create_time 有时是毫秒时间戳，统一成秒。
pub(crate) fn epoch_seconds(value: i64) -> i64 {
    if value > 10_000_000_000 {
        value / 1000
    } else {
        value
    }
}

/// 抖音会返回 "1.2万" 这类在线人数；解析失败不阻断房间状态。
pub(crate) fn parse_count(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (number, factor) = if let Some(value) = raw.strip_suffix('万') {
        (value, 10_000f64)
    } else if let Some(value) = raw.strip_suffix('亿') {
        (value, 100_000_000f64)
    } else {
        (raw, 1f64)
    };
    let value: f64 = number.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * factor).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_room_and_ignores_offline() {
        let raw = serde_json::json!({
            "id_str": "7708331906513767187",
            "status": 2,
            "title": "再见一面",
            "user_count": 1234,
            "start_time": 1_700_000_000,
            "owner": {
                "nickname": "不吃🍐",
                "web_rid": "938611933111",
                "avatar_thumb": { "url_list": ["https://example.com/a.jpg"] }
            },
            "cover": { "url_list": ["https://example.com/c.jpg"] }
        });
        let status = parse_room(&raw).expect("解析");
        assert_eq!(status.uid, "7708331906513767187");
        assert_eq!(status.room_id.as_deref(), Some("7708331906513767187"));
        assert_eq!(status.uname, "不吃🍐");
        assert!(status.is_live);
        assert_eq!(status.online, Some(1234));
        assert_eq!(status.started_at, Some(1_700_000_000));
    }

    #[test]
    fn malformed_room_without_id_is_skipped() {
        let raw = serde_json::json!({ "additional_stream_url": {} });
        assert!(parse_room(&raw).is_none());
    }

    #[test]
    fn timestamps_in_milliseconds_are_normalized() {
        assert_eq!(epoch_seconds(1_700_000_000), 1_700_000_000);
        assert_eq!(epoch_seconds(1_700_000_000_000), 1_700_000_000);
    }

    #[test]
    fn room_status_2_is_offline_and_web_rid_beats_zero_short_id() {
        let offline_raw = serde_json::json!({
            "id_str": "7708331906513767188",
            "room_status": 2,
            "title": "已下播",
            "owner": {
                "nickname": "主播A",
                "short_id": 0,
                "web_rid": "938611933222"
            }
        });
        let live_raw = serde_json::json!({
            "id_str": "7708331906513767189",
            "room_status": 0,
            "title": "在播",
            "owner": {
                "nickname": "主播B",
                "short_id": "0",
                "web_rid": "938611933333"
            }
        });
        let offline = parse_room(&offline_raw).expect("解析离线房");
        assert!(!offline.is_live, "room_status=2 必须判离线");
        assert_eq!(offline.short_id.as_deref(), Some("938611933222"));

        let live = parse_room(&live_raw).expect("解析在播房");
        assert!(live.is_live, "room_status=0 必须判在播");
        assert_eq!(
            live.short_id.as_deref(),
            Some("938611933333"),
            "short_id=0 不能覆盖有效 web_rid"
        );
    }

    #[test]
    fn parse_count_handles_chinese_units() {
        assert_eq!(parse_count("1234"), Some(1234));
        assert_eq!(parse_count("1.2万"), Some(12_000));
        assert_eq!(parse_count("1.5亿"), Some(150_000_000));
        assert_eq!(parse_count("隐藏"), None);
        assert_eq!(parse_count(""), None);
    }
}
