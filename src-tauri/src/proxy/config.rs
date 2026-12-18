//! 分平台代理的持久配置：读取、规范化、校验与写锁。
//!
//! 只负责三项设置键（`network.proxy_*`）的解析和规范化；运行时状态、暂停记录格式和
//! 探测由 proxy 模块其它文件维护。错误信息一律不回显用户原始输入，避免把含凭据的
//! 地址带到界面或日志里。

use omnirec_ipc::ProxyDraft;

use crate::db::Db;

pub const KEY_PROXY_ENABLED: &str = "network.proxy_enabled";
pub const KEY_PROXY_URL: &str = "network.proxy_url";
pub const KEY_PROXY_PLATFORMS: &str = "network.proxy_platforms";

/// 配置写入、暂停记录清理和快照发布的串行锁；暂停记录与设置保存共用。
/// 约定：持有本锁后同步调用 `ProxyManager::apply`，apply 内不得再次加锁。
pub static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const MAX_PROXY_URL_LEN: usize = 2048;

/// 解析后的代理配置。
///
/// `error` 取值：`storage`、`unreadable`、`invalid_scope`、`invalid_address`。
/// 读取范围类错误（存储读失败、开关不可判定、平台列表异常）时 `platforms` 为全部可能
/// 平台，`enabled` 为 true；仅地址损坏时 `platforms` 为已勾选的合法平台。`url` 永远是
/// 规范形式或空串，不会携带损坏原文。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    pub enabled: bool,
    pub url: String,
    pub platforms: Vec<String>,
    pub error: Option<String>,
}

impl ProxyConfig {
    pub(crate) fn is_storage_error(&self) -> bool {
        self.error.as_deref() == Some("storage")
    }
}

/// 读库失败时的保守配置：按全部平台可能受影响的暂停范围处理，不采用旧库默认关闭。
pub(crate) fn storage_error_config() -> ProxyConfig {
    ProxyConfig {
        enabled: true,
        url: String::new(),
        platforms: known_platforms(),
        error: Some("storage".into()),
    }
}

