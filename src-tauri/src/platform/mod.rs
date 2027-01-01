//! 平台适配层：只做「用户输入 → 房间引用 → 房间信息 / 流候选」，
//! 不打开连接、不写文件、不碰数据库与 UI（见 docs/04）。

pub mod abogus;
pub mod bilibili;
pub mod douyin;
pub mod douyin_batch;
pub mod douyin_follow;
pub mod douyin_sign;
pub mod douyu;
pub mod douyu_follow;
pub mod http;
pub mod huya;
pub mod huya_follow;
mod record_quality;
pub mod soop;
pub mod soop_follow;
pub(crate) use record_quality::{allowed_quality, compare_quality, line_id};

// 与观看共用平台实现，录制的精确回选及回退规则只在该异步请求里生效。
tokio::task_local! { static RECORDING: (); }

pub(crate) fn recording_selection() -> bool {
    RECORDING.try_with(|_| ()).is_ok()
}

pub(crate) async fn for_recording<T>(work: impl std::future::Future<Output = T>) -> T {
    RECORDING.scope((), work).await
}

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use omnirec_ipc::QualityInfo;
use serde::Serialize;
use url::Url;

pub type PlatformId = &'static str;

/// 房间引用：由用户输入解析出来的稳定标识，纯本地解析、不联网。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomRef {
    pub platform: String,
    /// 平台内稳定标识（B 站为真实 room_id 或短号）
    pub room_key: String,
    /// 规范化 URL（去掉追踪参数）
    pub canonical_url: String,
    /// 用户原始输入，用于展示与排障
    pub input: String,
}

/// 房间信息：随开播状态变化，可缓存。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomInfo {
    pub host_name: String,
    pub room_name: String,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    pub area_name: Option<String>,
    pub is_live: bool,
    /// 开播时间（Unix 秒）
    pub started_at: Option<i64>,
    pub online: Option<u64>,
    /// 平台内稳定标识（B 站真实 room_id）；短号/别名解析后用它做去重键。
    #[serde(default)]
    pub stable_id: Option<String>,
    /// 平台原始附加字段，原样透传
    pub extra: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)] // Dash / AudioOnly 为 M2 起的封装预留
pub enum StreamFormat {
    Flv,
    Hls,
    Dash,
    HttpTs,
    AudioOnly,
}

impl StreamFormat {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            StreamFormat::Flv => "flv",
            StreamFormat::Hls => "hls",
            StreamFormat::Dash => "dash",
            StreamFormat::HttpTs => "ts",
            StreamFormat::AudioOnly => "audio",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)]
pub enum Codec {
    H264,
    H265,
    Av1,
    Aac,
    Unknown,
}

impl Codec {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::H265 => "h265",
            Codec::Av1 => "av1",
            Codec::Aac => "aac",
            Codec::Unknown => "unknown",
        }
    }
}

/// 流候选：一个可直接交给下载器/播放器的地址。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamCandidate {
    /// 稳定 id，用于记住「用户上次选的档位」
    pub id: String,
    /// 展示名，平台原名优先
    pub name: String,
    /// 权重，越大越好；只在同一线路组内比较
    pub weight: f64,
    pub format: StreamFormat,
    pub codec: Option<Codec>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub bitrate_kbps: Option<u32>,
    pub url: Option<String>,
    /// 下载时必须带的请求头
    pub headers: BTreeMap<String, String>,
    /// 平台附加属性（qn、协议、编码原名等）
    pub attrs: BTreeMap<String, String>,
}

/// 按线路（CDN）分组的候选集合。组间是不同线路，组内按清晰度排序。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGroup {
    pub name: String,
    pub priority: u32,
    pub candidates: Vec<StreamCandidate>,
}

