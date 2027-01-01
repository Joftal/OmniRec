//! 媒体目标策略：平台 CDN 域名、端口、协议、敏感头范围与公网地址校验。

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use crate::proxy::fake_ip::{self, Tunnel};

use reqwest::header::{HeaderName, HeaderValue};
use url::{Host, Url};

/// 单条资源最多跟随的重定向次数。
pub(crate) const MAX_REDIRECTS: usize = 5;

/// 平台登记的媒体 CDN 域名后缀，按域名边界匹配。
pub(crate) fn platform_media_suffixes(platform: &str) -> &'static [&'static str] {
    match platform {
        "bilibili" => &[
            "bilivideo.com",
            "bilivideo.cn",
            "hdslb.com",
            "bilibili.com",
            "szbdyd.com",
            "acgvideo.com",
        ],
        "douyu" => &["douyucdn.cn", "douyucdn.com", "douyu.com"],
        "huya" => &["huya.com", "huyacdn.com"],
        "soop" => &["sooplive.com"],
        "douyin" => &[
            "douyincdn.com",
            "douyincdn.net",
            "douyin.com",
            "douyinvod.com",
        ],
        _ => &[],
    }
}

/// 拒绝原因统一映射为结构化错误码，文案不回显地址。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DenyReason {
    Scheme,
    Credentials,
    Host,
    Port,
    Domain,
    Address,
}

impl DenyReason {
    pub(crate) fn message(self) -> &'static str {
        match self {
            DenyReason::Scheme => "媒体地址协议不受支持",
            DenyReason::Credentials => "媒体地址包含不允许的凭据",
            DenyReason::Host => "媒体地址缺少有效主机",
            DenyReason::Port => "媒体地址端口不在允许范围",
            DenyReason::Domain => "媒体地址不在平台允许的域名范围",
            DenyReason::Address => "媒体目标属于本机、内网或特殊地址",
        }
    }
}

/// 候选地址的授权范围；子请求和重定向只能落在候选主机、端口或平台登记的 CDN 内。
#[derive(Clone, Debug)]
pub(crate) struct Policy {
    platform: String,
    candidate_host: String,
    pub(super) soop_identity: Option<u64>,
    pub(super) soop_broadcast: Option<String>,
    candidate_path: String,
    candidate_https_443: bool,
    douyin_flv_upgrade: bool,
    allow_loopback: bool,
}

impl Policy {
    /// 建立候选授权范围：生产只接受真实适配器给出的公网域名候选（标准端口）或平台登记 CDN；
    /// `allow_loopback` 仅由合成测试开启，且只放行回环地址。
    pub(crate) fn new(
        platform: &str,
        candidate: &Url,
        allow_loopback: bool,
    ) -> Result<Self, DenyReason> {
        if !matches!(candidate.scheme(), "http" | "https") {
            return Err(DenyReason::Scheme);
        }
        if !candidate.username().is_empty() || candidate.password().is_some() {
            return Err(DenyReason::Credentials);
        }
        let host = candidate.host().ok_or(DenyReason::Host)?;
        let port = candidate.port_or_known_default().ok_or(DenyReason::Port)?;
        let candidate_host = match host {
            Host::Ipv4(ip) => {
                if allow_loopback && ip.is_loopback() {
                    ip.to_string()
                } else {
                    return Err(DenyReason::Address);
                }
            }
            Host::Ipv6(ip) => {
                if allow_loopback && ip.is_loopback() {
                    ip.to_string()
                } else {
                    return Err(DenyReason::Address);
                }
            }
            Host::Domain(raw) => {
                let domain = normalize_domain(raw);
                if !valid_public_domain(&domain) {
                    return Err(DenyReason::Host);
                }
                domain
            }
        };
        if platform.eq_ignore_ascii_case("soop") && !allow_loopback {
            if !candidate_host.ends_with(".sooplive.com") {
                return Err(DenyReason::Domain);
            }
            if candidate.scheme() != "https" || port != 443 {
                return Err(DenyReason::Scheme);
            }
        }
        if !allow_loopback && !matches!(port, 80 | 443) {
            return Err(DenyReason::Port);
        }
        Ok(Self {
            platform: platform.to_ascii_lowercase(),
            douyin_flv_upgrade: !allow_loopback
                && platform.eq_ignore_ascii_case("douyin")
                && candidate.scheme() == "http"
                && port == 80
                && candidate.path().ends_with(".flv")
                && douyin_flv_cdn(&candidate_host).is_some(),
            candidate_host,
            soop_identity: None,
            soop_broadcast: None,
            candidate_path: candidate.path().to_string(),
            candidate_https_443: candidate.scheme() == "https"
                && candidate.port_or_known_default() == Some(443),
            allow_loopback,
        })
    }

    pub(super) fn bind_identity(mut self, candidate: &crate::platform::StreamCandidate) -> Self {
        if self.platform == "soop" {
            self.soop_broadcast = candidate.attrs.get("broadNo").cloned();
            self.soop_identity = candidate
                .attrs
                .get("soopIdentity")
                .map(|id| id.parse().unwrap_or(0)); // 无效授权标记绝不能降级为公开流。
        }
        self
    }
    pub(super) fn identity_current(&self) -> bool {
        self.soop_identity
            .is_none_or(|id| id == crate::soop_auth::identity())
    }

