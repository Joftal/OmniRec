//! 斗鱼关注列表：导入、批量状态发现。
//!
//! 关注列表接口一次返回 120 条，含房间号、主播名、标题、封面、在线人数、
//! show_status 与 videoLoop。批量监控只把它当作「状态发现」层；取流、画质、
//! 线路、弹幕仍然走每个房间自己的 betard / getEncryption / getH5PlayV1。
//!
//! 关键边界：
//! - 未登录时接口返回 error=-1，不能把任何房间判成离线；
//! - 返回体里的 show_status=1 还可能是轮播，必须同时满足 videoLoop=0；
//! - 列表只覆盖「关注」的房间，未导入/已取关的房间要由调用方回退单房检查。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Deserializer};

use omnirec_ipc::{DouyuFollowingPage, LiveStatus};

use crate::proxy::Purpose;

use super::douyu::decode_html_entities;
use super::http;
use super::PlatformError;

const FOLLOW_API: &str = "https://www.douyu.com/wgapi/livenc/liveweb/follow/list";
const REFERER: &str = "https://www.douyu.com/directory/myFollow";
const PAGE_SIZE: u32 = 120;
/// 防止异常账号（关注数极大）把一次批量检查拖成几十页请求。
/// 超过这个页数仍没找到的房间会回退单房 betard，不会漏掉状态。
const MAX_PAGES: u32 = 20;

#[derive(Debug, Deserialize)]
struct FollowEnvelope {
    #[serde(default)]
    error: i64,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    data: Option<FollowData>,
}

#[derive(Debug, Deserialize)]
struct FollowData {
    #[serde(default)]
    total: u64,
    #[serde(default, rename = "pageCount")]
    page_count: u32,
    #[serde(default, rename = "nowPage")]
    now_page: u32,
    #[serde(default)]
    list: Vec<FollowItem>,
}

#[derive(Debug, Deserialize)]
struct FollowItem {
    #[serde(default, deserialize_with = "de_id_string")]
    room_id: String,
    #[serde(default, deserialize_with = "de_title_string")]
    room_name: String,
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    avatar_small: Option<String>,
    #[serde(default)]
    room_src: Option<String>,
    #[serde(default)]
    show_status: i64,
    #[serde(default, rename = "videoLoop")]
    video_loop: i64,
    #[serde(default)]
    show_time: i64,
    #[serde(default, deserialize_with = "de_string")]
    online: String,
    #[serde(default)]
    game_name: Option<String>,
}

impl FollowItem {
    fn into_status(self) -> Option<LiveStatus> {
        let room_id = self.room_id.trim().to_string();
        if room_id.is_empty() {
            return None;
        }
        // 轮播录像的 show_status 也是 1，必须排除，否则会 7×24 一直录。
        let is_live = self.show_status == 1 && self.video_loop == 0;
        let title = decode_html_entities(&self.room_name);
        let uname = decode_html_entities(&self.nickname);
        Some(LiveStatus {
            // 斗鱼没有独立的关注 UID；房间号就是导入、去重与批量映射的键。
            uid: room_id.clone(),
            room_id: Some(room_id),
            short_id: None,
            uname: if uname.trim().is_empty() {
                "斗鱼主播".to_string()
            } else {
                uname
            },
            title,
            avatar_url: non_empty(self.avatar_small),
            cover_url: non_empty(self.room_src),
            area_name: non_empty(self.game_name),
            is_live,
            video_loop: self.video_loop != 0,
            // show_time 在离线时是「上次开播」，不能当作本场开播时间。
            started_at: if is_live && self.show_time > 0 {
                Some(self.show_time)
            } else {
                None
            },
            online: parse_online(&self.online),
        })
    }
}