/// 一次取流解析的结果：线路组 + 当前房间的真实画质清单。
#[derive(Debug, Clone)]
pub struct StreamPlan {
    pub groups: Vec<StreamGroup>,
    pub qualities: Vec<QualityInfo>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("账号已变更，请重试")]
    AccountChanged,
    /// 来自带登录态的平台网页，区别于媒体 CDN 的同码拒绝。
    #[error("平台接口拒绝访问（HTTP {0}）")]
    PageAccessDenied(u16),
    #[error("不支持的平台或输入：{0}")]
    Unsupported(String),
    #[error("房间不存在：{0}")]
    RoomNotFound(String),
    #[error("房间未开播")]
    NotLive,
    /// 房间确认在播，但本次响应里播放地址列表确实尚未生成且没有平台拒绝。
    /// 只有新场首次取流可据此安排一次短补试，普通断流/开录不额外重试。
    #[error("直播地址尚未生成：{0}")]
    StreamNotReady(String),
    #[error("平台返回错误 {code}：{message}")]
    Upstream { code: i64, message: String },
    #[error("网络请求失败：{0}")]
    Network(String),
    #[error("响应解析失败：{0}")]
    Parse(String),
    /// broker 本地冷却：这次请求根本没出门，按 retry_after 秒后重试即可。
    /// 它不是平台返回的错误，调用方不该把它计入失败次数。
    #[error("平台请求过快，请 {retry_after} 秒后重试")]
    Throttled { retry_after: u64 },
    /// 源站明确限流，与 broker 返回的本地冷却分开记账。
    #[error("{platform} 请求过快，请 {retry_after} 秒后重试")]
    UpstreamRateLimited {
        platform: &'static str,
        retry_after: u64,
    },
    /// 代理路由拒绝/受限；具体原因码由 proxy 管理器给出。
    #[error("代理路由受限：{0}")]
    Proxy(#[from] crate::proxy::Blocked),
}

fn parse_retry_after(raw: Option<&str>, now: std::time::SystemTime) -> u64 {
    let Some(raw) = raw.map(str::trim) else {
        return 30;
    };
    let secs = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        raw.parse::<u64>().ok()
    } else {
        httpdate::parse_http_date(raw)
            .ok()
            .and_then(|at| at.duration_since(now).ok())
            .map(|d| d.as_secs() + u64::from(d.subsec_nanos() > 0))
    };
    secs.unwrap_or(30).clamp(1, 86400)
}