    /// 校验完整 URL；只检查字面地址与域名范围，直连的真实解析结果另由 [`VerifiedResolver`] 校验。
    /// 始终执行普通域名策略，不接受仅根 FLV 302 跳转才可用的 CDN 特例。
    pub(crate) fn validate_url(&self, url: &Url) -> Result<(), DenyReason> {
        if !self.identity_current() {
            return Err(DenyReason::Credentials);
        }
        if self.platform == "soop"
            && !self.allow_loopback
            && (url.scheme() != "https" || url.port().is_some())
        {
            return Err(DenyReason::Scheme);
        }
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DenyReason::Scheme);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(DenyReason::Credentials);
        }
        let host = url.host().ok_or(DenyReason::Host)?;
        let port = url.port_or_known_default().ok_or(DenyReason::Port)?;
        match host {
            Host::Ipv4(ip) => {
                if self.allow_loopback && ip.is_loopback() {
                    return Ok(());
                }
                Err(DenyReason::Address)
            }
            Host::Ipv6(ip) => {
                if self.allow_loopback && ip.is_loopback() {
                    return Ok(());
                }
                Err(DenyReason::Address)
            }
            Host::Domain(raw) => {
                let domain = normalize_domain(raw);
                if !valid_public_domain(&domain) {
                    return Err(DenyReason::Host);
                }
                let standard_port = matches!(port, 80 | 443);
                if !self.allow_loopback && !standard_port {
                    return Err(DenyReason::Port);
                }
                if domain == self.candidate_host {
                    return Ok(());
                }
                let listed = platform_media_suffixes(&self.platform)
                    .iter()
                    .any(|suffix| host_in_suffix(&domain, suffix));
                if !listed && !self.allows_bilibili_smtcdns_target(&domain, url.scheme(), port) {
                    return Err(DenyReason::Domain);
                }
                Ok(())
            }
        }
    }

    /// 原始 FLV 候选是否属于允许单跳 302 的精确来源（平台、主机、HTTPS 443、.flv 路径）。
    fn raw_flv_redirect_source(&self) -> Option<SpecialRedirect> {
        // HTTP 候选只有在实际请求已升级为同域 HTTPS 时才可用，validate_redirect
        // 仍须逐项核对实际来源。代理的 CONNECT 另要求候选本身就是 HTTPS。
        if !(self.candidate_https_443 || self.douyin_flv_upgrade)
            || !self.candidate_path.ends_with(".flv")
        {
            return None;
        }
        match (self.platform.as_str(), self.candidate_host.as_str()) {
            ("douyu", "huos1a.douyucdn2.cn" | "huosa.douyucdn2.cn")
            | ("huya", "tx.flv.huya.com")
            | ("douyin", "pull-x4-t5.douyincdn.com") => Some(SpecialRedirect::Bytefcdn),
            (
                "douyu",
                "hwa.douyucdn2.cn" | "hw1a.douyucdn2.cn" | "hw3.douyucdn2.cn" | "hw3a.douyucdn2.cn",
            ) => Some(SpecialRedirect::LiveHwc),
            ("huya", "al.flv.huya.com") => Some(SpecialRedirect::Tbcache),
            ("douyin", host) => douyin_flv_cdn(host)?.redirect(),
            _ => None,
        }
    }

    /// 目标是否命中精确的特例主机/路径形状；不检查来源与跳数，由调用方结合跳转上下文约束。
    fn special_redirect_target(&self, url: &Url) -> Option<SpecialRedirect> {
        let expected = self.raw_flv_redirect_source()?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port_or_known_default() != Some(443)
        {
            return None;
        }
        let Host::Domain(raw) = url.host()? else {
            return None;
        };
        let domain = normalize_domain(raw);
        if !valid_public_domain(&domain) || !expected.matches_host(&domain) {
            return None;
        }
        match expected {
            SpecialRedirect::Bytefcdn => (url.path() == self.candidate_path).then_some(expected),
            SpecialRedirect::Tbcache
            | SpecialRedirect::LiveHwc
            | SpecialRedirect::Ctcdn
            | SpecialRedirect::Smtcdns => {
                let expected_path = format!("/{}{}", self.candidate_host, self.candidate_path);
                (url.path() == expected_path).then_some(expected)
            }
        }
    }

    /// 校验一次重定向跳转；普通目标沿用既有策略。特例只允许原始 FLV 根的首个 302 跳转，
    /// 且来源必须是原始候选本身（HTTPS 443、无凭据）。返回 `true` 表示使用了 FLV 特例。
    pub(crate) fn validate_redirect(
        &self,
        from: &Url,
        to: &Url,
        status: u16,
        raw_flv_first_hop: bool,
    ) -> Result<bool, DenyReason> {
        match self.validate_url(to) {
            Ok(()) => Ok(false),
            Err(reason) => {
                let from_is_candidate = from.scheme() == "https"
                    && from.username().is_empty()
                    && from.password().is_none()
                    && from.port_or_known_default() == Some(443)
                    && matches!(from.host(), Some(Host::Domain(raw)) if normalize_domain(raw) == self.candidate_host)
                    && from.path() == self.candidate_path;
                if raw_flv_first_hop
                    && status == 302
                    && from_is_candidate
                    && self.special_redirect_target(to).is_some()
                {
                    Ok(true)
                } else {
                    Err(reason)
                }
            }
        }
    }

    /// CONNECT 适配器对已获准隧道的独立形状校验：普通主机仍由 `validate_url` 判定；
    /// 特例主机只按精确后缀/标签/端口形态放行，不因隧道授权而泛化整个共享后缀。
    pub(crate) fn allows_redirect_tunnel(&self, url: &Url) -> bool {
        if !self.candidate_https_443
            || url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port_or_known_default() != Some(443)
        {
            return false;
        }
        let Some(Host::Domain(raw)) = url.host() else {
            return false;
        };
        let domain = normalize_domain(raw);
        if !valid_public_domain(&domain) {
            return false;
        }
        self.raw_flv_redirect_source()
            .is_some_and(|rule| rule.matches_host(&domain))
    }

    /// B 站 bilivideo 源的真实播放线路可能跳转到 `v.smtcdns.net` 的单个 32 位十六进制
    /// 主机；只放行该精确形状（HTTPS 443、官方后缀根、无嵌套子域），不扩大 CDN 白名单。
    fn allows_bilibili_smtcdns_target(&self, domain: &str, scheme: &str, port: u16) -> bool {
        if self.platform != "bilibili" || scheme != "https" || port != 443 {
            return false;
        }
        let from_bilivideo = host_in_suffix(&self.candidate_host, "bilivideo.com")
            || host_in_suffix(&self.candidate_host, "bilivideo.cn");
        if !from_bilivideo {
            return false;
        }
        SpecialRedirect::Smtcdns.matches_host(domain)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpecialRedirect {
    Bytefcdn,
    LiveHwc,
    Tbcache,
    Ctcdn,
    Smtcdns,
}

impl SpecialRedirect {
    fn matches_host(self, domain: &str) -> bool {
        match self {
            Self::Bytefcdn => bytefcdn_public_host(domain).is_some(),
            Self::LiveHwc => livehwc_redirect_host(domain).is_some(),
            Self::Tbcache => tbcache_redirect_host(domain).is_some(),
            Self::Ctcdn => domain.strip_suffix(".ctcdn.com.cn").is_some_and(|label| {
                matches!(label.len(), 13 | 14) && label.bytes().all(|b| b.is_ascii_lowercase())
            }),
            Self::Smtcdns => domain.strip_suffix(".v.smtcdns.net").is_some_and(|label| {
                label.len() == 32
                    && label
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }),
        }
    }
}

enum DouyinFlvCdn {
    SameHost,
    FirstHop(SpecialRedirect),
}

impl DouyinFlvCdn {
    fn redirect(self) -> Option<SpecialRedirect> {
        match self {
            Self::SameHost => None,
            Self::FirstHop(rule) => Some(rule),
        }
    }
}

// 只登记公开 FLV 实测来源。允许同域 HTTPS 不代表可以跳至任意第三方 CDN。
fn douyin_flv_cdn(domain: &str) -> Option<DouyinFlvCdn> {
    use DouyinFlvCdn::{FirstHop, SameHost};
    Some(match domain.strip_suffix(".douyincdn.com")? {
        "pull-flv-c1"
        | "pull-flv-c6"
        | "pull-flv-e1"
        | "pull-flv-h6"
        | "pull-flv-l26"
        | "pull-flv-c26"
        | "pull-flv-t26"
        | "pull-flv-gravity-l11" => SameHost,
        "pull-flv-l11" | "pull-flv-c11" | "pull-flv-d11" | "pull-flv-q11" => {
            FirstHop(SpecialRedirect::Smtcdns)
        }
        "pull-flv-l95" => FirstHop(SpecialRedirect::Ctcdn),
        "pull-cold-f5" | "pull-hs-f5.flive" | "pull-x0-t5" => FirstHop(SpecialRedirect::Bytefcdn),
        _ => return None,
    })
}

// 斗鱼指定华为线路根 FLV 的首跳。只允许实测的单级 32 位十六进制标签。
fn livehwc_redirect_host(domain: &str) -> Option<()> {
    let label = domain.strip_suffix(".livehwc4.com")?;
    (label.len() == 32
        && label
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(())
}

/// `<四个 0-255 公网样式整数由短横线分隔>.bytefcdnrd.com`，仅单级标签、规范十进制。
fn bytefcdn_public_host(domain: &str) -> Option<Ipv4Addr> {
    let label = domain.strip_suffix(".bytefcdnrd.com")?;
    if label.is_empty() || label.contains('.') {
        return None;
    }
    let ip: Ipv4Addr = label.replace('-', ".").parse().ok()?;
    ipv4_is_public(ip, false).then_some(ip)
}

/// 恰 33 位 ascii 小写字母或数字的单级标签 + `.mobgslb.tbcache.com`。
fn tbcache_redirect_host(domain: &str) -> Option<()> {
    let label = domain.strip_suffix(".mobgslb.tbcache.com")?;
    if label.len() == 33
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        Some(())
    } else {
        None
    }
}

/// 公网域名基本校验：至少两级标签、合法字符，拒绝 localhost/.local/.internal 等内网与非公网后缀。
pub(crate) fn valid_public_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 || !domain.is_ascii() {
        return false;
    }
    let domain = domain.trim_end_matches('.');
    if domain.is_empty() || domain.starts_with('.') || domain.contains("..") {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return false;
        }
    }
    let tld = labels[labels.len() - 1];
    if !tld.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    !matches!(
        tld,
        "localhost"
            | "local"
            | "localdomain"
            | "internal"
            | "intranet"
            | "lan"
            | "home"
            | "arpa"
            | "onion"
            | "test"
            | "example"
            | "invalid"
    )
}

fn host_key(url: &Url) -> Option<String> {
    match url.host()? {
        Host::Domain(raw) => {
            let domain = normalize_domain(raw);
            (!domain.is_empty()).then_some(domain)
        }
        Host::Ipv4(ip) => Some(ip.to_string()),
        Host::Ipv6(ip) => Some(ip.to_string()),
    }
}

pub(crate) fn normalize_domain(raw: &str) -> String {
    raw.trim_end_matches('.').to_ascii_lowercase()
}