/// 当前注册表里的全部平台 ID（排序去重）。
pub(crate) fn known_platforms() -> Vec<String> {
    let mut ids = crate::platform::registered_ids();
    ids.sort();
    ids.dedup();
    ids
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// 校验平台列表：拒绝未知 ID，返回排序去重后的结果。
pub(crate) fn normalize_platforms(platforms: &[String]) -> Result<Vec<String>, String> {
    let known = known_platforms();
    let mut out = Vec::with_capacity(platforms.len());
    for platform in platforms {
        if !known.iter().any(|id| id == platform) {
            return Err("代理平台列表包含未知平台".into());
        }
        out.push(platform.clone());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn parse_platforms_json(raw: &str) -> Result<Vec<String>, String> {
    let list: Vec<String> =
        serde_json::from_str(raw).map_err(|_| "代理平台列表格式无效".to_string())?;
    normalize_platforms(&list)
}

fn valid_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 || !domain.is_ascii() {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn port_error() -> String {
    "代理地址必须显式指定 1–65535 的有效端口".into()
}

/// 规范化并校验代理地址。
///
/// 只接受 `http://` 与 `https://`、有效主机、显式 1–65535 端口和可选根路径；拒绝控制
/// 字符、空白、反斜杠、用户信息、非根路径、查询与片段。保留显式 80/443 与 IPv6 方括号，
/// 规范主机大小写并去掉末尾根路径。错误文案不回显原文。
pub fn normalize(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("代理地址不能为空".into());
    }
    if raw.len() > MAX_PROXY_URL_LEN {
        return Err("代理地址过长".into());
    }
    if raw
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return Err("代理地址不能包含空白、控制字符或反斜杠".into());
    }
    let Some(scheme_end) = raw.find("://") else {
        return Err("代理地址必须使用 http:// 或 https:// 并包含主机和端口".into());
    };
    let raw_scheme = &raw[..scheme_end];
    let scheme = if raw_scheme.eq_ignore_ascii_case("http") {
        "http"
    } else if raw_scheme.eq_ignore_ascii_case("https") {
        "https"
    } else {
        return Err("代理地址只支持 http:// 或 https://".into());
    };
    let rest = &raw[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    if !(tail.is_empty() || tail == "/") {
        return Err("代理地址不能包含路径、查询或片段，只允许可选根路径".into());
    }
    if authority.is_empty() {
        return Err("代理地址缺少主机名".into());
    }
    if authority.contains('@') {
        return Err("代理地址不能包含用户名或密码".into());
    }

    // 先从未规范化原文中识别显式端口，避免默认端口被解析库省略。
    let (raw_host, raw_port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err("代理主机名无效".into());
        };
        let host = &after_open[..close];
        let after = &after_open[close + 1..];
        let Some(port) = after.strip_prefix(':') else {
            return Err(port_error());
        };
        (host, port)
    } else {
        let mut parts = authority.split(':');
        let host = parts.next().unwrap_or("");
        let Some(port) = parts.next() else {
            return Err(port_error());
        };
        if parts.next().is_some() {
            return Err(port_error());
        }
        if host.is_empty() {
            return Err("代理地址缺少主机名".into());
        }
        (host, port)
    };
    if raw_host.is_empty() {
        return Err("代理主机名无效".into());
    }
    // 前端接受前导零的十进制端口；这里按数值解析归一，仅拒绝非十进制、0 与溢出。
    if raw_port.is_empty() || !raw_port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(port_error());
    }
    let port: u16 = raw_port.parse().map_err(|_| port_error())?;
    if port == 0 {
        return Err(port_error());
    }

    let parsed = url::Url::parse(raw).map_err(|_| "代理地址格式无效".to_string())?;
    if parsed.scheme() != scheme
        || parsed.username() != ""
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.port_or_known_default() != Some(port)
    {
        return Err("代理地址格式无效".into());
    }
    let host = match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            let domain = domain.to_ascii_lowercase();
            if !valid_domain(&domain) {
                return Err("代理主机名无效".into());
            }
            domain
        }
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => format!("[{ip}]"),
        None => return Err("代理主机名无效".into()),
    };
    // 方括号形式必须对应 IPv6；未加方括号的 IPv6 已在端口分割阶段被拒绝。
    if authority.starts_with('[') != host.starts_with('[') {
        return Err("代理主机名无效".into());
    }
    Ok(format!("{scheme}://{host}:{port}"))
}

/// 校验启用状态下的完整草稿，返回可持久化的配置；允许零个平台。
pub fn validate(draft: &ProxyDraft) -> Result<ProxyConfig, String> {
    let url = normalize(&draft.url)?;
    let platforms = normalize_platforms(&draft.platforms)?;
    Ok(ProxyConfig {
        enabled: true,
        url,
        platforms,
        error: None,
    })
}

fn scoped_error(error: &'static str, platforms: Vec<String>, url: String) -> ProxyConfig {
    ProxyConfig {
        enabled: true,
        url,
        platforms,
        error: Some(error.to_string()),
    }
}

/// 读取持久配置并判定错误范围。
///
/// * 三个键全不存在：旧库默认关闭，不写回任何值。
/// * 开关明确为关闭：普通直连；损坏的地址/平台在返回值里清空，不阻断修复。
/// * 开关开启：地址损坏只暂停已选平台（`invalid_address`）；平台列表缺失/损坏/含未知 ID
///   时范围不可判定，暂停全部可能平台（`invalid_scope`）。
/// * 开关缺失或不可解析（`unreadable`）、整表读取失败（`storage`）：暂停全部可能平台，
///   不采用默认值。
pub fn load(db: &Db) -> ProxyConfig {
    match db.all_settings() {
        Ok(stored) => from_stored(&stored),
        Err(_) => storage_error_config(),
    }
}