impl PlatformError {
    pub(super) fn upstream_limit(platform: &'static str, response: &reqwest::Response) -> Self {
        let retry_after = parse_retry_after(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|h| h.to_str().ok()),
            std::time::SystemTime::now(),
        );
        Self::UpstreamRateLimited {
            platform,
            retry_after,
        }
    }

    /// 应用级错误码，供前端与日志使用。
    pub fn code(&self) -> &'static str {
        match self {
            PlatformError::AccountChanged => "account_changed",
            PlatformError::Unsupported(_) => "platform_unsupported",
            PlatformError::RoomNotFound(_) => "room_not_found",
            PlatformError::NotLive => "room_not_live",
            PlatformError::StreamNotReady(_) => "stream_not_ready",
            PlatformError::Upstream { code: -605, .. } => "soop_room_password",
            PlatformError::Upstream { code: -607, .. } => "soop_room_password_invalid",
            PlatformError::Upstream { code: -606, .. } => "soop_login",
            PlatformError::Upstream { code: -611, .. } => "soop_storage",
            PlatformError::Upstream { code: -612, .. } => "soop_record_denied",
            PlatformError::Upstream { code: -613, .. } => "soop_watch_denied",
            PlatformError::Upstream {
                code: -608 | -610, ..
            } => "soop_restricted",
            PlatformError::Upstream { code: -614, .. } => "soop_subscription",
            PlatformError::Upstream { code: -615, .. } => "soop_age",
            PlatformError::Upstream { code: -616, .. } => "soop_region",
            PlatformError::Upstream { code: -618, .. } => "soop_service",
            PlatformError::Upstream { code: -619, .. } => "soop_follow_denied",
            PlatformError::PageAccessDenied(_) | PlatformError::Upstream { .. } => {
                "platform_upstream"
            }
            PlatformError::Network(_) => "network",
            PlatformError::Parse(_) => "parse",
            PlatformError::Throttled { .. } | PlatformError::UpstreamRateLimited { .. } => {
                "platform_throttled"
            }
            PlatformError::Proxy(blocked) => match blocked.code.as_str() {
                "proxy_unavailable" => "proxy_unavailable",
                "proxy_config" => "proxy_config",
                "proxy_restricted" => "proxy_restricted",
                "proxy_stale" => "proxy_stale",
                _ => "proxy_unknown",
            },
        }
    }

    /// 已经到达源站且明确受限时，不得借补档、辅助探测或换 CDN 继续请求。
    pub(crate) fn prevents_alternate(&self) -> bool {
        self.is_rate_limited()
            || self.is_auth_expired()
            || self.is_risk_blocked()
            || matches!(
                self,
                Self::Upstream {
                    code: 401 | 403 | -616..=-605,
                    ..
                }
            )
    }

    /// 是否是代理路由层给出的阻断/拒绝（区别于普通网络错误）。
    pub fn is_proxy_blocked(&self) -> bool {
        matches!(self, PlatformError::Proxy(_))
    }

    /// 本地冷却剩余秒数或上游限流要求的等待秒数。
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            PlatformError::Throttled { retry_after }
            | PlatformError::UpstreamRateLimited { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    /// 限流或网络抖动：值得退避后再试，而不是当成房间本身出错。
    ///
    /// 这个判断比 [`Self::is_rate_limited`] 宽：单房间遇到网络错误时
    /// 也应该退避，不要立刻把失败算到房间头上。
    pub fn is_throttle(&self) -> bool {
        match self {
            PlatformError::Network(_) => true,
            PlatformError::Upstream { code, .. } => {
                matches!(*code, -352 | -412 | -429 | 412 | 429)
            }
            PlatformError::Throttled { .. } | PlatformError::UpstreamRateLimited { .. } => true,
            _ => false,
        }
    }

    /// 平台是否明确要求「慢一点」。
    ///
    /// 只认 429/412、B 站风控码和带秒数的 Throttled；普通超时、DNS、
    /// 5xx 都不算。批量检查用它决定「整平台冷却」还是「降级单查」：
    /// 普通网络故障不该让整个平台停 30 秒。
    pub fn is_rate_limited(&self) -> bool {
        match self {
            PlatformError::Throttled { .. } | PlatformError::UpstreamRateLimited { .. } => true,
            PlatformError::Upstream { code, .. } => {
                matches!(*code, -352 | -412 | -429 | 412 | 429)
            }
            _ => false,
        }
    }

    /// 平台明确返回「登录态失效」。
    ///
    /// 抖音是 8，B 站是 -101，斗鱼关注列表未登录是 -1；有些接口只在
    /// message 里写「未登录」/「登录态失效」。这类错误只说明批量接口
    /// 不能再用当前 Cookie，不代表平台在风控：应降级到匿名单房检查，
    /// 让监控继续更新，同时等账号维护循环复验/轮换 Cookie。
    pub fn is_auth_expired(&self) -> bool {
        match self {
            PlatformError::PageAccessDenied(_) => true,
            PlatformError::Upstream { code, message } => {
                // 905 是虎牙 WUP 的登录态无效/票据失效（实测无效 udb_uid 或过期 Cookie）；
                // 20003/401/403 是抖音直播关注在播接口的未登录/登录态失效。
                let lower = message.to_ascii_lowercase();
                matches!(*code, 8 | -101 | -1 | 905 | 20003 | 401 | 403)
                    || message.contains("未登录")
                    || message.contains("登录态失效")
                    || message.contains("请登录")
                    || lower.contains("not login")
                    || lower.contains("doesn't login")
            }
            _ => false,
        }
    }

    /// 平台明确返回「风控拦截」，而不是登录态失效。
    ///
    /// 抖音关注页被拦截时返回 10011/10012/10013。这时逐房降级只会把
    /// N 个请求变成新的风控证据，应像限流一样整平台冷却，等接口恢复。
    pub fn is_risk_blocked(&self) -> bool {
        match self {
            PlatformError::Upstream { code, message } => {
                matches!(*code, 10011..=10013) || {
                    let lower = message.to_ascii_lowercase();
                    lower.contains("blocked")
                        || message.contains("风控")
                        || message.contains("频繁")
                }
            }
            _ => false,
        }
    }
}

#[async_trait]
pub trait PlatformAdapter: Send + Sync {
    fn id(&self) -> PlatformId;
    /// 域名/URL 是否属于本平台
    fn matches(&self, url: &Url) -> bool;
    /// 纯本地解析：观众可零网络把房间加进列表
    fn resolve(&self, input: &str) -> Option<RoomRef>;
    async fn room_info(&self, room: &RoomRef) -> Result<RoomInfo, PlatformError>;
    /// qn 为期望清晰度，平台可能返回更低的档位（未登录/无权限）。
    /// 同时返回平台真实画质清单，供前端原样展示。
    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, PlatformError>;
    /// 只需要线路的调用方（录制、观看管线）继续用这个便捷方法。
    #[allow(dead_code)] // 集成测试仍直接调用它；生产路径走 broker 的 StreamPlan 缓存。
    async fn stream_groups(
        &self,
        room: &RoomRef,
        qn: u32,
    ) -> Result<Vec<StreamGroup>, PlatformError> {
        Ok(self.stream_plan(room, qn).await?.groups)
    }
}

fn registry() -> &'static Vec<Arc<dyn PlatformAdapter>> {
    static REGISTRY: OnceLock<Vec<Arc<dyn PlatformAdapter>>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        vec![
            Arc::new(bilibili::BilibiliAdapter::new()) as Arc<dyn PlatformAdapter>,
            Arc::new(douyu::DouyuAdapter::new()) as Arc<dyn PlatformAdapter>,
            Arc::new(huya::HuyaAdapter::new()),
            Arc::new(douyin::DouyinAdapter::new()),
            Arc::new(soop::Soop),
        ]
    })
}

