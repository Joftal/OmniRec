//! 账号凭据：Cookie 的标准化、按平台存取，以及注入 HTTP 请求的入口。
//!
//! 落库时由 db 层用 AES-256-GCM 加密（enc:v1: 前缀，密钥见 secret.rs），
//! 这一层拿到的 cookie 始终是明文，只管解析、合并、按域名分发。

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

static STORE: OnceLock<RwLock<BTreeMap<String, String>>> = OnceLock::new();
/// 凭据状态（ok / suspended / expired）随数据库恢复，单独缓存，查询时无需解密 Cookie。
static STATUS: OnceLock<RwLock<BTreeMap<String, String>>> = OnceLock::new();
static GENERATIONS: OnceLock<RwLock<BTreeMap<String, u64>>> = OnceLock::new();

fn store() -> &'static RwLock<BTreeMap<String, String>> {
    STORE.get_or_init(|| RwLock::new(BTreeMap::new()))
}

fn status_store() -> &'static RwLock<BTreeMap<String, String>> {
    STATUS.get_or_init(|| RwLock::new(BTreeMap::new()))
}

fn generations() -> &'static RwLock<BTreeMap<String, u64>> {
    GENERATIONS.get_or_init(|| RwLock::new(BTreeMap::new()))
}

pub(crate) fn generation(platform: &str) -> u64 {
    generations()
        .read()
        .expect("凭据代次被污染")
        .get(platform)
        .copied()
        .unwrap_or(0)
}

fn advance_generation(platform: &str) {
    let mut versions = generations().write().expect("凭据代次被污染");
    let version = versions.entry(platform.to_owned()).or_default();
    *version = version.wrapping_add(1);
}

/// 启动时把库里的凭据灌进内存，之后 HTTP 层直接按 URL 取用。
pub fn load_from_db(db: &crate::db::Db) {
    if let Err(err) = try_load_from_db(db) {
        tracing::warn!(error = %err, "读取账号凭据失败");
    }
}

/// Upgrade confirmation needs the actual outcome, including row conversion errors.
pub(crate) fn try_load_from_db(db: &crate::db::Db) -> Result<(), crate::error::AppError> {
    let rows = db.credentials()?;
    let mut guard = store().write().expect("凭据表被污染");
    let mut statuses = status_store().write().expect("凭据状态表被污染");
    guard.clear();
    statuses.clear();
    for row in rows {
        statuses.insert(row.platform.clone(), row.status);
        guard.insert(row.platform, row.cookie);
    }
    tracing::info!(count = guard.len(), "已加载账号凭据");
    Ok(())
}

pub fn set(platform: &str, cookie: &str) {
    store()
        .write()
        .expect("凭据表被污染")
        .insert(platform.to_string(), cookie.to_string());
    set_status(platform, "ok");
    advance_generation(platform);
}

pub fn remove(platform: &str) {
    store().write().expect("凭据表被污染").remove(platform);
    status_store()
        .write()
        .expect("凭据状态表被污染")
        .remove(platform);
    advance_generation(platform);
}

/// 只在明确拒绝短票、长期凭据尚可重试时暂停自动注入。保留登录资料供维护循环复验。
pub(crate) fn is_suspended(platform: &str) -> bool {
    status_store()
        .read()
        .expect("凭据状态表被污染")
        .get(platform)
        .is_some_and(|status| status == "suspended")
}

/// 同步凭据状态；持久状态由调用方先写进数据库。
pub fn set_status(platform: &str, status: &str) {
    let previous = status_store()
        .write()
        .expect("凭据状态表被污染")
        .insert(platform.to_string(), status.to_string());
    if previous.as_deref() != Some(status) {
        advance_generation(platform);
    }
}

pub(crate) fn has(platform: &str) -> bool {
    store().read().expect("凭据表被污染").contains_key(platform)
}

/// 只有 Cookie 存在且状态为 ok 才算登录态可用。
pub fn is_ok(platform: &str) -> bool {
    if !has(platform) {
        return false;
    }
    status_store()
        .read()
        .expect("凭据状态表被污染")
        .get(platform)
        .is_some_and(|status| status == "ok")
}

pub fn get(platform: &str) -> Option<String> {
    store().read().expect("凭据表被污染").get(platform).cloned()
}

