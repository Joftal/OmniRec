//! 301 第 6 节：按录制组保存中断、接回、来源变化与可靠缺口证据。
//!
//! 只保存脱敏后的计数、原因、时间和实际参数值，不保存媒体地址、代理地址、
//! 账号、凭据或弹幕正文。旧库没有证据时查询返回 `null`，不补造正常值。

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::{db_err, now_ts, Db};
use crate::error::AppError;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS recording_report_group (
    group_id TEXT PRIMARY KEY,
    room_id TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recording_gap_evidence (
    session_id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
    gap_ms INTEGER NOT NULL CHECK(gap_ms>0)
);
CREATE INDEX IF NOT EXISTS idx_gap_group ON recording_gap_evidence(group_id);

CREATE TABLE IF NOT EXISTS recording_interruption (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
    room_id TEXT NOT NULL DEFAULT '',
    session_id TEXT NOT NULL,
    task_id TEXT,
    process_seq INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    recovered_at INTEGER,
    recovered_session_id TEXT,
    waited_proxy INTEGER NOT NULL DEFAULT 0 CHECK (waited_proxy IN (0, 1)),
    line_changed INTEGER NOT NULL DEFAULT 0 CHECK (line_changed IN (0, 1)),
    from_quality TEXT,
    from_format TEXT,
    from_codec TEXT,
    from_line TEXT,
    gap_known INTEGER NOT NULL DEFAULT 0 CHECK (gap_known IN (0, 1)),
    gap_ms INTEGER NOT NULL DEFAULT 0 CHECK (gap_ms >= 0),
    gap_ranges TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL,
    UNIQUE (session_id, process_seq)
);

CREATE INDEX IF NOT EXISTS idx_recording_interruption_group
    ON recording_interruption (group_id, id);

CREATE TABLE IF NOT EXISTS recording_change (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
    change_key TEXT NOT NULL UNIQUE,
    old_id TEXT NOT NULL,
    new_id TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('quality', 'codec', 'format', 'unknown', 'line')),
    from_quality TEXT,
    to_quality TEXT,
    from_format TEXT,
    to_format TEXT,
    from_codec TEXT,
    to_codec TEXT,
    from_line TEXT,
    to_line TEXT,
    line_changed INTEGER CHECK (line_changed IN (0, 1)),
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_recording_change_group
    ON recording_change (group_id, id);

-- 删除分组最后一条会话时一并清理证据；删除单个片段或临时试录行时保留整组证据。
CREATE TRIGGER IF NOT EXISTS recording_report_session_deleted
AFTER DELETE ON record_session
WHEN EXISTS (
    SELECT 1 FROM recording_report_group
     WHERE group_id = COALESCE(NULLIF(OLD.group_id, ''), OLD.id)
)
BEGIN
    DELETE FROM recording_report_group
     WHERE group_id = COALESCE(NULLIF(OLD.group_id, ''), OLD.id)
       AND NOT EXISTS (
           SELECT 1 FROM record_session
            WHERE COALESCE(NULLIF(group_id, ''), id) =
                  COALESCE(NULLIF(OLD.group_id, ''), OLD.id)
       );
END;
";

/// 新录制的正式会话登记证据组；旧历史不调用这里，因此仍返回 `null`。
#[derive(Clone, Debug)]
pub(crate) struct RecordingInterruption {
    pub(crate) group_id: String,
    pub(crate) room_id: String,
    pub(crate) session_id: String,
    pub(crate) task_id: Option<String>,
    pub(crate) process_seq: i64,
    pub(crate) started_at: i64,
    pub(crate) waited_proxy: bool,
    pub(crate) line_changed: bool,
    pub(crate) from_quality: Option<String>,
    pub(crate) from_format: Option<String>,
    pub(crate) from_codec: Option<String>,
    pub(crate) from_line: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordingChange {
    pub(crate) group_id: String,
    pub(crate) change_key: String,
    pub(crate) old_id: String,
    pub(crate) new_id: String,
    pub(crate) reason: String,
    pub(crate) from_quality: Option<String>,
    pub(crate) to_quality: Option<String>,
    pub(crate) from_format: Option<String>,
    pub(crate) to_format: Option<String>,
    pub(crate) from_codec: Option<String>,
    pub(crate) to_codec: Option<String>,
    pub(crate) from_line: Option<String>,
    pub(crate) to_line: Option<String>,
    pub(crate) line_changed: Option<bool>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordingRecovery {
    pub(crate) early_media: bool,
    pub(crate) event_id: Option<i64>,
    pub(crate) group_id: String,
    pub(crate) event_session_id: String,
    pub(crate) process_seq: i64,
    pub(crate) recovered_session_id: String,
    pub(crate) recovered_at: i64,
    /// `Some([])` 表示有证据证明接回覆盖完整；`Some(ranges)` 是可靠缺口区间；
    /// `None` 表示没有足够证据，既不算 0 也不按断线时长猜测。
    pub(crate) gap_ranges: Option<Vec<(i64, i64)>>,
    pub(crate) line_changed: bool,
    pub(crate) line_change: Option<RecordingChange>,
}

fn normalize_ranges(ranges: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut sorted: Vec<(i64, i64)> = ranges
        .iter()
        .filter_map(|&(start, end)| {
            let (start, end) = if start <= end {
                (start, end)
            } else {
                (end, start)
            };
            let start = start.max(0);
            (end > start).then_some((start, end))
        })
        .collect();
    sorted.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(sorted.len());
    for (start, end) in sorted {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn union_ms(ranges: &[(i64, i64)]) -> i64 {
    normalize_ranges(ranges)
        .into_iter()
        .fold(0i64, |total, (start, end)| {
            total.saturating_add(end.saturating_sub(start))
        })
}

fn valid_reason(reason: &str) -> bool {
    matches!(reason, "quality" | "codec" | "format" | "unknown" | "line")
}

/// 去掉线路显示名尾部的封装/协议后缀（如抖音 `t26 FLV`、`t26 HLS`），
/// 避免仅切换格式时误判成换线。
fn strip_format_suffix(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        let stripped = s.rsplit_once(char::is_whitespace).and_then(|(head, tail)| {
            matches!(tail.to_ascii_lowercase().as_str(), "flv" | "hls" | "ts")
                .then(|| head.trim_end().trim_end_matches('·').trim_end())
                .filter(|next| !next.is_empty())
        });
        match stripped {
            Some(next) => s = next,
            None => break,
        }
    }
    s
}

/// 用于内部比较线路是否真实变化的归一化键（不用于直接展示，可能仍含原始域名或 URL）。
pub(crate) fn normalize_line_key(value: &str) -> Option<String> {
    let stripped = strip_format_suffix(value);
    if stripped.is_empty() || matches!(stripped.to_ascii_lowercase().as_str(), "flv" | "hls" | "ts")
    {
        return None;
    }
    Some(stripped.to_string())
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, byte)| {
        if matches!(idx, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

fn is_hex_id(value: &str) -> bool {
    value.len() >= 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_domain_or_ip(value: &str) -> bool {
    // 归一化全角点号，统一拦截纯 ASCII 域名/IP 与“域名混合中文”。
    let normalized = value.replace('．', ".");
    if !normalized.contains('.') {
        return false;
    }
    if normalized.is_ascii() {
        return true;
    }
    let bytes = normalized.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'.' {
            continue;
        }
        // 如 “中文.com”、“主线(a.cn)”、“主线．net”
        let right_alpha = bytes[idx + 1..]
            .iter()
            .take_while(|ch| ch.is_ascii_alphabetic())
            .count();
        if right_alpha >= 2 {
            return true;
        }
        // 如 “主线 a.b”、“主线（192.168.1.1）”、“腾讯云 118.24.1.2”
        let left_is_ascii =
            idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'-');
        let right_is_ascii = idx + 1 < bytes.len()
            && (bytes[idx + 1].is_ascii_alphanumeric() || bytes[idx + 1] == b'-');
        if left_is_ascii && right_is_ascii {
            return true;
        }
    }
    false
}

fn contains_sensitive_term(lower: &str) -> bool {
    [
        "cookie",
        "sessdata",
        "bili_jct",
        "ttwid",
        "authorization",
        "bearer ",
        "token",
        "secret",
        "auth_key",
        "wssecret",
        "signature",
        "password",
        "passwd",
    ]
    .iter()
    .any(|term| lower.contains(term))
}

fn is_huya_code(token: &str) -> bool {
    token
        .get(0..2)
        .is_some_and(|prefix| matches!(prefix, "AL" | "TX" | "HS" | "WS"))
        && token[2..].bytes().all(|byte| byte.is_ascii_digit())
}

/// 抖音等平台从 CDN 主机名提取的短节点标识（如 `t26`、`t96`、`c13`、`l11`、`f5a`、`c13v2`）。
fn is_cdn_short_tag(token: &str) -> bool {
    let bytes = token.as_bytes();
    let letters = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if !(1..=3).contains(&letters) || letters >= bytes.len() {
        return false;
    }
    let digits = bytes[letters..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    digits > 0
        && bytes[letters + digits..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric())
}

fn is_internal_token(token: &str) -> bool {
    if !token.is_ascii() || token.is_empty() {
        return false;
    }
    if is_uuid(token) || is_hex_id(token) || is_huya_code(token) || is_cdn_short_tag(token) {
        return true;
    }
    let lower = token.to_ascii_lowercase();
    if [
        "cdn-", "cdn_", "pull-", "push-", "node-", "line-", "line_", "room-", "id-",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    [
        "-h5", "_h5", "-flv", "_flv", "-hls", "_hls", "-rtmp", "_rtmp", "-cdn", "_cdn",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

fn is_internal_line_id(value: &str, lower: &str) -> bool {
    if lower.contains("--")
        || lower.contains("scdn")
        || lower.contains("gotcha")
        || lower.contains("bilivideo")
        || lower.contains("douyincdn")
        || lower.contains("douyucdn")
        || lower.contains("huyacdn")
    {
        return true;
    }
    value
        .split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '(' | ')'
                        | '（'
                        | '）'
                        | '['
                        | ']'
                        | '【'
                        | '】'
                        | '{'
                        | '}'
                        | '<'
                        | '>'
                        | ','
                        | '，'
                        | '。'
                        | ';'
                        | '；'
                        | '、'
                        | '|'
                )
        })
        .any(is_internal_token)
}

/// 过滤 URL、域名、IP、Cookie/凭据与内部线路编号，仅保留可展示的线路名。
pub(crate) fn sanitize_line_name(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) || raw.chars().count() > 64 {
        return None;
    }
    let key = normalize_line_key(raw)?;
    if key.chars().count() > 64 {
        return None;
    }
    if key.contains("://")
        || key.chars().any(|ch| {
            matches!(
                ch,
                '/' | '\\'
                    | '?'
                    | '&'
                    | '='
                    | ';'
                    | ':'
                    | '@'
                    | '%'
                    | '['
                    | ']'
                    | '<'
                    | '>'
                    | '"'
                    | '\''
            )
        })
    {
        return None;
    }
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "cdn" | "flv" | "hls" | "ts" | "unknown" | "auto" | "none" | "null" | "n/a" | "default"
    ) {
        return None;
    }
    if contains_sensitive_term(&lower)
        || key.bytes().all(|byte| byte.is_ascii_digit())
        || is_uuid(&key)
        || is_hex_id(&key)
        || is_domain_or_ip(&key)
        || is_internal_line_id(&key, &lower)
    {
        return None;
    }
    Some(key)
}

type SanitizedLines = (Option<String>, Option<String>, Option<i64>);

fn validate_and_sanitize_change(change: &RecordingChange) -> Result<SanitizedLines, AppError> {
    let group_id = change.group_id.trim();
    let old_id = change.old_id.trim();
    let new_id = change.new_id.trim();
    if group_id.is_empty() || old_id.is_empty() || new_id.is_empty() {
        return Err(AppError::User("录制来源变化标识无效".into()));
    }
    if change.change_key.trim().is_empty() {
        return Err(AppError::User("录制来源变化去重键无效".into()));
    }
    if !valid_reason(&change.reason) {
        return Err(AppError::User("录制来源变化原因无效".into()));
    }
    let from_key = change.from_line.as_deref().and_then(normalize_line_key);
    let to_key = change.to_line.as_deref().and_then(normalize_line_key);
    let raw_diff = from_key
        .as_ref()
        .zip(to_key.as_ref())
        .is_some_and(|(old, new)| old != new);
    if old_id == new_id {
        if change.reason != "line" {
            return Err(AppError::User("同会话变更仅支持线路变化".into()));
        }
        if from_key.is_some() && from_key == to_key {
            return Err(AppError::User("同会话线路未变化".into()));
        }
    }
    let line_changed = if old_id == new_id || change.line_changed == Some(true) || raw_diff {
        Some(1)
    } else if change.line_changed == Some(false) {
        Some(0)
    } else {
        None
    };
    Ok((
        sanitize_line_name(change.from_line.as_deref()),
        sanitize_line_name(change.to_line.as_deref()),
        line_changed,
    ))
}

fn insert_recording_change_in(
    tx: &Connection,
    change: &RecordingChange,
    now: i64,
) -> Result<(), AppError> {
    let (from_line, to_line, line_changed) = validate_and_sanitize_change(change)?;
    ensure_group_in(tx, &change.group_id, "")?;
    tx.execute(
        "INSERT INTO recording_change (
            group_id, change_key, old_id, new_id, reason,
            from_quality, to_quality, from_format, to_format,
            from_codec, to_codec, from_line, to_line, line_changed, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(change_key) DO UPDATE SET
            group_id = excluded.group_id,
            old_id = excluded.old_id,
            new_id = excluded.new_id,
            reason = excluded.reason,
            from_quality = excluded.from_quality,
            to_quality = excluded.to_quality,
            from_format = excluded.from_format,
            to_format = excluded.to_format,
            from_codec = excluded.from_codec,
            to_codec = excluded.to_codec,
            from_line = excluded.from_line,
            to_line = excluded.to_line,
            line_changed = excluded.line_changed",
        params![
            change.group_id.trim(),
            change.change_key.trim(),
            change.old_id.trim(),
            change.new_id.trim(),
            change.reason,
            change.from_quality.as_deref(),
            change.to_quality.as_deref(),
            change.from_format.as_deref(),
            change.to_format.as_deref(),
            change.from_codec.as_deref(),
            change.to_codec.as_deref(),
            from_line.as_deref(),
            to_line.as_deref(),
            line_changed,
            now,
        ],
    )
    .map_err(db_err)?;
    Ok(())
}

/// 一次查询内按录制组预加载的分割拓扑，避免多条换线反复扫描同组历史或误判其他会话分割。
struct GroupSplitIndex {
    link_tails: HashMap<String, Option<String>>,
    handoff_roots: HashSet<String>,
    members: Vec<(String, i64, Option<String>)>,
}

impl GroupSplitIndex {
    fn is_split(&self, session_id: &str, clip_index: i64) -> bool {
        // 已有正式 clip_link.old_tail 绑定时直接以绑定为准：
        // old_tail == session_id 可直接排除同组其他会话后续分割的干扰。
        if let Some(Some(tail)) = self.link_tails.get(session_id) {
            return tail != session_id;
        }
        let next_handoff_index = self
            .members
            .iter()
            .filter(|(id, idx, _)| {
                id != session_id && *idx > clip_index && self.handoff_roots.contains(id)
            })
            .map(|(_, idx, _)| *idx)
            .min();
        self.members.iter().any(|(id, idx, split_reason)| {
            id != session_id
                && *idx > clip_index
                && next_handoff_index.is_none_or(|limit| *idx < limit)
                && !self.handoff_roots.contains(id)
                && matches!(split_reason.as_deref(), Some("duration" | "size" | "title"))
        })
    }
}

fn load_group_split_index(conn: &Connection, group_id: &str) -> Result<GroupSplitIndex, AppError> {
    let mut link_tails = HashMap::new();
    let mut handoff_roots = HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT old_root, new_root, old_tail
                   FROM clip_link
                  WHERE group_id = ?1",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![group_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(db_err)?;
        for row in rows {
            let (old_root, new_root, old_tail) = row.map_err(db_err)?;
            link_tails.insert(old_root, old_tail);
            handoff_roots.insert(new_root);
        }
    }
    {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT new_id
                   FROM recording_change
                  WHERE group_id = ?1 AND old_id <> new_id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![group_id], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        for row in rows {
            handoff_roots.insert(row.map_err(db_err)?);
        }
    }
    let mut members = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, clip_index, split_reason
                   FROM record_session
                  WHERE COALESCE(NULLIF(group_id, ''), id) = ?1
                    AND status <> 'absorbed'",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![group_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(db_err)?;
        for row in rows {
            let (id, clip_index, split_reason) = row.map_err(db_err)?;
            if matches!(
                split_reason.as_deref(),
                Some("quality_upgrade" | "quality_upgraded")
            ) {
                handoff_roots.insert(id.clone());
            }
            members.push((id, clip_index, split_reason));
        }
    }
    Ok(GroupSplitIndex {
        link_tails,
        handoff_roots,
        members,
    })
}

fn is_session_split_cached(
    conn: &Connection,
    split_cache: &mut HashMap<String, GroupSplitIndex>,
    session_id: &str,
    group_id: &str,
    clip_index: i64,
) -> Result<bool, AppError> {
    if !split_cache.contains_key(group_id) {
        let index = load_group_split_index(conn, group_id)?;
        split_cache.insert(group_id.to_string(), index);
    }
    Ok(split_cache
        .get(group_id)
        .is_some_and(|index| index.is_split(session_id, clip_index)))
}

/// 同会话换线（oldId = newId）的交付状态：
/// - `continuing`：仍在录制（未停录封口，且未进入待交付清单）
/// - `pending`：已停录或尚有收尾清单/跨来源待交付，等待确认最终交付
/// - `joined`：已确认交付为同一份非空文件（单文件 finished 或被 source_delivery 吸收到已完成代表文件），且未被分割另行交付
/// - `None`：分割、失败、中止、空文件或状态不足以确认
fn same_session_delivery_cached(
    conn: &Connection,
    delivery_cache: &mut HashMap<String, Option<&'static str>>,
    split_cache: &mut HashMap<String, GroupSplitIndex>,
    session_id: &str,
) -> Result<Option<&'static str>, AppError> {
    if let Some(&cached) = delivery_cache.get(session_id) {
        return Ok(cached);
    }
    let result = same_session_delivery(conn, split_cache, session_id)?;
    delivery_cache.insert(session_id.to_string(), result);
    Ok(result)
}

fn same_session_delivery(
    conn: &Connection,
    split_cache: &mut HashMap<String, GroupSplitIndex>,
    session_id: &str,
) -> Result<Option<&'static str>, AppError> {
    let row = conn
        .query_row(
            "SELECT s.status,
                    s.file_size,
                    s.capture_closed_at,
                    COALESCE(NULLIF(TRIM(s.split_manifest), ''), '') <> '',
                    s.post_state,
                    COALESCE(NULLIF(s.group_id, ''), s.id),
                    s.clip_index,
                    m.representative_id,
                    rep.status,
                    rep.file_size,
                    COALESCE(NULLIF(TRIM(rep.split_manifest), ''), '') <> '',
                    rep.post_state,
                    COALESCE(NULLIF(rep.group_id, ''), rep.id),
                    rep.clip_index
               FROM record_session s
               LEFT JOIN source_delivery_member m ON m.absorbed_id = s.id
               LEFT JOIN record_session rep ON rep.id = m.representative_id
              WHERE s.id = ?1",
            params![session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                    row.get::<_, Option<i64>>(13)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?;
    let Some((
        status,
        file_size,
        capture_closed_at,
        manifest_pending,
        post_state,
        group_id,
        clip_index,
        rep_id,
        rep_status,
        rep_size,
        rep_manifest_pending,
        rep_post_state,
        rep_group_id,
        rep_clip_index,
    )) = row
    else {
        return Ok(None);
    };
    match status.as_str() {
        "recording" => {
            if capture_closed_at.is_some() || manifest_pending {
                Ok(Some("pending"))
            } else {
                Ok(Some("continuing"))
            }
        }
        "absorbed" => {
            let Some(rep_id) = rep_id else {
                return Ok(None);
            };
            match rep_status.as_deref() {
                Some("finished")
                    if rep_size.unwrap_or(0) > 0
                        && rep_manifest_pending == Some(0)
                        && rep_post_state.as_deref() != Some("recording") =>
                {
                    let rep_group = rep_group_id.as_deref().unwrap_or(rep_id.as_str());
                    if is_session_split_cached(
                        conn,
                        split_cache,
                        &rep_id,
                        rep_group,
                        rep_clip_index.unwrap_or(0),
                    )? {
                        Ok(None)
                    } else {
                        Ok(Some("joined"))
                    }
                }
                Some("recording") => Ok(Some("pending")),
                _ => Ok(None),
            }
        }
        "finished" => {
            if file_size <= 0 || post_state == "recording" {
                return Ok(None);
            }
            let in_source_pending: bool = conn
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM source_pending WHERE id = ?1 OR next_id = ?1
                     )",
                    params![session_id],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(db_err)?
                != 0;
            if manifest_pending || in_source_pending {
                return Ok(Some("pending"));
            }
            if is_session_split_cached(conn, split_cache, session_id, &group_id, clip_index)? {
                return Ok(None);
            }
            Ok(Some("joined"))
        }
        _ => Ok(None),
    }
}

fn ensure_group_in(conn: &Connection, group_id: &str, room_id: &str) -> Result<(), AppError> {
    let group_id = group_id.trim();
    if group_id.is_empty() {
        return Err(AppError::User("录制组标识无效".into()));
    }
    let room_id = room_id.trim();
    let room_id = if room_id.is_empty() {
        conn.query_row(
            "SELECT COALESCE(
                (SELECT room_id FROM record_session
                  WHERE COALESCE(NULLIF(group_id, ''), id) = ?1 LIMIT 1), '')",
            params![group_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(db_err)?
    } else {
        room_id.to_string()
    };
    let now = now_ts();
    conn.execute(
        "INSERT OR IGNORE INTO recording_report_group
            (group_id, room_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3)",
        params![group_id, room_id, now],
    )
    .map_err(db_err)?;
    conn.execute(
        "UPDATE recording_report_group SET updated_at = ?2 WHERE group_id = ?1",
        params![group_id, now],
    )
    .map_err(db_err)?;
    Ok(())
}

impl Db {
    /// 建表并安装分组清理触发器；可重复执行，由打开数据库流程调用。
    pub(crate) fn save_recording_gaps(
        &self,
        session: &str,
        ranges: &[(i64, i64)],
    ) -> Result<(), AppError> {
        let total = union_ms(ranges);
        if total > 0 {
            self.lock()
                .execute(
                    "INSERT INTO recording_gap_evidence (session_id,group_id,gap_ms)
                 SELECT s.id,r.group_id,?2 FROM record_session s
                 JOIN recording_report_group r ON r.group_id=COALESCE(s.group_id,s.id) WHERE s.id=?1
                 ON CONFLICT(session_id) DO UPDATE SET gap_ms=excluded.gap_ms",
                    params![session, total],
                )
                .map_err(db_err)?;
        }
        Ok(())
    }

    pub(crate) fn init_recording_report(&self) -> Result<(), AppError> {
        let conn = self.lock();
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        let has_line_changed: bool = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(recording_change)")
                .map_err(db_err)?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(db_err)?;
            cols.collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?
                .iter()
                .any(|name| name == "line_changed")
        };
        if !has_line_changed {
            conn.execute(
                "ALTER TABLE recording_change ADD COLUMN line_changed INTEGER CHECK (line_changed IN (0, 1))",
                [],
            )
            .map_err(db_err)?;
        }
        Ok(())
    }

    /// 新正式录制开始时登记证据组，具备“无事件”的可信起点。
    pub(crate) fn begin_recording_report(
        &self,
        group_id: &str,
        room_id: &str,
    ) -> Result<(), AppError> {
        let conn = self.lock();
        ensure_group_in(&conn, group_id, room_id)
    }

    /// 记录一次实际意外中断；同一旧采集会话与进程序号只登记一次，多次重试复用原事件。
    pub(crate) fn record_recording_interruption(
        &self,
        event: &RecordingInterruption,
    ) -> Result<i64, AppError> {
        if event.session_id.trim().is_empty() || event.process_seq <= 0 {
            return Err(AppError::User("录制中断事件标识无效".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        ensure_group_in(&tx, &event.group_id, &event.room_id)?;
        let now = now_ts();
        let started_at = if event.started_at > 0 {
            event.started_at
        } else {
            now
        };
        tx.execute(
            "INSERT OR IGNORE INTO recording_interruption (
                group_id, room_id, session_id, task_id, process_seq, started_at,
                waited_proxy, line_changed, from_quality, from_format, from_codec,
                from_line, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                event.group_id.trim(),
                event.room_id.trim(),
                event.session_id.trim(),
                event.task_id.as_deref(),
                event.process_seq,
                started_at,
                event.waited_proxy as i64,
                event.line_changed as i64,
                event.from_quality.as_deref(),
                event.from_format.as_deref(),
                event.from_codec.as_deref(),
                event.from_line.as_deref(),
                now,
            ],
        )
        .map_err(db_err)?;
        let id = tx
            .query_row(
                "SELECT id FROM recording_interruption
                  WHERE session_id = ?1 AND process_seq = ?2",
                params![event.session_id.trim(), event.process_seq],
                |row| row.get::<_, i64>(0),
            )
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(id)
    }

    /// 实际确认有效新增后登记接回并沿用原中断事件；无证据时不写入 0 或推测值。
    pub(crate) fn recover_recording_interruption(
        &self,
        recovery: &RecordingRecovery,
    ) -> Result<(), AppError> {
        if recovery.group_id.trim().is_empty() {
            return Err(AppError::User("录制组标识无效".into()));
        }
        let recovered_at = if recovery.recovered_at > 0 {
            recovery.recovered_at
        } else {
            now_ts()
        };
        let evidence = recovery.gap_ranges.as_ref().map(|ranges| {
            let merged = normalize_ranges(ranges);
            let gap_ms = union_ms(&merged);
            (
                gap_ms,
                serde_json::to_string(&merged).unwrap_or_else(|_| "[]".into()),
            )
        });
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let changed = if let Some(event_id) = recovery.event_id {
            if let Some((gap_ms, gap_ranges)) = evidence.as_ref() {
                tx.execute(
                    "UPDATE recording_interruption
                        SET recovered_at = ?2,
                            ended_at = COALESCE(ended_at, ?2),
                            recovered_session_id = ?3,
                            line_changed = CASE WHEN ?4 = 1 THEN 1 ELSE line_changed END,
                            gap_known = 1, gap_ms = ?5, gap_ranges = ?6
                      WHERE id = ?1 AND group_id = ?7 AND recovered_at IS NULL",
                    params![
                        event_id,
                        recovered_at,
                        recovery.recovered_session_id,
                        recovery.line_changed as i64,
                        gap_ms,
                        gap_ranges,
                        recovery.group_id.trim(),
                    ],
                )
                .map_err(db_err)?
            } else {
                tx.execute(
                    "UPDATE recording_interruption
                        SET recovered_at = ?2,
                            ended_at = COALESCE(ended_at, ?2),
                            recovered_session_id = ?3,
                            line_changed = CASE WHEN ?4 = 1 THEN 1 ELSE line_changed END
                      WHERE id = ?1 AND group_id = ?5 AND recovered_at IS NULL",
                    params![
                        event_id,
                        recovered_at,
                        recovery.recovered_session_id,
                        recovery.line_changed as i64,
                        recovery.group_id.trim(),
                    ],
                )
                .map_err(db_err)?
            }
        } else if let Some((gap_ms, gap_ranges)) = evidence.as_ref() {
            tx.execute(
                "UPDATE recording_interruption
                    SET recovered_at = ?4,
                        ended_at = COALESCE(ended_at, ?4),
                        recovered_session_id = ?5,
                        line_changed = CASE WHEN ?6 = 1 THEN 1 ELSE line_changed END,
                        gap_known = 1, gap_ms = ?7, gap_ranges = ?8
                  WHERE group_id = ?1 AND session_id = ?2 AND process_seq = ?3
                    AND recovered_at IS NULL",
                params![
                    recovery.group_id.trim(),
                    recovery.event_session_id,
                    recovery.process_seq,
                    recovered_at,
                    recovery.recovered_session_id,
                    recovery.line_changed as i64,
                    gap_ms,
                    gap_ranges,
                ],
            )
            .map_err(db_err)?
        } else {
            tx.execute(
                "UPDATE recording_interruption
                    SET recovered_at = ?4,
                        ended_at = COALESCE(ended_at, ?4),
                        recovered_session_id = ?5,
                        line_changed = CASE WHEN ?6 = 1 THEN 1 ELSE line_changed END
                  WHERE group_id = ?1 AND session_id = ?2 AND process_seq = ?3
                    AND recovered_at IS NULL",
                params![
                    recovery.group_id.trim(),
                    recovery.event_session_id,
                    recovery.process_seq,
                    recovered_at,
                    recovery.recovered_session_id,
                    recovery.line_changed as i64,
                ],
            )
            .map_err(db_err)?
        };
        if changed > 0 {
            if let Some(line_change) = recovery.line_change.as_ref() {
                if line_change.group_id.trim() != recovery.group_id.trim()
                    || line_change.old_id.trim() != line_change.new_id.trim()
                    || line_change.old_id.trim() != recovery.recovered_session_id.trim()
                    || line_change.reason != "line"
                {
                    return Err(AppError::User("同会话换线证据与接回事件不匹配".into()));
                }
                insert_recording_change_in(&tx, line_change, recovered_at)?;
            }
            tx.execute(
                "UPDATE recording_report_group SET updated_at = ?2 WHERE group_id = ?1",
                params![recovery.group_id.trim(), recovered_at],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 记录实际来源变化；跨会话与同会话换线都通过去重键保持幂等。
    pub(crate) fn record_recording_change(&self, change: &RecordingChange) -> Result<(), AppError> {
        let now = now_ts();
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        insert_recording_change_in(&tx, change, now)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 采集最终结束时补齐仍未接回事件的退出时间；不改接回状态或缺口证据。
    pub(crate) fn finish_recording_report_interruptions(
        &self,
        group_id: &str,
        ended_at: i64,
    ) -> Result<(), AppError> {
        if group_id.trim().is_empty() {
            return Ok(());
        }
        let ended_at = if ended_at > 0 { ended_at } else { now_ts() };
        let conn = self.lock();
        conn.execute(
            "UPDATE recording_interruption
                SET ended_at = COALESCE(ended_at, ?2)
              WHERE group_id = ?1 AND recovered_at IS NULL",
            params![group_id.trim(), ended_at],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// 按录制组汇总：有证据组返回固定 JSON，旧库无证据或组不存在返回 `null`。
    pub fn recording_report(&self, group_id: &str) -> Result<Value, AppError> {
        let requested = group_id.trim();
        if requested.is_empty() {
            return Ok(Value::Null);
        }
        let conn = self.lock();
        let direct: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM recording_report_group WHERE group_id = ?1)",
                params![requested],
                |row| row.get::<_, i64>(0),
            )
            .map_err(db_err)?
            != 0;
        let group = if direct {
            requested.to_string()
        } else {
            let resolved: Option<String> = conn
                .query_row(
                    "SELECT rr.group_id
                       FROM record_session s
                       JOIN recording_report_group rr
                         ON rr.group_id = COALESCE(NULLIF(s.group_id, ''), s.id)
                      WHERE s.id = ?1",
                    params![requested],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(group) = resolved else {
                return Ok(Value::Null);
            };
            group
        };

        let mut interruptions = 0i64;
        let mut recovered = 0i64;
        let mut possible_gap = false;
        let mut known_gaps = false;
        let mut gap_ranges: Vec<(i64, i64)> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT recovered_at, gap_known, gap_ms, gap_ranges
                       FROM recording_interruption
                      WHERE group_id = ?1
                      ORDER BY id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![group], |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let (recovered_at, gap_known, gap_ms, raw_ranges) = row.map_err(db_err)?;
                interruptions = interruptions.saturating_add(1);
                if recovered_at.is_some() {
                    recovered = recovered.saturating_add(1);
                } else {
                    possible_gap = true;
                }
                if gap_known == 0 {
                    possible_gap = true;
                } else {
                    known_gaps = true;
                    let parsed: Vec<(i64, i64)> =
                        serde_json::from_str(&raw_ranges).unwrap_or_default();
                    if parsed.is_empty() && gap_ms > 0 {
                        gap_ranges.push((0, gap_ms));
                    } else {
                        gap_ranges.extend(parsed);
                    }
                    if gap_ms > 0 {
                        possible_gap = true;
                    }
                }
            }
        }
        let verified: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(gap_ms), 0) FROM recording_gap_evidence
                  WHERE group_id = ?1",
                [&group],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if verified > 0 {
            possible_gap = true;
        }
        let confirmed_gap_ms =
            (known_gaps || verified > 0).then(|| union_ms(&gap_ranges).saturating_add(verified));

        let raw_changes = {
            let mut stmt = conn
                .prepare(
                    "SELECT old_id, new_id, reason,
                            from_quality, to_quality,
                            from_format, to_format,
                            from_codec, to_codec,
                            from_line, to_line,
                            line_changed
                       FROM recording_change
                      WHERE group_id = ?1
                      ORDER BY id",
                )
                .map_err(db_err)?;
            let mapped = stmt
                .query_map(params![group], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, Option<String>>(10)?,
                        row.get::<_, Option<i64>>(11)?,
                    ))
                })
                .map_err(db_err)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let mut delivery_cache: HashMap<String, Option<&'static str>> = HashMap::new();
        let mut split_cache: HashMap<String, GroupSplitIndex> = HashMap::new();
        let mut changes = Vec::with_capacity(raw_changes.len());
        for (
            old_id,
            new_id,
            reason,
            from_quality,
            to_quality,
            from_format,
            to_format,
            from_codec,
            to_codec,
            from_line,
            to_line,
            stored_line_changed,
        ) in raw_changes
        {
            let raw_diff = from_line
                .as_deref()
                .and_then(normalize_line_key)
                .zip(to_line.as_deref().and_then(normalize_line_key))
                .is_some_and(|(old, new)| old != new);
            let line_changed = match stored_line_changed {
                Some(1) => Some(true),
                _ if raw_diff => Some(true),
                Some(0) => Some(false),
                _ => None,
            };
            let mut item = json!({
                "oldId": old_id,
                "newId": new_id,
                "reason": reason,
                "fromQuality": from_quality,
                "toQuality": to_quality,
                "fromFormat": from_format,
                "toFormat": to_format,
                "fromCodec": from_codec,
                "toCodec": to_codec,
                "fromLine": sanitize_line_name(from_line.as_deref()),
                "toLine": sanitize_line_name(to_line.as_deref()),
            });
            if let Some(changed) = line_changed {
                item["lineChanged"] = json!(changed);
            }
            if old_id == new_id {
                if let Some(delivery) = same_session_delivery_cached(
                    &conn,
                    &mut delivery_cache,
                    &mut split_cache,
                    &old_id,
                )? {
                    item["delivery"] = json!(delivery);
                }
            }
            changes.push(item);
        }

        Ok(json!({
            "interruptions": interruptions,
            "recovered": recovered,
            "possibleGap": possible_gap,
            "confirmedGapMs": confirmed_gap_ms,
            "changes": changes,
        }))
    }
}

/// 启动恢复把崩溃遗留的 recording 行收口时，若该组已有新证据且没有未接回事件，
/// 记一次未接回中断；不猜测时长，不补造缺口证据。
pub(super) fn record_orphan_interruption(
    conn: &Connection,
    session_id: &str,
    ended_at: i64,
) -> Result<(), AppError> {
    let group: Option<String> = conn
        .query_row(
            "SELECT COALESCE(NULLIF(group_id, ''), id)
               FROM record_session WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    let Some(group) = group else {
        return Ok(());
    };
    let has_report: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM recording_report_group WHERE group_id = ?1)",
            params![group],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_err)?
        != 0;
    if !has_report {
        return Ok(());
    }
    let open: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM recording_interruption
                            WHERE group_id = ?1 AND recovered_at IS NULL)",
            params![group],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_err)?
        != 0;
    if open {
        return Ok(());
    }
    let (room_id, quality, line): (String, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT room_id, quality, line FROM record_session WHERE id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_err)?
        .unwrap_or_default();
    let now = now_ts();
    let started = if ended_at > 0 { ended_at } else { now };
    conn.execute(
        "INSERT OR IGNORE INTO recording_interruption (
            group_id, room_id, session_id, task_id, process_seq, started_at, ended_at,
            waited_proxy, line_changed, from_quality, from_line, created_at
         ) VALUES (?1, ?2, ?3, NULL, -1, ?4, ?4, 0, 0, ?5, ?6, ?7)",
        params![group, room_id, session_id, started, quality, line, now],
    )
    .map_err(db_err)?;
    conn.execute(
        "UPDATE recording_report_group SET updated_at = ?2 WHERE group_id = ?1",
        params![group, now],
    )
    .map_err(db_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn memory_db() -> Db {
        Db::open(Path::new(":memory:")).expect("打开内存库失败")
    }

    fn seed_session(db: &Db, id: &str, group: Option<&str>) {
        db.exec_batch_for_test(&format!(
            "INSERT OR IGNORE INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r1', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '标题', 0, 0);
             INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index)
             VALUES ('{id}', 'r1', 100, 'recording', '/tmp/{id}.flv', 0, 0,
                     '原画', '线路A', {}, 0);",
            group.map_or("NULL".to_string(), |g| format!("'{g}'"))
        ))
        .expect("播种会话失败");
    }

    #[test]
    fn legacy_history_without_evidence_is_null() {
        let db = memory_db();
        seed_session(&db, "old", None);
        assert_eq!(db.recording_report("old").unwrap(), Value::Null);
        assert_eq!(db.recording_report("missing").unwrap(), Value::Null);
    }

    #[test]
    fn interruption_dedupes_retries_and_does_not_guess_gap() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let event = |seq| RecordingInterruption {
            group_id: "s1".into(),
            room_id: "r1".into(),
            session_id: "s1".into(),
            task_id: None,
            process_seq: seq,
            started_at: 120,
            waited_proxy: false,
            line_changed: false,
            from_quality: Some("原画".into()),
            from_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            from_line: Some("线路A".into()),
        };
        let id1 = db.record_recording_interruption(&event(1)).unwrap();
        let id2 = db.record_recording_interruption(&event(1)).unwrap();
        assert_eq!(id1, id2, "同会话同进程序号多次登记必须复用事件");
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 0);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], Value::Null);
        assert_eq!(report["changes"], json!([]));

        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(id1),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 1,
            recovered_session_id: "s1".into(),
            recovered_at: 180,
            gap_ranges: None,
            line_changed: false,
            line_change: None,
        })
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 1);
        assert_eq!(
            report["possibleGap"], true,
            "接回本身不能证明没有缺失，没有证据时不报无缺失"
        );
        assert_eq!(report["confirmedGapMs"], Value::Null);

        // 接回后再录到新内容并再次中断，记为第二次。
        db.record_recording_interruption(&event(2)).unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 2);
        assert_eq!(report["recovered"], 1);
    }

    #[test]
    fn explicit_coverage_and_gap_ranges_are_unioned_without_duration_guess() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let record = |seq| {
            db.record_recording_interruption(&RecordingInterruption {
                group_id: "s1".into(),
                room_id: "r1".into(),
                session_id: "s1".into(),
                task_id: None,
                process_seq: seq,
                started_at: 100,
                waited_proxy: true,
                line_changed: false,
                from_quality: None,
                from_format: None,
                from_codec: None,
                from_line: None,
            })
            .unwrap()
        };
        let first = record(1);
        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(first),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 1,
            recovered_session_id: "s1".into(),
            recovered_at: 150,
            gap_ranges: Some(vec![(0, 2_000), (1_000, 3_000), (5_000, 5_500)]),
            line_changed: true,
            line_change: None,
        })
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], 3_500, "重叠区间只计一次");

        // 明确证明完整覆盖（空区间集合）后，才显示无缺失与 0。
        let second = record(2);
        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(second),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 2,
            recovered_session_id: "s1".into(),
            recovered_at: 300,
            gap_ranges: Some(vec![]),
            line_changed: false,
            line_change: None,
        })
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 2);
        assert_eq!(report["recovered"], 2);
        assert_eq!(
            report["possibleGap"], true,
            "仍有一处已确认缺口，不能声称全部无缺失"
        );
        assert_eq!(report["confirmedGapMs"], 3_500);

        seed_session(&db, "s2", Some("s2"));
        db.begin_recording_report("s2", "r1").unwrap();
        let clean = db
            .record_recording_interruption(&RecordingInterruption {
                group_id: "s2".into(),
                room_id: "r1".into(),
                session_id: "s2".into(),
                task_id: None,
                process_seq: 1,
                started_at: 100,
                waited_proxy: false,
                line_changed: false,
                from_quality: None,
                from_format: None,
                from_codec: None,
                from_line: None,
            })
            .unwrap();
        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(clean),
            group_id: "s2".into(),
            event_session_id: "s2".into(),
            process_seq: 1,
            recovered_session_id: "s2".into(),
            recovered_at: 150,
            gap_ranges: Some(vec![]),
            line_changed: false,
            line_change: None,
        })
        .unwrap();
        let report = db.recording_report("s2").unwrap();
        assert_eq!(report["recovered"], 1);
        assert_eq!(report["possibleGap"], false);
        assert_eq!(report["confirmedGapMs"], 0);
    }

    #[test]
    fn changes_are_ordered_idempotent_and_cleanup_follows_group_deletion() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let change = |old: &str, new: &str, reason: &str| RecordingChange {
            group_id: "s1".into(),
            change_key: format!("handoff:{old}:{new}"),
            old_id: old.into(),
            new_id: new.into(),
            reason: reason.into(),
            from_quality: Some("超清".into()),
            to_quality: Some("超清".into()),
            from_format: Some("flv".into()),
            to_format: Some("ts".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("线路A".into()),
            to_line: Some("线路B".into()),
            line_changed: None,
        };
        db.record_recording_change(&change("s1", "s2", "format"))
            .unwrap();
        db.record_recording_change(&change("s1", "s2", "format"))
            .unwrap();
        let report = db.recording_report("s1").unwrap();
        let changes = report["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["oldId"], "s1");
        assert_eq!(changes[0]["newId"], "s2");
        assert_eq!(changes[0]["reason"], "format");
        assert_eq!(changes[0]["fromQuality"], "超清");
        assert_eq!(changes[0]["toQuality"], "超清");
        assert_eq!(changes[0]["fromFormat"], "flv");
        assert_eq!(changes[0]["toFormat"], "ts");
        assert_eq!(changes[0]["fromCodec"], "h264");
        assert_eq!(changes[0]["toCodec"], "h264");
        assert_eq!(changes[0]["fromLine"], "线路A");
        assert_eq!(changes[0]["toLine"], "线路B");

        // 删除单个会话后整组证据一并清理；重复删除不报错。
        db.delete_session("s1").unwrap();
        assert_eq!(db.recording_report("s1").unwrap(), Value::Null);
        let rows: i64 = db
            .lock()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM recording_change)
                      + (SELECT COUNT(*) FROM recording_report_group)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);

        // 旧库历史没有证据，删除不影响。
        seed_session(&db, "legacy", None);
        db.delete_session("legacy").unwrap();
        assert_eq!(db.recording_report("legacy").unwrap(), Value::Null);
    }

    #[test]
    fn reported_verified_gap_evidence_is_unioned_and_marks_possible_gap() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        db.save_recording_gaps("s1", &[(0, 1_000), (500, 3_000), (5_000, 5_500)])
            .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["confirmedGapMs"], 3_500);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["interruptions"], 0);
    }

    #[test]
    fn crash_recovery_records_unrecovered_interruption_once() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        db.close_orphan_sessions(&Default::default()).unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 0);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], Value::Null);

        // 未登记证据的旧会话崩溃收口不补造报告。
        seed_session(&db, "old", None);
        db.close_orphan_sessions(&Default::default()).unwrap();
        assert_eq!(db.recording_report("old").unwrap(), Value::Null);
    }

    #[test]
    fn same_session_line_change_delivery_states_and_split_guard() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let line_change = |key: &str, session: &str, from: &str, to: &str| RecordingChange {
            group_id: "s1".into(),
            change_key: key.into(),
            old_id: session.into(),
            new_id: session.into(),
            reason: "line".into(),
            from_quality: Some("超清".into()),
            to_quality: Some("超清".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some(from.into()),
            to_line: Some(to.into()),
            line_changed: Some(true),
        };
        db.record_recording_change(&line_change("line:s1:1->2", "s1", "阿里云", "华为云"))
            .unwrap();

        // 正在录制：continuing，不得提前称已保存。
        assert_eq!(
            db.recording_report("s1").unwrap()["changes"][0]["delivery"],
            "continuing"
        );

        // 已停录封口但尚未写回 finished：pending。
        db.exec_batch_for_test(
            "UPDATE record_session SET capture_closed_at = 200 WHERE id = 's1';",
        )
        .unwrap();
        assert_eq!(
            db.recording_report("s1").unwrap()["changes"][0]["delivery"],
            "pending"
        );

        // 结束但仍是空文件：不得标 joined。
        db.exec_batch_for_test(
            "UPDATE record_session SET status = 'finished', file_size = 0 WHERE id = 's1';",
        )
        .unwrap();
        assert!(db.recording_report("s1").unwrap()["changes"][0]
            .get("delivery")
            .is_none());

        // 有非空文件但收尾清单未清除：pending。
        db.exec_batch_for_test(
            "UPDATE record_session SET file_size = 1024, split_manifest = '{}' WHERE id = 's1';",
        )
        .unwrap();
        assert_eq!(
            db.recording_report("s1").unwrap()["changes"][0]["delivery"],
            "pending"
        );

        // 单文件确认完成且未分割：joined。
        db.exec_batch_for_test(
            "UPDATE record_session SET split_manifest = NULL, post_state = 'done' WHERE id = 's1';",
        )
        .unwrap();
        assert_eq!(
            db.recording_report("s1").unwrap()["changes"][0]["delivery"],
            "joined"
        );

        // 跨会话交接产生的新段不算 s1 本身被分割。
        db.exec_batch_for_test(
            "INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index, split_reason, post_state)
             VALUES ('s2', 'r1', 200, 'finished', '/tmp/s2.flv', 2048, 1000,
                     '高清', '腾讯云 15', 's1', 1, 'quality_upgrade', 'done');",
        )
        .unwrap();
        db.mark_handover("s1", "s2").unwrap();
        db.bind_tail("s1", "s1").unwrap();
        assert_eq!(
            db.recording_report("s1").unwrap()["changes"][0]["delivery"],
            "joined"
        );

        // 后续跨会话 s2 若被按时长分割，不应连带把未分割的 s1 误判为分割。
        db.exec_batch_for_test(
            "INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index, split_reason, post_state)
             VALUES ('s2_c1', 'r1', 300, 'finished', '/tmp/s2_c1.flv', 1024, 1000,
                     '高清', '腾讯云 15', 's1', 2, 'duration', 'done');",
        )
        .unwrap();
        assert_eq!(
            db.recording_report("s1").unwrap()["changes"][0]["delivery"],
            "joined"
        );
        // s2 自身同会话换线则因存在 s2_c1（duration 分割）不得标 joined。
        db.record_recording_change(&line_change("line:s2:1->2", "s2", "腾讯云 15", "网宿"))
            .unwrap();
        assert!(db.recording_report("s1").unwrap()["changes"][1]
            .get("delivery")
            .is_none());

        // 失败/中止态不得标 joined、pending 或 continuing。
        db.exec_batch_for_test("UPDATE record_session SET status = 'failed' WHERE id = 's1';")
            .unwrap();
        assert!(db.recording_report("s1").unwrap()["changes"][0]
            .get("delivery")
            .is_none());
        db.exec_batch_for_test("UPDATE record_session SET status = 'aborted' WHERE id = 's1';")
            .unwrap();
        assert!(db.recording_report("s1").unwrap()["changes"][0]
            .get("delivery")
            .is_none());

        // 本会话通过 clip_link.old_tail 证实被分割，即使未保留子段也不得标 joined。
        seed_session(&db, "p1", Some("p1"));
        db.begin_recording_report("p1", "r1").unwrap();
        db.exec_batch_for_test(
            "UPDATE record_session SET status = 'finished', file_size = 512, post_state = 'done' WHERE id = 'p1';
             INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index, split_reason, post_state)
             VALUES ('p1_c1', 'r1', 150, 'finished', '/tmp/p1_c1.flv', 512, 500,
                     '原画', '线路B', 'p1', 1, 'title', 'done'),
                    ('p2', 'r1', 200, 'finished', '/tmp/p2.flv', 512, 500,
                     '超清', '线路B', 'p1', 2, 'quality_upgrade', 'done');",
        )
        .unwrap();
        db.mark_handover("p1", "p2").unwrap();
        db.bind_tail("p1", "p1_c1").unwrap();
        db.record_recording_change(&RecordingChange {
            group_id: "p1".into(),
            change_key: "line:p1:1->2".into(),
            old_id: "p1".into(),
            new_id: "p1".into(),
            reason: "line".into(),
            from_quality: Some("原画".into()),
            to_quality: Some("原画".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("线路A".into()),
            to_line: Some("线路B".into()),
            line_changed: Some(true),
        })
        .unwrap();
        assert!(db.recording_report("p1").unwrap()["changes"][0]
            .get("delivery")
            .is_none());

        // source_delivery 吸收的成员跟随代表文件交付状态。
        seed_session(&db, "rep", Some("rep"));
        db.begin_recording_report("rep", "r1").unwrap();
        db.exec_batch_for_test(
            "UPDATE record_session SET status = 'finished', file_size = 4096, post_state = 'done', clip_index = 0 WHERE id = 'rep';
             INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index, post_state)
             VALUES ('abs', 'r1', 150, 'absorbed', '/tmp/abs.flv', 0, 0,
                     '原画', '华为云', 'abs', 0, 'done');
             INSERT INTO source_delivery_member (absorbed_id, representative_id, group_id, ordinal, absorbed_at)
             VALUES ('abs', 'rep', 'rep', 1, 200);",
        )
        .unwrap();
        db.record_recording_change(&RecordingChange {
            group_id: "rep".into(),
            change_key: "line:abs:1->2".into(),
            old_id: "abs".into(),
            new_id: "abs".into(),
            reason: "line".into(),
            from_quality: Some("原画".into()),
            to_quality: Some("原画".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("阿里云".into()),
            to_line: Some("华为云".into()),
            line_changed: Some(true),
        })
        .unwrap();
        assert_eq!(
            db.recording_report("rep").unwrap()["changes"][0]["delivery"],
            "joined"
        );

        // 即使没有 clip_link（如 mark_handover 失败），后续跨会话 s_up（quality_upgrade）
        // 自己的按时长分割也不应把前段 s_single 的多次同会话换线误判成已分割。
        seed_session(&db, "s_single", Some("s_single"));
        db.begin_recording_report("s_single", "r1").unwrap();
        db.exec_batch_for_test(
            "UPDATE record_session SET status = 'finished', file_size = 2048, post_state = 'done', clip_index = 0 WHERE id = 's_single';
             INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index, split_reason, post_state)
             VALUES ('s_up', 'r1', 200, 'finished', '/tmp/s_up.flv', 2048, 1000,
                     '高清', '华为云', 's_single', 1, 'quality_upgrade', 'done'),
                    ('s_up_c1', 'r1', 300, 'finished', '/tmp/s_up_c1.flv', 1024, 1000,
                     '高清', '华为云', 's_single', 2, 'duration', 'done');",
        )
        .unwrap();
        db.record_recording_change(&RecordingChange {
            group_id: "s_single".into(),
            change_key: "line:s_single:1->2".into(),
            old_id: "s_single".into(),
            new_id: "s_single".into(),
            reason: "line".into(),
            from_quality: Some("原画".into()),
            to_quality: Some("原画".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("阿里云".into()),
            to_line: Some("腾讯云 15".into()),
            line_changed: Some(true),
        })
        .unwrap();
        db.record_recording_change(&RecordingChange {
            group_id: "s_single".into(),
            change_key: "line:s_single:2->3".into(),
            old_id: "s_single".into(),
            new_id: "s_single".into(),
            reason: "line".into(),
            from_quality: Some("原画".into()),
            to_quality: Some("原画".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("腾讯云 15".into()),
            to_line: Some("华为云".into()),
            line_changed: Some(true),
        })
        .unwrap();
        let multi = db.recording_report("s_single").unwrap();
        assert_eq!(multi["changes"][0]["delivery"], "joined");
        assert_eq!(multi["changes"][1]["delivery"], "joined");
    }

    #[test]
    fn same_session_line_change_sanitizes_and_validates_names() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();

        // 平台确认的可读线路名保留。
        for readable in [
            "阿里云",
            "腾讯云",
            "腾讯云 15",
            "华为云",
            "网宿",
            "线路 7",
            "线路A",
            "线路B",
            "线路A1",
            "主线路",
            "备用线路1",
            "默认线路",
            "A",
            "B",
            "Line A",
            "Line 1",
        ] {
            assert_eq!(
                sanitize_line_name(Some(readable)),
                Some(readable.into()),
                "应保留可读线路名：{readable}"
            );
        }
        // URL、域名（含域名混合中文与全角点号）、IP、抖音 CDN 短标识、虎牙代号、Cookie、内部编号与占位符全部过滤。
        for unsafe_val in [
            "https://pull-flv-t26.douyincdn.com/live/x.flv?auth_key=1",
            "d1--cn-gotcha09.bilivideo.com",
            "主线 d1--cn-gotcha09.bilivideo.com",
            "主线(example.com)",
            "中文.com",
            "主线．cn",
            "腾讯云 118.24.1.2",
            "主线（10.0.0.1）",
            "主线（cdn-node-01）",
            "线路 tct-h5",
            "备用 scdncth5",
            "主线bilivideo",
            "192.168.1.1",
            "[::1]",
            "t26",
            "t96",
            "c13",
            "t5",
            "t6",
            "t1",
            "l11",
            "f5a",
            "c13v2",
            "t26 FLV",
            "t96 HLS",
            "c13 FLV",
            "主线 t26",
            "主线（c13）",
            "cdn:AL",
            "cdn-deadbeef",
            "line:42",
            "AL",
            "TX15",
            "tct-h5",
            "scdncth5",
            "Cookie: SESSDATA=abc",
            "ttwid=xyz",
            "550e8400-e29b-41d4-a716-446655440000",
            "123456",
            "CDN",
            "FLV",
            "default",
        ] {
            assert_eq!(
                sanitize_line_name(Some(unsafe_val)),
                None,
                "不应泄露：{unsafe_val}"
            );
        }

        // 仅格式后缀变化或相同线路必须拒绝。
        let make =
            |key: &str, reason: &str, from: Option<&str>, to: Option<&str>| RecordingChange {
                group_id: "s1".into(),
                change_key: key.into(),
                old_id: "s1".into(),
                new_id: "s1".into(),
                reason: reason.into(),
                from_quality: Some("超清".into()),
                to_quality: Some("超清".into()),
                from_format: Some("flv".into()),
                to_format: Some("hls".into()),
                from_codec: Some("h264".into()),
                to_codec: Some("h264".into()),
                from_line: from.map(str::to_owned),
                to_line: to.map(str::to_owned),
                line_changed: None,
            };
        assert!(db
            .record_recording_change(&make("bad1", "format", Some("t26"), Some("t96")))
            .is_err());
        assert!(db
            .record_recording_change(&make("bad2", "line", Some("t26 FLV"), Some("t26 HLS")))
            .is_err());
        assert!(db
            .record_recording_change(&make("bad3", "line", Some("阿里云"), Some("阿里云")))
            .is_err());

        // 原始域名或抖音短标识不同但不能展示：仍记录换线事实与 lineChanged=true，名称字段为空。
        db.record_recording_change(&make(
            "redacted",
            "line",
            Some("d1--cn-gotcha09.bilivideo.com"),
            Some("d1--cn-gotcha10.bilivideo.com"),
        ))
        .unwrap();
        // 跨会话同时换画质和抖音短标识：隐藏名字但保留 lineChanged=true。
        db.record_recording_change(&RecordingChange {
            group_id: "s1".into(),
            change_key: "handoff:s1->s2".into(),
            old_id: "s1".into(),
            new_id: "s2".into(),
            reason: "quality".into(),
            from_quality: Some("蓝光".into()),
            to_quality: Some("超清".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("t26 FLV".into()),
            to_line: Some("t96 FLV".into()),
            line_changed: Some(true),
        })
        .unwrap();
        // 历史脏行（无 line_changed 列值）在读取时也必须脱敏，并从原始差异保留 lineChanged=true。
        db.exec_batch_for_test(
            "INSERT INTO recording_change
                (group_id, change_key, old_id, new_id, reason, from_line, to_line, created_at)
             VALUES ('s1', 'legacy-dirty', 's1', 's1', 'line',
                     'https://cdn.example.com/a?cookie=SESSDATA=1', 'cdn:TX15', 100);",
        )
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        let changes = report["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 3);
        for item in changes {
            assert_eq!(item["fromLine"], Value::Null);
            assert_eq!(item["toLine"], Value::Null);
            assert_eq!(item["lineChanged"], true);
        }
        assert_eq!(changes[1]["oldId"], "s1");
        assert_eq!(changes[1]["newId"], "s2");
        assert_eq!(changes[1]["reason"], "quality");
    }

    #[test]
    fn init_recording_report_migrates_legacy_change_table_without_line_changed_column() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        db.exec_batch_for_test(
            "DROP TABLE recording_change;
             CREATE TABLE recording_change (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
                 change_key TEXT NOT NULL UNIQUE,
                 old_id TEXT NOT NULL,
                 new_id TEXT NOT NULL,
                 reason TEXT NOT NULL CHECK (reason IN ('quality', 'codec', 'format', 'unknown', 'line')),
                 from_quality TEXT,
                 to_quality TEXT,
                 from_format TEXT,
                 to_format TEXT,
                 from_codec TEXT,
                 to_codec TEXT,
                 from_line TEXT,
                 to_line TEXT,
                 created_at INTEGER NOT NULL
             );
             INSERT INTO recording_change
                (group_id, change_key, old_id, new_id, reason, from_line, to_line, created_at)
             VALUES ('s1', 'old-cross', 's1', 's2', 'quality', '主线 t26', '备线 c13', 100);",
        )
        .unwrap();
        db.init_recording_report().unwrap();
        let report = db.recording_report("s1").unwrap();
        let change = &report["changes"][0];
        assert_eq!(change["fromLine"], Value::Null);
        assert_eq!(change["toLine"], Value::Null);
        assert_eq!(change["lineChanged"], true);
    }

    #[test]
    fn same_session_a_to_b_to_c_orders_with_handoff_and_preserves_counts() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let int = |seq, line: &str| {
            db.record_recording_interruption(&RecordingInterruption {
                group_id: "s1".into(),
                room_id: "r1".into(),
                session_id: "s1".into(),
                task_id: None,
                process_seq: seq,
                started_at: 100 + seq,
                waited_proxy: false,
                line_changed: false,
                from_quality: Some("蓝光".into()),
                from_format: Some("flv".into()),
                from_codec: Some("h264".into()),
                from_line: Some(line.into()),
            })
            .unwrap()
        };
        let change = |key: &str, from: &str, to: &str| RecordingChange {
            group_id: "s1".into(),
            change_key: key.into(),
            old_id: "s1".into(),
            new_id: "s1".into(),
            reason: "line".into(),
            from_quality: Some("蓝光".into()),
            to_quality: Some("蓝光".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some(from.into()),
            to_line: Some(to.into()),
            line_changed: Some(true),
        };

        let e1 = int(1, "阿里云");
        let rec1 = RecordingRecovery {
            early_media: false,
            event_id: Some(e1),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 1,
            recovered_session_id: "s1".into(),
            recovered_at: 120,
            gap_ranges: Some(vec![(0, 1_500)]),
            line_changed: true,
            line_change: Some(change("line:s1:1->2", "阿里云", "华为云")),
        };
        db.recover_recording_interruption(&rec1).unwrap();
        // 重复提交同一接回不得重复增加换线或计数。
        db.recover_recording_interruption(&rec1).unwrap();

        // 不匹配的 line_change 必须被拒绝。
        let e2 = int(2, "华为云");
        let mut bad = RecordingRecovery {
            early_media: false,
            event_id: Some(e2),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 2,
            recovered_session_id: "s1".into(),
            recovered_at: 140,
            gap_ranges: None,
            line_changed: true,
            line_change: Some(change("line:s1:2->3", "华为云", "腾讯云 15")),
        };
        bad.line_change.as_mut().unwrap().new_id = "other".into();
        assert!(db.recover_recording_interruption(&bad).is_err());

        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(e2),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 2,
            recovered_session_id: "s1".into(),
            recovered_at: 140,
            gap_ranges: None,
            line_changed: true,
            line_change: Some(change("line:s1:2->3", "华为云", "腾讯云 15")),
        })
        .unwrap();

        // 随后发生跨会话交接，顺序、缺口与计数全部保留。
        db.record_recording_change(&RecordingChange {
            group_id: "s1".into(),
            change_key: "handoff:s1->s2".into(),
            old_id: "s1".into(),
            new_id: "s2".into(),
            reason: "quality".into(),
            from_quality: Some("蓝光".into()),
            to_quality: Some("超清".into()),
            from_format: Some("flv".into()),
            to_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("腾讯云 15".into()),
            to_line: Some("网宿".into()),
            line_changed: Some(true),
        })
        .unwrap();

        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 2);
        assert_eq!(report["recovered"], 2);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], 1_500);
        let changes = report["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["oldId"], "s1");
        assert_eq!(changes[0]["newId"], "s1");
        assert_eq!(changes[0]["reason"], "line");
        assert_eq!(changes[0]["fromLine"], "阿里云");
        assert_eq!(changes[0]["toLine"], "华为云");
        assert_eq!(changes[0]["delivery"], "continuing");
        assert_eq!(changes[1]["fromLine"], "华为云");
        assert_eq!(changes[1]["toLine"], "腾讯云 15");
        assert_eq!(changes[1]["delivery"], "continuing");
        assert_eq!(changes[2]["oldId"], "s1");
        assert_eq!(changes[2]["newId"], "s2");
        assert_eq!(changes[2]["reason"], "quality");
        assert!(changes[2].get("delivery").is_none());
    }
}