pub(crate) fn is_registered(platform: &str) -> bool {
    registry().iter().any(|adapter| adapter.id() == platform)
}

/// 当前注册的平台 ID（顺序与 registry 一致），供配置校验/前端选项使用。
pub(crate) fn registered_ids() -> Vec<String> {
    registry()
        .iter()
        .map(|adapter| adapter.id().to_string())
        .collect()
}

/// 把用户输入（房间号 / 短号 / 直播链接）解析成房间引用。
pub fn resolve_input(input: &str) -> Result<RoomRef, PlatformError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(PlatformError::Unsupported("输入为空".into()));
    }

    // 只把 http(s) 当链接；`douyu:9999` 这类显式前缀交给各平台适配器。
    let parsed = Url::parse(raw)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    if let Some(url) = &parsed {
        for adapter in registry() {
            if adapter.matches(url) {
                return adapter.resolve(raw).ok_or_else(|| {
                    PlatformError::Unsupported(crate::logging::redact_url_secrets(raw))
                });
            }
        }
        return Err(PlatformError::Unsupported(format!(
            "暂不支持的直播地址：{}",
            crate::logging::redact_url_secrets(raw)
        )));
    }

    for adapter in registry() {
        if let Some(room) = adapter.resolve(raw) {
            return Ok(room);
        }
    }
    Err(PlatformError::Unsupported(format!(
        "无法识别的输入：{}",
        crate::logging::redact_url_secrets(raw)
    )))
}

/// 按平台取适配器；未知平台返回错误而不是 panic。
pub fn adapter_for(platform: &str) -> Result<Arc<dyn PlatformAdapter>, PlatformError> {
    registry()
        .iter()
        .find(|adapter| adapter.id() == platform)
        .cloned()
        .ok_or_else(|| PlatformError::Unsupported(platform.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{resolve_input, PlatformError};

    #[test]
    fn rate_limited_only_matches_explicit_platform_requests() {
        assert!(PlatformError::Throttled { retry_after: 30 }.is_rate_limited());
        assert!(PlatformError::Upstream {
            code: -352,
            message: "risk control".into()
        }
        .is_rate_limited());
        assert!(!PlatformError::Network("timeout".into()).is_rate_limited());
        assert!(!PlatformError::Parse("bad json".into()).is_rate_limited());
        assert!(!PlatformError::RoomNotFound("42".into()).is_rate_limited());
    }

    #[test]
    fn auth_expiry_is_separate_from_risk_blocking() {
        for (code, message) in [
            (8, "not login"),
            (-101, "账号未登录"),
            (-1, "未登录"),
            (905, ""),
            (20003, ""),
            (401, ""),
            (403, ""),
            (0, "User doesn't login"),
            (0, "请登录后进入直播间"),
        ] {
            let err = PlatformError::Upstream {
                code,
                message: message.into(),
            };
            assert!(err.is_auth_expired(), "code {code} 应判登录态失效");
            assert!(!err.is_risk_blocked(), "code {code} 不是风控");
        }

        let blocked = PlatformError::Upstream {
            code: 10011,
            message: "blocked".into(),
        };
        assert!(blocked.is_risk_blocked());
        assert!(!blocked.is_auth_expired());

        let server = PlatformError::Upstream {
            code: 500,
            message: "server error".into(),
        };
        assert!(!server.is_auth_expired());
        assert!(!server.is_risk_blocked());
        assert!(!PlatformError::Network("timeout".into()).is_auth_expired());
    }

    #[test]
    fn generic_network_errors_still_back_off_per_room() {
        assert!(PlatformError::Network("timeout".into()).is_throttle());
        assert!(!PlatformError::Network("timeout".into()).is_rate_limited());
    }

    #[test]
    fn unsupported_input_never_echoes_query_userinfo_or_headers() {
        for input in [
            "https://u:MARK@example.invalid/live?key=MARK",
            "Cookie: sid=MARK",
        ] {
            let err = resolve_input(input).unwrap_err();
            assert_eq!(err.code(), "platform_unsupported");
            assert!(!err.to_string().contains("MARK"));
        }
    }

    #[test]
    fn explicit_platform_prefix_is_not_treated_as_url() {
        let room = resolve_input("douyu:9999").expect("显式斗鱼前缀应可解析");
        assert_eq!(room.platform, "douyu");
        assert_eq!(room.room_key, "9999");
        assert_eq!(room.canonical_url, "https://www.douyu.com/9999");
    }
}