/// 从同一份设置快照判定代理配置，供读取与保存共用，避免两次查询看到不同版本。
pub(crate) fn from_stored(stored: &std::collections::HashMap<String, String>) -> ProxyConfig {
    let enabled_raw = stored.get(KEY_PROXY_ENABLED).map(String::as_str);
    let url_raw = stored.get(KEY_PROXY_URL).map(String::as_str);
    let platforms_raw = stored.get(KEY_PROXY_PLATFORMS).map(String::as_str);
    if enabled_raw.is_none() && url_raw.is_none() && platforms_raw.is_none() {
        return ProxyConfig::default();
    }

    let Some(enabled) = enabled_raw.and_then(parse_bool) else {
        return scoped_error("unreadable", known_platforms(), String::new());
    };
    if !enabled {
        // 明确关闭：地址或列表损坏都不影响普通直连，也不把原文回传前端。
        let url = url_raw
            .and_then(|raw| normalize(raw).ok())
            .unwrap_or_default();
        let platforms = platforms_raw
            .and_then(|raw| parse_platforms_json(raw).ok())
            .unwrap_or_default();
        return ProxyConfig {
            enabled: false,
            url,
            platforms,
            error: None,
        };
    }

    let url_result = url_raw.map(normalize);
    let safe_url = match &url_result {
        Some(Ok(url)) => url.clone(),
        _ => String::new(),
    };
    let platforms_result = platforms_raw.map(parse_platforms_json);
    match (platforms_result, url_result) {
        (Some(Ok(platforms)), Some(Ok(url))) => ProxyConfig {
            enabled: true,
            url,
            platforms,
            error: None,
        },
        (Some(Err(_)), _) => scoped_error("invalid_scope", known_platforms(), safe_url),
        (None, _) => scoped_error("invalid_scope", known_platforms(), safe_url),
        (Some(Ok(platforms)), Some(Err(_))) => {
            scoped_error("invalid_address", platforms, String::new())
        }
        (Some(Ok(platforms)), None) => scoped_error("invalid_address", platforms, String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        Db::open(std::path::Path::new(":memory:")).expect("内存库")
    }

    #[test]
    fn normalize_keeps_explicit_ports_and_ipv6_brackets() {
        for (raw, expected) in [
            ("http://127.0.0.1:7890", "http://127.0.0.1:7890"),
            (
                "https://proxy.example.com:443",
                "https://proxy.example.com:443",
            ),
            ("http://proxy.example.com:80", "http://proxy.example.com:80"),
            ("http://[::1]:8080", "http://[::1]:8080"),
            (
                "HTTP://Proxy.Example.COM:8080/",
                "http://proxy.example.com:8080",
            ),
            ("http://[2001:DB8::1]:443/", "http://[2001:db8::1]:443"),
            ("http://localhost:1", "http://localhost:1"),
            ("https://192.168.1.10:65535", "https://192.168.1.10:65535"),
            // 前导零十进制端口按数值归一，显式默认端口仍保留。
            (
                "http://proxy.example.com:080",
                "http://proxy.example.com:80",
            ),
            ("https://[::1]:00443", "https://[::1]:443"),
            ("http://127.0.0.1:0007890", "http://127.0.0.1:7890"),
        ] {
            assert_eq!(normalize(raw).unwrap(), expected, "样例 {raw}");
        }
    }

    #[test]
    fn normalize_rejects_invalid_forms_without_echoing_input() {
        let cases = [
            "",
            "  ",
            "127.0.0.1:7890",
            "proxy.example.com:8080",
            "socks5://127.0.0.1:1080",
            "pac+http://proxy.example.com:8080",
            "ftp://proxy.example.com:21",
            "http://user:topsecret@proxy.example.com:8080",
            "http://user@proxy.example.com:8080",
            "http://@proxy.example.com:8080",
            "http://proxy.example.com:8080/path",
            "http://proxy.example.com:8080//",
            "http://proxy.example.com:8080/?x=1",
            "http://proxy.example.com:8080?x=1",
            "http://proxy.example.com:8080#frag",
            "http://proxy.example.com:8080\\foo",
            "http://proxy.example.com",
            "http://proxy.example.com/",
            "http://[::1]",
            "http://proxy.example.com:0",
            "http://proxy.example.com:65536",
            "http://proxy.example.com:99999",
            "http://proxy.example.com:abc",
            "http://proxy.example.com:",
            "http://proxy.example.com:+80",
            "http://proxy.example.com:-80",
            "http://proxy.example.com:0x50",
            "http://proxy.example.com:00000",
            "http://proxy.example.com:00065536",
            "http://proxy.example.com:80:90",
            "http://-bad.example.com:80",
            "http://bad-.example.com:80",
            "http://a..b.example.com:80",
            "http://bad_host.example.com:80",
            "http://:8080",
            "http://[::1:8080",
            "http://[]:8080",
            "http://[gggg::1]:8080",
            "http://proxy.example.com:8080\nX: y",
        ];
        for raw in cases {
            let err = normalize(raw).expect_err(&format!("应拒绝：{raw:?}"));
            assert!(!err.contains("topsecret"), "错误不能回显原文：{err}");
            assert!(!err.contains(raw.trim()) || raw.trim().is_empty());
        }
    }

    #[test]
    fn validate_sorts_dedups_platforms_and_rejects_unknown() {
        let cfg = validate(&ProxyDraft {
            url: "HTTP://127.0.0.1:7890/".into(),
            platforms: vec![
                "huya".into(),
                "bilibili".into(),
                "huya".into(),
                "douyu".into(),
            ],
        })
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.url, "http://127.0.0.1:7890");
        assert_eq!(cfg.platforms, vec!["bilibili", "douyu", "huya"]);
        assert_eq!(cfg.error, None);

        let empty = validate(&ProxyDraft {
            url: "http://127.0.0.1:7890".into(),
            platforms: vec![],
        })
        .unwrap();
        assert!(empty.platforms.is_empty(), "允许启用但零勾选");

        assert!(validate(&ProxyDraft {
            url: "http://127.0.0.1:7890".into(),
            platforms: vec!["unknown".into()],
        })
        .is_err());
        assert!(validate(&ProxyDraft {
            url: "".into(),
            platforms: vec![],
        })
        .is_err());
    }

    #[test]
    fn load_missing_keys_uses_legacy_default_disabled() {
        let db = db();
        let cfg = load(&db);
        assert_eq!(cfg, ProxyConfig::default());
        let stored = db.all_settings().unwrap();
        for key in [KEY_PROXY_ENABLED, KEY_PROXY_URL, KEY_PROXY_PLATFORMS] {
            assert_eq!(stored.get(key), None, "读取不得写回默认值");
        }
    }

    #[test]
    fn load_normalizes_valid_enabled_config() {
        let db = db();
        db.set_setting(KEY_PROXY_ENABLED, "true").unwrap();
        db.set_setting(KEY_PROXY_URL, "HTTPS://Proxy.Example.com:443/")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["douyu","bilibili","douyu"]"#)
            .unwrap();
        let cfg = load(&db);
        assert!(cfg.enabled);
        assert_eq!(cfg.url, "https://proxy.example.com:443");
        assert_eq!(cfg.platforms, vec!["bilibili", "douyu"]);
        assert_eq!(cfg.error, None);
    }

    #[test]
    fn load_disabled_stays_direct_even_with_corrupt_values() {
        let db = db();
        db.set_setting(KEY_PROXY_ENABLED, "false").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://user:secret@proxy.example.com:99999")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, "not json").unwrap();
        let cfg = load(&db);
        assert!(!cfg.enabled);
        assert_eq!(cfg.url, "");
        assert!(cfg.platforms.is_empty());
        assert_eq!(cfg.error, None);

        db.set_setting(KEY_PROXY_URL, "HTTP://127.0.0.1:80/")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["huya","huya"]"#)
            .unwrap();
        let cfg = load(&db);
        assert!(!cfg.enabled);
        assert_eq!(cfg.url, "http://127.0.0.1:80", "关闭时保留合法地址");
        assert_eq!(cfg.platforms, vec!["huya"], "关闭时保留合法勾选");
        assert_eq!(cfg.error, None);
    }

    #[test]
    fn load_enabled_corrupt_address_pauses_only_selected_platforms() {
        let db = db();
        db.set_setting(KEY_PROXY_ENABLED, "true").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://user:secret@host:0/path")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["huya","bilibili"]"#)
            .unwrap();
        let cfg = load(&db);
        assert!(cfg.enabled);
        assert_eq!(cfg.url, "", "不得回传含凭据的损坏值");
        assert_eq!(cfg.platforms, vec!["bilibili", "huya"]);
        assert_eq!(cfg.error.as_deref(), Some("invalid_address"));

        db.set_setting(KEY_PROXY_URL, "not a url").unwrap();
        let cfg = load(&db);
        assert_eq!(cfg.error.as_deref(), Some("invalid_address"));
        assert_eq!(cfg.platforms, vec!["bilibili", "huya"]);
    }

    #[test]
    fn load_scope_errors_pause_all_possible_platforms() {
        let db = db();
        let all = known_platforms();
        db.set_setting(KEY_PROXY_ENABLED, "true").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://127.0.0.1:7890")
            .unwrap();

        // 列表缺失
        let cfg = load(&db);
        assert_eq!(cfg.error.as_deref(), Some("invalid_scope"));
        assert_eq!(cfg.platforms, all);
        assert_eq!(cfg.url, "http://127.0.0.1:7890");

        // 非法 JSON
        db.set_setting(KEY_PROXY_PLATFORMS, "{bad").unwrap();
        let cfg = load(&db);
        assert_eq!(cfg.error.as_deref(), Some("invalid_scope"));
        assert_eq!(cfg.platforms, all);

        // 未知平台 ID 不能被悄悄丢弃
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["bilibili","newplatform"]"#)
            .unwrap();
        let cfg = load(&db);
        assert_eq!(cfg.error.as_deref(), Some("invalid_scope"));
        assert_eq!(cfg.platforms, all);
    }

    #[test]
    fn load_unreadable_switch_or_missing_switch_pauses_all() {
        let db = db();
        let all = known_platforms();
        db.set_setting(KEY_PROXY_URL, "http://127.0.0.1:7890")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, r#"["bilibili"]"#)
            .unwrap();
        let cfg = load(&db);
        assert_eq!(cfg.error.as_deref(), Some("unreadable"));
        assert!(cfg.enabled);
        assert_eq!(cfg.platforms, all);
        assert_eq!(cfg.url, "");

        db.set_setting(KEY_PROXY_ENABLED, "maybe").unwrap();
        let cfg = load(&db);
        assert_eq!(cfg.error.as_deref(), Some("unreadable"));
        assert_eq!(cfg.platforms, all);
    }

    #[test]
    fn load_storage_failure_pauses_all_without_writing_defaults() {
        let db = db();
        db.exec_batch_for_test("DROP TABLE app_setting;").unwrap();
        let cfg = load(&db);
        assert!(cfg.enabled);
        assert_eq!(cfg.error.as_deref(), Some("storage"));
        assert_eq!(cfg.platforms, known_platforms());
        assert_eq!(cfg.url, "");
    }

    #[test]
    fn load_tolerates_numeric_booleans_like_settings() {
        let db = db();
        db.set_setting(KEY_PROXY_ENABLED, "0").unwrap();
        db.set_setting(KEY_PROXY_URL, "http://127.0.0.1:7890")
            .unwrap();
        db.set_setting(KEY_PROXY_PLATFORMS, "[]").unwrap();
        let cfg = load(&db);
        assert!(!cfg.enabled);
        assert_eq!(cfg.error, None);
    }
}