/// 拉取一页关注列表。斗鱼服务端硬上限 120 条/页（传更大的 limit 仍只返回 120）。
pub async fn fetch_follow_page(page: u32) -> Result<DouyuFollowingPage, PlatformError> {
    let page = page.max(1);
    let url = format!("{FOLLOW_API}?sort=0&cid1=0&limit={PAGE_SIZE}&page={page}");
    let envelope: FollowEnvelope =
        http::get_json("douyu", Purpose::Follow, &url, REFERER, &[]).await?;
    if envelope.error != 0 {
        let message = envelope.msg.trim().to_string();
        return Err(PlatformError::Upstream {
            code: envelope.error,
            message: if message.is_empty() {
                "斗鱼关注列表请求失败".to_string()
            } else {
                message
            },
        });
    }
    let data = envelope
        .data
        .ok_or_else(|| PlatformError::Parse("斗鱼关注列表缺少 data".into()))?;
    let total = data.total;
    let page_count = data
        .page_count
        .max(if total > 0 {
            ((total as f64) / PAGE_SIZE as f64).ceil() as u32
        } else {
            1
        })
        .max(1);
    let items: Vec<LiveStatus> = data
        .list
        .into_iter()
        .filter_map(FollowItem::into_status)
        .collect();
    Ok(DouyuFollowingPage {
        total,
        page: data.now_page.max(page),
        page_size: PAGE_SIZE,
        page_count,
        items,
    })
}

/// 批量查一组斗鱼房间状态，并顺带探测手动添加房是否已出现在关注列表里。
///
/// - `required_room_ids` 是已知的关注批量房（`batch_follow = true`）：决定翻页早停条件，
///   找齐后立刻停翻，绝不因为未关注的手动房多翻一页。
/// - `probe_room_ids` 是手动添加房（`batch_follow = false`）：
///   - 当 `required_room_ids` 非空时，只免费搭便车匹配已翻过的页面（0 额外请求）；
///   - 当 `required_room_ids` 为空（全是手动房）时，严格只拉第 1 页（前 120 条，在播置顶），
///     绝不翻第 2..20 页。
///
/// 一次关注批量查询的覆盖范围：已读页、总页数、下一页与是否还有未读页。
/// 未读页里的必查房间不能算取关、离线或连续缺失。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FollowCoverage {
    pub fetched_pages: u32,
    pub page_count: u32,
    pub next_page: Option<u32>,
    pub incomplete: bool,
}

#[derive(Debug, Default)]
pub struct FollowStatusBatch {
    pub statuses: Vec<LiveStatus>,
    pub coverage: FollowCoverage,
}

/// 只返回读取范围内找到的房间；没返回的由调用方按覆盖范围区分未读与真实缺项，
/// 绝不当成离线。
pub async fn fetch_live_statuses(
    required_room_ids: &[String],
    probe_room_ids: &[String],
) -> Result<FollowStatusBatch, PlatformError> {
    fetch_live_statuses_with(
        required_room_ids,
        probe_room_ids,
        Duration::from_millis(80),
        fetch_follow_page,
    )
    .await
}

async fn fetch_live_statuses_with<F, Fut>(
    required_room_ids: &[String],
    probe_room_ids: &[String],
    inter_page_delay: Duration,
    mut fetch_page: F,
) -> Result<FollowStatusBatch, PlatformError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<DouyuFollowingPage, PlatformError>>,
{
    let required: HashSet<&str> = required_room_ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .collect();
    let probes: HashSet<&str> = probe_room_ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty() && !required.contains(id))
        .collect();
    let mut coverage = FollowCoverage {
        page_count: 1,
        ..Default::default()
    };
    if required.is_empty() && probes.is_empty() {
        return Ok(FollowStatusBatch {
            statuses: Vec::new(),
            coverage,
        });
    }
    let max_pages = if required.is_empty() { 1 } else { MAX_PAGES };
    let mut found: HashMap<String, LiveStatus> = HashMap::new();
    let mut found_required: HashSet<String> = HashSet::new();
    let mut page = 1u32;
    loop {
        let fetched = match fetch_page(page).await {
            Ok(fetched) => fetched,
            Err(err)
                if !err.is_rate_limited() && !err.is_risk_blocked() && !err.is_auth_expired() =>
            {
                // 网络类失败不丢已读页；未读范围原样带回，由调用方保留旧状态，
                // 不主动降级为全量逐房补查。
                tracing::warn!(
                    page,
                    error = %err,
                    "斗鱼关注列表翻页失败，保留已读页并标记未读范围"
                );
                coverage.next_page = Some(page);
                coverage.incomplete = true;
                break;
            }
            Err(err) => return Err(err),
        };
        coverage.fetched_pages = page;
        coverage.page_count = fetched.page_count.max(1);
        for status in fetched.items {
            if required.contains(status.uid.as_str()) {
                found_required.insert(status.uid.clone());
                found.entry(status.uid.clone()).or_insert(status);
            } else if probes.contains(status.uid.as_str()) {
                found.entry(status.uid.clone()).or_insert(status);
            }
        }
        let required_done = !required.is_empty() && found_required.len() >= required.len();
        if required_done || page >= coverage.page_count {
            break;
        }
        if page >= max_pages {
            // 纯手动房探测只取第 1 页是刻意限制，对探测目的而言覆盖已完成。
            if !required.is_empty() {
                coverage.next_page = Some(page + 1);
                coverage.incomplete = true;
            }
            break;
        }
        page += 1;
        if !inter_page_delay.is_zero() {
            tokio::time::sleep(inter_page_delay).await;
        }
    }
    Ok(FollowStatusBatch {
        statuses: found.into_values().collect(),
        coverage,
    })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn de_id_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(text) => text,
        serde_json::Value::Number(number) => number.to_string(),
        _ => String::new(),
    })
}