pub(crate) fn host_in_suffix(host: &str, suffix: &str) -> bool {
    host == suffix
        || host
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// 来源（scheme + host + 有效端口），用于判断敏感头是否可以携带。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    pub(crate) fn from_url(url: &Url) -> Option<Self> {
        Some(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host: host_key(url)?,
            port: url.port_or_known_default()?,
        })
    }
}

/// 解析并过滤候选请求头：只保留平台需要的头，Cookie 只允许 `dy_did`。
pub(crate) fn sanitize_candidate_headers(
    raw: &BTreeMap<String, String>,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::new();
    for (name, value) in raw {
        let lower = name.to_ascii_lowercase();
        let parsed_name = match lower.as_str() {
            "referer" | "origin" | "user-agent" | "accept" | "accept-language" | "cookie" => {
                match HeaderName::from_bytes(lower.as_bytes()) {
                    Ok(name) => name,
                    Err(_) => continue,
                }
            }
            _ => continue,
        };
        if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            continue;
        }
        let cleaned = match lower.as_str() {
            "cookie" => match device_cookie_only(value) {
                Some(cookie) => cookie,
                None => continue,
            },
            "referer" | "origin" => match Url::parse(value.trim()) {
                Ok(url)
                    if matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none() =>
                {
                    value.trim().to_string()
                }
                _ => continue,
            },
            _ => value.trim().to_string(),
        };
        if cleaned.is_empty() {
            continue;
        }
        if let Ok(parsed) = HeaderValue::from_str(&cleaned) {
            out.push((parsed_name, parsed));
        }
    }
    out
}

/// 候选头里的 Cookie 仅保留与取流一致的设备标识 `dy_did`，不扩展为登录 Cookie。
fn device_cookie_only(raw: &str) -> Option<String> {
    let mut kept = Vec::new();
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        if name.trim() != "dy_did" {
            continue;
        }
        let value = value.trim();
        if value.is_empty()
            || !value
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'"' | b'\\'))
        {
            continue;
        }
        kept.push(format!("dy_did={value}"));
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
}

/// IPv4 公网单播地址判断（拒绝回环、私网、链路本地、CGNAT、文档、组播、保留与广播）。
pub(crate) fn ipv4_is_public(ip: Ipv4Addr, allow_loopback: bool) -> bool {
    let [a, b, c, _] = ip.octets();
    if ip.is_loopback() {
        return allow_loopback;
    }
    if ip.is_unspecified()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (a == 192 && b == 88 && c == 99)
    {
        return false;
    }
    true
}

/// IPv6 公网单播判断：只接受全球单播 2000::/3，并排除文档、Teredo 与内嵌私网地址。
pub(crate) fn ipv6_is_public(ip: Ipv6Addr, allow_loopback: bool) -> bool {
    if ip.is_loopback() {
        return allow_loopback;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return ipv4_is_public(v4, allow_loopback);
    }
    let seg = ip.segments();
    if (seg[0] & 0xe000) != 0x2000 {
        return false;
    }
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    if seg[0] == 0x2001 && seg[1] == 0x0000 {
        return false;
    }
    if seg[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            seg[1] as u8,
            (seg[2] >> 8) as u8,
            seg[2] as u8,
        );
        return ipv4_is_public(v4, allow_loopback);
    }
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        return ipv4_is_public(v4, allow_loopback);
    }
    true
}

pub(crate) fn ip_is_public(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_public(v4, allow_loopback),
        IpAddr::V6(v6) => ipv6_is_public(v6, allow_loopback),
    }
}

async fn lookup(host: &str, port: u16) -> Result<Vec<SocketAddr>, ResolveError> {
    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| ResolveError::Temporary)?
        .collect();
    if addrs.is_empty() {
        return Err(ResolveError::Temporary);
    }
    Ok(addrs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum ResolveError {
    #[error("target address denied by media policy")]
    Denied,
    #[error("temporary name resolution failure")]
    Temporary,
    #[error("verified media network binding changed")]
    BindingChanged,
}

/// 只能通过逐跳校验取得，不能用任意适配器候选直接构建允许 Fake-IP 的解析器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MediaHost<'a>(&'a str);

impl<'a> MediaHost<'a> {
    pub(super) fn name(self) -> &'a str {
        self.0
    }
}

impl Policy {
    // 抖音在同一房间会轮换编号，部分线路仍下发 HTTP。只认适配器给出的同一主机和
    // 精确的 pull-flv-fN / pull-hls-fN，不能把整个共享后缀或 302 目标当作可信来源。
    fn douyin_pull_host(&self, domain: &str) -> bool {
        if self.platform != "douyin" || domain != self.candidate_host {
            return false;
        }
        domain
            .strip_suffix(".douyinliving.com")
            .and_then(|label| {
                label
                    .strip_prefix("pull-flv-f")
                    .or_else(|| label.strip_prefix("pull-hls-f"))
            })
            .is_some_and(|n| matches!(n.len(), 1..=2) && n.bytes().all(|b| b.is_ascii_digit()))
    }

    fn https_alternative(&self, url: &Url) -> Option<Url> {
        if url.scheme() != "http"
            || url.port().is_some()
            || self.allow_loopback
            || self.candidate_https_443
            || self.candidate_path != url.path()
            || !(self.douyin_pull_host(url.domain()?)
                || self.douyin_flv_upgrade && url.domain()? == self.candidate_host)
            || self.validate_url(url).is_err()
        {
            return None;
        }
        let mut https = url.clone();
        https.set_scheme("https").ok()?;
        Some(https)
    }

    /// 只在直连、原始 HTTP 候选确实由 Fake-IP 隧道接管时尝试同域 HTTPS。
    /// 公网、明文目标和代理的原有策略不变。实际发送时仍需逐跳授权、重新解析及校验证书。
    pub(super) async fn direct_https_upgrade(&self, url: &Url) -> Option<Url> {
        let https = self.https_alternative(url)?;
        #[cfg(test)]
        println!("media stage=https_candidate");
        let addrs = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lookup(https.domain()?, 443),
        )
        .await
        .ok()?
        .ok()?;
        fake_ip::destination(&addrs).and_then(fake_ip::tunnel)?;
        Some(https)
    }

    /// 普通直连仍可使用未登记的候选和 HTTP，但只允许其解析到公网地址。
    pub(super) fn tunnel_host<'a>(
        &self,
        url: &'a Url,
        special_redirect: bool,
    ) -> Option<MediaHost<'a>> {
        let host = url.domain()?;
        if self.allow_loopback
            || !self.identity_current()
            || url.scheme() != "https"
            || url.port().is_some()
            || !valid_public_domain(host)
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let domain = host.trim_end_matches('.');
        let trusted = if special_redirect {
            // 仅 fetch_follow 已核准的原始 FLV 首个 302，不能用作普通分片。
            self.special_redirect_target(url).is_some()
        } else if self.platform == "soop" {
            domain.ends_with(".sooplive.com")
        } else {
            platform_media_suffixes(&self.platform)
                .iter()
                .any(|suffix| host_in_suffix(domain, suffix))
                || self.douyin_pull_host(domain)
                || self.allows_bilibili_smtcdns_target(domain, "https", 443)
                || (domain == self.candidate_host
                    && url.path() == self.candidate_path
                    && self.raw_flv_redirect_source().is_some())
        };
        trusted.then_some(MediaHost(host))
    }
}

fn media_binding<T>(
    addrs: &[SocketAddr],
    detect: impl FnOnce(Ipv4Addr) -> Option<T>,
) -> Result<Option<T>, ResolveError> {
    if addrs.is_empty() {
        return Err(ResolveError::Temporary);
    }
    if addrs.iter().all(|addr| ip_is_public(addr.ip(), false)) {
        return Ok(None);
    }
    fake_ip::destination(addrs)
        .and_then(detect)
        .map(Some)
        .ok_or(ResolveError::Denied)
}

/// 初次解析同时决定客户端的本地绑定。第一次建连消费同一组结果，后续建连重新解析，
/// 仅在与原客户端出口一致时使用新地址。复用存活连接时不重复查询 DNS 或枚举网卡。
pub(super) struct MediaResolver {
    host: String,
    first: Mutex<Option<Vec<SocketAddr>>>,
    pub(super) tunnel: Option<Tunnel>,
}