/// 按请求 URL 的域名找对应平台的 Cookie。
///
/// 只认平台自己的 HTTPS 接口域名：流地址落在 CDN（bilivideo.com、douyucdn.cn 等）上，
/// 不该把登录态发给第三方节点，也绝不通过明文 HTTP 发送登录态。
pub fn cookie_for_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_lowercase();
    let platform = platform_for_host(&host)?;
    // 已标记过期的 Cookie 不再发给平台接口：斗鱼在过期态会按匿名封顶画质，
    // 但把失效登录态继续带上可能触发风控。需要复验/续期的地方都直接读
    // credential::get(row.cookie)，不依赖这里的自动注入。
    if !is_ok(platform) {
        return None;
    }
    get(platform)
}

pub fn platform_for_host(host: &str) -> Option<&'static str> {
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let matches = |suffix: &str| host == suffix || host.ends_with(&format!(".{suffix}"));
    if matches("bilibili.com") || matches("b23.tv") {
        Some("bilibili")
    } else if matches("douyu.com") || matches("douyu.tv") {
        Some("douyu")
    } else if matches("huya.com") {
        Some("huya")
    } else if matches("douyin.com") || matches("iesdouyin.com") {
        // 注意不要把 douyincdn.com 映射成 douyin：流地址落在第三方 CDN，
        // 自动注入会把账号 Cookie 发给 CDN。取流侧只带 Referer/UA。
        Some("douyin")
    } else {
        None
    }
}

/// 兼容用户从整理文件里直接复制的「哔哩哔哩：SESSDATA=…」格式。
fn strip_platform_prefix(text: &str) -> &str {
    for label in [
        "哔哩哔哩",
        "B站",
        "斗鱼",
        "虎牙",
        "抖音",
        "bilibili",
        "Bilibili",
        "douyu",
        "huya",
        "douyin",
    ] {
        if let Some(rest) = text.strip_prefix(label) {
            // 兼容从整理文件里复制的「哔哩哔哩Cookie：…」「Bilibili Cookie: …」。
            let rest = rest.trim_start();
            let rest = rest
                .strip_prefix("Cookie")
                .or_else(|| rest.strip_prefix("cookie"))
                .unwrap_or(rest)
                .trim_start();
            if let Some(rest) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('：')) {
                let rest = rest.trim_start();
                if !rest.is_empty() {
                    return rest;
                }
            }
        }
    }
    text
}

/// 把用户粘贴的内容收敛成 a=1; b=2 形态。
///
/// 兼容：浏览器 DevTools 复制的一整行、只复制了 Cookie: 后面的值、
/// 以及从别处拷来的多行（有的工具按行输出 name=value;）。
pub fn normalize(raw: &str) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("Cookie 为空".into());
    }
    if text.len() > 16_384 {
        return Err("Cookie 过长（超过 16 KB）".into());
    }
    let text = text
        .strip_prefix("Cookie:")
        .or_else(|| text.strip_prefix("cookie:"))
        .unwrap_or(text);
    let text = strip_platform_prefix(text);
    let mut pairs: Vec<(String, String)> = Vec::new();
    for chunk in text.split(';') {
        for line in chunk.split('\n') {
            let piece = line.trim().trim_end_matches(',');
            if piece.is_empty() {
                continue;
            }
            let Some((name, value)) = piece.split_once('=') else {
                // 真实浏览器（如抖音网页）在 Cookie 头里可能携带 RFC 6265 无名/无值裸片段
                // （例如 `douyin.com;`）；单个不含空白与控制字符的裸片段直接忽略，
                // 仅当整段没有任何 name=value 或包含明显非 Cookie 文本时才报错。
                if !piece.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    continue;
                }
                return Err("无法识别的 Cookie 格式，请检查粘贴内容".into());
            };
            let name = name.trim();
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b'=' | b','))
            {
                return Err("Cookie 名称包含非法字符".into());
            }
            let value = value.trim();
            if !value.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
                return Err("Cookie 值仅支持可见 ASCII 字符，请重新从浏览器复制".into());
            }
            pairs.push((name.to_string(), value.to_string()));
        }
    }
    if pairs.is_empty() {
        return Err("Cookie 中没有 name=value".into());
    }
    let mut merged: Vec<(String, String)> = Vec::new();
    for (name, value) in pairs {
        match merged.iter_mut().find(|(existing, _)| existing == &name) {
            Some(slot) => slot.1 = value,
            None => merged.push((name, value)),
        }
    }
    Ok(merged
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; "))
}