fn de_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(text) => text,
        serde_json::Value::Number(number) => number.to_string(),
        _ => String::new(),
    })
}

/// 关注列表标题只接受字符串；缺失、null 或非字符串按无标题（未知）处理，
/// 不能从最终空串反推明确空标题。
fn de_title_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(text) => text,
        _ => String::new(),
    })
}

/// 斗鱼在线人数是 "475.4万"、"2093" 这类字符串；解析失败不阻断整行导入。
fn parse_online(raw: &str) -> Option<u64> {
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

    fn item(room_id: &str, show_status: i64, video_loop: i64) -> FollowItem {
        FollowItem {
            room_id: room_id.into(),
            room_name: "标题 &amp; 副标题".into(),
            nickname: "主播".into(),
            avatar_small: Some("https://a/avatar.jpg".into()),
            room_src: Some("https://a/cover.jpg".into()),
            show_status,
            video_loop,
            show_time: 1_792_050_615,
            online: "475.4万".into(),
            game_name: Some("英雄联盟".into()),
        }
    }

    #[test]
    fn live_requires_show_status_and_not_loop() {
        let live = item("9999", 1, 0).into_status().unwrap();
        assert!(live.is_live);
        assert!(!live.video_loop);
        assert_eq!(live.started_at, Some(1_792_050_615));
        assert_eq!(live.online, Some(4_754_000));

        let looped = item("9418", 1, 1).into_status().unwrap();
        assert!(!looped.is_live, "轮播录像不能当直播");
        assert!(looped.video_loop);
        assert_eq!(looped.started_at, None, "轮播没有本场开播时间");

        let offline = item("9998", 2, 0).into_status().unwrap();
        assert!(!offline.is_live);
        assert_eq!(offline.started_at, None);
    }

    #[test]
    fn decodes_titles_and_online_units() {
        assert_eq!(
            decode_html_entities("崩铁&amp;原神&nbsp;直播"),
            "崩铁&原神 直播"
        );
        assert_eq!(decode_html_entities("&#20320;&#x597d;"), "你好");
        assert_eq!(parse_online("2093"), Some(2093));
        assert_eq!(parse_online("475.4万"), Some(4_754_000));
        assert_eq!(parse_online("1.2亿"), Some(120_000_000));
        assert_eq!(parse_online(""), None);
        assert_eq!(parse_online("bad"), None);
    }

    #[test]
    fn t02_follow_title_uses_shared_html_decode_and_blank_is_unknown() {
        let live = FollowItem {
            room_name: "A&amp;B&#32;直播".into(),
            ..item("9999", 1, 0)
        }
        .into_status()
        .unwrap();
        assert_eq!(live.title, "A&B 直播");
        // 列表空标题只是未知，不能标记为明确空；是否补查由上层根据来源判断。
        let blank = FollowItem {
            room_name: "&nbsp;".into(),
            ..item("9998", 1, 0)
        };
        let raw = serde_json::json!({
            "room_id": "9997",
            "room_name": blank.room_name,
            "nickname": "主播",
            "show_status": 1,
            "videoLoop": 0,
            "show_time": 100,
            "online": "10"
        });
        let status = FollowItem::into_status(serde_json::from_value(raw).unwrap()).unwrap();
        assert_eq!(status.title, " ");
        assert!(!crate::scene::explicit_empty_title(
            &crate::platform::RoomInfo {
                host_name: status.uname.clone(),
                room_name: status.title.clone(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: None,
                online: None,
                stable_id: None,
                extra: serde_json::json!({}),
            }
        ));
        let blank_raw = FollowItem {
            room_name: "   ".into(),
            ..item("9996", 1, 0)
        };
        let raw = serde_json::json!({
            "room_id": "9996",
            "room_name": blank_raw.room_name,
            "nickname": "主播",
            "show_status": 1,
            "videoLoop": 0,
            "show_time": 100,
            "online": "10"
        });
        let status = FollowItem::into_status(serde_json::from_value(raw).unwrap()).unwrap();
        assert_eq!(status.title, "   ");
        for missing in [
            serde_json::json!({"room_id": "9995", "show_status": 1}),
            serde_json::json!({"room_id": "9995", "show_status": 1, "room_name": null}),
            serde_json::json!({"room_id": "9995", "show_status": 1, "room_name": 123}),
        ] {
            let item: FollowItem = serde_json::from_value(missing).expect("缺标题列表项仍应解析");
            assert_eq!(item.into_status().unwrap().title, "");
        }
    }

    #[test]
    fn follows_without_room_id_are_skipped() {
        let mut missing = item("", 1, 0);
        missing.room_id = String::new();
        assert!(missing.into_status().is_none());
    }

    #[test]
    fn parses_follow_envelope_with_numeric_room_id() {
        let json = r#"{
            "error": 0,
            "data": {
                "total": 2,
                "pageCount": 1,
                "nowPage": 1,
                "list": [
                    {"room_id": 9999, "room_name": "A", "nickname": "甲", "show_status": 1, "videoLoop": 0, "show_time": 100, "online": "10"},
                    {"room_id": "9418", "room_name": "B", "nickname": "乙", "show_status": 1, "videoLoop": 1, "show_time": 200, "online": "0"}
                ]
            }
        }"#;
        let envelope: FollowEnvelope = serde_json::from_str(json).unwrap();
        assert_eq!(envelope.error, 0);
        let data = envelope.data.unwrap();
        assert_eq!(data.total, 2);
        assert_eq!(data.page_count, 1);
        let statuses: Vec<LiveStatus> = data
            .list
            .into_iter()
            .filter_map(FollowItem::into_status)
            .collect();
        assert_eq!(statuses[0].uid, "9999");
        assert!(statuses[0].is_live);
        assert_eq!(statuses[1].uid, "9418");
        assert!(!statuses[1].is_live);
    }

    fn mock_page(page: u32, page_count: u32, room_ids: &[&str]) -> DouyuFollowingPage {
        DouyuFollowingPage {
            total: u64::from(page_count) * u64::from(PAGE_SIZE),
            page,
            page_size: PAGE_SIZE,
            page_count,
            items: room_ids
                .iter()
                .map(|id| item(id, 1, 0).into_status().unwrap())
                .collect(),
        }
    }

    #[tokio::test]
    async fn probe_only_stops_after_first_page_even_when_manual_rooms_missing() {
        let mut fetched_pages = Vec::new();
        let statuses = fetch_live_statuses_with(
            &[],
            &["1001".into(), "9999".into()],
            Duration::ZERO,
            |page| {
                fetched_pages.push(page);
                let res = match page {
                    1 => Ok(mock_page(1, 5, &["1001"])),
                    _ => Ok(mock_page(page, 5, &["9999"])),
                };
                async move { res }
            },
        )
        .await
        .expect("探测不应失败");
        assert_eq!(
            fetched_pages,
            vec![1],
            "纯手动房探测严格只拉第 1 页，绝不翻第 2..5 页"
        );
        assert_eq!(statuses.statuses.len(), 1);
        assert_eq!(statuses.statuses[0].uid, "1001");
        assert!(!statuses.coverage.incomplete);
        assert_eq!(statuses.coverage.fetched_pages, 1);
    }

    #[tokio::test]
    async fn unfollowed_probe_never_forces_extra_pages_past_required_rooms() {
        let mut fetched_pages = Vec::new();
        let statuses = fetch_live_statuses_with(
            &["1001".into()],
            &["unfollowed-9999".into()],
            Duration::ZERO,
            |page| {
                fetched_pages.push(page);
                let res = Ok(mock_page(page, 5, if page == 1 { &["1001"] } else { &[] }));
                async move { res }
            },
        )
        .await
        .expect("查询不应失败");
        assert_eq!(
            fetched_pages,
            vec![1],
            "关注房第 1 页找齐后必须立刻停翻，不能因未关注手动房继续翻页"
        );
        assert_eq!(statuses.statuses.len(), 1);
        assert_eq!(statuses.statuses[0].uid, "1001");
        assert!(!statuses.coverage.incomplete);
    }

    #[tokio::test]
    async fn opportunistic_probe_hits_on_pages_already_scanned_for_required_rooms() {
        let mut fetched_pages = Vec::new();
        let statuses = fetch_live_statuses_with(
            &["2001".into()],
            &["2002".into(), "unfollowed".into()],
            Duration::ZERO,
            |page| {
                fetched_pages.push(page);
                let res = match page {
                    1 => Ok(mock_page(1, 4, &["1000"])),
                    2 => Ok(mock_page(2, 4, &["2001", "2002"])),
                    _ => Ok(mock_page(page, 4, &[])),
                };
                async move { res }
            },
        )
        .await
        .expect("查询不应失败");
        assert_eq!(fetched_pages, vec![1, 2]);
        let ids: HashSet<String> = statuses.statuses.into_iter().map(|s| s.uid).collect();
        assert_eq!(ids, HashSet::from(["2001".to_string(), "2002".to_string()]));
        assert!(!statuses.coverage.incomplete);
    }

    #[tokio::test]
    async fn second_page_transient_error_keeps_first_page_results() {
        let statuses = fetch_live_statuses_with(
            &["1001".into(), "2002".into()],
            &[],
            Duration::ZERO,
            |page| {
                let res = match page {
                    1 => Ok(mock_page(1, 2, &["1001"])),
                    _ => Err(PlatformError::Network("connection reset".into())),
                };
                async move { res }
            },
        )
        .await
        .expect("第 2 页普通网络错误不应丢弃第 1 页结果");
        let ids: HashSet<String> = statuses.statuses.into_iter().map(|s| s.uid).collect();
        assert_eq!(ids, HashSet::from(["1001".to_string()]));
        assert!(statuses.coverage.incomplete, "第 2 页失败必须标明未读范围");
        assert_eq!(statuses.coverage.next_page, Some(2));
        assert_eq!(statuses.coverage.fetched_pages, 1);
    }

    #[tokio::test]
    async fn first_page_transient_error_returns_incomplete_coverage_instead_of_full_fallback() {
        let batch = fetch_live_statuses_with(
            &["1001".into(), "2002".into()],
            &[],
            Duration::ZERO,
            |_page| async { Err(PlatformError::Network("timeout".into())) },
        )
        .await
        .expect("首屏网络失败也不降级为全量错误");
        assert!(batch.statuses.is_empty());
        assert!(batch.coverage.incomplete);
        assert_eq!(batch.coverage.next_page, Some(1));
        assert_eq!(batch.coverage.fetched_pages, 0);
    }

    #[tokio::test]
    async fn max_pages_stop_marks_remaining_pages_unread() {
        let batch = fetch_live_statuses_with(&["1001".into()], &[], Duration::ZERO, |page| {
            let res = Ok(mock_page(page, MAX_PAGES + 3, &[]));
            async move { res }
        })
        .await
        .unwrap();
        assert_eq!(batch.coverage.fetched_pages, MAX_PAGES);
        assert!(batch.coverage.incomplete);
        assert_eq!(batch.coverage.next_page, Some(MAX_PAGES + 1));
    }

    #[tokio::test]
    async fn second_page_rate_limit_or_auth_error_still_fails() {
        let throttled = fetch_live_statuses_with(
            &["1001".into(), "2002".into()],
            &[],
            Duration::ZERO,
            |page| {
                let res = match page {
                    1 => Ok(mock_page(1, 2, &["1001"])),
                    _ => Err(PlatformError::Throttled { retry_after: 45 }),
                };
                async move { res }
            },
        )
        .await;
        assert!(matches!(
            throttled,
            Err(PlatformError::Throttled { retry_after: 45 })
        ));

        let auth = fetch_live_statuses_with(
            &["1001".into(), "2002".into()],
            &[],
            Duration::ZERO,
            |page| {
                let res = match page {
                    1 => Ok(mock_page(1, 2, &["1001"])),
                    _ => Err(PlatformError::Upstream {
                        code: -1,
                        message: "未登录".into(),
                    }),
                };
                async move { res }
            },
        )
        .await;
        assert!(matches!(auth, Err(err) if err.is_auth_expired()));
    }
}