impl MediaResolver {
    pub(super) async fn new(host: MediaHost<'_>) -> Result<Self, ResolveError> {
        let host = host.name();
        let addrs = lookup(host, 443).await?;
        let tunnel = media_binding(&addrs, fake_ip::tunnel)?;
        Ok(Self {
            host: host.to_owned(),
            first: Mutex::new(Some(addrs)),
            tunnel,
        })
    }

    async fn addresses(&self, host: &str) -> Result<Vec<SocketAddr>, ResolveError> {
        if host != self.host {
            return Err(ResolveError::Denied);
        }
        if let Some(addrs) = self.first.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Ok(addrs);
        }
        let addrs = lookup(host, 443).await?;
        self.check_binding(media_binding(&addrs, fake_ip::tunnel)?)?;
        Ok(addrs)
    }

    fn check_binding(&self, current: Option<Tunnel>) -> Result<(), ResolveError> {
        if current == self.tunnel {
            Ok(())
        } else {
            // 新出口也已通过校验，但不能让旧客户端拿着原网卡绑定去连接。
            Err(ResolveError::BindingChanged)
        }
    }
}

#[derive(Clone)]
pub(super) enum VerifiedResolver {
    Public { allow_loopback: bool },
    Media(Arc<MediaResolver>),
}

impl VerifiedResolver {
    async fn addresses(&self, host: &str) -> Result<Vec<SocketAddr>, ResolveError> {
        match self {
            Self::Media(resolver) => resolver.addresses(host).await,
            Self::Public { allow_loopback } => {
                let addrs = lookup(host, 0).await?;
                if !addrs.iter().all(|a| ip_is_public(a.ip(), *allow_loopback)) {
                    return Err(ResolveError::Denied);
                }
                Ok(addrs)
            }
        }
    }
}