/// 合并两段 Cookie，后来者覆盖同名项（扫码拿到的 Set-Cookie 要并进旧 Cookie）。
pub fn merge(base: &str, extra: &str) -> String {
    let mut map: Vec<(String, String)> = Vec::new();
    for part in [base, extra] {
        for chunk in part.split(';') {
            let piece = chunk.trim();
            if piece.is_empty() {
                continue;
            }
            if let Some((name, value)) = piece.split_once('=') {
                let name = name.trim().to_string();
                match map.iter_mut().find(|(existing, _)| existing == &name) {
                    Some(slot) => slot.1 = value.trim().to_string(),
                    None => map.push((name, value.trim().to_string())),
                }
            }
        }
    }
    map.into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 取单个 Cookie 的值；同名项保留最后一个（与 merge 的覆盖语义一致）。
pub fn value<'a>(cookie: &'a str, name: &str) -> Option<&'a str> {
    cookie
        .split(';')
        .filter_map(|chunk| chunk.split_once('='))
        .filter(|(key, _)| key.trim() == name)
        .map(|(_, value)| value.trim())
        .next_back()
}

/// 去掉指定 Cookie 项（例如换号时清掉旧号的 ac_time_value）。
pub fn without(cookie: &str, name: &str) -> String {
    cookie
        .split(';')
        .filter_map(|chunk| chunk.trim().split_once('='))
        .filter(|(key, _)| key.trim() != name)
        .map(|(key, value)| format!("{}={}", key.trim(), value.trim()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 是否具备自动续期所需的最小凭据（B 站：ac_time_value + bili_jct）。
pub fn has_refresh_token(cookie: &str) -> bool {
    value(cookie, "ac_time_value").is_some_and(|token| !token.is_empty())
        && value(cookie, "bili_jct").is_some_and(|token| !token.is_empty())
}

/// 给界面展示的条目名（不含值，避免把登录态渲染到屏幕上）。
pub fn names(cookie: &str) -> Vec<String> {
    let mut names: Vec<String> = cookie
        .split(';')
        .filter_map(|chunk| chunk.split_once('='))
        .map(|(name, _)| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_devtools_line() {
        let raw = "SESSDATA=abc%2Cdef; bili_jct=token; DedeUserID=42";
        assert_eq!(
            normalize(raw).unwrap(),
            "SESSDATA=abc%2Cdef; bili_jct=token; DedeUserID=42"
        );
    }

    #[test]
    fn strips_prefix_and_multiline() {
        let raw = "Cookie: dy_did=1\n; acf_uid=2;";
        assert_eq!(normalize(raw).unwrap(), "dy_did=1; acf_uid=2");
    }

    #[test]
    fn strips_platform_label_prefix() {
        assert_eq!(
            normalize("哔哩哔哩：SESSDATA=a; b=2").unwrap(),
            "SESSDATA=a; b=2"
        );
        assert_eq!(
            normalize("抖音: ttwid=x; uid_tt=y").unwrap(),
            "ttwid=x; uid_tt=y"
        );
        // 普通 Cookie 名里带平台字样不能被误删。
        assert_eq!(normalize("huya_uid=1; b=2").unwrap(), "huya_uid=1; b=2");
    }

    #[test]
    fn keeps_last_duplicate() {
        assert_eq!(normalize("a=1; b=2; a=3").unwrap(), "a=3; b=2");
    }

    #[test]
    fn ignores_nameless_cookie_tokens() {
        let raw = "uc_secure=load_success; douyin.com; sessionid=abc123";
        assert_eq!(
            normalize(raw).unwrap(),
            "uc_secure=load_success; sessionid=abc123"
        );
        // 带空格的整句非 Cookie 文本仍应报错。
        assert!(normalize("sessionid=abc; not a cookie phrase").is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(normalize("   ").is_err());
        assert!(normalize("SESSDATA").is_err());
        assert!(normalize("has space=1").is_err());
    }

    #[test]
    fn merge_overrides_by_name() {
        let base = "SESSDATA=old; bili_jct=j1; DedeUserID=42";
        let extra = "SESSDATA=new; sid=s9";
        assert_eq!(
            merge(base, extra),
            "SESSDATA=new; bili_jct=j1; DedeUserID=42; sid=s9"
        );
    }

    #[test]
    fn host_mapping_ignores_cdn() {
        assert_eq!(platform_for_host("api.live.bilibili.com"), Some("bilibili"));
        assert_eq!(platform_for_host("www.douyu.com:443"), Some("douyu"));
        assert_eq!(platform_for_host("d1--cn-gotcha09.bilivideo.com"), None);
        assert_eq!(platform_for_host("pull-flv-c13.douyincdn.com"), None);
        assert_eq!(platform_for_host("live.douyin.com"), Some("douyin"));
        assert_eq!(platform_for_host("example.com"), None);
    }

    #[test]
    fn cookie_only_goes_to_platform_hosts() {
        set("douyu", "dy_did=abc");
        assert_eq!(
            cookie_for_url("https://www.douyu.com/9999").as_deref(),
            Some("dy_did=abc")
        );
        // CDN 域名不匹配平台，避免把登录态发给第三方节点。
        assert_eq!(
            cookie_for_url("https://hw-tct.douyucdn.cn/live/x.flv"),
            None
        );
        remove("douyu");
        assert_eq!(cookie_for_url("https://www.douyu.com/9999"), None);
    }

    #[test]
    fn expired_cookie_is_not_injected() {
        set("huya", "x=1");
        set_status("huya", "expired");
        assert_eq!(
            cookie_for_url("https://www.huya.com/123"),
            None,
            "过期 Cookie 不能继续注入平台请求"
        );
        set_status("huya", "ok");
        assert!(cookie_for_url("https://www.huya.com/123").is_some());
        remove("huya");
    }

    #[test]
    fn strips_cookie_file_platform_prefix() {
        for raw in [
            "哔哩哔哩Cookie：buvid3=b; SESSDATA=s; bili_jct=j",
            "哔哩哔哩 Cookie: buvid3=b; SESSDATA=s; bili_jct=j",
            "Bilibili Cookie: buvid3=b; SESSDATA=s; bili_jct=j",
            "B站：buvid3=b; SESSDATA=s; bili_jct=j",
        ] {
            let normalized = normalize(raw).unwrap();
            assert_eq!(value(&normalized, "buvid3"), Some("b"), "raw={raw}");
            assert!(!names(&normalized).iter().any(|name| name.contains('：')));
        }
    }

    #[test]
    fn credential_status_gates_quality_access() {
        set("unit-status", "SESSDATA=x");
        assert!(is_ok("unit-status"));
        set_status("unit-status", "expired");
        assert!(!is_ok("unit-status"), "过期 Cookie 不能按登录态使用");
        set_status("unit-status", "ok");
        assert!(is_ok("unit-status"));
        remove("unit-status");
        assert!(!is_ok("unit-status"), "删掉 Cookie 后状态不再生效");
    }

    #[test]
    fn cookie_for_url_rejects_cleartext_http() {
        set("douyin", "sessionid=secret");
        assert_eq!(
            cookie_for_url("http://v.douyin.com/iAbCdEf/"),
            None,
            "明文 http 请求绝不能附带平台 Cookie"
        );
        assert_eq!(
            cookie_for_url("http://live.douyin.com/938611933111"),
            None,
            "明文 http 主站请求也不得附带 Cookie"
        );
        assert_eq!(
            cookie_for_url("https://live.douyin.com/938611933111").as_deref(),
            Some("sessionid=secret")
        );
        remove("douyin");
    }

    #[test]
    fn names_are_sorted_and_unique() {
        assert_eq!(
            names("bili_jct=x; SESSDATA=y; bili_jct=z"),
            vec!["SESSDATA".to_string(), "bili_jct".to_string()]
        );
    }

    #[test]
    fn rejects_non_ascii_and_never_echoes_secret_in_error() {
        let secret = "SUPER_SECRET_TOKEN_9981";
        let err = normalize(&format!("bad name={secret}")).unwrap_err();
        assert!(!err.contains(secret), "报错不得回显敏感凭据片段: {err}");
        assert!(!err.contains("bad name"), "报错不得回显原始字段名: {err}");

        let err_non_ascii = normalize("SESSDATA=中文值").unwrap_err();
        assert!(
            !err_non_ascii.contains("SESSDATA") && !err_non_ascii.contains("中文值"),
            "非 ASCII Cookie 应被拒且不得回显原文: {err_non_ascii}"
        );
        assert!(normalize("SESSDATA=abc\x07def").is_err());
    }
}