impl reqwest::dns::Resolve for VerifiedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_ascii_lowercase();
        let resolver = self.clone();
        Box::pin(async move {
            let addrs = resolver.addresses(&host).await?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// 只识别解析器自身的类型标记，不从外部错误文案推测是否可以重新绑定。
pub(super) fn resolve_error(err: &(dyn std::error::Error + 'static)) -> Option<ResolveError> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(item) = cur {
        if let Some(reason) = item.downcast_ref::<ResolveError>() {
            return Some(*reason);
        }
        cur = item.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("url")
    }

    #[test]
    fn soop_direct_requires_a_trusted_https_host_before_resolution() {
        let root = url("https://edge.sooplive.com/live/index.m3u8");
        let policy = Policy::new("soop", &root, false).unwrap();
        for valid in [
            "https://edge.sooplive.com/live/index.m3u8",
            "https://part.cdn.sooplive.com:443/chunk.ts",
        ] {
            let next = url(valid);
            assert!(policy.validate_url(&next).is_ok());
            assert_eq!(
                policy.tunnel_host(&next, false).map(MediaHost::name),
                next.domain()
            );
        }
        for invalid in [
            "http://cdn.sooplive.com/live",
            "https://cdn.sooplive.com:8443/live",
            "https://name@cdn.sooplive.com/live",
            "https://cdn.sooplive.com.example.org/live",
            "https://notsooplive.com/live",
            "https://198.18.0.2/live",
            "https://127.0.0.1/live",
            "https://[::1]/live",
        ] {
            let next = url(invalid);
            assert!(policy.validate_redirect(&root, &next, 302, false).is_err());
            assert_eq!(policy.tunnel_host(&next, false), None);
        }
    }

    #[test]
    fn tunnel_hosts_are_platform_scoped_and_redirect_grants_are_not_reusable() {
        for (platform, host) in [
            ("bilibili", "edge.bilivideo.com"),
            ("douyu", "tc-tct.douyucdn.cn"),
            ("huya", "tx.flv.huya.com"),
            ("douyin", "pull-x4-t5.douyincdn.com"),
            ("soop", "edge.sooplive.com"),
        ] {
            let root = url(&format!("https://{host}/a.flv"));
            let policy = Policy::new(platform, &root, false).unwrap();
            for path in ["a.flv", "index.m3u8", "init.mp4", "1.ts", "2.m4s"] {
                assert!(policy
                    .tunnel_host(&root.join(path).unwrap(), false)
                    .is_some());
            }
            for bad in [
                format!("http://{host}/a.flv"),
                format!("https://{host}:80/a.flv"),
                format!("https://{host}.other.net/a.flv"),
                format!("https://x@{host}/a.flv"),
                "https://198.18.0.2/a.flv".into(),
                "https://other.net/a.flv".into(),
            ] {
                assert!(policy.tunnel_host(&url(&bad), false).is_none());
            }
            if platform != "soop" {
                let other = url("https://cdn.example.com/a.flv");
                let p = Policy::new(platform, &other, false).unwrap();
                assert!(p.validate_url(&other).is_ok() && p.tunnel_host(&other, false).is_none());
            }
        }
        for (platform, origin, target) in [
            ("douyu", "huos1a.douyucdn2.cn", "1-2-3-4.bytefcdnrd.com"),
            (
                "douyu",
                "hwa.douyucdn2.cn",
                "0123456789abcdef0123456789abcdef.livehwc4.com/hwa.douyucdn2.cn",
            ),
            (
                "huya",
                "al.flv.huya.com",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.mobgslb.tbcache.com/al.flv.huya.com",
            ),
            (
                "douyin",
                "pull-x4-t5.douyincdn.com",
                "1-2-3-4.bytefcdnrd.com",
            ),
        ] {
            let root = url(&format!("https://{origin}/a.flv"));
            let next = url(&format!("https://{target}/a.flv"));
            let policy = Policy::new(platform, &root, false).unwrap();
            assert!(policy.tunnel_host(&root, false).is_some());
            assert_eq!(policy.validate_redirect(&root, &next, 302, true), Ok(true));
            assert!(policy.tunnel_host(&next, true).is_some());
            assert!(policy.tunnel_host(&next, false).is_none());
            assert!(policy
                .tunnel_host(&next.join("b.flv").unwrap(), true)
                .is_none());
            assert!(policy.validate_redirect(&root, &next, 301, true).is_err());
            assert!(policy.validate_redirect(&root, &next, 302, false).is_err());
        }
        let policy =
            Policy::new("bilibili", &url("https://edge.bilivideo.com/a.flv"), false).unwrap();
        assert!(policy
            .tunnel_host(
                &url("https://0123456789abcdef0123456789abcdef.v.smtcdns.net/a.flv"),
                false
            )
            .is_some());
        assert!(policy
            .tunnel_host(&url("https://x.v.smtcdns.net/a.flv"), false)
            .is_none());
    }

    #[test]
    fn douyin_https_alternative_is_scoped_to_the_exact_http_candidate() {
        for label in ["pull-flv-f1", "pull-flv-f26", "pull-hls-f6"] {
            let raw = url(&format!("http://{label}.douyinliving.com/live/a.flv?q=1"));
            let policy = Policy::new("douyin", &raw, false).unwrap();
            let secure = policy.https_alternative(&raw).unwrap();
            assert_eq!(secure.scheme(), "https");
            assert_eq!(secure.query(), raw.query());
            assert_eq!(secure.domain(), raw.domain());
            assert!(policy.tunnel_host(&raw, false).is_none());
            assert!(policy.tunnel_host(&secure, false).is_some());
            assert!(policy.https_alternative(&secure).is_none());
            assert!(policy
                .https_alternative(&raw.join("b.flv").unwrap())
                .is_none());
            assert!(Policy::new("douyu", &raw, false)
                .unwrap()
                .https_alternative(&raw)
                .is_none());
        }
        for bad in [
            "pull-flv-f1.douyinliving.com.example.org",
            "pull-flv-f1.douyinliving.com:443",
            "pull-flv-f.douyinliving.com",
            "pull-flv-f1-other.douyinliving.com",
            "other.douyinliving.com",
        ] {
            let raw = url(&format!("http://{bad}/a.flv"));
            assert!(Policy::new("douyin", &raw, false)
                .unwrap()
                .https_alternative(&raw)
                .is_none());
        }
    }

    #[test]
    fn media_fake_ip_requires_an_unambiguous_mapping_and_a_real_tunnel() {
        let fake = "198.18.0.2:443".parse().unwrap();
        let public = "1.1.1.1:443".parse().unwrap();
        let unexpected = |_| -> Option<u8> { panic!("unexpected tunnel lookup") };
        assert_eq!(media_binding(&[public], unexpected), Ok(None));
        assert_eq!(media_binding(&[], unexpected), Err(ResolveError::Temporary));
        assert_eq!(
            media_binding(&[fake], |_| None::<u8>),
            Err(ResolveError::Denied)
        );
        assert_eq!(
            media_binding(&[fake, fake], |ip| {
                assert_eq!(IpAddr::V4(ip), fake.ip());
                Some(1)
            }),
            Ok(Some(1))
        );
        for addrs in [
            vec![fake, public],
            vec![public, fake],
            vec![fake, "198.18.0.3:443".parse().unwrap()],
            vec!["198.18.0.2:80".parse().unwrap()],
            vec!["192.168.0.1:443".parse().unwrap()],
            vec!["[::ffff:198.18.0.2]:443".parse().unwrap()],
            vec![public, "169.254.0.1:443".parse().unwrap()],
        ] {
            assert_eq!(media_binding(&addrs, unexpected), Err(ResolveError::Denied));
        }
        assert!(!ip_is_public(fake.ip(), false));
    }

    #[tokio::test]
    async fn soop_pinned_addresses_are_scoped_to_the_original_host_and_consumed_once() {
        let host = "edge.sooplive.com";
        let addrs = vec![
            "1.1.1.1:443".parse().unwrap(),
            "8.8.8.8:443".parse().unwrap(),
        ];
        let resolver = Arc::new(MediaResolver {
            host: host.to_owned(),
            first: Mutex::new(Some(addrs.clone())),
            tunnel: None,
        });
        let client_dns = VerifiedResolver::Media(resolver.clone());
        assert_eq!(
            client_dns.addresses("other.sooplive.com").await,
            Err(ResolveError::Denied)
        );
        assert_eq!(client_dns.addresses(host).await.unwrap(), addrs);
        assert!(resolver.first.lock().unwrap().is_none());
        let public = VerifiedResolver::Public {
            allow_loopback: false,
        };
        assert_eq!(
            public.addresses("198.18.0.2").await,
            Err(ResolveError::Denied)
        );
    }

    #[test]
    fn platform_cdn_suffixes_cover_real_hosts_and_reject_lookalikes() {
        let policy = Policy::new(
            "bilibili",
            &url("https://d1--cn-gotcha09.bilivideo.com/live-bvc/a.flv"),
            false,
        )
        .expect("candidate");
        assert!(policy
            .validate_url(&url("https://d1--cn-gotcha09.bilivideo.com/x.m3u8"))
            .is_ok());
        assert!(policy
            .validate_url(&url("https://cn-gotcha01.bilivideo.cn/x.ts"))
            .is_ok());
        assert!(policy
            .validate_url(&url("https://upos-sz-mirror01.bilivideo.com/x.m4s"))
            .is_ok());
        assert!(policy
            .validate_url(&url("https://evilbilivideo.com/x.ts"))
            .is_err());
        assert!(policy
            .validate_url(&url("https://bilivideo.com.evil.test/x.ts"))
            .is_err());
        assert!(policy
            .validate_url(&url("https://example.com/x.ts"))
            .is_err());

        let douyin = Policy::new(
            "douyin",
            &url("https://pull-flv-c13.douyincdn.com/stage/a.flv"),
            false,
        )
        .expect("candidate");
        assert!(douyin
            .validate_url(&url("https://pull-hls-t5.douyincdn.com/stage/a.m3u8"))
            .is_ok());
        assert!(douyin
            .validate_url(&url("http://pull-t5.douyincdn.com/stage/a.flv"))
            .is_ok());

        let douyu = Policy::new(
            "douyu",
            &url("https://tc-tct.douyucdn.cn/live/a.flv"),
            false,
        )
        .unwrap();
        assert!(douyu
            .validate_url(&url("https://hdltc1.douyucdn.cn/live/b.flv"))
            .is_ok());
        assert!(douyu
            .validate_url(&url("https://tc-tct.douyucdn.cn:8443/live/b.flv"))
            .is_err());

        let huya = Policy::new("huya", &url("https://tx.flv.huya.com/src/a.flv"), false).unwrap();
        assert!(huya
            .validate_url(&url("https://al.hls.huya.com/src/a.m3u8"))
            .is_ok());
    }

    #[test]
    fn bilibili_bilivideo_smtcdns_redirect_is_narrow() {
        let hex = "0123456789abcdef0123456789abcdef";
        let target = format!("https://{hex}.v.smtcdns.net/live/a.m4s");
        for candidate in [
            "https://d1--cn-gotcha09.bilivideo.com/live/a.flv",
            "https://cn-gotcha01.bilivideo.cn/live/a.ts",
            "https://bilivideo.com/live/a.flv",
        ] {
            let policy = Policy::new("bilibili", &url(candidate), false).expect("候选");
            assert!(
                policy.validate_url(&url(&target)).is_ok(),
                "{candidate} → {target}"
            );
        }

        let policy = Policy::new(
            "bilibili",
            &url("https://d1--cn-gotcha09.bilivideo.com/live/a.flv"),
            false,
        )
        .unwrap();
        for bad in [
            format!("http://{hex}.v.smtcdns.net/live/a.m4s"),
            format!("https://{hex}.v.smtcdns.net:8443/live/a.m4s"),
            format!("https://{}.v.smtcdns.net/live/a.m4s", &hex[..31]),
            format!("https://{hex}0.v.smtcdns.net/live/a.m4s"),
            format!("https://{}g.v.smtcdns.net/live/a.m4s", &hex[..31]),
            format!("https://a.{hex}.v.smtcdns.net/live/a.m4s"),
            format!("https://{hex}.x.smtcdns.net/live/a.m4s"),
            format!("https://{hex}.smtcdns.net/live/a.m4s"),
            format!("https://{hex}.v.smtcdns.com/live/a.m4s"),
            format!("https://{hex}.v.smtcdns.net.evil.com/live/a.m4s"),
            "https://smtcdns.net/live/a.m4s".into(),
            "https://v.smtcdns.net/live/a.m4s".into(),
            "https://foo.smtcdns.net/live/a.m4s".into(),
        ] {
            assert!(
                matches!(
                    policy.validate_url(&url(&bad)),
                    Err(DenyReason::Domain | DenyReason::Port)
                ),
                "不应放行 {bad}"
            );
        }

        // 其他平台即便候选主机是 bilivideo 也不获得授权；B 站非 bilivideo 候选不授权。
        let other_platform = Policy::new(
            "douyin",
            &url("https://d1--cn-gotcha09.bilivideo.com/live/a.flv"),
            false,
        )
        .unwrap();
        assert!(matches!(
            other_platform.validate_url(&url(&target)),
            Err(DenyReason::Domain)
        ));
        for candidate in [
            "https://i0.hdslb.com/live/a.flv",
            "https://evilbilivideo.com/live/a.flv",
            "https://bilivideo.com.evil.com/live/a.flv",
        ] {
            let policy = Policy::new("bilibili", &url(candidate), false).unwrap();
            assert!(
                matches!(policy.validate_url(&url(&target)), Err(DenyReason::Domain)),
                "非 bilivideo 候选不应放行：{candidate}"
            );
        }
    }

    #[test]
    fn rejects_private_loopback_and_weird_hosts() {
        let policy = Policy::new(
            "douyu",
            &url("https://tc-tct.douyucdn.cn/live/a.flv"),
            false,
        )
        .unwrap();
        for bad in [
            "http://127.0.0.1/live/a.flv",
            "http://localhost/live/a.flv",
            "http://[::1]/live/a.flv",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.8/a.flv",
            "http://2130706433/a.flv",
            "https://user:pass@tc-tct.douyucdn.cn/live/a.flv",
            "ftp://tc-tct.douyucdn.cn/live/a.flv",
            "https://tc-tct.douyucdn.cn:2053/live/a.flv",
            "https://evil-douyucdn.cn/live/a.flv",
        ] {
            assert!(policy.validate_url(&url(bad)).is_err(), "应拒绝 {bad}");
        }
        assert!(policy
            .validate_url(&url("https://tc-tct.douyucdn.cn:8443/live/a.flv"))
            .is_err());
    }

    #[test]
    fn candidate_policy_rejects_local_bare_and_nonstandard_ports() {
        for bad in [
            "http://localhost/live/a.flv",
            "http://localhost:8080/live/a.flv",
            "http://media.local/a.flv",
            "http://box.localdomain/a.flv",
            "http://nas.internal/a.flv",
            "http://router/a.flv",
            "http://127.0.0.1/live/a.flv",
            "http://[::1]/live/a.flv",
            "http://10.0.0.5/live/a.flv",
            "https://tc-tct.douyucdn.cn:8443/live/a.flv",
            "https://tc-tct.douyucdn.cn:2053/live/a.flv",
            "http://tc-tct.douyucdn.cn:0/live/a.flv",
            "https://user:pw@tc-tct.douyucdn.cn/live/a.flv",
            "ftp://tc-tct.douyucdn.cn/live/a.flv",
            "https://foo_bar.example-cdn.cn/a.flv",
            "https://cdn.example/a.flv",
        ] {
            assert!(
                Policy::new("douyu", &url(bad), false).is_err(),
                "候选应被拒绝 {bad}"
            );
        }
        // 真实适配器给出的公网域名候选可用；测试开关只放行回环合成源。
        assert!(Policy::new(
            "douyu",
            &url("https://tc-tct.douyucdn.cn/live/a.flv"),
            false
        )
        .is_ok());
        assert!(Policy::new(
            "douyu",
            &url("https://new-cdn.douyucdn.cn:8443/live/a.flv"),
            true
        )
        .is_ok());
        assert!(Policy::new("douyu", &url("http://127.0.0.1:4567/live/a.flv"), true).is_ok());
        assert!(Policy::new("douyu", &url("http://127.0.0.1:4567/live/a.flv"), false).is_err());
    }

    #[test]
    fn ip_classification_blocks_special_ranges() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!ip_is_public(ip.parse().unwrap(), false), "{ip}");
        }
        for ip in ["1.1.1.1", "8.8.8.8", "223.5.5.5", "119.29.29.29"] {
            assert!(ip_is_public(ip.parse().unwrap(), false), "{ip}");
        }
        assert!(ipv4_is_public(Ipv4Addr::LOCALHOST, true));
        for ip in [
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::1",
        ] {
            assert!(!ip_is_public(ip.parse().unwrap(), false), "{ip}");
        }
        assert!(ip_is_public("2400:3200::1".parse().unwrap(), false));
    }

    #[test]
    fn douyu_hw_lines_allow_only_matching_first_flv_redirect() {
        let host = format!("{}.livehwc4.com", "0abc".repeat(8));
        for cdn_host in [
            "hwa.douyucdn2.cn",
            "hw1a.douyucdn2.cn",
            "hw3.douyucdn2.cn",
            "hw3a.douyucdn2.cn",
        ] {
            let from = url(&format!("https://{cdn_host}/live/a.flv"));
            let policy = Policy::new("douyu", &from, false).unwrap();
            let path = format!("/{cdn_host}/live/a.flv");
            let to = url(&format!("https://{host}{path}"));
            assert!(policy.tunnel_host(&from, false).is_some());
            assert!(policy
                .tunnel_host(&from.join("b.flv").unwrap(), false)
                .is_none());
            assert!(policy.tunnel_host(&to, false).is_none());
            assert!(policy.tunnel_host(&to, true).is_some());
            assert_eq!(policy.validate_redirect(&from, &to, 302, true), Ok(true));
            assert!(policy.allows_redirect_tunnel(&url(&format!("https://{host}/"))));
            assert!(policy.validate_url(&to).is_err());
            assert!(policy.validate_redirect(&from, &to, 302, false).is_err());
            assert!(policy.validate_redirect(&from, &to, 301, true).is_err());
            assert!(policy.validate_redirect(&to, &to, 302, true).is_err());
            assert!(Policy::new("huya", &from, false)
                .unwrap()
                .validate_redirect(&from, &to, 302, true)
                .is_err());
            for wrong in [
                format!("https://{host}/live/a.flv"),
                format!("https://{host}/{cdn_host}/live/b.flv"),
                format!("https://{host}:8443{path}"),
                format!("http://{host}{path}"),
                format!("https://x.{host}{path}"),
                format!("https://{host}.example.org{path}"),
                format!("https://x{}{}", &host[1..], path),
                format!("https://{}{}", &host[1..], path),
            ] {
                assert!(policy
                    .validate_redirect(&from, &url(&wrong), 302, true)
                    .is_err());
            }
        }
        for raw in [
            "https://huos3.douyucdn2.cn/live/a.flv",
            "https://hw30.douyucdn2.cn/live/a.flv",
            "https://x.hw3a.douyucdn2.cn/live/a.flv",
            "https://hw3a.douyucdn2.cn/live/a.m3u8",
            "http://hw3.douyucdn2.cn/live/a.flv",
        ] {
            let other = url(raw);
            let policy = Policy::new("douyu", &other, false).unwrap();
            let to = url(&format!(
                "https://{host}/{}{}",
                other.domain().unwrap(),
                other.path()
            ));
            assert!(policy.tunnel_host(&other, false).is_none());
            assert!(policy.validate_redirect(&other, &to, 302, true).is_err());
        }
    }

    #[test]
    fn douyin_cdn_upgrade_and_redirect_are_scoped_to_the_actual_https_first_hop() {
        let smt = format!("{}.v.smtcdns.net", "0123abcd".repeat(4));
        let ct = "abcdefghijklm.ctcdn.com.cn";
        let ct_long = "abcdefghijklmn.ctcdn.com.cn";
        let byte = "119-167-228-118.bytefcdnrd.com";
        for (host, target, prefixed) in [
            ("pull-flv-l11.douyincdn.com", smt.as_str(), true),
            ("pull-flv-c11.douyincdn.com", &smt, true),
            ("pull-flv-d11.douyincdn.com", &smt, true),
            ("pull-flv-q11.douyincdn.com", &smt, true),
            ("pull-x0-t5.douyincdn.com", byte, false),
            ("pull-flv-l95.douyincdn.com", ct, true),
            ("pull-flv-l95.douyincdn.com", ct_long, true),
            ("pull-cold-f5.douyincdn.com", byte, false),
            ("pull-hs-f5.flive.douyincdn.com", byte, false),
        ] {
            let raw = url(&format!("http://{host}/stage/a.flv?key=1%2B2&sign=b"));
            let policy = Policy::new("douyin", &raw, false).unwrap();
            let secure = policy.https_alternative(&raw).unwrap();
            assert_eq!(secure.scheme(), "https");
            assert_eq!(secure.domain(), raw.domain());
            assert_eq!(secure.path(), raw.path());
            assert_eq!(secure.query(), raw.query());
            let prefix = if prefixed {
                format!("/{host}")
            } else {
                String::new()
            };
            let to = url(&format!("https://{target}{prefix}/stage/a.flv"));
            let connect = to.join("/").unwrap();
            assert!(policy.validate_redirect(&raw, &to, 302, true).is_err());
            assert!(!policy.allows_redirect_tunnel(&connect));
            for from in [&secure, &raw] {
                let p = Policy::new("douyin", from, false).unwrap();
                assert_eq!(p.validate_redirect(&secure, &to, 302, true), Ok(true));
                assert!(p.validate_url(&to).is_err());
                assert_eq!(p.allows_redirect_tunnel(&connect), from.scheme() == "https");
                assert!(p.tunnel_host(&secure, false).is_some());
                assert!(p.tunnel_host(&to, true).is_some());
                assert!(p.tunnel_host(&to, false).is_none());
                assert!(p.validate_redirect(&secure, &to, 301, true).is_err());
                assert!(p.validate_redirect(&secure, &to, 302, false).is_err());
                assert!(p.validate_redirect(&to, &to, 302, true).is_err());
                assert!(p
                    .validate_redirect(&secure.join("b.flv").unwrap(), &to, 302, true)
                    .is_err());
                for bad in [
                    format!("http://{target}{prefix}/stage/a.flv"),
                    format!("https://{target}:8443{prefix}/stage/a.flv"),
                    format!("https://x.{target}{prefix}/stage/a.flv"),
                    format!("https://{target}.example.org{prefix}/stage/a.flv"),
                    format!("https://{target}{prefix}/stage/b.flv"),
                    format!("https://{target}/other{prefix}/stage/a.flv"),
                    format!("https://127.0.0.1{prefix}/stage/a.flv"),
                    format!("https://10-0-0-1.bytefcdnrd.com{prefix}/stage/a.flv"),
                    format!("https://short.ctcdn.com.cn{prefix}/stage/a.flv"),
                    format!("https://abcdefghijklmno.ctcdn.com.cn{prefix}/stage/a.flv"),
                    format!("https://abcdefghijk12.ctcdn.com.cn{prefix}/stage/a.flv"),
                    format!(
                        "https://{}.v.smtcdns.net{prefix}/stage/a.flv",
                        "x".repeat(32)
                    ),
                    format!(
                        "https://{}{prefix}/stage/a.flv",
                        if target == ct || target == ct_long {
                            &smt
                        } else {
                            ct
                        }
                    ),
                ] {
                    let bad = url(&bad);
                    assert!(p.validate_redirect(&secure, &bad, 302, true).is_err());
                    assert!(p.tunnel_host(&bad, true).is_none());
                }
            }
        }
    }

    #[test]
    fn douyin_http_upgrade_requires_a_verified_pull_origin_and_flv_root() {
        for label in [
            "pull-flv-l26",
            "pull-flv-c26",
            "pull-flv-t26",
            "pull-flv-gravity-l11",
            "pull-flv-c6",
            "pull-flv-c1",
            "pull-flv-e1",
            "pull-flv-h6",
        ] {
            let raw = url(&format!("http://{label}.douyincdn.com/stage/a.flv"));
            let p = Policy::new("douyin", &raw, false).unwrap();
            assert!(p.https_alternative(&raw).is_some());
            assert!(p.raw_flv_redirect_source().is_none());
            assert!(p.https_alternative(&raw.join("b.flv").unwrap()).is_none());
            assert!(Policy::new("huya", &raw, false)
                .unwrap()
                .https_alternative(&raw)
                .is_none());
        }
        for raw in [
            "http://pull-flv-q1.douyincdn.com/a.flv",
            "http://pull-flv-q11-admin.douyincdn.com/a.flv",
            "http://pull-x0-t5-hls.douyincdn.com/a.flv",
            "http://pull-flv-h60.douyincdn.com/a.flv",
            "http://pull-flv-e11.douyincdn.com/a.flv",
            "http://pull-flv-l110.douyincdn.com/a.flv",
            "http://x.pull-flv-l11.douyincdn.com/a.flv",
            "http://pull-flv-l11.douyincdn.com.example.org/a.flv",
            "http://pull-flv-l11.douyincdn.com:443/a.flv",
            "http://pull-flv-l11.douyincdn.com/a.m3u8",
            "http://pull-cold-f5.douyincdn.com/a.ts",
        ] {
            let raw = url(raw);
            assert!(Policy::new("douyin", &raw, false)
                .unwrap()
                .https_alternative(&raw)
                .is_none());
        }
    }

    #[test]
    fn douyin_exact_https_redirect_passes_and_http_ipv4_stays_rejected() {
        let from = url("https://pull-x4-t5.douyincdn.com/thirdgame/a.flv");
        let policy = Policy::new("douyin", &from, false).unwrap();
        let target = url("https://119-167-228-118.bytefcdnrd.com/thirdgame/a.flv");
        assert_eq!(
            policy.validate_redirect(&from, &target, 302, true),
            Ok(true)
        );
        assert!(policy.allows_redirect_tunnel(&url("https://119-167-228-118.bytefcdnrd.com/")));
        assert!(policy.validate_url(&target).is_err());
        assert!(policy
            .validate_redirect(&from, &target, 302, false)
            .is_err());
        assert!(policy.validate_redirect(&from, &target, 301, true).is_err());
        assert!(policy
            .validate_redirect(&target, &target, 302, true)
            .is_err());
        for bad in [
            "https://119-167-228-118.bytefcdnrd.com/thirdgame/b.flv",
            "http://119-167-228-118.bytefcdnrd.com/thirdgame/a.flv",
            "https://119-167-228-118.bytefcdnrd.com:8443/thirdgame/a.flv",
            "https://10-0-0-1.bytefcdnrd.com/thirdgame/a.flv",
            "http://116.148.232.78/thirdgame/a.flv",
        ] {
            assert!(policy
                .validate_redirect(&from, &url(bad), 302, true)
                .is_err());
        }
        // 未逐一实证的 douyincdn.com 子域与 HTTP 80 -> IPv4 一律拒绝且不授权隧道。
        let other_https = url("https://pull-flv-q1.douyincdn.com/stage/a.flv");
        let other_policy = Policy::new("douyin", &other_https, false).unwrap();
        assert!(other_policy
            .validate_redirect(
                &other_https,
                &url("https://119-167-228-118.bytefcdnrd.com/stage/a.flv"),
                302,
                true
            )
            .is_err());
        assert!(
            !other_policy.allows_redirect_tunnel(&url("https://119-167-228-118.bytefcdnrd.com/"))
        );
        for (src, dst) in [
            (
                "http://pull-flv-q1.douyincdn.com/stage/a.flv",
                "http://101.64.178.237/pull-flv-q1.douyincdn.com/stage/a.flv",
            ),
            (
                "http://pull-x4-t5.douyincdn.com/thirdgame/a.flv",
                "http://116.148.232.78/thirdgame/a.flv",
            ),
            (
                "http://pull-x4-t5.douyincdn.com/thirdgame/a.flv",
                "https://119-167-228-118.bytefcdnrd.com/thirdgame/a.flv",
            ),
        ] {
            let p = Policy::new("douyin", &url(src), false).unwrap();
            assert!(
                p.validate_redirect(&url(src), &url(dst), 302, true)
                    .is_err(),
                "不应放行 {src} -> {dst}"
            );
            assert!(!p.allows_redirect_tunnel(&url("https://119-167-228-118.bytefcdnrd.com/")));
        }
    }

    #[test]
    fn raw_flv_redirect_allows_only_exact_public_first_hop_targets() {
        // 斗鱼 huos1a -> bytefcdnrd：同路径、公网样式四段、HTTPS 443 合法。
        let douyu = Policy::new(
            "douyu",
            &url("https://huos1a.douyucdn2.cn/live/a.flv?token=1"),
            false,
        )
        .unwrap();
        let byte_target = url("https://61-147-163-158.bytefcdnrd.com/live/a.flv");
        let from = url("https://huos1a.douyucdn2.cn/live/a.flv");
        // 普通 validate_url 保持严格策略：直接传入共享 CDN 或紧随其后的子资源均拒绝。
        assert!(douyu.validate_url(&byte_target).is_err());
        assert!(douyu.validate_url(&from).is_ok());
        assert_eq!(
            douyu.validate_redirect(&from, &byte_target, 302, true),
            Ok(true)
        );
        let alt = url("https://huosa.douyucdn2.cn/live/a.flv");
        let policy = Policy::new("douyu", &alt, false).unwrap();
        assert_eq!(
            policy.validate_redirect(&alt, &byte_target, 302, true),
            Ok(true)
        );
        assert!(policy
            .validate_redirect(&from, &byte_target, 302, true)
            .is_err());
        assert!(policy
            .validate_redirect(&alt, &byte_target, 302, false)
            .is_err());
        assert!(policy.validate_url(&byte_target).is_err());
        assert!(douyu
            .validate_redirect(&from, &byte_target, 301, true)
            .is_err());
        assert!(douyu
            .validate_redirect(&from, &byte_target, 302, false)
            .is_err());
        // 第二跳来源已不是原候选，特例失效。
        assert!(douyu
            .validate_redirect(&byte_target, &byte_target, 302, true)
            .is_err());

        for bad in [
            "https://61-147-163-158.bytefcdnrd.com/live/b.flv",
            "https://61-147-163-158.bytefcdnrd.com/live/a.flv/extra",
            "http://61-147-163-158.bytefcdnrd.com/live/a.flv",
            "https://61-147-163-158.bytefcdnrd.com:8443/live/a.flv",
            "https://61-147-163-158.bytefcdnrd.com:80/live/a.flv",
            "https://u:p@61-147-163-158.bytefcdnrd.com/live/a.flv",
            "https://10-0-0-1.bytefcdnrd.com/live/a.flv",
            "https://127-0-0-1.bytefcdnrd.com/live/a.flv",
            "https://0-0-0-0.bytefcdnrd.com/live/a.flv",
            "https://169-254-169-254.bytefcdnrd.com/live/a.flv",
            "https://256-1-2-3.bytefcdnrd.com/live/a.flv",
            "https://61-147-163.bytefcdnrd.com/live/a.flv",
            "https://61-147-163-158-1.bytefcdnrd.com/live/a.flv",
            "https://061-147-163-158.bytefcdnrd.com/live/a.flv",
            "https://a.61-147-163-158.bytefcdnrd.com/live/a.flv",
            "https://bytefcdnrd.com/live/a.flv",
            "https://61-147-163-158.bytefcdnrd.com.evil.com/live/a.flv",
            "https://61-147-163-158.xbytefcdnrd.com/live/a.flv",
            "https://evil.example/live/a.flv",
        ] {
            assert!(
                douyu.validate_url(&url(bad)).is_err(),
                "斗鱼特例不应放行 {bad}"
            );
        }
        // 斗鱼特例不允许跳跃到虎牙 tbcache 目标。
        let tb = format!(
            "https://{}.mobgslb.tbcache.com/al.flv.huya.com/live/a.flv",
            "a".repeat(33)
        );
        assert!(douyu.validate_url(&url(&tb)).is_err());

        // 虎牙 tx.flv -> bytefcdnrd；不允许 tbcache。
        let tx = Policy::new("huya", &url("https://tx.flv.huya.com/src/a.flv"), false).unwrap();
        assert!(tx
            .validate_url(&url("https://1-2-3-4.bytefcdnrd.com/src/a.flv"))
            .is_err());
        assert_eq!(
            tx.validate_redirect(
                &url("https://tx.flv.huya.com/src/a.flv"),
                &url("https://1-2-3-4.bytefcdnrd.com/src/a.flv"),
                302,
                true
            ),
            Ok(true)
        );
        assert!(tx
            .validate_url(&url(&tb.replace("al.flv.huya.com/live", "src")))
            .is_err());
        assert!(!tx.allows_redirect_tunnel(&url(&format!(
            "https://{}.mobgslb.tbcache.com/",
            "a".repeat(33)
        ))));

        // 虎牙 al.flv -> 恰 33 位标签.mobgslb.tbcache.com，路径必须加 /al.flv.huya.com 前缀。
        let al = Policy::new("huya", &url("https://al.flv.huya.com/src/a.flv"), false).unwrap();
        let good_tb = format!(
            "https://{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
            "a".repeat(33)
        );
        assert!(al.validate_url(&url(&good_tb)).is_err());
        assert_eq!(
            al.validate_redirect(
                &url("https://al.flv.huya.com/src/a.flv"),
                &url(&good_tb),
                302,
                true
            ),
            Ok(true)
        );
        for bad in [
            format!("https://{}.mobgslb.tbcache.com/src/a.flv", "a".repeat(33)),
            format!(
                "https://{}.mobgslb.tbcache.com/al.flv.huya.com/src/b.flv",
                "a".repeat(33)
            ),
            format!(
                "https://{}.mobgslb.tbcache.com/x/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            format!(
                "https://{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(32)
            ),
            format!(
                "https://{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(34)
            ),
            format!(
                "https://{}-.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(32)
            ),
            format!(
                "https://a.{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            format!(
                "http://{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            format!(
                "https://{}.mobgslb.tbcache.com:8443/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            format!(
                "https://u:p@{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            format!(
                "https://{}.mobgslb.tbcache.com.evil.com/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            format!(
                "https://{}.tbcache.com/al.flv.huya.com/src/a.flv",
                "a".repeat(33)
            ),
            "https://mobgslb.tbcache.com/al.flv.huya.com/src/a.flv".to_string(),
        ] {
            assert!(al.validate_url(&url(&bad)).is_err(), "应拒绝 {bad}");
        }
        assert!(al
            .validate_url(&url("https://1-2-3-4.bytefcdnrd.com/src/a.flv"))
            .is_err());

        // 非候选来源、非 .flv、非 HTTPS 443、跨平台均不获得特例；普通策略不放宽。
        for (platform, candidate_url) in [
            ("douyu", "https://tc-tct.douyucdn.cn/live/a.flv"),
            ("douyu", "https://huos1a.douyucdn2.cn/live/a.m3u8"),
            ("douyu", "https://huos1a.douyucdn2.cn/live/a.ts"),
            ("huya", "https://huos1a.douyucdn2.cn/live/a.flv"),
            ("douyu", "https://tx.flv.huya.com/src/a.flv"),
            ("huya", "https://al.flv.huya.com/src/a.ts"),
        ] {
            let policy = Policy::new(platform, &url(candidate_url), false).unwrap();
            assert!(
                policy
                    .validate_url(&url("https://1-2-3-4.bytefcdnrd.com/live/a.flv"))
                    .is_err(),
                "{platform} {candidate_url} 不应获得 bytefcdnrd 特例"
            );
            assert!(
                policy.validate_url(&url(&good_tb)).is_err(),
                "{platform} {candidate_url} 不应获得 tbcache 特例"
            );
        }
        let http_source = Policy::new(
            "douyu",
            &url("http://huos1a.douyucdn2.cn/live/a.flv"),
            false,
        )
        .unwrap();
        assert!(http_source
            .validate_url(&url("https://1-2-3-4.bytefcdnrd.com/live/a.flv"))
            .is_err());
        let nonstandard = Policy::new(
            "douyu",
            &url("https://huos1a.douyucdn2.cn:8443/live/a.flv"),
            true,
        )
        .unwrap();
        assert!(nonstandard
            .validate_url(&url("https://1-2-3-4.bytefcdnrd.com/live/a.flv"))
            .is_err());

        // CONNECT 适配器的独立隧道形状校验：只接受精确特例主机与 443。
        assert!(douyu.allows_redirect_tunnel(&url("https://61-147-163-158.bytefcdnrd.com/")));
        assert!(!douyu.allows_redirect_tunnel(&url("https://61-147-163-158.bytefcdnrd.com:8443/")));
        assert!(!douyu.allows_redirect_tunnel(&url("http://61-147-163-158.bytefcdnrd.com/")));
        assert!(!douyu.allows_redirect_tunnel(&url("https://a.61-147-163-158.bytefcdnrd.com/")));
        assert!(!douyu.allows_redirect_tunnel(&url("https://bytefcdnrd.com/")));
        assert!(al.allows_redirect_tunnel(&url(&format!(
            "https://{}.mobgslb.tbcache.com/",
            "a".repeat(33)
        ))));
        assert!(!al.allows_redirect_tunnel(&url(&format!(
            "https://{}.mobgslb.tbcache.com/",
            "a".repeat(32)
        ))));
        assert!(!al.allows_redirect_tunnel(&url("https://mobgslb.tbcache.com/")));
        let hls_policy =
            Policy::new("huya", &url("https://al.flv.huya.com/src/a.m3u8"), false).unwrap();
        assert!(!hls_policy.allows_redirect_tunnel(&url(&format!(
            "https://{}.mobgslb.tbcache.com/",
            "a".repeat(33)
        ))));
        // 普通域名与既有 B 站特例保持不变。
        assert!(douyu
            .validate_url(&url("https://hdltc1.douyucdn.cn/live/b.flv"))
            .is_ok());
        assert!(douyu
            .validate_url(&url("https://evil.example/live/b.flv"))
            .is_err());
    }

    #[test]
    fn cookie_sanitizer_keeps_only_device_id() {
        let mut raw = BTreeMap::new();
        raw.insert("Referer".into(), "https://www.douyu.com/9999".into());
        raw.insert("Origin".into(), "https://www.douyu.com".into());
        raw.insert("User-Agent".into(), "Mozilla/5.0 test".into());
        raw.insert(
            "Cookie".into(),
            "SESSDATA=secret; dy_did=abc123; acf_uid=1".into(),
        );
        raw.insert("Authorization".into(), "Bearer secret".into());
        raw.insert("X-Custom".into(), "drop".into());
        let out = sanitize_candidate_headers(&raw);
        let names: Vec<String> = out.iter().map(|(n, _)| n.as_str().to_string()).collect();
        assert!(names.contains(&"cookie".to_string()));
        assert!(!names.contains(&"authorization".to_string()));
        assert!(!names.contains(&"x-custom".to_string()));
        let cookie = out
            .iter()
            .find(|(n, _)| n.as_str() == "cookie")
            .map(|(_, v)| v.to_str().unwrap().to_string())
            .unwrap();
        assert_eq!(cookie, "dy_did=abc123");
    }
}
