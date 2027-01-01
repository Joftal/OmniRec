//! SQLite 持久层：房间列表 + 录制历史。
//!
//! 为什么用 rusqlite 而不是 async 版：本地单文件、查询都是毫秒级，
//! 加一层 spawn_blocking 或 async 包装只会让代码更难读；这里用 Mutex 串行化，
//! 并通过 WAL 让读不阻塞写。真正的长任务（ffmpeg）不在锁内。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use omnirec_ipc::{
    BurnOptions, DouyinFollow, MediaFile, MediaItem, MediaKind, PlatformCount, QualitySegment,
    RecordSession, RemovedRoom, RoomRecord, SessionSummary, TaskRecord,
};
use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::AppError;
use crate::platform::RoomInfo;

pub(crate) mod auto_merge;
mod burn_output;
pub(crate) mod chat_archives;
mod clip_links;
mod delivery_journal;
#[cfg(test)]
mod last_recording_tests;
mod post_output;
#[cfg(test)]
mod quality_spec_tests;
mod quality_trial;
pub(crate) mod recording_report;
mod source_delivery;

// 供命令层按 `crate::db::ArchiveRow` 登记弹幕归档；子模块路径同样可用。
#[allow(unused_imports)]
pub(crate) use chat_archives::ArchiveRow;
#[allow(unused_imports)]
pub(crate) use delivery_journal::RetainedCounts;
#[allow(unused_imports)]
pub(crate) use source_delivery::SourceDelivery;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS room (\n    id TEXT PRIMARY KEY,\n    platform TEXT NOT NULL,\n    room_key TEXT NOT NULL,\n    platform_uid TEXT,\n    -- 关注导入标记：抖音关注房可用 follow/feed 批量状态，手动房仍走单房\n    batch_follow INTEGER NOT NULL DEFAULT 0,\n    -- 平台内部房间号：抖音批量状态用 19 位 room_id，room_key 是 web_rid\n    internal_room_id TEXT,\n    canonical_url TEXT NOT NULL,\n    title TEXT NOT NULL DEFAULT '',\n    host_name TEXT NOT NULL DEFAULT '',\n    avatar_url TEXT,\n    cover_url TEXT,\n    area_name TEXT,\n    is_live INTEGER NOT NULL DEFAULT 0,\n    started_at INTEGER,\n    online INTEGER,\n    -- 最近一次真正写入 online 的时间；人数节流独立于 last_checked_at（成功房态时间）。\n    online_written_at INTEGER,\n    auto_record INTEGER NOT NULL DEFAULT 1,\n    monitor_paused INTEGER NOT NULL DEFAULT 0,\n    record_qn INTEGER NOT NULL DEFAULT 10000,\n    view_qn INTEGER NOT NULL DEFAULT 0,\n    record_line TEXT,\n    last_checked_at INTEGER,\n    created_at INTEGER NOT NULL,\n    updated_at INTEGER NOT NULL,\n    -- 软删除：移除房间只打时间戳，录像历史仍挂在它上面\n    removed_at INTEGER,\n    last_session_id TEXT,\n    last_session_started_at INTEGER,\n    last_session_duration_ms INTEGER NOT NULL DEFAULT 0,\n    last_session_status TEXT,\n    last_session_reason TEXT,\n    last_session_file_size INTEGER NOT NULL DEFAULT 0,\n    last_session_quality TEXT,\n    note TEXT NOT NULL DEFAULT '',\n    tags TEXT NOT NULL DEFAULT '',\n    title_include TEXT,\n    title_exclude TEXT,\n    split_max_duration_sec INTEGER,\n    split_max_size_mb INTEGER,\n    notify_live INTEGER,\n    notify_error INTEGER,\n    UNIQUE (platform, room_key)\n);\n\n-- 抖音关注池：离线关注没有 web_rid，先留在这里等开播；开播拿到 web_rid 后
-- 转成正式 room，`promoted_room_id` 指回房间。
CREATE TABLE IF NOT EXISTS douyin_follow (
    uid TEXT PRIMARY KEY,
    sec_uid TEXT NOT NULL DEFAULT '',
    uname TEXT NOT NULL DEFAULT '',
    avatar_url TEXT,
    web_rid TEXT,
    internal_room_id TEXT,
    is_live INTEGER NOT NULL DEFAULT 0,
    title TEXT NOT NULL DEFAULT '',
    cover_url TEXT,
    area_name TEXT,
    online INTEGER,
    started_at INTEGER,
    monitor INTEGER NOT NULL DEFAULT 1,
    auto_record INTEGER NOT NULL DEFAULT 0,
    promoted_room_id TEXT,
    last_checked_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_douyin_follow_pending
    ON douyin_follow (promoted_room_id, last_checked_at);

CREATE TABLE IF NOT EXISTS record_session (\n    id TEXT PRIMARY KEY,\n    room_id TEXT NOT NULL REFERENCES room(id) ON DELETE CASCADE,\n    started_at INTEGER NOT NULL,\n    ended_at INTEGER,\n    status TEXT NOT NULL,\n    reason TEXT,\n    file_path TEXT,\n    file_size INTEGER NOT NULL DEFAULT 0,\n    duration_ms INTEGER NOT NULL DEFAULT 0,\n    quality TEXT,\n    line TEXT,\n    error TEXT,\n    danmaku_path TEXT,\n    danmaku_count INTEGER NOT NULL DEFAULT 0,\n    -- 分割录制：同一场直播的片段共享 group_id，clip_index 从 0 递增\n    group_id TEXT,\n    clip_index INTEGER NOT NULL DEFAULT 0,\n    split_reason TEXT,\n    split_manifest TEXT,\n    -- 后处理：源封装母带 + 派生文件。source_deleted 只表示源已进回收站。\n    source_path TEXT,\n    post_mode TEXT NOT NULL DEFAULT 'source',\n    post_state TEXT NOT NULL DEFAULT 'done',\n    source_deleted INTEGER NOT NULL DEFAULT 0,\n    post_error TEXT,\n    burn_options TEXT,\n    burn_task_id TEXT,\n    burn_path TEXT,\n    burn_state TEXT NOT NULL DEFAULT 'none',\n    burn_error TEXT,\n    quality_history TEXT,\n    burn_receipt TEXT,\n    auto_ass INTEGER NOT NULL DEFAULT 0,\n    capture_closed_at INTEGER,\n    video_width INTEGER,\n    video_height INTEGER,\n    output_mixed_dimensions INTEGER\n);\n\nCREATE INDEX IF NOT EXISTS idx_record_session_room\n    ON record_session (room_id, started_at DESC);\n\nCREATE INDEX IF NOT EXISTS idx_record_session_status\n    ON record_session (status, started_at DESC);\n\n-- 任务中心按开始时间倒序扫全表；没有这个索引时每次轮询都会临时排序。\nCREATE INDEX IF NOT EXISTS idx_record_session_started\n    ON record_session (started_at DESC);\n";

const TASK_EVENT_FTS_SCHEMA: &str = "
-- 跨 Run 检索的全文索引：trigram 支持 `LIKE '%foo%'` 的任意子串，
-- 但至少 3 个字符才进索引；1–2 字符由调用方回退到阶段/状态枚举与 LIKE。
-- rowid 直接复用 task_event.id，触发器保证增删改同步，避免检索到已删除事件。
CREATE VIRTUAL TABLE IF NOT EXISTS task_event_fts USING fts5(
    body,
    tokenize = 'trigram'
);

CREATE TRIGGER IF NOT EXISTS task_event_fts_ai AFTER INSERT ON task_event BEGIN
    INSERT INTO task_event_fts(rowid, body)
    VALUES (new.id,
        COALESCE(new.message, '') || ' ' || new.stage || ' ' || new.state || ' ' ||
        new.kind || ' ' || new.task_id);
END;

CREATE TRIGGER IF NOT EXISTS task_event_fts_ad AFTER DELETE ON task_event BEGIN
    DELETE FROM task_event_fts WHERE rowid = old.id;
END;

CREATE TRIGGER IF NOT EXISTS task_event_fts_au
AFTER UPDATE OF message, stage, state, kind, task_id ON task_event BEGIN
    DELETE FROM task_event_fts WHERE rowid = old.id;
    INSERT INTO task_event_fts(rowid, body)
    VALUES (new.id,
        COALESCE(new.message, '') || ' ' || new.stage || ' ' || new.state || ' ' ||
        new.kind || ' ' || new.task_id);
END;
";

/// 后续里程碑追加的表：与初始 SCHEMA 分开，避免每次都要改那一行超长字符串。
const EXTRA_SCHEMA: &str = "
-- Durable intent before touching the profile's OS credential store.
CREATE TABLE IF NOT EXISTS soop_vault_intent (
    reference TEXT PRIMARY KEY NOT NULL,
    profile TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS soop_manual_stop (
    room_id TEXT PRIMARY KEY REFERENCES room(id) ON DELETE CASCADE,
    broadcast TEXT NOT NULL CHECK (broadcast <> '')
);
CREATE TABLE IF NOT EXISTS post_output_receipt (
    session_id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
    receipt TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS recording_recovery_copy (
    session_id TEXT NOT NULL REFERENCES record_session(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    sha256 TEXT NOT NULL,
    PRIMARY KEY (session_id, path)
);
-- 同一秒内的多条场次必须有稳定次序，否则 OFFSET 分页可能重复或漏行。
CREATE INDEX IF NOT EXISTS idx_record_session_started_id
    ON record_session (started_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS app_setting (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

-- 代理暂停记录：单行 JSON，由 proxy 模块自行序列化；不进入设置快照、撤销或日志。
CREATE TABLE IF NOT EXISTS proxy_block_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    payload TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS credential (
    platform TEXT PRIMARY KEY,
    account_id TEXT NOT NULL DEFAULT '',
    cookie TEXT NOT NULL,
    uid TEXT NOT NULL DEFAULT '',
    account_name TEXT NOT NULL DEFAULT '',
    avatar TEXT,
    status TEXT NOT NULL DEFAULT 'ok',
    updated_at INTEGER NOT NULL
);

-- 任务中心历史：运行中的任务也会先落一行，进程异常退出后启动时改成 interrupted。
CREATE TABLE IF NOT EXISTS task_history (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    detail TEXT,
    state TEXT NOT NULL,
    percent INTEGER NOT NULL DEFAULT 0,
    stage TEXT,
    message TEXT,
    session_id TEXT,
    room_id TEXT,
    started_at INTEGER NOT NULL,
    -- 入队与真正开始执行分开记：排队时长不能被任务创建时间糊掉
    queued_at INTEGER,
    started_running_at INTEGER,
    finished_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_task_history_started
    ON task_history (started_at DESC);

CREATE INDEX IF NOT EXISTS idx_task_history_session
    ON task_history (session_id);

-- 阶段事件：只记转换与 25/50/75/100 里程碑，不按秒膨胀。
CREATE TABLE IF NOT EXISTS task_event (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    run_id TEXT,
    kind TEXT NOT NULL,
    stage TEXT NOT NULL,
    state TEXT NOT NULL,
    percent INTEGER NOT NULL DEFAULT 0,
    message TEXT,
    at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_task_event_run
    ON task_event (run_id, at);

CREATE INDEX IF NOT EXISTS idx_task_event_run_id
    ON task_event (run_id, id);

CREATE INDEX IF NOT EXISTS idx_task_event_task
    ON task_event (task_id, at);

-- 事件检索按 (at, id) 倒序取命中与统计；失败筛选索引同时覆盖排序，避免全表排序。
CREATE INDEX IF NOT EXISTS idx_task_event_at_id
    ON task_event (at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_task_event_state_at_id
    ON task_event (state, at DESC, id DESC);

-- 一条录像登记在册的全部文件：主文件、源封装母带、后处理派生文件。
-- record_session 的 file_path/source_path 仍是播放与兼容的主索引，这张表负责完整清单。
CREATE TABLE IF NOT EXISTS media_root_history (path TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS media_file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES record_session(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'derived',
    size INTEGER NOT NULL DEFAULT 0,
    format TEXT,
    state TEXT NOT NULL DEFAULT 'present',
    created_at INTEGER NOT NULL,
    deleted_at INTEGER,
    UNIQUE (session_id, path)
);

CREATE INDEX IF NOT EXISTS idx_media_file_session
    ON media_file (session_id, role);

-- 平台长期凭证（目前只有斗鱼用）：LTP0 与配套设备号单独加密存放，
-- 不混进主站 Cookie，避免被带到所有 douyu.com 请求与界面字段列表里。
CREATE TABLE IF NOT EXISTS credential_secret (
    platform TEXT PRIMARY KEY,
    refresh_token TEXT NOT NULL DEFAULT '',
    device_id TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
);

-- Cookie 自动续期的最近一次检查结果：只存状态，不重复存 Cookie。
CREATE TABLE IF NOT EXISTS credential_refresh (
    platform TEXT PRIMARY KEY,
    checked_at INTEGER NOT NULL DEFAULT 0,
    outcome TEXT NOT NULL DEFAULT 'never',
    message TEXT,
    key_stale INTEGER NOT NULL DEFAULT 0,
    last_refreshed_at INTEGER NOT NULL DEFAULT 0
);
";

/// 已结束的原始任务按组计场次。合并副本只计文件与体积，不因删除其他
/// 任务或新增录像而改变统计身份。正在录制的任务不能提前计作成功。
const ROOM_TASK_CTE: &str = "
WITH scoped AS (
    SELECT started_at, status, reason, file_path, file_size, duration_ms,
           COALESCE(group_id, id) AS group_key
      FROM record_session
     WHERE room_id = ?1 AND status <> 'absorbed'
),
tasks AS (
    SELECT MIN(started_at) AS started_at,
           SUM(duration_ms) AS duration_ms,
           MAX(status IN ('failed', 'aborted')) AS failed
      FROM scoped
     WHERE reason IS NOT 'merge'
     GROUP BY group_key
    HAVING MAX(status = 'recording') = 0
)";

/// 任务中心保留策略的删除结果，供日志与测试使用。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrunedTaskData {
    pub history: usize,
    pub events: usize,
}

/// 任务中心一页数据：普通历史页 + 分页之外仍需关注的近 24 小时失败/中断候选。
#[derive(Debug, Default)]
pub(crate) struct TaskCenterPage {
    pub sessions: Vec<RecordSession>,
    pub tasks: Vec<TaskRecord>,
    pub attention_sessions: Vec<RecordSession>,
    pub attention_tasks: Vec<TaskRecord>,
    /// 取消、中断或含空段的组中，所有非空主文件均已登记，且无待处理清单或发布回执。
    pub registered_stopped_groups: std::collections::HashSet<String>,
}

/// 媒体库筛选条件：全部下推到 SQL，前端不再把 200 条拉回来自己过滤。
#[derive(Debug, Clone)]
pub struct MediaFilter {
    pub query: Option<String>,
    pub platform: Option<String>,
    /// 只看某个房间（主播页用它下钻），None 表示全库
    pub room_id: Option<String>,
    /// 只要最近 N 天（None 表示不限）
    pub days: Option<i64>,
    pub only_danmaku: bool,
    /// recent / duration / size，其余值按 recent 处理
    pub sort: String,
    pub limit: usize,
    pub offset: usize,
}

impl Default for MediaFilter {
    fn default() -> Self {
        Self {
            query: None,
            platform: None,
            room_id: None,
            days: None,
            only_danmaku: false,
            sort: "recent".into(),
            limit: 60,
            offset: 0,
        }
    }
}

/// 拼出媒体库的 WHERE 片段。
///
/// include_platform=false 用于统计各平台条数：此时忽略平台筛选本身，
/// 否则选了斗鱼之后其它平台的计数会变成 0，菜单看起来像坏了。
fn media_where(filter: &MediaFilter, include_platform: bool) -> (String, Vec<SqlValue>) {
    let mut where_sql = String::from(
        " WHERE s.status <> 'absorbed' AND s.file_path IS NOT NULL AND s.file_path <> ''",
    );
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(keyword) = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|one| !one.is_empty())
    {
        where_sql.push_str(r" AND (r.title LIKE ? ESCAPE '\' OR r.host_name LIKE ? ESCAPE '\')");
        let like = format!(
            "%{}%",
            keyword
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        args.push(SqlValue::Text(like.clone()));
        args.push(SqlValue::Text(like));
    }
    if include_platform {
        if let Some(platform) = filter
            .platform
            .as_deref()
            .filter(|one| !one.is_empty() && *one != "all")
        {
            where_sql.push_str(" AND r.platform = ?");
            args.push(SqlValue::Text(platform.to_string()));
        }
    }
    if let Some(room_id) = filter.room_id.as_deref().filter(|one| !one.is_empty()) {
        where_sql.push_str(" AND s.room_id = ?");
        args.push(SqlValue::Text(room_id.to_string()));
    }
    if let Some(days) = filter.days.filter(|days| *days > 0) {
        where_sql.push_str(" AND s.started_at >= ?");
        // 「今天」是本地零点，不是滚动 24 小时；其余天数仍按滚动窗口。
        let since = if days == 1 {
            crate::clock::today_start_secs()
        } else {
            now_ts() - days * 86_400
        };
        args.push(SqlValue::Integer(since));
    }
    if filter.only_danmaku {
        where_sql.push_str(" AND s.danmaku_count > 0");
    }
    (where_sql, args)
}

impl MediaFilter {
    /// 只允许白名单里的三种排序，避免把用户输入拼进 SQL。
    fn order_by(&self) -> &'static str {
        match self.sort.as_str() {
            "duration" => "s.duration_ms DESC, s.started_at DESC",
            "size" => "s.file_size DESC, s.started_at DESC",
            _ => "s.started_at DESC",
        }
    }
}

pub struct Db {
    conn: Mutex<Connection>,
    media_locks: Mutex<HashMap<String, std::sync::Weak<tokio::sync::RwLock<()>>>>,
    /// 凭据列的加解密器；密钥文件与库文件同目录。
    secret: crate::secret::Secret,
    /// 当前进程是否可使用 FTS。启动检查或运行中探测失败时，检索退回 LIKE。
    fts_ready: std::sync::atomic::AtomicBool,
}

type OrphanSessionRow = (String, Option<String>, i64, String, Option<i64>);

/// 监控快照真正依赖的房间字段：不含 updated_at/online_written_at 等纯展示或节流时间。
/// 写库后对比前后快照，避免 SQLite 对同值 UPDATE 也报告 changed>0 而制造无用作废。
#[derive(Clone, PartialEq, Eq)]
struct RoomSnapshotFields {
    platform: String,
    title: String,
    host_name: String,
    avatar_url: Option<String>,
    cover_url: Option<String>,
    area_name: Option<String>,
    is_live: bool,
    started_at: Option<i64>,
    online: Option<i64>,
    platform_uid: Option<String>,
    internal_room_id: Option<String>,
    batch_follow: bool,
    last_checked_at: Option<i64>,
}

/// 只有同一场的缺图响应可以沿用旧封面。离线仍保留历史资料，展示由房态决定。
fn room_cover<'a>(previous: Option<&'a RoomSnapshotFields>, info: &'a RoomInfo) -> Option<&'a str> {
    if let Some(url) = info
        .cover_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return Some(url);
    }
    let old = previous?;
    if info.is_live {
        let changed_broadcast = matches!(old.platform.as_str(), "soop" | "douyin")
            && old
                .internal_room_id
                .as_deref()
                .zip(internal_room_id_of(info).as_deref())
                .is_some_and(|(before, after)| {
                    before != after
                        && !(old.platform == "soop"
                            && crate::platform::soop::rotation_from(info) == Some(before))
                });
        // 抖音两种时间来源不可直接比较。其余平台复用秒/毫秒归一化与来源检查。
        if !old.is_live
            || changed_broadcast
            || crate::scene::verdict(&old.platform, old.started_at, None, info)
                == crate::scene::SceneVerdict::NewScene
        {
            return None;
        }
    }
    old.cover_url.as_deref()
}

fn read_room_snapshot_fields(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<Option<RoomSnapshotFields>> {
    conn.query_row(
        "SELECT title, host_name, avatar_url, cover_url, area_name, is_live, started_at,
                online, platform_uid, internal_room_id, batch_follow, last_checked_at, platform
           FROM room WHERE id = ?1",
        params![id],
        |row| {
            Ok(RoomSnapshotFields {
                title: row.get(0)?,
                host_name: row.get(1)?,
                avatar_url: row.get(2)?,
                cover_url: row.get(3)?,
                area_name: row.get(4)?,
                is_live: row.get::<_, i64>(5)? != 0,
                started_at: row.get(6)?,
                online: row.get(7)?,
                platform_uid: row.get(8)?,
                internal_room_id: row.get(9)?,
                batch_follow: row.get::<_, i64>(10)? != 0,
                last_checked_at: row.get(11)?,
                platform: row.get(12)?,
            })
        },
    )
    .optional()
}

impl Db {
    pub(crate) fn upgrade_challenge(&self) -> Result<String, AppError> {
        self.secret.seal("OmniRec upgrade")
    }

    pub fn open(path: &Path) -> Result<Self, AppError> {
        tracing::debug!(path = %path.display(), "打开数据库");
        let conn = Connection::open(path).map_err(db_err)?;
        // 房间、任务和媒体库共用一个档位解析器，避免在每条分组 SQL 中展开多层后缀判断。
        conn.create_aggregate_function(
            "quality_specs_mixed",
            6,
            FunctionFlags::SQLITE_UTF8,
            QualitySpecsMixedAgg,
        )
        .map_err(db_err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(db_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(db_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(db_err)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        conn.execute_batch(EXTRA_SCHEMA).map_err(db_err)?;
        migrate(&conn)?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_record_session_group_key
                            ON record_session (COALESCE(group_id, id));
             CREATE INDEX IF NOT EXISTS idx_record_session_group_id
                            ON record_session (group_id) WHERE group_id IS NOT NULL;
             CREATE INDEX IF NOT EXISTS idx_task_history_session_state_finished
                            ON task_history (session_id, state, finished_at);
             CREATE INDEX IF NOT EXISTS idx_task_history_state_finished
                            ON task_history (state, finished_at);",
        )
        .map_err(db_err)?;
        // 密钥跟库文件放一起；内存库（单测）落到临时目录，避免在仓库里生成文件。
        let key_path = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join("secret.bin"),
            _ => std::env::temp_dir().join(format!("omnirec-memory-{}.bin", std::process::id())),
        };
        let secret = crate::secret::Secret::load_or_create(&key_path)?;
        let db = Self {
            conn: Mutex::new(conn),
            media_locks: Mutex::new(HashMap::new()),
            secret,
            fts_ready: std::sync::atomic::AtomicBool::new(false),
        };
        db.init_clip_links()?;
        db.init_auto_merge()?;
        db.init_delivery_journal()?;
        db.init_chat_archives()?;
        db.init_quality_trials()?;
        db.init_recording_report()?;
        db.init_source_delivery()?;
        // 老库没有 media_file 表：启动时按 file_path/source_path 回填一次。
        match db.backfill_media_files() {
            Ok(count) if count > 0 => {
                tracing::info!(count, "数据库迁移：回填媒体文件登记")
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, "回填媒体文件登记失败"),
        }
        // 早期版本只给后续片段写 group_id，首片段为空；COALESCE 已经能兼容，
        // 这里把首片段也指向自己，让所有旧场次都有稳定的分组键。
        match db.backfill_session_groups() {
            Ok(count) if count > 0 => {
                tracing::info!(count, "数据库迁移：补全旧录制场次分组")
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, "补全旧录制场次分组失败"),
        }
        // 跨 Run 检索的 FTS 索引：老库第一次启动时回填一次。失败不阻塞启动，
        // 检索会自动退回 LIKE（见 task_event_search），最多慢一点，不会功能缺失。
        let fts_ready = match db.ensure_task_event_fts() {
            Ok(count) => {
                if count > 0 {
                    tracing::info!(count, "数据库迁移：回填任务事件全文索引");
                }
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "初始化任务事件全文索引失败，检索将回退 LIKE");
                if let Err(err) = Self::disable_task_event_fts(&mut db.lock()) {
                    tracing::warn!(error = %err, "停用任务事件全文索引触发器失败");
                }
                false
            }
        };
        db.fts_ready
            .store(fts_ready, std::sync::atomic::Ordering::Relaxed);
        Ok(db)
    }

    /// 只给单测用：跨模块播种数据（retention 等测试需要直接写表）。
    #[cfg(test)]
    pub(crate) fn exec_batch_for_test(&self, sql: &str) -> Result<(), AppError> {
        self.lock().execute_batch(sql).map_err(db_err)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("数据库连接被污染")
    }

    /// 启动时把上次异常退出留下的 recording 记录收尾，避免历史页永远显示「录制中」。
    ///
    /// 结束时间取这批分片最后一次写入的 mtime，而不是「这次启动的时刻」（I1）：
    /// 崩溃后隔一夜再打开应用，32 KB 的残留分片不该显示成录了十个小时。
    /// 连文件都找不到时才退回 now。已登记 `capture_closed_at` 的记录沿用该时刻，
    /// 不重新按文件时间猜测，转入现有失败/中止恢复流程。
    pub fn close_orphan_sessions(
        &self,
        deferred: &std::collections::HashSet<String>,
    ) -> Result<usize, AppError> {
        let mut deferred = deferred.clone();
        let trial_deferred = self.recover_quality_trials_after_reap(&deferred)?;
        deferred.extend(trial_deferred);
        let now = now_ts();
        let rows: Vec<OrphanSessionRow> = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT id, file_path, started_at, room_id, capture_closed_at
                       FROM record_session
                      WHERE status = 'recording'",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let mut changed = 0;
        for (id, file_path, started_at, room_id, capture_closed_at) in rows {
            if deferred.contains(&id) {
                continue;
            }
            let ended_at = match capture_closed_at {
                Some(closed_at) => closed_at,
                None => {
                    let last_data = file_path.as_deref().and_then(crate::segment::last_data_at);
                    orphan_ended_at(started_at, last_data, now)
                }
            };
            let conn = self.lock();
            changed += conn
                .execute(
                    "UPDATE record_session
                        SET status = 'aborted', reason = 'app_exit',
                            ended_at = COALESCE(capture_closed_at, ?2),
                            duration_ms = MAX(0, (COALESCE(capture_closed_at, ?2) - started_at) * 1000)
                      WHERE id = ?1 AND status = 'recording'",
                    params![id, ended_at],
                )
                .map_err(db_err)?;
            if let Err(err) = recording_report::record_orphan_interruption(&conn, &id, ended_at) {
                tracing::warn!(%err, session_id = %id, "恢复录制中断证据失败");
            }
            refresh_room_last_session(&conn, &room_id).map_err(db_err)?;
        }
        Ok(changed)
    }

    pub fn list_rooms(&self) -> Result<Vec<RoomRecord>, AppError> {
        self.list_rooms_with(&room_select_sql())
    }

    /// 调度缓存不展示上场录像的分辨率，不必每次刷新都逐房聚合整组片段。
    pub(crate) fn list_monitor_rooms(&self) -> Result<Vec<RoomRecord>, AppError> {
        self.list_rooms_with(&room_select_with_specs("NULL"))
    }

    /// 监控首屏仅需要两个入口计数，明细（含历史录像聚合）在打开时读取。
    pub(crate) fn room_aux_counts(&self) -> Result<(i64, i64), AppError> {
        self.lock()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM room WHERE removed_at IS NOT NULL),
                    (SELECT COUNT(*) FROM douyin_follow WHERE promoted_room_id IS NULL)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_err)
    }

    /// 监控身份校验不需要录像规格。和完整查询共用字段映射，保留软删除标记。
    pub(crate) fn monitor_room(&self, id: &str) -> Result<Option<RoomRecord>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare_cached(&format!("{} WHERE id = ?1", room_select_with_specs("NULL")))
            .map_err(db_err)?;
        stmt.query_row([id], map_room).optional().map_err(db_err)
    }

    pub(crate) fn monitor_room_changes(&self, ids: &[&str]) -> Result<Vec<RoomRecord>, AppError> {
        let mut changed = Vec::with_capacity(ids.len());
        let select = room_select_with_specs("NULL");
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let conn = self.lock();
            let mut stmt = conn
                .prepare_cached(&format!("{select} WHERE id IN ({placeholders})"))
                .map_err(db_err)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(chunk), map_room)
                .map_err(db_err)?;
            for row in rows {
                changed.push(row.map_err(db_err)?);
            }
        }
        Ok(changed)
    }

    fn list_rooms_with(&self, select: &str) -> Result<Vec<RoomRecord>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!(
                "{select} WHERE removed_at IS NULL ORDER BY created_at ASC"
            ))
            .map_err(db_err)?;
        let rows = stmt.query_map([], map_room).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// 已移除的直播间：软删除后房间不再出现在监控列表，但录像仍要能找回。
    pub fn list_removed_rooms(&self) -> Result<Vec<RemovedRoom>, AppError> {
        let conn = self.lock();
        let rooms = {
            let mut stmt = conn
                .prepare(&format!(
                    "{} WHERE removed_at IS NOT NULL ORDER BY removed_at DESC",
                    room_select_sql()
                ))
                .map_err(db_err)?;
            let rows = stmt.query_map([], map_room).map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        if rooms.is_empty() {
            return Ok(Vec::new());
        }
        // 和 ROOM_TASK_CTE 一样按原任务统计，合并成品只计字节。先限定移除的房间，
        // 再利用 (room_id, group_key) 索引取录像，避免为每个房间重复编译和执行查询。
        let mut stmt = conn
            .prepare(
                "WITH groups_by_room AS (
                 SELECT s.room_id, SUM(s.file_size) AS bytes,
                        MAX(s.reason IS NOT 'merge') AS original,
                        MAX(s.reason IS NOT 'merge' AND s.status = 'recording') AS active
                   FROM room r CROSS JOIN record_session s ON s.room_id = r.id
                  WHERE r.removed_at IS NOT NULL AND s.status <> 'absorbed'
                  GROUP BY s.room_id, COALESCE(s.group_id, s.id)
             )
             SELECT room_id, SUM(original AND NOT active), COALESCE(SUM(bytes), 0)
               FROM groups_by_room GROUP BY room_id",
            )
            .map_err(db_err)?;
        let totals = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
                ))
            })
            .map_err(db_err)?
            .collect::<Result<HashMap<_, _>, _>>()
            .map_err(db_err)?;
        Ok(rooms
            .into_iter()
            .map(|room| {
                let (session_count, total_bytes) =
                    totals.get(&room.id).copied().unwrap_or_default();
                RemovedRoom {
                    room,
                    session_count,
                    total_bytes,
                }
            })
            .collect())
    }

    pub fn get_room(&self, id: &str) -> Result<Option<RoomRecord>, AppError> {
        let conn = self.lock();
        conn.query_row(
            &format!("{} WHERE id = ?1", room_select_sql()),
            params![id],
            map_room,
        )
        .optional()
        .map_err(db_err)
    }

    pub fn find_room(
        &self,
        platform: &str,
        room_key: &str,
    ) -> Result<Option<RoomRecord>, AppError> {
        let conn = self.lock();
        conn.query_row(
            &format!(
                "{} WHERE platform = ?1 AND room_key = ?2",
                room_select_sql()
            ),
            params![platform, room_key],
            map_room,
        )
        .optional()
        .map_err(db_err)
    }

    pub fn find_room_by_uid(
        &self,
        platform: &str,
        platform_uid: &str,
    ) -> Result<Option<RoomRecord>, AppError> {
        let conn = self.lock();
        conn.query_row(
            &format!(
                "{} WHERE platform = ?1 AND platform_uid = ?2 \
                 ORDER BY (removed_at IS NULL) DESC, created_at ASC LIMIT 1",
                room_select_sql()
            ),
            params![platform, platform_uid],
            map_room,
        )
        .optional()
        .map_err(db_err)
    }

    /// 把旧短号行改挂到平台稳定 ID 上；保留主键，历史 session 不受影响。
    pub fn rekey_room(
        &self,
        id: &str,
        room_key: &str,
        canonical_url: &str,
    ) -> Result<(), AppError> {
        let conn = self.lock();
        let previous: Option<(String, String)> = conn
            .query_row(
                "SELECT room_key, canonical_url FROM room WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        let changed = conn
            .execute(
                "UPDATE room SET room_key = ?2, canonical_url = ?3 WHERE id = ?1",
                params![id, room_key, canonical_url],
            )
            .map_err(db_err)?;
        if changed > 0
            && previous
                .as_ref()
                .is_some_and(|(old_key, old_url)| old_key != room_key || old_url != canonical_url)
        {
            crate::monitor::note_room_snapshot_changed_for(id);
        }
        Ok(())
    }

    /// 合并两条指向同一直播间的旧记录：保留 keep，把 drop 的 session/history 迁过去。
    pub fn merge_room(&self, keep_id: &str, drop_id: &str) -> Result<(), AppError> {
        if keep_id == drop_id {
            return Ok(());
        }
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute(
            "UPDATE room SET
                note = CASE WHEN COALESCE(note, '') = '' THEN
                    COALESCE((SELECT note FROM room WHERE id = ?2), '') ELSE note END,
                tags = CASE WHEN COALESCE(tags, '') = '' THEN
                    COALESCE((SELECT tags FROM room WHERE id = ?2), '') ELSE tags END,
                auto_record = MAX(auto_record, COALESCE((SELECT auto_record FROM room WHERE id = ?2), 0)),
                monitor_paused = MIN(monitor_paused, COALESCE((SELECT monitor_paused FROM room WHERE id = ?2), 0)),
                platform_uid = COALESCE(platform_uid, (SELECT platform_uid FROM room WHERE id = ?2)),
                batch_follow = MAX(batch_follow, COALESCE((SELECT batch_follow FROM room WHERE id = ?2), 0)),
                internal_room_id = COALESCE(internal_room_id, (SELECT internal_room_id FROM room WHERE id = ?2)),
                record_qn = CASE WHEN COALESCE(record_qn, 0) = 0 THEN
                    COALESCE((SELECT record_qn FROM room WHERE id = ?2), 0) ELSE record_qn END,
                view_qn = CASE WHEN COALESCE(view_qn, 0) = 0 THEN
                    COALESCE((SELECT view_qn FROM room WHERE id = ?2), 0) ELSE view_qn END,
                record_line = COALESCE(record_line, (SELECT record_line FROM room WHERE id = ?2)),
                title_include = COALESCE(title_include, (SELECT title_include FROM room WHERE id = ?2)),
                title_exclude = COALESCE(title_exclude, (SELECT title_exclude FROM room WHERE id = ?2)),
                split_max_duration_sec = COALESCE(split_max_duration_sec, (SELECT split_max_duration_sec FROM room WHERE id = ?2)),
                split_max_size_mb = COALESCE(split_max_size_mb, (SELECT split_max_size_mb FROM room WHERE id = ?2)),
                notify_live = COALESCE(notify_live, (SELECT notify_live FROM room WHERE id = ?2)),
                notify_error = COALESCE(notify_error, (SELECT notify_error FROM room WHERE id = ?2))
              WHERE id = ?1",
            params![keep_id, drop_id],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE record_session SET room_id = ?1 WHERE room_id = ?2",
            params![keep_id, drop_id],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE task_history SET room_id = ?1 WHERE room_id = ?2",
            params![keep_id, drop_id],
        )
        .map_err(db_err)?;
        tx.execute("DELETE FROM room WHERE id = ?1", params![drop_id])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        refresh_room_last_session(&conn, keep_id).map_err(db_err)?;
        // 合并同时改了保留行的配置字段并移除了被并行走：两者都必须及时使缓存失效。
        crate::monitor::note_room_snapshot_changed_for(keep_id);
        crate::monitor::note_room_snapshot_changed_for(drop_id);
        crate::monitor::note_room_membership_changed();
        Ok(())
    }

    /// 新房间入库；同平台同房间号视为同一条，更新展示信息并返回。
    pub fn insert_room(&self, room: &RoomRecord, info: &RoomInfo) -> Result<RoomRecord, AppError> {
        let previous_removed = self
            .find_room(&room.platform, &room.room_key)?
            .is_some_and(|existing| existing.removed_at.is_some());
        Self::write_room(&self.lock(), room, info)?;
        let saved = self
            .find_room(&room.platform, &room.room_key)?
            .ok_or_else(|| AppError::Internal("房间写入后读取失败".into()))?;
        crate::monitor::note_room_snapshot_changed_for(&saved.id);
        crate::monitor::note_room_membership_changed();
        // 软删重加等同于恢复：旧身份代次与监控检查代次都不得接续新房间。
        if previous_removed {
            crate::monitor::bump_room_epoch(&saved.id);
            crate::monitor::bump_room_check_generation(&saved.id);
        }
        Ok(saved)
    }

    fn write_room(conn: &Connection, room: &RoomRecord, info: &RoomInfo) -> Result<(), AppError> {
        let now = now_ts();
        let existing: Option<String> = conn
            .query_row(
                "SELECT id FROM room WHERE platform = ?1 AND room_key = ?2",
                params![room.platform, room.room_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let previous = if let Some(id) = &existing {
            read_room_snapshot_fields(conn, id).map_err(db_err)?
        } else {
            None
        };
        let (started_at, source) = soop_start(conn, existing.as_ref().unwrap_or(&room.id), info)?;
        let existing_host = previous.as_ref().map(|old| old.host_name.clone());
        // 平台在主播资料失败时会给出「主播 UID」占位名：只给没有历史昵称的新房用。
        let has_history = existing_host
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty());
        let host_name = if info.host_name.trim().is_empty() {
            if has_history {
                existing_host.clone().unwrap_or_default()
            } else {
                room.host_name.clone()
            }
        } else if is_placeholder_host(info)
            && has_history
            && existing_host.as_deref() != Some(info.host_name.as_str())
        {
            existing_host.clone().unwrap_or_default()
        } else {
            info.host_name.clone()
        };
        conn.execute(
                "INSERT INTO room (
                    id, platform, room_key, platform_uid, canonical_url, title, host_name,
                    avatar_url, cover_url, area_name, is_live, started_at, online, auto_record,
                    monitor_paused, record_qn, view_qn, last_checked_at, created_at, updated_at,
                    batch_follow, internal_room_id, online_written_at, soop_start_source
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)
                ON CONFLICT (platform, room_key) DO UPDATE SET
                    platform_uid = COALESCE(excluded.platform_uid, platform_uid),
                    -- 关注来源是粘性的：手动重新添加同一直播间也不该丢掉批量资格。
                    batch_follow = MAX(batch_follow, excluded.batch_follow),
                    internal_room_id = COALESCE(excluded.internal_room_id, internal_room_id),
                    canonical_url = excluded.canonical_url,
                    title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE title END,
                    host_name = CASE WHEN excluded.host_name <> '' THEN excluded.host_name ELSE host_name END,
                    avatar_url = COALESCE(excluded.avatar_url, avatar_url),
                    cover_url = excluded.cover_url,
                    area_name = COALESCE(excluded.area_name, area_name),
                    is_live = excluded.is_live,
                    started_at = excluded.started_at,
                    soop_start_source = excluded.soop_start_source,
                    online = COALESCE(excluded.online, online),
                    online_written_at = CASE WHEN excluded.online IS NOT NULL
                        THEN excluded.online_written_at ELSE online_written_at END,
                    -- 重新添加同一个房间时，按这次弹窗里的开关覆盖。
                    auto_record = excluded.auto_record,
                    monitor_paused = excluded.monitor_paused,
                    last_checked_at = excluded.last_checked_at,
                    -- 重新添加同一房间等于恢复：把软删除标记清掉。
                    removed_at = NULL,
                    updated_at = excluded.updated_at",
                params![
                    room.id,
                    room.platform,
                    room.room_key,
                    platform_uid_of(info).or_else(|| room.platform_uid.clone()),
                    room.canonical_url,
                    if info.room_name.trim().is_empty() {
                        room.title.as_str()
                    } else {
                        info.room_name.as_str()
                    },
                    host_name.as_str(),
                    info.avatar_url,
                    room_cover(previous.as_ref(), info),
                    info.area_name,
                    info.is_live as i64,
                    started_at,
                    info.online.map(|value| value as i64),
                    room.auto_record as i64,
                    room.monitor_paused as i64,
                    room.record_qn,
                    room.view_qn,
                    if room.platform == "soop" && info.extra["pending"] == true {
                        None
                    } else {
                        Some(now)
                    },
                    room.created_at,
                    now,
                    room.batch_follow as i64,
                    internal_room_id_of(info).or_else(|| room.internal_room_id.clone()),
                    info.online.map(|_| now),
                    source,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Only an outstanding explicit import may create or restore a room.
    pub fn promote_douyin_follow(
        &self,
        uid: &str,
        mut draft: RoomRecord,
        info: &RoomInfo,
    ) -> Result<Option<String>, AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let flags = tx.query_row("SELECT monitor, auto_record FROM douyin_follow WHERE uid=?1 AND promoted_room_id IS NULL",
            [uid], |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?))).optional().map_err(db_err)?;
        let Some((monitor, auto_record)) = flags else {
            return Ok(None);
        };
        draft.monitor_paused = !monitor;
        draft.auto_record = auto_record;
        let existing = tx.query_row("SELECT id, removed_at IS NULL, monitor_paused, auto_record FROM room WHERE platform='douyin' AND room_key=?1",
            [&draft.room_key], |r| Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?,r.get::<_,bool>(2)?,r.get::<_,bool>(3)?))).optional().map_err(db_err)?;
        let restored_removed = existing
            .as_ref()
            .is_some_and(|(_, visible, _, _)| !*visible);
        if let Some((id, visible, paused, record)) = existing {
            draft.id = id;
            if visible {
                draft.monitor_paused = paused;
                draft.auto_record = record;
            }
        }
        Self::write_room(&tx, &draft, info)?;
        tx.execute("UPDATE douyin_follow SET promoted_room_id=?2, is_live=1, updated_at=?3, last_checked_at=?3 WHERE uid=?1", params![uid,draft.id,now_ts()]).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        crate::monitor::note_room_snapshot_changed_for(&draft.id);
        crate::monitor::note_room_membership_changed();
        crate::monitor::note_douyin_follows_changed();
        if restored_removed {
            crate::monitor::bump_room_epoch(&draft.id);
            crate::monitor::bump_room_check_generation(&draft.id);
        }
        Ok(Some(draft.id))
    }

    pub fn update_room_info(&self, id: &str, info: &RoomInfo) -> Result<(), AppError> {
        self.update_room_info_inner(id, info, now_ts(), false)
    }

    /// 抖音关注批量命中后，把关注身份与本次房态一起写入，避免预先补标记
    /// 改动 updated_at 后让本次快照在 apply_room_info 里被误判为过期。
    pub(crate) fn update_room_info_and_mark_douyin_batch(
        &self,
        id: &str,
        info: &RoomInfo,
    ) -> Result<(), AppError> {
        self.update_room_info_inner(id, info, now_ts(), true)
    }

    #[cfg(test)]
    fn update_room_info_at(&self, id: &str, info: &RoomInfo, now: i64) -> Result<(), AppError> {
        self.update_room_info_inner(id, info, now, false)
    }

    fn update_room_info_inner(
        &self,
        id: &str,
        info: &RoomInfo,
        now: i64,
        mark_douyin_batch: bool,
    ) -> Result<(), AppError> {
        let guard = self.lock();
        let rotation = crate::platform::soop::rotation_from(info);
        let transaction = rotation
            .map(|_| guard.unchecked_transaction().map_err(db_err))
            .transpose()?;
        let conn: &Connection = match &transaction {
            Some(tx) => tx,
            None => &guard,
        };
        let previous_snapshot = read_room_snapshot_fields(conn, id).map_err(db_err)?;
        if let Some(old) = rotation {
            let new = internal_room_id_of(info);
            let applicable: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM room WHERE id=?1
                AND platform='soop' AND is_live=1 AND internal_room_id=?2 AND removed_at IS NULL)",
                    params![id, old],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if applicable {
                conn.execute(
                    "UPDATE soop_manual_stop SET broadcast=?3 WHERE room_id=?1 AND broadcast=?2",
                    params![id, old, new],
                )
                .map_err(db_err)?;
                conn.execute(
                    "UPDATE app_setting SET value=?3 WHERE key='soop.notice.'||?1 AND value=?2",
                    params![id, old, new],
                )
                .map_err(db_err)?;
            }
        }
        let existing_host: Option<String> = previous_snapshot
            .as_ref()
            .map(|snapshot| snapshot.host_name.clone());
        let has_history = existing_host
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty());
        // 占位名不得覆盖历史昵称；空值保留旧值，由 SQL 的 CASE/COALESCE 兜底。
        let host_name = if is_placeholder_host(info)
            && has_history
            && existing_host.as_deref() != Some(info.host_name.as_str())
        {
            existing_host.clone().unwrap_or_default()
        } else {
            info.host_name.clone()
        };
        // 关注列表里的抖音 UID 按原字符串保存，不能按其他接口的整型规则截断。
        let platform_uid = mark_douyin_batch
            .then(|| info.extra["uid"].as_str())
            .flatten()
            .map(str::trim)
            .filter(|uid| !uid.is_empty())
            .map(str::to_owned)
            .or_else(|| platform_uid_of(info));
        let (started_at, source) = soop_start(conn, id, info)?;
        let changed = conn
            .execute(
                "UPDATE room SET
                title = CASE WHEN ?2 <> '' THEN ?2 ELSE title END,
                host_name = CASE WHEN ?3 <> '' THEN ?3 ELSE host_name END,
                avatar_url = COALESCE(?4, avatar_url),
                cover_url = ?5,
                area_name = COALESCE(?6, area_name),
                -- 在播缺开播时间时保留本场已有证据；下播清空，不能带给下一场。
                started_at = CASE
                    WHEN platform='soop' THEN ?8
                    WHEN ?7 = 1
                    THEN COALESCE(?8, CASE WHEN is_live = 1 THEN started_at ELSE NULL END)
                    ELSE NULL END,
                soop_start_source = ?14,
                is_live = ?7,
                online = COALESCE(?9, online),
                online_written_at = CASE WHEN ?9 IS NOT NULL THEN ?10 ELSE online_written_at END,
                platform_uid = COALESCE(?11, platform_uid),
                internal_room_id = COALESCE(?12, internal_room_id),
                batch_follow = CASE WHEN ?13 = 1 AND platform = 'douyin' THEN 1 ELSE batch_follow END,
                last_checked_at = ?10, updated_at = ?10
              WHERE id = ?1",
                params![
                    id,
                    info.room_name,
                    host_name,
                    info.avatar_url,
                    room_cover(previous_snapshot.as_ref(), info),
                    info.area_name,
                    info.is_live as i64,
                    started_at,
                    info.online.map(|value| value as i64),
                    now,
                    platform_uid,
                    internal_room_id_of(info),
                    mark_douyin_batch as i64,
                    source,
                ],
            )
            .map_err(db_err)?;
        if let Some(tx) = transaction {
            tx.commit().map_err(db_err)?;
        }
        if changed > 0 {
            let current_snapshot = read_room_snapshot_fields(&guard, id).map_err(db_err)?;
            if previous_snapshot != current_snapshot {
                crate::monitor::note_room_snapshot_changed_for(id);
            }
        }
        Ok(())
    }

    /// 只记录失败尝试时间：`last_checked_at` 保留最近一次有效房态的成功时间。
    pub fn touch_room(&self, id: &str) -> Result<(), AppError> {
        self.touch_room_at(id, now_ts())
    }

    pub(crate) fn touch_room_at(&self, id: &str, now: i64) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE room SET updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 关注池：新增或刷新一条关注项。已转正式房间的行不会被重新覆盖成待开播。
    pub fn upsert_douyin_follow(
        &self,
        item: &DouyinFollow,
        monitor: bool,
        auto_record: bool,
    ) -> Result<(), AppError> {
        let now = now_ts();
        self.lock()
            .execute(
                "INSERT INTO douyin_follow (
                    uid, sec_uid, uname, avatar_url, web_rid, internal_room_id, is_live,
                    title, cover_url, area_name, online, started_at, monitor, auto_record,
                    last_checked_at, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, ?15)
                ON CONFLICT (uid) DO UPDATE SET
                    sec_uid = CASE WHEN excluded.sec_uid <> '' THEN excluded.sec_uid ELSE sec_uid END,
                    uname = CASE WHEN excluded.uname <> '' THEN excluded.uname ELSE uname END,
                    avatar_url = COALESCE(excluded.avatar_url, avatar_url),
                    web_rid = COALESCE(excluded.web_rid, web_rid),
                    internal_room_id = COALESCE(excluded.internal_room_id, internal_room_id),
                    is_live = excluded.is_live,
                    title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE title END,
                    cover_url = COALESCE(excluded.cover_url, cover_url),
                    area_name = COALESCE(excluded.area_name, area_name),
                    online = excluded.online,
                    started_at = excluded.started_at,
                    monitor = excluded.monitor,
                    auto_record = excluded.auto_record,
                    last_checked_at = excluded.last_checked_at,
                    updated_at = excluded.updated_at",
                params![
                    item.uid,
                    item.sec_uid,
                    item.uname,
                    item.avatar_url,
                    item.web_rid,
                    item.internal_room_id,
                    item.is_live as i64,
                    item.title,
                    item.cover_url,
                    item.area_name,
                    item.online.map(|value| value as i64),
                    item.started_at,
                    monitor as i64,
                    auto_record as i64,
                    now,
                ],
            )
            .map_err(db_err)?;
        crate::monitor::note_douyin_follows_changed();
        Ok(())
    }

    /// 关注导入只需当前页的入池、转正标记。缺少键表示未入池，空值表示尚未转正。
    pub(crate) fn douyin_follow_membership(
        &self,
        items: &[DouyinFollow],
    ) -> Result<HashMap<String, Option<String>>, AppError> {
        let conn = self.lock();
        let mut saved = HashMap::new();
        for chunk in items.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT uid, promoted_room_id FROM douyin_follow WHERE uid IN ({placeholders})"
                ))
                .map_err(db_err)?;
            let params = rusqlite::params_from_iter(chunk.iter().map(|item| &item.uid));
            let rows = stmt
                .query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(db_err)?;
            for row in rows {
                let (uid, room_id) = row.map_err(db_err)?;
                saved.insert(uid, room_id);
            }
        }
        Ok(saved)
    }

    #[cfg(test)]
    pub fn list_douyin_follows(&self) -> Result<Vec<DouyinFollow>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT uid, sec_uid, uname, avatar_url, web_rid, internal_room_id, is_live,
                        title, cover_url, area_name, online, started_at, monitor, auto_record, promoted_room_id
                   FROM douyin_follow
                  ORDER BY is_live DESC, last_checked_at DESC, uname ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], map_douyin_follow)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// 是否存在还没转成正式房间的关注项；走 idx_douyin_follow_pending 轻量判定。
    pub fn has_pending_douyin_follows(&self) -> Result<bool, AppError> {
        let conn = self.lock();
        let exists: i64 = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM douyin_follow WHERE promoted_room_id IS NULL)",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        Ok(exists != 0)
    }

    /// 还没转成正式房间的关注项；后台只扫描这些，已转正的交给 follow/feed。
    pub fn pending_douyin_follows(&self) -> Result<Vec<DouyinFollow>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT uid, sec_uid, uname, avatar_url, web_rid, internal_room_id, is_live,
                        title, cover_url, area_name, online, started_at, monitor, auto_record, promoted_room_id
                   FROM douyin_follow
                  WHERE promoted_room_id IS NULL
                  ORDER BY last_checked_at ASC, uid ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], map_douyin_follow)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// 扫描关注列表后的状态写回；不动 monitor / auto_record / promoted_room_id。
    pub fn update_douyin_follow_status(&self, item: &DouyinFollow) -> Result<(), AppError> {
        let now = now_ts();
        self.lock()
            .execute(
                "UPDATE douyin_follow SET
                    sec_uid = CASE WHEN ?2 <> '' THEN ?2 ELSE sec_uid END,
                    uname = CASE WHEN ?3 <> '' THEN ?3 ELSE uname END,
                    avatar_url = COALESCE(?4, avatar_url),
                    web_rid = COALESCE(?5, web_rid),
                    internal_room_id = COALESCE(?6, internal_room_id),
                    is_live = ?7,
                    title = CASE WHEN ?8 <> '' THEN ?8 ELSE title END,
                    cover_url = COALESCE(?9, cover_url),
                    area_name = COALESCE(?10, area_name),
                    online = ?11,
                    started_at = ?12,
                    last_checked_at = ?13,
                    updated_at = ?13
                  WHERE uid = ?1",
                params![
                    item.uid,
                    item.sec_uid,
                    item.uname,
                    item.avatar_url,
                    item.web_rid,
                    item.internal_room_id,
                    item.is_live as i64,
                    item.title,
                    item.cover_url,
                    item.area_name,
                    item.online.map(|value| value as i64),
                    item.started_at,
                    now,
                ],
            )
            .map_err(db_err)?;
        crate::monitor::note_douyin_follows_changed();
        Ok(())
    }

    /// 修改待首播关注项的监控与自动录制开关；已转正的记录不受影响。
    pub fn update_douyin_follow_flags(
        &self,
        uid: &str,
        monitor: bool,
        auto_record: bool,
    ) -> Result<bool, AppError> {
        let now = now_ts();
        let changed = self
            .lock()
            .execute(
                "UPDATE douyin_follow
                    SET monitor = ?2, auto_record = ?3, updated_at = ?4
                  WHERE uid = ?1 AND promoted_room_id IS NULL",
                params![uid, monitor as i64, (monitor && auto_record) as i64, now],
            )
            .map_err(db_err)?;
        if changed > 0 {
            crate::monitor::note_douyin_follows_changed();
        }
        Ok(changed > 0)
    }

    /// 从待首播关注池移除指定关注项；只删未转正的行，返回实际删除条数。
    pub fn remove_douyin_follows(&self, uids: &[String]) -> Result<usize, AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let mut removed = 0usize;
        for uid in uids {
            removed += tx
                .execute(
                    "DELETE FROM douyin_follow WHERE uid = ?1 AND promoted_room_id IS NULL",
                    params![uid.as_str()],
                )
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        if removed > 0 {
            crate::monitor::note_douyin_follows_changed();
        }
        Ok(removed)
    }

    /// 关注池项已转成正式房间，后续不再扫描它。
    pub fn mark_douyin_follow_promoted(
        &self,
        uid: &str,
        promoted_room_id: &str,
    ) -> Result<(), AppError> {
        let now = now_ts();
        let changed = self
            .lock()
            .execute(
                "UPDATE douyin_follow
                    SET promoted_room_id = ?2, is_live = 1, last_checked_at = ?3, updated_at = ?3
                  WHERE uid = ?1 AND promoted_room_id IS NULL",
                params![uid, promoted_room_id, now],
            )
            .map_err(db_err)?;
        if changed > 0 {
            crate::monitor::note_douyin_follows_changed();
        }
        Ok(())
    }

    /// 把已有抖音房间补成「关注批量」房间。
    ///
    /// 用户可能先手动添加、之后才导入关注；导入接口命中已有行时不会重建，
    /// 但必须补上 batch_follow 与关注 uid，否则这个房间永远走单房轮询。
    /// 关注池转正命中已有房间也走这里。
    pub fn mark_douyin_batch_room(
        &self,
        room_id: &str,
        uid: Option<&str>,
        internal_room_id: Option<&str>,
    ) -> Result<(), AppError> {
        let now = now_ts();
        let conn = self.lock();
        let previous: Option<(bool, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT batch_follow, platform_uid, internal_room_id
                   FROM room WHERE id = ?1 AND platform = 'douyin'",
                params![room_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((old_batch, old_uid, old_internal)) = previous else {
            return Ok(());
        };
        let changed = conn
            .execute(
                "UPDATE room SET
                    batch_follow = 1,
                    platform_uid = COALESCE(?2, platform_uid),
                    internal_room_id = COALESCE(?3, internal_room_id),
                    updated_at = ?4
                  WHERE id = ?1 AND platform = 'douyin'",
                params![room_id, uid, internal_room_id, now],
            )
            .map_err(db_err)?;
        let next_uid = uid.map(str::to_string).or(old_uid.clone());
        let next_internal = internal_room_id
            .map(str::to_string)
            .or(old_internal.clone());
        if changed > 0 && (!old_batch || next_uid != old_uid || next_internal != old_internal) {
            crate::monitor::note_room_snapshot_changed_for(room_id);
        }
        Ok(())
    }

    /// 给已有房间补批量标记（虎牙先手动添加、后导入关注时用）。
    ///
    /// 只改平台匹配的行，避免把别的平台房间误标成批量；uid 为 None 时保留
    /// 原值，重复导入不会把已经解析出的 UID 清空。
    pub fn mark_platform_batch_room(
        &self,
        room_id: &str,
        platform: &str,
        uid: Option<&str>,
    ) -> Result<(), AppError> {
        let now = now_ts();
        let conn = self.lock();
        let previous: Option<(bool, Option<String>)> = conn
            .query_row(
                "SELECT batch_follow, platform_uid FROM room WHERE id = ?1 AND platform = ?2",
                params![room_id, platform],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((old_batch, old_uid)) = previous else {
            return Ok(());
        };
        let changed = conn
            .execute(
                "UPDATE room SET
                    batch_follow = 1,
                    platform_uid = COALESCE(?3, platform_uid),
                    updated_at = ?4
                  WHERE id = ?1 AND platform = ?2",
                params![room_id, platform, uid, now],
            )
            .map_err(db_err)?;
        let next_uid = uid.map(str::to_string).or(old_uid.clone());
        if changed > 0 && (!old_batch || next_uid != old_uid) {
            crate::monitor::note_room_snapshot_changed_for(room_id);
        }
        Ok(())
    }

    /// 连续多次在关注列表里找不到这个房间：退回单房检查。
    ///
    /// 不删平台 UID，也不删房间；只是清掉 `batch_follow`，下一拍开始走
    /// 单房接口。用户重新导入关注时会再次补上标记。
    pub fn clear_batch_follow(&self, room_id: &str) -> Result<(), AppError> {
        let now = now_ts();
        let conn = self.lock();
        let previous: Option<bool> = conn
            .query_row(
                "SELECT batch_follow FROM room WHERE id = ?1",
                params![room_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let changed = conn
            .execute(
                "UPDATE room SET batch_follow = 0, updated_at = ?2 WHERE id = ?1",
                params![room_id, now],
            )
            .map_err(db_err)?;
        if changed > 0 && previous == Some(true) {
            crate::monitor::note_room_snapshot_changed_for(room_id);
        }
        Ok(())
    }

    /// 房间被删除时一起删掉对应的关注池项。
    ///
    /// 不能只把 promoted_room_id 置空：关注仍在池里，下一轮扫描会把刚删掉的
    /// 房间重新转正，用户会看到「删了又回来」。要恢复关注批量，重新导入即可。
    fn delete_douyin_follow_for_room_in(
        conn: &Connection,
        room_id: &str,
    ) -> Result<usize, AppError> {
        conn.execute(
            "DELETE FROM douyin_follow WHERE promoted_room_id = ?1 OR
                (promoted_room_id IS NULL AND EXISTS (
                    SELECT 1 FROM room WHERE id=?1 AND platform='douyin'
                    AND (platform_uid=douyin_follow.uid OR room_key=douyin_follow.web_rid)))",
            params![room_id],
        )
        .map_err(db_err)
    }

    #[cfg(test)]
    fn delete_douyin_follow_for_room(&self, room_id: &str) -> Result<usize, AppError> {
        Self::delete_douyin_follow_for_room_in(&self.lock(), room_id)
    }

    /// 没有结构性变化时的写库（G2）：成功房态时间与人数写入节流分开计算。
    ///
    /// 每次有效房态都推进 `last_checked_at`；`online` 仅在自身时间戳
    /// `online_written_at` 距上次真实写入至少 `min_interval` 秒时写入，缺失人数
    /// 只推进成功时间、保留旧人数。读旧人数/旧时间与写回在同一把库锁内完成，
    /// 并发检测同一房间时不会同时越过节流或漏记时间戳。
    /// 监控仅在数据库里的实际人数变化时广播。
    pub(crate) fn touch_room_throttled(
        &self,
        id: &str,
        online: Option<u64>,
        min_interval: i64,
    ) -> Result<RoomTouchOutcome, AppError> {
        self.touch_room_throttled_at(id, online, min_interval, now_ts())
    }

    /// 可控时间入口：测试无需 sleep 即可验证 5/10 秒边界与失败不推进成功时间。
    pub(crate) fn touch_room_throttled_at(
        &self,
        id: &str,
        online: Option<u64>,
        min_interval: i64,
        now: i64,
    ) -> Result<RoomTouchOutcome, AppError> {
        let conn = self.lock();
        let previous: Option<(Option<i64>, Option<i64>, Option<i64>)> = conn
            .query_row(
                "SELECT online, online_written_at, last_checked_at FROM room WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((old_online_raw, last_written_at, old_checked_at)) = previous else {
            return Ok(RoomTouchOutcome::default());
        };
        let new_online = online.map(|value| value as i64);
        let (write_online, online_changed) = match online {
            None => (false, false),
            Some(value) => {
                let interval = min_interval.max(0);
                // 时钟回拨（记录时间在未来）时立即允许重写并校正时间戳，避免人数卡死。
                let due =
                    last_written_at.is_none_or(|at| at > now || at <= now.saturating_sub(interval));
                let old_online = old_online_raw.map(|old| old.max(0) as u64);
                (due, due && old_online != Some(value))
            }
        };
        let changed = conn
            .execute(
                "UPDATE room SET
                    online = CASE WHEN ?2 = 1 THEN ?3 ELSE online END,
                    online_written_at = CASE WHEN ?2 = 1 THEN ?4 ELSE online_written_at END,
                    last_checked_at = ?4, updated_at = ?4
                  WHERE id = ?1",
                params![id, write_online as i64, new_online, now],
            )
            .map_err(db_err)?;
        // 只有成功时间或在线人数真的变化才使快照失效；同一秒重复写入同一人数
        // 只动 updated_at，不应让健康状态或缓存无谓重读。
        if changed > 0 && (old_checked_at != Some(now) || (write_online && online_changed)) {
            crate::monitor::note_room_snapshot_changed_for(id);
        }
        Ok(RoomTouchOutcome {
            online_written: changed > 0 && write_online,
            online_changed: changed > 0 && online_changed,
        })
    }

    pub fn set_auto_record(&self, id: &str, enabled: bool) -> Result<(), AppError> {
        let changed = self
            .lock()
            .execute(
                "UPDATE room SET auto_record = ?2, updated_at = ?3
                  WHERE id = ?1 AND auto_record <> ?2",
                params![id, enabled as i64, now_ts()],
            )
            .map_err(db_err)?;
        if changed > 0 {
            // 先标快照版本再推进代次：任何在两步之间读到旧缓存行的调度器
            // 都会因版本不匹配被拒，不会出现旧行配新代次令牌。
            crate::monitor::note_room_snapshot_changed_for(id);
            crate::monitor::bump_room_check_generation(id);
        }
        Ok(())
    }

    /// 暂停/恢复定时监控；暂停只停轮询，不影响已有录制。
    pub fn set_monitor_paused(&self, id: &str, paused: bool) -> Result<(), AppError> {
        let changed = self
            .lock()
            .execute(
                "UPDATE room SET monitor_paused = ?2, updated_at = ?3
                  WHERE id = ?1 AND monitor_paused <> ?2",
                params![id, paused as i64, now_ts()],
            )
            .map_err(db_err)?;
        if changed > 0 {
            crate::monitor::note_room_snapshot_changed_for(id);
            crate::monitor::bump_room_check_generation(id);
        }
        Ok(())
    }

    /// 画质偏好只影响下一次观看/开录取流，不改变监控检测结果或自动开录策略；
    /// 仍按真实更新时间写入 updated_at，但不推进监控检查代次。
    pub fn set_quality(
        &self,
        id: &str,
        record_qn: Option<u32>,
        view_qn: Option<u32>,
    ) -> Result<(), AppError> {
        let conn = self.lock();
        let previous: Option<(Option<i64>, Option<i64>)> = conn
            .query_row(
                "SELECT record_qn, view_qn FROM room WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        let changed = conn
            .execute(
                "UPDATE room SET record_qn = COALESCE(?2,record_qn), view_qn = COALESCE(?3,view_qn), updated_at = ?4 WHERE id = ?1",
                params![id, record_qn, view_qn, now_ts()],
            )
            .map_err(db_err)?;
        if let Some((old_record, _)) = previous {
            let next_record = record_qn.map(i64::from).or(old_record);
            // 观看画质不进监控快照；只有录制画质真实变化才需要刷新调度缓存。
            if changed > 0 && next_record != old_record {
                crate::monitor::note_room_snapshot_changed_for(id);
            }
        }
        Ok(())
    }

    /// 录制线路偏好；None 表示自动选最优。只影响下一次取流，不改变监控判断；
    /// 仍写入真实 updated_at，但不推进监控检查代次。
    pub fn set_record_line(&self, id: &str, line: Option<&str>) -> Result<(), AppError> {
        let conn = self.lock();
        let previous: Option<(Option<String>,)> = conn
            .query_row(
                "SELECT record_line FROM room WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?,)),
            )
            .optional()
            .map_err(db_err)?;
        let changed = conn
            .execute(
                "UPDATE room SET record_line = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, line, now_ts()],
            )
            .map_err(db_err)?;
        if let Some((old_line,)) = previous {
            let next_line = line.map(str::to_string);
            if changed > 0 && next_line != old_line {
                crate::monitor::note_room_snapshot_changed_for(id);
            }
        }
        Ok(())
    }

    /// 移除房间只做软删除。
    ///
    /// record_session.room_id 是 ON DELETE CASCADE：真删会把该房间的全部录像历史
    /// 一起带走（文件还在磁盘上，媒体库却再也看不到）。这里只打 removed_at，
    /// 监控列表把它过滤掉，历史录像仍能从该房间的「录制文件」里找到；
    /// 重新添加同一房间会清掉标记并恢复它。
    pub fn delete_room(&self, id: &str) -> Result<usize, AppError> {
        let now = now_ts();
        let removed = {
            let mut conn = self.lock();
            let tx = conn.transaction().map_err(db_err)?;
            let removed = Self::delete_douyin_follow_for_room_in(&tx, id)?;
            tx.execute("DELETE FROM soop_manual_stop WHERE room_id=?1", [id])
                .map_err(db_err)?;
            let changed = tx
                .execute(
                    "UPDATE room SET removed_at = ?2, monitor_paused = 1, updated_at = ?2
                          WHERE id = ?1",
                    params![id, now],
                )
                .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            (removed, changed)
        };
        if removed.1 > 0 {
            crate::monitor::note_room_membership_changed();
            crate::monitor::note_room_snapshot_changed_for(id);
            crate::monitor::bump_room_epoch(id);
            crate::monitor::bump_room_check_generation(id);
        }
        if removed.0 > 0 {
            crate::monitor::note_douyin_follows_changed();
        }
        Ok(removed.0)
    }

    /// 恢复一个软删除的房间：重新进入监控列表，并马上安排一次检查。
    pub fn restore_room(&self, id: &str) -> Result<(), AppError> {
        let now = now_ts();
        let changed = self
            .lock()
            .execute(
                "UPDATE room
                    SET removed_at = NULL, monitor_paused = 0,
                        is_live = 0, started_at = NULL,
                        last_checked_at = NULL, updated_at = ?2
                  WHERE id = ?1",
                params![id, now],
            )
            .map_err(db_err)?;
        if changed > 0 {
            crate::monitor::note_room_snapshot_changed_for(id);
            crate::monitor::bump_room_epoch(id);
            crate::monitor::bump_room_check_generation(id);
            crate::monitor::note_room_membership_changed();
        }
        Ok(())
    }

    /// 这条房间是否已被移除（软删除）。
    pub fn room_removed(&self, id: &str) -> Result<bool, AppError> {
        self.lock()
            .query_row(
                "SELECT removed_at IS NOT NULL FROM room WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(db_err)
            .map(|found| found.unwrap_or(0) != 0)
    }

    pub fn create_session(&self, session: &RecordSession) -> Result<(), AppError> {
        self.create_recording_session(session, false)
    }

    /// The first recording row and its export policy must survive a crash together.
    pub fn create_recording_session(
        &self,
        session: &RecordSession,
        auto_ass: bool,
    ) -> Result<(), AppError> {
        self.create_recording_segment(session, auto_ass, None)
    }

    /// 新段和同场归属一起提交。旧会话消失或片号登记失败时不得留下孤立的在录任务。
    pub(crate) fn create_recording_segment(
        &self,
        session: &RecordSession,
        auto_ass: bool,
        previous: Option<&str>,
    ) -> Result<(), AppError> {
        let (video_width, video_height) =
            valid_dim_pair(session.video_width.zip(session.video_height));
        let output_mixed = session.output_mixed_dimensions.map(|v| v as i64);
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        conn.execute(
            "INSERT INTO record_session (
                    id, room_id, started_at, ended_at, status, reason, file_path,
                    file_size, duration_ms, quality, line, error,
                    danmaku_path, danmaku_count, group_id, clip_index, source_path,
                    post_mode, post_state, source_deleted, post_error,
                    burn_path, burn_state, burn_error, quality_history, auto_ass,
                    video_width, video_height, output_mixed_dimensions
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                          ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26,
                          ?27, ?28, ?29)",
            params![
                session.id,
                session.room_id,
                session.started_at,
                session.ended_at,
                session.status,
                session.reason,
                session.file_path,
                session.file_size,
                session.duration_ms,
                session.quality,
                session.line,
                session.error,
                session.danmaku_path,
                session.danmaku_count,
                session.id,
                0_i64,
                session.source_path,
                session.post_mode,
                session.post_state,
                session.source_deleted as i64,
                session.post_error,
                session.burn_path,
                session.burn_state,
                session.burn_error,
                serde_json::to_string(&session.quality_history).unwrap_or_else(|_| "[]".into()),
                auto_ass,
                video_width,
                video_height,
                output_mixed,
            ],
        )
        .map_err(db_err)?;
        if let Some(old) = previous {
            let group: String = conn
                .query_row(
                    "SELECT COALESCE(group_id,id) FROM record_session
                 WHERE id=?1 AND room_id=?2 AND id<>?3 AND status='recording'",
                    params![old, session.room_id, session.id],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            conn.execute(
                "UPDATE record_session SET group_id=?2 WHERE id=?1 AND group_id IS NULL",
                params![old, group],
            )
            .map_err(db_err)?;
            // 与历史同场不兼容换段共用交接标记，供尾片绑定与中断恢复互证。
            conn.execute(
                "UPDATE record_session SET group_id=?2, split_reason='quality_upgrade',
                 clip_index=(SELECT COALESCE(MAX(clip_index),0)+1 FROM record_session
                            WHERE (group_id=?2 OR id=?2) AND status<>'absorbed')
                 WHERE id=?1",
                params![session.id, group],
            )
            .map_err(db_err)?;
        }
        sync_media_files_on(
            &conn,
            &session.id,
            session.file_path.as_deref(),
            session.source_path.as_deref(),
            session.source_deleted,
        )
        .map_err(db_err)?;
        refresh_room_last_session(&conn, &session.room_id).map_err(db_err)?;
        conn.commit().map_err(db_err)
    }

    pub fn update_merged_duration(&self, session: &RecordSession) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let changed = tx
            .execute(
                "UPDATE record_session SET started_at=?1, duration_ms=?2
             WHERE id=?3 AND room_id=?4 AND reason='merge' AND file_path=?5",
                params![
                    session.started_at,
                    session.duration_ms,
                    session.id,
                    session.room_id,
                    session.file_path
                ],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Err(AppError::User("合并登记单与录像记录不匹配".into()));
        }
        refresh_room_last_session(&tx, &session.room_id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 创建一个分割片段：group_id 指向首片段，clip_index 从 0 递增。
    pub fn create_clip(
        &self,
        session: &RecordSession,
        group_id: &str,
        clip_index: i64,
        split_reason: Option<&str>,
    ) -> Result<(), AppError> {
        let (video_width, video_height) =
            valid_dim_pair(session.video_width.zip(session.video_height));
        let output_mixed = session.output_mixed_dimensions.map(|v| v as i64);
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        conn.execute(
            "INSERT INTO record_session (
                    id, room_id, started_at, ended_at, status, reason, file_path,
                    file_size, duration_ms, quality, line, error,
                    danmaku_path, danmaku_count, group_id, clip_index, split_reason,
                    source_path, post_mode, post_state, source_deleted, post_error,
                    burn_path, burn_state, burn_error, quality_history, auto_ass,
                    video_width, video_height, output_mixed_dimensions
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                          ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26,
                          COALESCE((SELECT auto_ass FROM record_session WHERE id = ?15), 0),
                          ?27, ?28, ?29)",
            params![
                session.id,
                session.room_id,
                session.started_at,
                session.ended_at,
                session.status,
                session.reason,
                session.file_path,
                session.file_size,
                session.duration_ms,
                session.quality,
                session.line,
                session.error,
                session.danmaku_path,
                session.danmaku_count,
                group_id,
                clip_index,
                split_reason,
                session.source_path,
                session.post_mode,
                session.post_state,
                session.source_deleted as i64,
                session.post_error,
                session.burn_path,
                session.burn_state,
                session.burn_error,
                serde_json::to_string(&session.quality_history).unwrap_or_else(|_| "[]".into()),
                video_width,
                video_height,
                output_mixed,
            ],
        )
        .map_err(db_err)?;
        sync_media_files_on(
            &conn,
            &session.id,
            session.file_path.as_deref(),
            session.source_path.as_deref(),
            session.source_deleted,
        )
        .map_err(db_err)?;
        refresh_room_last_session(&conn, &session.room_id).map_err(db_err)?;
        conn.commit().map_err(db_err)
    }

    /// 登记旧会话采集已安全结束的时刻（Unix 秒）。只写交接证明，不改状态、时长或成片。
    ///
    /// 按房间、会话与 recording 状态条件更新；重复提交同一时刻视为成功，
    /// 已登记其他时刻、会话已收尾或归属不符时拒绝，避免过期回调改写记录。
    pub fn mark_capture_closed(
        &self,
        room_id: &str,
        id: &str,
        ended_at: i64,
    ) -> Result<(), AppError> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE record_session
                    SET capture_closed_at = ?3
                  WHERE id = ?2 AND room_id = ?1
                    AND status = 'recording' AND capture_closed_at IS NULL",
                params![room_id, id, ended_at],
            )
            .map_err(db_err)?;
        if changed == 1 {
            return Ok(());
        }
        let existing: Option<Option<i64>> = conn
            .query_row(
                "SELECT capture_closed_at FROM record_session
                  WHERE id = ?2 AND room_id = ?1",
                params![room_id, id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match existing {
            Some(Some(closed_at)) if closed_at == ended_at => Ok(()),
            Some(Some(_)) => Err(AppError::User("录像采集结束时间已登记为其他时刻".into())),
            Some(None) => Err(AppError::User(
                "录像状态已变化，无法登记采集结束时间".into(),
            )),
            None => Err(AppError::User("录像不存在或不属于该房间".into())),
        }
    }

    /// 读取会话的采集安全结束时刻；未登记或会话不存在均为 None。
    pub fn capture_closed_at(&self, id: &str) -> Result<Option<i64>, AppError> {
        self.lock()
            .query_row(
                "SELECT capture_closed_at FROM record_session WHERE id = ?1",
                params![id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(db_err)
            .map(Option::flatten)
    }

    /// 收尾并提交后处理结果：路径可能从源封装变成派生文件，所以一并更新。
    /// `ended_at` 始终是实际结束墙钟；`duration_ms` 为 `Some` 时按调用方给出的有效
    /// 成品时长（含有效区间估算，0 也算明确值）写入，只有 `None` 才退回旧的无断点墙钟估算。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn finish_session_with_post(
        &self,
        id: &str,
        status: &str,
        reason: &str,
        ended_at: i64,
        file_path: &str,
        file_size: i64,
        source_path: Option<&str>,
        post_mode: &str,
        post_state: &str,
        source_deleted: bool,
        post_error: Option<&str>,
        danmaku_path: Option<&str>,
        danmaku_count: i64,
        error: Option<&str>,
        duration_ms: Option<i64>,
    ) -> Result<(), AppError> {
        self.finish_session_with_post_and_video(
            id,
            status,
            reason,
            ended_at,
            file_path,
            file_size,
            source_path,
            post_mode,
            post_state,
            source_deleted,
            post_error,
            danmaku_path,
            danmaku_count,
            error,
            duration_ms,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_session_with_post_and_video(
        &self,
        id: &str,
        status: &str,
        reason: &str,
        ended_at: i64,
        file_path: &str,
        file_size: i64,
        source_path: Option<&str>,
        post_mode: &str,
        post_state: &str,
        source_deleted: bool,
        post_error: Option<&str>,
        danmaku_path: Option<&str>,
        danmaku_count: i64,
        error: Option<&str>,
        duration_ms: Option<i64>,
        video_size: Option<(u32, u32)>,
        replace_video_size: bool,
    ) -> Result<(), AppError> {
        // 显式时长不做「<=0 当缺省」过滤：有断点的录像即使估算为 0 也不能用墙钟差补回等待时间。
        let explicit_duration = duration_ms.map(|ms| ms.max(0));
        let (video_width, video_height) = valid_dim_pair(video_size);
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        conn.execute(
            "UPDATE record_session SET
                    status = ?2, reason = ?3, ended_at = ?4, file_path = ?5,
                    file_size = ?6, duration_ms = COALESCE(?15, MAX(0, (?4 - started_at) * 1000)),
                    source_path = ?7, post_mode = ?8, post_state = ?9,
                    source_deleted = ?10, post_error = ?11,
                    danmaku_path = ?12, danmaku_count = ?13, error = ?14,
                    video_width = CASE WHEN ?18 OR (?16 IS NOT NULL AND ?17 IS NOT NULL) THEN ?16 ELSE video_width END,
                    video_height = CASE WHEN ?18 OR (?16 IS NOT NULL AND ?17 IS NOT NULL) THEN ?17 ELSE video_height END
                  WHERE id = ?1",
            params![
                id,
                status,
                reason,
                ended_at,
                file_path,
                file_size,
                source_path,
                post_mode,
                post_state,
                source_deleted as i64,
                post_error,
                danmaku_path,
                danmaku_count,
                error,
                explicit_duration,
                video_width,
                video_height,
                replace_video_size,
            ],
        )
        .map_err(db_err)?;
        if file_size <= 0 && matches!(reason, "empty" | "disk_lost") {
            conn.execute(
                "DELETE FROM media_file WHERE session_id = ?1 AND size <= 0",
                params![id],
            )
            .map_err(db_err)?;
        } else {
            sync_media_files_on(&conn, id, Some(file_path), source_path, source_deleted)
                .map_err(db_err)?;
        }
        let room_id: String = conn
            .query_row(
                "SELECT room_id FROM record_session WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        refresh_room_last_session(&conn, &room_id).map_err(db_err)?;
        conn.commit().map_err(db_err)
    }

    /// 磁盘检查在事务外执行。提交时复核同组成员、主文件身份与登记状态，
    /// 只更新单纯收尾失败的行，保留原先已完成的片段、独立烧录与任务历史。
    pub(crate) fn converge_recovered_finalize_sessions(
        &self,
        members: &[RecordSession],
    ) -> Result<usize, AppError> {
        let Some(first) = members.first() else {
            return Ok(0);
        };
        let group = first.group_id.as_deref().unwrap_or(&first.id);
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        let current: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM record_session
                  WHERE COALESCE(group_id,id)=?1 AND status <> 'absorbed'
                    AND NOT EXISTS (SELECT 1 FROM source_pending WHERE group_id=?1)",
                [group],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if current != members.len() as i64 {
            return Ok(0);
        }
        let mut seen = std::collections::HashSet::new();
        for member in members {
            if !seen.insert(&member.id) {
                return Ok(0);
            }
            let valid: bool = conn
                .query_row(
                    "SELECT EXISTS (
                        SELECT 1 FROM record_session r
                        JOIN media_file m ON m.session_id=r.id AND m.role='main'
                          AND m.state='present' AND m.path=r.file_path AND m.size=r.file_size
                        WHERE r.id=?1 AND COALESCE(r.group_id,r.id)=?2 AND r.room_id=?3
                          AND r.status=?4 AND r.reason IS ?5
                          AND r.file_path=?6 AND r.file_size=?7 AND r.file_size > 0
                          AND r.post_state='done' AND r.post_error IS NULL
                          AND (r.split_manifest IS NULL OR TRIM(r.split_manifest)='')
                          AND NOT EXISTS (SELECT 1 FROM post_output_receipt WHERE session_id=r.id)
                    )",
                    params![
                        member.id,
                        group,
                        first.room_id,
                        member.status,
                        member.reason,
                        member.file_path,
                        member.file_size
                    ],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if !valid {
                return Ok(0);
            }
        }
        let Some(upgraded) = clip_links::recover_handover_in(&conn, group)? else {
            return Ok(0);
        };
        let updated = conn
            .execute(
                "UPDATE record_session SET status='finished', error=NULL,
                        reason=CASE WHEN id IN (SELECT value FROM json_each(?2))
                                    THEN 'quality_upgrade' ELSE 'stream_interrupted' END
                  WHERE COALESCE(group_id,id)=?1 AND status='failed' AND reason='finalize_failed'",
                params![group, serde_json::Value::from(upgraded).to_string()],
            )
            .map_err(db_err)?;
        if updated > 0 {
            refresh_room_last_session(&conn, &first.room_id).map_err(db_err)?;
        }
        conn.commit().map_err(db_err)?;
        Ok(updated)
    }

    /// 整场收尾完成后才能补充保存说明，避免覆盖其他失败或后续的恢复结果。
    pub(crate) fn confirm_interrupted_recording_saved(
        &self,
        id: &str,
        original: &str,
        saved: &str,
    ) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE record_session SET error = ?3 WHERE id = ?1 AND error = ?2
             AND status = 'failed' AND reason = 'error' AND file_size > 0",
                params![id, original, saved],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 校准录像真实时长（例如回放首次 ffprobe 发现旧库 duration_ms=0 或墙钟偏小）。
    pub fn update_session_duration(&self, id: &str, duration_ms: i64) -> Result<(), AppError> {
        if duration_ms <= 0 {
            return Ok(());
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        tx.execute(
            "UPDATE record_session SET duration_ms = ?2 WHERE id = ?1",
            params![id, duration_ms],
        )
        .map_err(db_err)?;
        refresh_room_last_session_for_session(&tx, id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 源已经移进回收站后单独打标；失败只影响展示，不影响播放。
    pub fn set_source_deleted(&self, id: &str, deleted: bool) -> Result<(), AppError> {
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        conn.execute(
            "UPDATE record_session SET source_deleted = ?2 WHERE id = ?1",
            params![id, deleted as i64],
        )
        .map_err(db_err)?;
        let source: Option<Option<String>> = conn
            .query_row(
                "SELECT source_path FROM record_session WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(Some(source)) = source {
            if deleted {
                conn.execute(
                    "UPDATE media_file SET state = 'deleted', deleted_at = ?3
                      WHERE session_id = ?1 AND path = ?2",
                    params![id, source, now_ts()],
                )
                .map_err(db_err)?;
            } else {
                conn.execute(
                    "UPDATE media_file SET state = 'present', deleted_at = NULL
                      WHERE session_id = ?1 AND path = ?2",
                    params![id, source],
                )
                .map_err(db_err)?;
            }
        }
        conn.commit().map_err(db_err)
    }

    /// 参数、状态与本次尝试的唯一任务号一起提交，供重试及启动恢复使用。
    pub fn begin_session_burn(
        &self,
        id: &str,
        options: &BurnOptions,
        task_id: &str,
    ) -> Result<(), AppError> {
        let raw = serde_json::to_string(&options.sanitized())
            .map_err(|err| AppError::Internal(format!("烧录参数序列化失败：{err}")))?;
        let changed = self
            .lock()
            .execute(
                "UPDATE record_session SET burn_options = ?2, burn_task_id = ?3,
                        burn_state = 'running', burn_error = NULL WHERE id = ?1 AND burn_receipt IS NULL",
                params![id, raw, task_id],
            )
            .map_err(db_err)?;
        if changed == 0 {
            return Err(AppError::User("录像不存在或烧录成品仍待登记".into()));
        }
        Ok(())
    }

    pub fn session_burn_options(&self, id: &str) -> Result<Option<BurnOptions>, AppError> {
        let conn = self.lock();
        let raw = conn
            .query_row(
                "SELECT burn_options FROM record_session WHERE id = ?1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(db_err)?
            .flatten();
        Ok(raw
            .and_then(|value| serde_json::from_str::<BurnOptions>(&value).ok())
            .map(|options| options.sanitized()))
    }

    /// 烧录开始/失败/取消：只改独立烧录状态，不碰主文件与 post_state。
    pub fn set_session_burn_state(
        &self,
        id: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE record_session SET burn_state = ?2, burn_error = ?3 WHERE id = ?1",
                params![id, state, error],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 烧录成功：登记派生文件，主文件 file_path/source_path/post_* 保持不变。
    pub fn finish_session_burn(&self, id: &str, burn_path: &str) -> Result<(), AppError> {
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        conn.execute(
            "UPDATE task_history SET state='done', stage='done', percent=100, message=NULL, finished_at=?2
              WHERE id=(SELECT burn_task_id FROM record_session WHERE id=?1 AND burn_receipt IS NOT NULL)",
            params![id, now_ts()],
        ).map_err(db_err)?;
        let changed = conn.execute(
            "UPDATE record_session SET burn_path = ?2, burn_state = 'done', burn_error = NULL, burn_receipt = NULL
              WHERE id = ?1",
            params![id, burn_path],
        )
        .map_err(db_err)?;
        if changed != 1 {
            return Err(AppError::User("录像不存在".into()));
        }
        // 只保留最新烧录版为 role=burn；旧产物降级为 derived，文件清单里
        // 不会出现多个“烧录版”条目，但仍计入容量/删除/保留策略。
        conn.execute(
            "UPDATE media_file SET role = 'derived'
              WHERE session_id = ?1 AND role = 'burn' AND path <> ?2",
            params![id, burn_path],
        )
        .map_err(db_err)?;
        upsert_media_file(&conn, id, burn_path, "burn", "present", now_ts()).map_err(db_err)?;
        conn.commit().map_err(db_err)
    }

    /// 启动时把上次进程中断的烧录收口；主文件不受影响。
    ///
    /// 退出流程可能已经把任务写成 cancelled，但命令层来不及写回 burn_state；
    /// 先按任务历史恢复成 cancelled，再兜底 failed，避免用户看到“中断失败”。
    pub fn recover_interrupted_burns(&self) -> Result<usize, AppError> {
        let conn = self.lock();
        let cancelled = conn
            .execute(
                "UPDATE record_session
                    SET burn_state = 'cancelled', burn_error = '上次烧录已取消'
                  WHERE burn_state = 'running' AND burn_receipt IS NULL
                    AND EXISTS (SELECT 1 FROM task_history
                                 WHERE id = record_session.burn_task_id
                                   AND session_id = record_session.id
                                   AND kind = 'burn' AND state = 'cancelled')",
                [],
            )
            .map_err(db_err)?;
        let failed = conn
            .execute(
                "UPDATE record_session
                    SET burn_state = 'failed', burn_error = '上次烧录被中断'
                  WHERE burn_state = 'running' AND burn_receipt IS NULL",
                [],
            )
            .map_err(db_err)?;
        Ok(cancelled + failed)
    }

    pub(crate) fn set_clip_track(
        &self,
        id: &str,
        track: Option<&str>,
        count: i64,
    ) -> Result<(), AppError> {
        let changed = self
            .lock()
            .execute(
                "UPDATE record_session SET danmaku_path=?2, danmaku_count=?3 WHERE id=?1",
                params![id, track, count],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Err(AppError::User("录像不存在".into()));
        }
        Ok(())
    }

    pub(crate) fn session_auto_ass(&self, id: &str) -> Result<bool, AppError> {
        self.lock()
            .query_row(
                "SELECT auto_ass FROM record_session WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map(|value| value.unwrap_or(false))
            .map_err(db_err)
    }

    /// A split recording shares one lifetime: group deletion conflicts with every member.
    pub(crate) fn media_group_lock(&self, group: &str) -> std::sync::Arc<tokio::sync::RwLock<()>> {
        let mut locks = self.media_locks.lock().expect("媒体锁表被污染");
        if let Some(lock) = locks.get(group).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = std::sync::Arc::new(tokio::sync::RwLock::new(()));
        locks.insert(group.to_owned(), std::sync::Arc::downgrade(&lock));
        lock
    }

    pub(crate) fn report_groups(&self, ids: &[String]) -> Result<Vec<(String, String)>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT i.value, COALESCE(m.group_id,s.group_id, i.value)
             FROM json_each(?1) i LEFT JOIN record_session s ON s.id = i.value
             LEFT JOIN source_delivery_member m ON m.absorbed_id=i.value",
            )
            .map_err(db_err)?;
        let keys = serde_json::Value::from(ids.to_vec()).to_string();
        let rows = stmt
            .query_map([keys], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    pub(crate) fn session_media_lock(
        &self,
        id: &str,
    ) -> Result<std::sync::Arc<tokio::sync::RwLock<()>>, AppError> {
        let group: String = self
            .lock()
            .query_row(
                "SELECT COALESCE(group_id,id) FROM record_session WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| AppError::User("录像不存在".into()))?;
        Ok(self.media_group_lock(&group))
    }

    pub(crate) fn use_media(
        &self,
        id: &str,
    ) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, AppError> {
        self.session_media_lock(id)?
            .try_read_owned()
            .map_err(|_| AppError::User("录像正在清理，请稍后重试".into()))
    }

    pub fn get_session(&self, id: &str) -> Result<Option<RecordSession>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!("{SESSION_SELECT} WHERE id = ?1"))
            .map_err(db_err)?;
        let mut rows = stmt.query_map(params![id], map_session).map_err(db_err)?;
        match rows.next() {
            Some(row) => Ok(Some(row.map_err(db_err)?)),
            None => Ok(None),
        }
    }

    /// 一次查询取回多条录像；供自动合并待办等批量展示，避免逐条 get_session 的 N+1。
    pub(crate) fn sessions_by_ids(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, RecordSession>, AppError> {
        let mut out = HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let conn = self.lock();
        let keys = serde_json::Value::from(ids.to_vec()).to_string();
        let mut stmt = conn
            .prepare(&format!(
                "{SESSION_SELECT} WHERE id IN (SELECT value FROM json_each(?1))"
            ))
            .map_err(db_err)?;
        let rows = stmt.query_map([keys], map_session).map_err(db_err)?;
        for row in rows {
            let session = row.map_err(db_err)?;
            out.insert(session.id.clone(), session);
        }
        Ok(out)
    }

    /// 一次查询取回多个房间的平台，供批量待办展示，避免逐条 get_room。
    pub(crate) fn room_platforms_by_ids(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, String>, AppError> {
        let mut out = HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let conn = self.lock();
        let keys = serde_json::Value::from(ids.to_vec()).to_string();
        let mut stmt = conn
            .prepare(
                "SELECT id, platform FROM room
                  WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([keys], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        for row in rows {
            let (id, platform) = row.map_err(db_err)?;
            out.insert(id, platform);
        }
        Ok(out)
    }

    pub fn list_sessions(
        &self,
        room_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RecordSession>, AppError> {
        let conn = self.lock();
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset as i64;
        let mut sessions = Vec::new();
        match room_id {
            Some(id) => {
                let mut stmt = conn
                    .prepare(&format!(
                        "{SESSION_SELECT} WHERE room_id = ?1 AND status <> 'absorbed' ORDER BY started_at DESC, id DESC LIMIT ?2 OFFSET ?3"
                    ))
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![id, limit, offset], map_session)
                    .map_err(db_err)?;
                for row in rows {
                    sessions.push(row.map_err(db_err)?);
                }
            }
            None => {
                let mut stmt = conn
                    .prepare(&format!(
                        "{SESSION_SELECT} WHERE status <> 'absorbed' ORDER BY started_at DESC, id DESC LIMIT ?1 OFFSET ?2"
                    ))
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![limit, offset], map_session)
                    .map_err(db_err)?;
                for row in rows {
                    sessions.push(row.map_err(db_err)?);
                }
            }
        }
        Ok(sessions)
    }

    /// 单房间录制历史汇总：场次/失败/最近 7 天/时长按原任务分组，不随分页变化；
    /// 磁盘体积仍按实际文件累计，可合并数量只计实际可参与合并的原始文件行。
    pub fn session_summary(&self, room_id: &str) -> Result<SessionSummary, AppError> {
        let conn = self.lock();
        let since = now_ts() - 7 * 86_400;
        let sql = format!(
            "{ROOM_TASK_CTE}
             SELECT totals.*, files.bytes, files.mergeable, files.recent_bytes, files.count
               FROM (SELECT COUNT(*), COALESCE(SUM(duration_ms), 0),
                    COUNT(*) FILTER (WHERE started_at >= ?2),
                    COALESCE(SUM(duration_ms) FILTER (WHERE started_at >= ?2), 0),
                    COALESCE(SUM(failed), 0) FROM tasks) AS totals
               CROSS JOIN (SELECT COALESCE(SUM(file_size), 0) AS bytes,
                            COUNT(*) FILTER (WHERE reason IS NOT 'merge') AS mergeable,
                            COALESCE(SUM(file_size) FILTER (WHERE started_at >= ?2), 0) AS recent_bytes,
                            COUNT(*) AS count
                       FROM scoped WHERE status <> 'recording' AND file_path <> '') AS files"
        );
        conn.query_row(&sql, params![room_id, since], |row| {
            Ok(SessionSummary {
                total: row.get(0)?,
                total_duration_ms: row.get(1)?,
                recent_count: row.get(2)?,
                recent_duration_ms: row.get(3)?,
                failed_count: row.get(4)?,
                total_bytes: row.get(5)?,
                mergeable: row.get(6)?,
                recent_bytes: row.get(7)?,
                file_count: row.get(8)?,
            })
        })
        .map_err(db_err)
    }

    /// 单房间规则/备注：一次写回，避免每个字段拆成单独命令。
    // 逐列写回房间规则；拆结构体只会多一层搬运。
    // 普通备注/标签/通知等仍按真实更新时间写入 updated_at；
    // 只有标题包含/排除词真正变化才影响自动开录判断并推进监控检查代次。
    #[allow(clippy::too_many_arguments)]
    pub fn set_room_rules(
        &self,
        id: &str,
        note: &str,
        tags: &str,
        title_include: Option<&str>,
        title_exclude: Option<&str>,
        split_max_duration_sec: Option<i64>,
        split_max_size_mb: Option<i64>,
        notify_live: Option<bool>,
        notify_error: Option<bool>,
    ) -> Result<(), AppError> {
        let (changed, monitor_changed, snapshot_changed) = {
            let conn = self.lock();
            let previous = conn
                .query_row(
                    "SELECT title_include, title_exclude, split_max_duration_sec, split_max_size_mb
                       FROM room WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some((
                previous_include,
                previous_exclude,
                previous_split_duration,
                previous_split_size,
            )) = previous
            else {
                return Ok(());
            };
            let monitor_changed = crate::monitor::normalized_keywords(previous_include.as_deref())
                != crate::monitor::normalized_keywords(title_include)
                || crate::monitor::normalized_keywords(previous_exclude.as_deref())
                    != crate::monitor::normalized_keywords(title_exclude);
            let split_changed = previous_split_duration != split_max_duration_sec
                || previous_split_size != split_max_size_mb;
            let changed = conn
                .execute(
                    "UPDATE room SET
                        note = ?2, tags = ?3,
                        title_include = ?4, title_exclude = ?5,
                        split_max_duration_sec = ?6, split_max_size_mb = ?7,
                        notify_live = ?8, notify_error = ?9,
                        updated_at = ?10
                      WHERE id = ?1",
                    params![
                        id,
                        note,
                        tags,
                        title_include,
                        title_exclude,
                        split_max_duration_sec,
                        split_max_size_mb,
                        notify_live.map(|value| value as i64),
                        notify_error.map(|value| value as i64),
                        now_ts(),
                    ],
                )
                .map_err(db_err)?;
            (changed, monitor_changed, monitor_changed || split_changed)
        };
        // 备注/标签/通知等非监控偏好只写真实 updated_at，不清监控缓存或健康状态。
        if changed > 0 && snapshot_changed {
            crate::monitor::note_room_snapshot_changed_for(id);
        }
        if changed > 0 && monitor_changed {
            crate::monitor::bump_room_check_generation(id);
        }
        Ok(())
    }

    /// 手停按直播编号持久化。一次离线观测不清除编号，确认下播后由录制器解除。
    pub(crate) fn save_soop_manual_stop(&self, id: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO soop_manual_stop(room_id, broadcast)
                 SELECT id, internal_room_id FROM room
                 WHERE id=?1 AND platform='soop' AND removed_at IS NULL AND internal_room_id<>''
                 ON CONFLICT(room_id) DO UPDATE SET broadcast=excluded.broadcast",
                [id],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn clear_soop_manual_stop(&self, id: &str) -> Result<(), AppError> {
        self.lock()
            .execute("DELETE FROM soop_manual_stop WHERE room_id=?1", [id])
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn soop_manual_stops(&self) -> Result<Vec<String>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT r.id FROM soop_manual_stop s JOIN room r ON r.id=s.room_id
                 WHERE r.platform='soop' AND r.removed_at IS NULL AND r.internal_room_id=s.broadcast",
            )
            .map_err(db_err)?;
        let rows = stmt.query_map([], |row| row.get(0)).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Atomically deduplicate automatic access notifications, including across restarts.
    /// A delayed failure must never replace a newer broadcast's marker.
    pub(crate) fn claim_soop_access_notice(
        &self,
        room_id: &str,
        broadcast: &str,
    ) -> Result<bool, AppError> {
        let changed = self
            .lock()
            .execute(
                "INSERT INTO app_setting(key, value, updated_at)
             SELECT 'soop.notice.' || id, internal_room_id, ?3 FROM room
             WHERE platform='soop' AND id=?1 AND internal_room_id=?2 AND internal_room_id<>''
               AND removed_at IS NULL AND is_live=1 AND monitor_paused=0 AND auto_record=1
               AND COALESCE(notify_error, 1)=1
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at
             WHERE app_setting.value <> excluded.value",
                params![room_id, broadcast, now_ts()],
            )
            .map_err(db_err)?;
        Ok(changed == 1)
    }

    // ---- 设置（v1 单一作用域，key 用点分命名，例如 record.default_qn） ----

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, AppError> {
        let conn = self.lock();
        conn.query_row(
            "SELECT value FROM app_setting WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)
    }

    /// 一次 SELECT 读出全部设置：设置页读十几项，逐键查询会在并发保存时
    /// 跨多个事务混读（文档 200-19）。单条语句天然是一个快照。
    pub fn all_settings(&self) -> Result<HashMap<String, String>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT key, value FROM app_setting")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        let mut values = HashMap::new();
        for row in rows {
            let (key, value) = row.map_err(db_err)?;
            values.insert(key, value);
        }
        Ok(values)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO app_setting (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, value, now_ts()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 一次事务写入一批设置：保存设置要么整套生效，要么整套保持原样。
    pub fn set_settings(&self, values: &[(&str, String)]) -> Result<(), AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        Self::write_settings_tx(&tx, values)?;
        tx.commit().map_err(db_err)
    }

    /// 写入设置，并在同一事务内按需清理代理暂停记录。
    /// 代理配置发生变动时旧暂停记录随提交一起失效；任一步失败都整体回滚。
    pub(crate) fn set_settings_with_proxy_reset(
        &self,
        values: &[(&str, String)],
        clear_proxy_blocks: bool,
    ) -> Result<(), AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        Self::write_settings_tx(&tx, values)?;
        if clear_proxy_blocks {
            tx.execute("DELETE FROM proxy_block_state WHERE id = 1", [])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    fn write_settings_tx(
        tx: &rusqlite::Transaction<'_>,
        values: &[(&str, String)],
    ) -> Result<(), AppError> {
        if values
            .iter()
            .any(|(key, value)| *key == crate::settings::KEY_AUTO_MERGE_QUALITY && value == "false")
        {
            Self::auto_disable_in(tx)?;
        }
        if let Some((_, root)) = values
            .iter()
            .find(|(key, _)| *key == crate::settings::KEY_MEDIA_ROOT)
        {
            let previous: Option<String> = tx
                .query_row(
                    "SELECT value FROM app_setting WHERE key=?1",
                    [crate::settings::KEY_MEDIA_ROOT],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(previous) = previous
                .as_deref()
                .filter(|v| *v != root && Path::new(v).is_absolute())
            {
                tx.execute(
                    "INSERT OR IGNORE INTO media_root_history(path) VALUES(?1)",
                    [previous],
                )
                .map_err(db_err)?;
            }
            Self::locate_legacy_paths_on(tx, Path::new(root), previous.as_deref().map(Path::new))?;
        }
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO app_setting (key, value, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                )
                .map_err(db_err)?;
            let now = now_ts();
            for (key, value) in values {
                stmt.execute(params![key, value, now]).map_err(db_err)?;
            }
        }
        Ok(())
    }

    // ---- 代理暂停记录（内部单行 JSON，不参与设置快照、撤销或日志） ----

    pub fn proxy_blocks(&self) -> Result<Option<String>, AppError> {
        let conn = self.lock();
        conn.query_row(
            "SELECT payload FROM proxy_block_state WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)
    }

    pub fn set_proxy_blocks(&self, raw: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO proxy_block_state (id, payload) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
                params![raw],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 媒体库单行映射：列表和整组补齐共用，避免两处 SELECT 漂移。
    /// 不在 SQLite 锁内做磁盘 stat，文件存在性由锁外 `populate_media_presence` 统一填充。
    fn media_item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaItem> {
        let path: String = row.get(5)?;
        let reason: Option<String> = row.get(24)?;
        let quality = row
            .get::<_, Option<String>>(25)?
            .and_then(|value| (!value.trim().is_empty()).then_some(value));
        let (video_width, video_height) = read_dim_pair(row.get(26)?, row.get(27)?);
        let output_mixed_dimensions = row.get::<_, Option<i64>>(28)?.map(|value| value != 0);
        let source_path: Option<String> = row.get(16)?;
        let source_deleted = row.get::<_, i64>(19)? != 0;
        let burn_path: Option<String> = row.get(21)?;
        Ok(MediaItem {
            id: row.get(0)?,
            room_id: row.get(1)?,
            platform: row.get(2)?,
            title: row.get(3)?,
            host_name: row.get(4)?,
            path,
            size: row.get(6)?,
            duration_ms: row.get(7)?,
            started_at: row.get(8)?,
            status: row.get(9)?,
            media_kind: media_kind_from_reason(reason.as_deref()),
            quality,
            video_width,
            video_height,
            output_mixed_dimensions,
            group_spec_mixed: false,
            danmaku_count: row.get(10)?,
            danmaku_path: row.get(11)?,
            has_file: false,
            thumbnail_url: None,
            group_id: row.get(12)?,
            clip_index: row.get(13)?,
            split_reason: row.get(14)?,
            clip_count: row.get(15)?,
            source_path,
            post_mode: row.get(17)?,
            post_state: row.get(18)?,
            source_deleted,
            post_error: row.get(20)?,
            has_source: false,
            burn_path,
            burn_state: row.get(22)?,
            burn_error: row.get(23)?,
            has_burn: false,
        })
    }

    /// 一次查询汇总本页涉及的整组规格状态，避免每段重复反序列化同组历史。
    fn fill_group_spec_mixed(conn: &Connection, items: &mut [MediaItem]) -> rusqlite::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut group_ids: Vec<String> = items.iter().map(|item| item.group_id.clone()).collect();
        group_ids.sort();
        group_ids.dedup();
        let placeholders = vec!["?"; group_ids.len()].join(",");
        let sql = format!(
            "SELECT COALESCE(group_id, id), quality_specs_mixed(
                    started_at, ended_at, quality, quality_history, video_width, video_height)
               FROM record_session
              WHERE status <> 'absorbed'
                AND COALESCE(group_id, id) IN ({placeholders})
              GROUP BY COALESCE(group_id, id)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(group_ids.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
        })?;
        let mut mixed_by_group = HashMap::with_capacity(group_ids.len());
        for row in rows {
            let (group_id, mixed) = row?;
            mixed_by_group.insert(group_id, mixed);
        }
        for item in items {
            item.group_spec_mixed = mixed_by_group.get(&item.group_id).copied().unwrap_or(false);
        }
        Ok(())
    }

    /// 在释放 SQLite 全局锁后再做文件 stat，避免慢磁盘/外置盘阻塞其它库读写。
    fn populate_media_presence(items: &mut [MediaItem]) {
        for item in items {
            item.has_file = Path::new(&item.path).is_absolute() && Path::new(&item.path).is_file();
            item.has_source = !item.source_deleted
                && item.source_path.as_deref().is_some_and(|source| {
                    source != item.path
                        && Path::new(source).is_absolute()
                        && Path::new(source).is_file()
                });
            item.has_burn = item.burn_path.as_deref().is_some_and(|burn| {
                burn != item.path && Path::new(burn).is_absolute() && Path::new(burn).is_file()
            });
        }
    }

    /// 媒体库列表：会话左连房间，筛选/排序/分页全部下推到 SQL。
    ///
    /// has_file 在释放 SQLite 锁后统一查磁盘，避免最多 1500 次 stat 持有全局库锁。
    pub fn media_list(&self, filter: &MediaFilter) -> Result<(Vec<MediaItem>, i64), AppError> {
        let (mut items, total) = {
            let conn = self.lock();
            let (where_sql, args) = media_where(filter, true);

            let total: i64 = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM record_session s JOIN room r ON r.id = s.room_id{where_sql}"
                    ),
                    rusqlite::params_from_iter(args.iter()),
                    |row| row.get(0),
                )
                .map_err(db_err)?;

            let mut page_args = args;
            page_args.push(SqlValue::Integer(filter.limit.clamp(1, 500) as i64));
            page_args.push(SqlValue::Integer(filter.offset as i64));
            let sql = format!(
                "SELECT s.id, s.room_id, r.platform, r.title, r.host_name, s.file_path,
                        s.file_size, s.duration_ms, s.started_at, s.status, s.danmaku_count,
                        s.danmaku_path,
                        COALESCE(s.group_id, s.id), s.clip_index, s.split_reason,
                        (SELECT COUNT(*) FROM record_session x
                          WHERE COALESCE(x.group_id, x.id) = COALESCE(s.group_id, s.id)
                            AND x.status <> 'absorbed'),
                        s.source_path, s.post_mode, s.post_state, s.source_deleted, s.post_error,
                        s.burn_path, s.burn_state, s.burn_error,
                        s.reason, s.quality, s.video_width, s.video_height, s.output_mixed_dimensions
                   FROM record_session s
                   JOIN room r ON r.id = s.room_id{where_sql}
                  ORDER BY {}
                  LIMIT ? OFFSET ?",
                filter.order_by()
            );
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(page_args.iter()),
                    Self::media_item_from_row,
                )
                .map_err(db_err)?;
            let mut items = rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?;
            Self::fill_group_spec_mixed(&conn, &mut items).map_err(db_err)?;
            (items, total)
        };
        Self::populate_media_presence(&mut items);
        Ok((items, total))
    }

    /// 取一整场直播的全部片段：分页只按片段返回时，前端可能拿不到整组，
    /// 单独用这个接口补齐，避免“+N”点了没反应。
    pub fn media_group_items(&self, group_id: &str) -> Result<Vec<MediaItem>, AppError> {
        let mut items = {
            let conn = self.lock();
            let sql =
                "SELECT s.id, s.room_id, r.platform, r.title, r.host_name, s.file_path,
                        s.file_size, s.duration_ms, s.started_at, s.status, s.danmaku_count,
                        s.danmaku_path,
                        COALESCE(s.group_id, s.id), s.clip_index, s.split_reason,
                        (SELECT COUNT(*) FROM record_session x
                          WHERE COALESCE(x.group_id, x.id) = COALESCE(s.group_id, s.id)
                            AND x.status <> 'absorbed'),
                        s.source_path, s.post_mode, s.post_state, s.source_deleted, s.post_error,
                        s.burn_path, s.burn_state, s.burn_error,
                        s.reason, s.quality, s.video_width, s.video_height, s.output_mixed_dimensions
                   FROM record_session s
                   JOIN room r ON r.id = s.room_id
                  WHERE COALESCE(s.group_id, s.id) = ?1 AND s.status <> 'absorbed'
                  ORDER BY s.clip_index ASC, s.started_at ASC";
            let mut stmt = conn.prepare(sql).map_err(db_err)?;
            let rows = stmt
                .query_map([group_id], Self::media_item_from_row)
                .map_err(db_err)?;
            let mut items = rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?;
            Self::fill_group_spec_mixed(&conn, &mut items).map_err(db_err)?;
            items
        };
        Self::populate_media_presence(&mut items);
        Ok(items)
    }

    /// 各平台在当前筛选条件下的条数（忽略平台筛选本身）。
    pub fn media_platform_counts(
        &self,
        filter: &MediaFilter,
    ) -> Result<Vec<PlatformCount>, AppError> {
        let conn = self.lock();
        let (where_sql, args) = media_where(filter, false);
        let sql = format!(
            "SELECT r.platform, COUNT(DISTINCT COALESCE(s.group_id, s.id))
               FROM record_session s
               JOIN room r ON r.id = s.room_id{where_sql}
              GROUP BY r.platform
              ORDER BY COUNT(DISTINCT COALESCE(s.group_id, s.id)) DESC, r.platform ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                Ok(PlatformCount {
                    platform: row.get(0)?,
                    count: row.get(1)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// 删除一条会话记录（只删数据库行，不动文件）。
    pub fn delete_session(&self, id: &str) -> Result<(), AppError> {
        let conn = self.lock();
        let room_id: Option<String> = conn
            .query_row(
                "SELECT room_id FROM record_session WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        conn.execute("DELETE FROM record_session WHERE id = ?1", params![id])
            .map_err(db_err)?;
        if let Some(room_id) = room_id {
            refresh_room_last_session(&conn, &room_id).map_err(db_err)?;
        }
        Ok(())
    }

    /// 原子删除一段已经移入回收站的录制分组：核对房间、分组起点与完整片段集合后，
    /// 在同一事务里清理全部会话、关联索引和最近一场摘要；任一分支不符或删除失败则整体回滚。
    pub(crate) fn delete_recording_group_atomic(
        &self,
        room_id: &str,
        root_session_id: &str,
        expected_ids: &[String],
    ) -> Result<(), AppError> {
        self.remove_group_rows(room_id, root_session_id, expected_ids, true)
    }

    /// 手动移除失效记录时，首片可能已在上一次部分删除中移除。
    /// 调用方持有组写锁并已在库锁外复查文件。这里不接触磁盘上的媒体。
    pub(crate) fn forget_missing_group(
        &self,
        room_id: &str,
        group_id: &str,
        expected_ids: &[String],
    ) -> Result<(), AppError> {
        self.remove_group_rows(room_id, group_id, expected_ids, false)
    }

    fn remove_group_rows(
        &self,
        room_id: &str,
        root_session_id: &str,
        expected_ids: &[String],
        require_root: bool,
    ) -> Result<(), AppError> {
        let expected: std::collections::BTreeSet<&str> =
            expected_ids.iter().map(String::as_str).collect();
        if expected.is_empty() || expected.len() != expected_ids.len() {
            return Err(AppError::User("本次录像分组会话清单无效".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let root: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT room_id, group_id FROM record_session WHERE id = ?1",
                params![root_session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((root_room, root_group)) = root {
            if root_room != room_id
                || root_group
                    .as_deref()
                    .is_some_and(|group| group != root_session_id)
            {
                return Err(AppError::User(
                    "录像不属于该房间或不是本次任务的起始分组".into(),
                ));
            }
        } else if require_root {
            return Err(AppError::User("录像不存在或不属于该房间".into()));
        }
        if !require_root {
            let pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM record_session r
                    WHERE COALESCE(r.group_id, r.id)=?1 AND r.status <> 'absorbed'
                    AND (r.status='recording' OR r.burn_state='running' OR r.burn_receipt IS NOT NULL
                         OR r.post_state IN ('recording','sealed','posting','validating','committing')
                         OR r.split_manifest IS NOT NULL
                         OR EXISTS(SELECT 1 FROM post_output_receipt WHERE session_id=r.id)))
                 OR EXISTS(SELECT 1 FROM source_pending WHERE group_id=?1)",
                [root_session_id], |row| row.get(0)
            ).map_err(db_err)?;
            if pending {
                return Err(AppError::User(crate::i18n::text(
                    "这场录像仍在处理或等待恢复。请先在任务页检查进度，完成后再移除记录。",
                    "This recording is still being processed or awaiting recovery. Check Tasks before removing the entry.",
                ).into()));
            }
        }
        let rows: Vec<(String, String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, room_id, COALESCE(group_id, id)
                       FROM record_session
                      WHERE COALESCE(group_id, id) = ?1 AND status <> 'absorbed'
                      ORDER BY clip_index, started_at, id",
                )
                .map_err(db_err)?;
            let mapped = stmt
                .query_map(params![root_session_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(db_err)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let actual: std::collections::BTreeSet<&str> =
            rows.iter().map(|(id, _, _)| id.as_str()).collect();
        if rows.is_empty()
            || rows
                .iter()
                .any(|(_, room, group)| room != room_id || group != root_session_id)
            || actual != expected
        {
            return Err(AppError::User(
                "录像分组或片段已变化，清理已取消，请刷新后重试".into(),
            ));
        }
        tx.execute(
            "DELETE FROM clip_check WHERE group_id = ?1",
            params![root_session_id],
        )
        .map_err(db_err)?;
        for id in &actual {
            let changed = tx
                .execute(
                    "DELETE FROM record_session
                      WHERE id = ?1 AND room_id = ?2 AND COALESCE(group_id, id) = ?3",
                    params![id, room_id, root_session_id],
                )
                .map_err(db_err)?;
            if changed != 1 {
                return Err(AppError::User("录像记录已变化，清理已取消".into()));
            }
        }
        refresh_room_last_session(&tx, room_id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 这条录像所属场次一共有几个片段。老数据没有 group_id 时算 1。
    #[cfg(test)]
    pub fn session_group_size(&self, id: &str) -> Result<i64, AppError> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM record_session
              WHERE status <> 'absorbed'
                AND COALESCE(group_id, id) = COALESCE(
                  (SELECT COALESCE(group_id, id) FROM record_session WHERE id = ?1), ?1)",
            params![id],
            |row| row.get(0),
        )
        .map_err(db_err)
    }

    /// 同一场直播的全部片段。老数据 group_id 为空时按自己的 id 成组。
    pub fn group_sessions(&self, group_id: &str) -> Result<Vec<RecordSession>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!(
                "{SESSION_SELECT} WHERE COALESCE(group_id, id) = ?1 AND status <> 'absorbed' ORDER BY clip_index, started_at"
            ))
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![group_id], map_session)
            .map_err(db_err)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row.map_err(db_err)?);
        }
        Ok(sessions)
    }

    // ---- 崩溃恢复与保留策略（M7.1） ----

    pub(crate) fn other_session_owns_stem(&self, id: &str, path: &Path) -> Result<bool, AppError> {
        let mut prefix = path.with_extension("").to_string_lossy().into_owned();
        prefix.push('.');
        self.lock()
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM (
              SELECT id, file_path AS path FROM record_session UNION ALL
              SELECT id, source_path FROM record_session UNION ALL
              SELECT id, danmaku_path FROM record_session UNION ALL
              SELECT id, burn_path FROM record_session UNION ALL
              SELECT session_id, path FROM media_file UNION ALL
              SELECT session_id, raw_path FROM chat_archive UNION ALL
              SELECT session_id, map_path FROM chat_archive
            ) WHERE id <> ?1 AND substr(path,1,length(?2)) = ?2 COLLATE NOCASE)",
                params![id, prefix],
                |row| row.get(0),
            )
            .map_err(db_err)
    }

    /// 其他录像是否按精确路径引用该文件；归档旁挂与用户导出不能靠基名判断。
    pub(crate) fn other_session_owns_path(&self, id: &str, path: &Path) -> Result<bool, AppError> {
        let path = path.to_string_lossy();
        let path = path.trim();
        if path.is_empty() {
            return Ok(false);
        }
        self.lock()
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM (
              SELECT id AS owner, file_path AS path FROM record_session UNION ALL
              SELECT id, source_path FROM record_session UNION ALL
              SELECT id, danmaku_path FROM record_session UNION ALL
              SELECT id, burn_path FROM record_session UNION ALL
              SELECT id, split_manifest FROM record_session UNION ALL
              SELECT session_id, path FROM media_file UNION ALL
              SELECT session_id, path FROM recording_recovery_copy UNION ALL
              SELECT session_id, raw_path FROM chat_archive UNION ALL
              SELECT session_id, map_path FROM chat_archive
            ) WHERE owner <> ?1 AND path = ?2 COLLATE NOCASE)",
                params![id, path],
                |row| row.get(0),
            )
            .map_err(db_err)
    }

    pub fn room_has_unclosed_recording(
        &self,
        room_id: &str,
        handoff: Option<&str>,
    ) -> Result<bool, AppError> {
        self.lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM record_session
                  WHERE room_id = ?1 AND status = 'recording'
                    AND capture_closed_at IS NULL AND id IS NOT ?2)",
                params![room_id, handoff],
                |row| row.get(0),
            )
            .map_err(db_err)
    }

    /// 上次没收尾的会话：启动时据此把遗留分片合成 mp4。
    ///
    /// 必须在 close_orphan_sessions 之前调用，否则状态已被改成 aborted，就找不到了。
    /// 已登记 capture_closed_at 的记录已确认停止采集，不再进入杀进程/整组暂缓名单。
    pub fn recording_sessions(&self) -> Result<Vec<(String, String)>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, file_path FROM record_session
                  WHERE status = 'recording' AND capture_closed_at IS NULL
                    AND file_path IS NOT NULL AND file_path <> ''",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// 已收尾但可能留下分片的会话：失败/中止的收尾可能没来得及合并（G4）。
    ///
    /// 按稳定的主键游标分批遍历，较新的失败行不会遮住旧分片。
    pub fn unfinished_sessions(
        &self,
        after: Option<&str>,
    ) -> Result<Vec<(String, String)>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, file_path FROM record_session
                  WHERE status IN ('failed', 'aborted')
                    AND file_path IS NOT NULL AND file_path <> ''
                    AND (?1 IS NULL OR id > ?1)
                  ORDER BY id LIMIT 200",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([after], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// 记录 / 清除分割收尾清单。写清单后、收尾完成前崩溃，启动时按清单恢复。
    pub fn set_split_manifest(&self, id: &str, manifest: Option<&str>) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE record_session SET split_manifest = ?2 WHERE id = ?1",
                params![id, manifest],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn mark_manifest_unreadable(&self, id: &str, manifest: &str) -> Result<(), AppError> {
        self.lock().execute(
            "UPDATE record_session SET post_error = '收尾清单无法读取或内容无效，请恢复清单后重试'
             WHERE id = ?1 AND split_manifest = ?2",
            params![id, manifest],
        ).map_err(db_err)?;
        Ok(())
    }

    /// 有收尾清单的非录制中会话须先按清单恢复。
    pub fn manifest_sessions(&self) -> Result<Vec<(String, String)>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, split_manifest FROM record_session
                  WHERE split_manifest IS NOT NULL AND split_manifest <> ''
                    AND status <> 'recording' AND status <> 'absorbed'",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    pub fn pending_finalize_groups(&self) -> Result<std::collections::HashSet<String>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT COALESCE(group_id, id) FROM record_session
             WHERE split_manifest IS NOT NULL AND split_manifest <> ''
               AND status <> 'absorbed'
             UNION SELECT group_id FROM source_pending",
            )
            .map_err(db_err)?;
        let rows = stmt.query_map([], |row| row.get(0)).map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// 给已经写入的会话补上片段归属（首片段收尾后才知道自己是 group 的起点）。
    pub fn set_session_group(
        &self,
        id: &str,
        group_id: &str,
        clip_index: i64,
        split_reason: Option<&str>,
    ) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        tx.execute(
            "UPDATE record_session
                SET group_id = ?2, clip_index = ?3, split_reason = ?4
              WHERE id = ?1",
            params![id, group_id, clip_index, split_reason],
        )
        .map_err(db_err)?;
        refresh_room_last_session_for_session(&tx, id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 计算某个录制分组的下一个递增片段号（避免 v2 画质升档叠加分段时撞号）。
    #[cfg(test)]
    pub fn next_group_clip_index(&self, group_id: &str) -> Result<i64, AppError> {
        self.lock()
            .query_row(
                "SELECT COALESCE(MAX(clip_index), -1) + 1
                   FROM record_session
                  WHERE (group_id = ?1 OR id = ?1) AND status <> 'absorbed'",
                params![group_id],
                |row| row.get(0),
            )
            .map_err(db_err)
    }

    /// 当分组内某段（例如 v2 升档前的旧会话）收尾产出多个分段时，
    /// 把其后已登记的同组成员（如升档后的新会话）clip_index 顺延，保持时间顺序且不撞号。
    pub fn shift_group_clip_indices_if_needed(
        &self,
        group_id: &str,
        base_clip_index: i64,
        extra: i64,
        exclude_ids: &[String],
    ) -> Result<(), AppError> {
        if extra <= 0 {
            return Ok(());
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let rows: Vec<(String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, clip_index FROM record_session
                      WHERE group_id = ?1 AND clip_index > ?2 AND status <> 'absorbed'
                      ORDER BY clip_index DESC",
                )
                .map_err(db_err)?;
            let mapped = stmt
                .query_map(params![group_id, base_clip_index], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(db_err)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let conflict = rows.iter().any(|(id, idx)| {
            !exclude_ids.iter().any(|ex| ex == id) && *idx <= base_clip_index.saturating_add(extra)
        });
        if conflict {
            for (id, idx) in rows {
                if exclude_ids.iter().any(|ex| ex == &id) {
                    continue;
                }
                tx.execute(
                    "UPDATE record_session SET clip_index = ?2
                      WHERE id = ?1 AND status <> 'absorbed'",
                    params![id, idx.saturating_add(extra)],
                )
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    /// 更新分段收尾后确定的单段实际画质标签（多段切档时不把末段档位套给前段）。
    pub fn set_session_quality_label(
        &self,
        id: &str,
        quality: Option<&str>,
    ) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        tx.execute(
            "UPDATE record_session SET quality = ?2 WHERE id = ?1",
            params![id, quality],
        )
        .map_err(db_err)?;
        refresh_room_last_session_for_session(&tx, id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 仅在会话仍处于 recording 时写入或清空实时探测的实际显示宽高，避免晚到结果覆盖终态。
    pub fn update_recording_video_size(
        &self,
        id: &str,
        size: Option<(u32, u32)>,
    ) -> Result<(), AppError> {
        let (video_width, video_height) = valid_dim_pair(size);
        self.lock()
            .execute(
                "UPDATE record_session
                    SET video_width = ?2, video_height = ?3
                  WHERE id = ?1 AND status = 'recording'",
                params![id, video_width, video_height],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 断流续录拿到不同实际档位时更新会话元数据。
    ///
    /// 只改画质单值与 history，不碰状态、时长、路径：录制仍在同一个会话里继续。
    #[cfg(test)]
    pub fn update_session_quality(
        &self,
        id: &str,
        quality: &str,
        line: &str,
        history: &[QualitySegment],
    ) -> Result<(), AppError> {
        self.update_session_quality_with_video_reset(id, quality, line, history, false)
    }

    pub fn update_session_quality_with_video_reset(
        &self,
        id: &str,
        quality: &str,
        line: &str,
        history: &[QualitySegment],
        clear_video_size: bool,
    ) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        tx.execute(
            "UPDATE record_session
                SET quality = ?2, line = ?3, quality_history = ?4,
                    video_width = CASE WHEN ?5 THEN NULL ELSE video_width END,
                    video_height = CASE WHEN ?5 THEN NULL ELSE video_height END
              WHERE id = ?1",
            params![
                id,
                quality,
                line,
                serde_json::to_string(history).unwrap_or_else(|_| "[]".into()),
                clear_video_size
            ],
        )
        .map_err(db_err)?;
        refresh_room_last_session_for_session(&tx, id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 手动转封装成功后把主文件切到派生文件，同时保留源封装母带。
    ///
    /// 只改后处理相关列，不动状态、时长和弹幕：转封装不改录制本身。
    // 后处理字段逐列更新；保持与 SQL 列一一对应。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn update_session_post_file(
        &self,
        id: &str,
        file_path: &str,
        file_size: i64,
        source_path: Option<&str>,
        post_mode: &str,
        post_state: &str,
        source_deleted: bool,
        post_error: Option<&str>,
    ) -> Result<(), AppError> {
        self.update_session_post_file_with_size(
            id,
            file_path,
            file_size,
            source_path,
            post_mode,
            post_state,
            source_deleted,
            post_error,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_session_post_file_with_size(
        &self,
        id: &str,
        file_path: &str,
        file_size: i64,
        source_path: Option<&str>,
        post_mode: &str,
        post_state: &str,
        source_deleted: bool,
        post_error: Option<&str>,
        video_size: Option<(u32, u32)>,
        replace_video_size: bool,
    ) -> Result<(), AppError> {
        let (video_width, video_height) = valid_dim_pair(video_size);
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        conn.execute(
            "UPDATE record_session SET
                    file_path = ?2, file_size = ?3, source_path = ?4,
                    post_mode = ?5, post_state = ?6, source_deleted = ?7, post_error = ?8,
                    video_width = CASE WHEN ?11 OR (?9 IS NOT NULL AND ?10 IS NOT NULL) THEN ?9 ELSE video_width END,
                    video_height = CASE WHEN ?11 OR (?9 IS NOT NULL AND ?10 IS NOT NULL) THEN ?10 ELSE video_height END
                  WHERE id = ?1",
            params![
                id,
                file_path,
                file_size,
                source_path,
                post_mode,
                post_state,
                source_deleted as i64,
                post_error,
                video_width,
                video_height,
                replace_video_size
            ],
        )
        .map_err(db_err)?;
        sync_media_files_on(&conn, id, Some(file_path), source_path, source_deleted)
            .map_err(db_err)?;
        refresh_room_last_session_for_session(&conn, id).map_err(db_err)?;
        conn.commit().map_err(db_err)
    }

    /// 容量预算包含受保护的整场录像。任一个片段待恢复或仍在处理，整组暂不参与淘汰。
    pub(crate) fn retention_rows(&self) -> Result<Vec<crate::retention::Entry>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(m.representative_id, COALESCE(r.group_id, r.id)),
                        SUM(MAX(0, COALESCE((SELECT SUM(size) FROM media_file
                              WHERE session_id = r.id AND state <> 'deleted'),
                            CASE WHEN r.file_path <> '' THEN r.file_size ELSE 0 END))
                            + COALESCE((SELECT SUM(size) FROM recording_recovery_copy
                                WHERE session_id = r.id), 0)
                            + COALESCE((SELECT COALESCE(raw_size, 0) + COALESCE(map_size, 0)
                                FROM chat_archive WHERE session_id = r.id), 0)) AS bytes,
                        MIN(CASE WHEN r.file_path <> '' THEN r.started_at END) AS first_started,
                        MAX(CASE WHEN r.status = 'recording'
                                   OR r.split_manifest IS NOT NULL
                                   OR EXISTS(SELECT 1 FROM source_pending p WHERE p.group_id=COALESCE(r.group_id,r.id))
                                   OR r.burn_state = 'running'
                                   OR r.burn_receipt IS NOT NULL
                                   OR EXISTS (SELECT 1 FROM post_output_receipt WHERE session_id = r.id)
                                   OR r.post_state IN ('recording','sealed','posting','validating','committing')
                                 THEN 1 ELSE 0 END)
                   FROM record_session r
                   LEFT JOIN source_delivery_member m ON m.absorbed_id = r.id
                  WHERE r.status <> 'absorbed' OR m.representative_id IS NOT NULL
                  GROUP BY COALESCE(m.group_id, r.group_id, r.id)
                  HAVING first_started IS NOT NULL OR bytes > 0",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                let started_at = row.get::<_, Option<i64>>(2)?;
                Ok(crate::retention::Entry {
                    id: row.get(0)?,
                    size: row.get(1)?,
                    started_at: started_at.unwrap_or_default(),
                    protected: started_at.is_none() || row.get::<_, bool>(3)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }
}

/// 任务中心与文件登记：与录制历史同库，但独立成表，删除录像不会连带删任务历史。
impl Db {
    /// 自动收尾的作业以采集会话为取消域。片段登记成功后才把已结束的任务和
    /// 事件归到实际片段。保留作业 ID 和全部时间戳，清单重复恢复时可安全重入。
    pub(crate) fn bind_split_post_task(
        &self,
        head: &str,
        index: usize,
        clip_id: &str,
    ) -> Result<(), AppError> {
        if index == 0 || head == clip_id {
            return Ok(());
        }
        let task_id = format!("auto:{head}:{index}");
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let bound = tx
            .execute(
                "UPDATE task_history SET session_id = ?3
             WHERE id = ?1 AND session_id = ?2 AND kind IN ('post','remux')
               AND state NOT IN ('running','queued')
               AND EXISTS (
                 SELECT 1 FROM record_session h JOIN record_session c ON c.room_id=h.room_id
                  WHERE h.id=?2 AND c.id=?3 AND COALESCE(h.group_id,h.id)=c.group_id
                    AND h.status <> 'absorbed' AND c.status <> 'absorbed'
               )",
                params![task_id, head, clip_id],
            )
            .map_err(db_err)?;
        if bound == 1 {
            tx.execute(
                "UPDATE task_event SET run_id = 'session:' || ?3
                 WHERE task_id = ?1 AND run_id = 'session:' || ?2",
                params![task_id, head, clip_id],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    /// 按当前分组读取重试确认所需的任务，使用与任务中心相同的同秒顺序。
    pub(crate) fn group_task_records(&self, group: &str) -> Result<Vec<TaskRecord>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, title, detail, state, percent, stage, message,
                    session_id, room_id, started_at, queued_at, started_running_at, finished_at
               FROM task_history
              WHERE session_id IN (SELECT id FROM record_session
                      WHERE COALESCE(group_id,id)=?1 AND status <> 'absorbed')
              ORDER BY started_at DESC, rowid DESC",
            )
            .map_err(db_err)?;
        let rows = stmt.query_map(params![group], map_task).map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    pub fn task_start(&self, task: &TaskRecord) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO task_history (
                    id, kind, title, detail, state, percent, stage, message,
                    session_id, room_id, started_at, queued_at, started_running_at, finished_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, NULL, NULL)
                 ON CONFLICT(id) DO UPDATE SET
                    kind = excluded.kind, title = excluded.title, detail = excluded.detail,
                    state = excluded.state, percent = excluded.percent, stage = excluded.stage,
                    message = excluded.message, session_id = excluded.session_id,
                    room_id = excluded.room_id, started_at = excluded.started_at,
                    queued_at = excluded.queued_at, started_running_at = NULL,
                    finished_at = NULL",
                params![
                    task.id,
                    task.kind,
                    task.title,
                    task.detail,
                    task.state,
                    task.percent,
                    task.stage,
                    task.message,
                    task.session_id,
                    task.room_id,
                    task.started_at,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 进度落库；queue→running 的边沿同时补 started_running_at（只写一次）。
    pub fn task_progress(
        &self,
        id: &str,
        percent: i64,
        stage: Option<&str>,
        state: &str,
        message: Option<&str>,
        at: i64,
    ) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE task_history SET state = ?2, percent = ?3, stage = ?4, message = ?5,
                    started_running_at = CASE
                        WHEN started_running_at IS NULL AND ?2 = 'running' AND ?4 <> 'queued'
                        THEN ?6 ELSE started_running_at END
                  WHERE id = ?1 AND state IN ('running', 'queued')",
                params![id, state, percent.clamp(0, 100), stage, message, at],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 老库第一次引入 FTS 时回填；用 app_setting 标记，避免每次启动重建。
    /// 触发器已经接管新事件，因此只需把历史行按 id 写进索引。
    fn ensure_task_event_fts(&self) -> Result<usize, AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let existing_objects: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                  WHERE (type = 'table' AND name = 'task_event_fts')
                     OR (type = 'trigger' AND tbl_name = 'task_event'
                         AND name IN ('task_event_fts_ai', 'task_event_fts_ad', 'task_event_fts_au'))",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        tx.execute_batch(TASK_EVENT_FTS_SCHEMA).map_err(db_err)?;
        // 即使旧库有回填标记，也要确认当前表能执行真正的 FTS 查询。
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_event_fts WHERE task_event_fts MATCH 'omnirec')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(db_err)?;
        let ready: Option<String> = tx
            .query_row(
                "SELECT value FROM app_setting WHERE key = 'db.task_event_fts_v1'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if existing_objects == 4 && ready.as_deref() == Some("1") {
            tx.commit().map_err(db_err)?;
            return Ok(0);
        }
        tx.execute("DELETE FROM task_event_fts", [])
            .map_err(db_err)?;
        let count = tx
            .execute(
                "INSERT INTO task_event_fts(rowid, body)
                 SELECT id, COALESCE(message, '') || ' ' || stage || ' ' || state || ' ' ||
                        kind || ' ' || task_id
                   FROM task_event",
                [],
            )
            .map_err(db_err)?;
        tx.execute(
            "INSERT INTO app_setting (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params!["db.task_event_fts_v1", "1", now_ts()],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(count)
    }

    fn disable_task_event_fts(conn: &mut Connection) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        // 旧库可能留下触发器；停用后增删改事件也能继续使用普通表。
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS task_event_fts_ai;
             DROP TRIGGER IF EXISTS task_event_fts_ad;
             DROP TRIGGER IF EXISTS task_event_fts_au;
             DELETE FROM app_setting WHERE key = 'db.task_event_fts_v1';",
        )?;
        tx.commit()
    }

    fn with_task_event_index<T>(
        &self,
        operation: impl Fn(&mut Connection, bool) -> rusqlite::Result<T>,
    ) -> Result<T, AppError> {
        let mut conn = self.lock();
        let ready = self.fts_ready.load(std::sync::atomic::Ordering::Relaxed);
        match operation(&mut conn, ready) {
            Err(err) if task_event_index_error(&err) => {
                // 索引与基础事件表分开保留。清除回填标记后，下次正常启动可从事件表重建。
                self.fts_ready
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(error = %err, "运行中的任务事件全文索引不可用，检索将回退 LIKE");
                if let Err(err) = Self::disable_task_event_fts(&mut conn) {
                    tracing::warn!(error = %err, "停用任务事件全文索引触发器失败");
                }
                operation(&mut conn, false).map_err(db_err)
            }
            result => result.map_err(db_err),
        }
    }

    /// 追加一条阶段事件。id 由 SQLite 自增，传入值会被忽略。
    pub fn task_event(&self, event: &omnirec_ipc::TaskEvent) -> Result<(), AppError> {
        self.with_task_event_index(|conn, _| {
            conn.execute(
                "INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    event.task_id,
                    event.run_id,
                    event.kind,
                    event.stage,
                    event.state,
                    event.percent.clamp(0, 100),
                    event.message,
                    event.at,
                ],
            )?;
            Ok(())
        })
    }

    /// 按稳定的会话与事件类型去重写入一条阶段事件；重复调用或恢复补发不会重复计数。
    pub fn task_event_once(&self, event: &omnirec_ipc::TaskEvent) -> Result<bool, AppError> {
        self.with_task_event_index(|conn, _| {
            let changed = conn.execute(
                "INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
                  WHERE NOT EXISTS (
                      SELECT 1 FROM task_event
                       WHERE task_id = ?1 AND kind = ?3 AND stage = ?4
                  )",
                params![
                    event.task_id,
                    event.run_id,
                    event.kind,
                    event.stage,
                    event.state,
                    event.percent.clamp(0, 100),
                    event.message,
                    event.at,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// 把 session id 或 group id 解析成同一场录制的所有片段 id。
    /// 任务中心懒加载时间线时用它把 session:group 展开成每个片段的
    /// session:id，否则分割录制的详情只能看到首片段事件。
    pub fn session_group_ids(&self, session_or_group_id: &str) -> Result<Vec<String>, AppError> {
        let conn = self.lock();
        // 调用方可能传 group id，也可能传组内某个片段 id；后者要先找到它
        // 所属的 group，否则只会返回该片段自己。
        let group_id: Option<String> = conn
            .query_row(
                "SELECT COALESCE(group_id, id) FROM record_session
                  WHERE id = ?1 AND status <> 'absorbed' LIMIT 1",
                [session_or_group_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let group_id = group_id.as_deref().unwrap_or(session_or_group_id);
        let mut stmt = conn
            .prepare(
                "SELECT id FROM record_session
                  WHERE (id = ?1 OR group_id = ?1) AND status <> 'absorbed'
                  ORDER BY started_at ASC, id ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([group_id], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(db_err)?);
        }
        Ok(ids)
    }

    /// 跨 Run 检索阶段事件。直接查 task_event，不依赖任务页当前加载的历史窗口。
    /// 通过 `session:<id>` 关联录像与房间，任务级事件没有房间信息时留空。
    pub fn task_event_search(
        &self,
        query: &str,
        only_failed: bool,
        platform: Option<&str>,
        limit: usize,
    ) -> Result<omnirec_ipc::TaskEventSearch, AppError> {
        let query = query.trim();
        // trigram 索引至少 3 个字符；短词与纯标点直接走 LIKE 和阶段/状态标签。
        let can_use_fts = query.chars().count() >= 3 && query.chars().any(char::is_alphanumeric);
        self.with_task_event_index(|conn, ready| {
            Self::query_task_events(
                conn,
                query,
                only_failed,
                platform,
                limit,
                ready && can_use_fts,
            )
        })
    }

    fn task_event_search_sql(
        query: &str,
        only_failed: bool,
        platform: Option<&str>,
        limit: usize,
        use_fts: bool,
    ) -> TaskEventSearchSql {
        let platform = platform.unwrap_or("").trim();
        let limit = limit.clamp(1, 50_000);
        let mut args: Vec<SqlValue> = Vec::new();
        let mut clauses: Vec<String> = Vec::new();
        // 界面显示的是「录制 / 封面 / Running」，数据库存的是 record/thumbnail/running。
        // 阶段/状态先按中英文标签映射回内部枚举，用 IN 走索引；消息等自由文本才进 FTS。
        if !query.is_empty() {
            let pattern_index = args.len() + 1;
            args.push(SqlValue::Text(like_pattern(query)));
            let mut matches = Vec::new();
            if use_fts {
                let fts_index = args.len() + 1;
                // 整体加引号做短语匹配；内部双引号按 FTS5 规则翻倍。
                args.push(SqlValue::Text(format!(
                    "\"{}\"",
                    query.replace('"', "\"\"")
                )));
                matches.push(format!(
                    "e.id IN (SELECT rowid FROM task_event_fts WHERE task_event_fts MATCH ?{fts_index})"
                ));
            } else {
                matches.push(format!(r"e.message LIKE ?{pattern_index} ESCAPE '\'"));
            }
            if let Some(clause) = enum_in_clause("e.stage", &crate::labels::matching_stages(query))
            {
                matches.push(clause);
            }
            if let Some(clause) = enum_in_clause("e.state", &crate::labels::matching_states(query))
            {
                matches.push(clause);
            }
            // 房间名改走 room 小表 + run_id/task_id 索引，避免 JOIN 后对事件表全表 LIKE。
            matches.push(format!(
                r"e.run_id IN (
                    SELECT 'session:' || s2.id FROM record_session s2
                      JOIN room r2 ON r2.id = s2.room_id
                     WHERE r2.host_name LIKE ?{pattern_index} ESCAPE '\'
                        OR r2.title LIKE ?{pattern_index} ESCAPE '\'
                  )"
            ));
            matches.push(format!(
                r"e.task_id IN (
                    SELECT th2.id FROM task_history th2
                      JOIN room r3 ON r3.id = th2.room_id
                     WHERE r3.host_name LIKE ?{pattern_index} ESCAPE '\'
                        OR r3.title LIKE ?{pattern_index} ESCAPE '\'
                  )"
            ));
            clauses.push(format!("({})", matches.join(" OR ")));
        }
        let absorbed_filter = "(e.run_id IS NULL OR e.run_id NOT IN (
                  SELECT 'session:' || sa.id FROM record_session sa
                   WHERE sa.status = 'absorbed'
              ))";
        if only_failed {
            clauses.push("e.state IN ('failed', 'interrupted', 'partial')".to_string());
        }
        // 平台为空时不需要外部 s/th/r 连接；吸收场次过滤保留 NULL run_id 历史事件。
        clauses.push(absorbed_filter.to_string());
        let base_filter = format!("WHERE {}", clauses.join("\n              AND "));
        let platform_index = if platform.is_empty() {
            None
        } else {
            let index = args.len() + 1;
            args.push(SqlValue::Text(platform.to_string()));
            Some(index)
        };
        // 空查询的命中按 (at, id) 倒序直接取最近 N 条。非仅失败查询强制走排序索引，
        // 避免先把全部平台匹配事件排序后再 LIMIT；仅失败空查询改由下方按状态索引
        // 分别取最近 N 条合并，稀疏失败或零命中平台时不再沿时间索引扫完整表。
        let ordered_scan = if query.is_empty() && !only_failed {
            " INDEXED BY idx_task_event_at_id"
        } else {
            ""
        };
        let limit_index = args.len() + 1;
        let (filter, count_sql) = match platform_index {
            None => (
                base_filter.clone(),
                // 未指定平台时计数无需外部元数据连接。
                format!("SELECT COUNT(*) FROM task_event e {base_filter}"),
            ),
            Some(index) => {
                let filter = format!(
                    "{base_filter}\n              AND (r.platform = ?{index} OR r.platform IS NULL)"
                );
                // 平台筛选等价于「总数 - 明确属于其它平台的会话事件 - 无会话且属于
                // 其它平台的任务事件」。先按小表物化平台集合，避免对每条事件做三路
                // 主键关联；房间缺失/平台 NULL 的事件始终保留。
                let count_sql = format!(
                    "WITH mismatch_session_runs(run_id) AS MATERIALIZED (
                       SELECT 'session:' || s.id FROM record_session s
                         JOIN room r ON r.id = s.room_id
                        WHERE r.platform IS NOT NULL AND r.platform <> ?{index}
                     ), all_session_runs(run_id) AS MATERIALIZED (
                       SELECT 'session:' || s.id FROM record_session s
                     ), mismatch_task_ids(task_id) AS MATERIALIZED (
                       SELECT th.id FROM task_history th
                         JOIN room r ON r.id = th.room_id
                        WHERE r.platform IS NOT NULL AND r.platform <> ?{index}
                     )
                     SELECT COUNT(*) FROM task_event e
                     {base_filter}
                       AND (e.run_id IS NULL OR e.run_id NOT IN (
                           SELECT run_id FROM mismatch_session_runs
                       ))
                       AND (
                           (e.run_id IS NOT NULL AND e.run_id IN (
                               SELECT run_id FROM all_session_runs
                           ))
                           OR e.task_id NOT IN (SELECT task_id FROM mismatch_task_ids)
                       )"
                );
                (filter, count_sql)
            }
        };
        let hits_sql = if query.is_empty() && only_failed {
            // 仅失败筛选严格包含 failed/interrupted/partial 三个状态。每个分支以
            // state 等值条件走 idx_task_event_state_at_id（state, at DESC, id DESC），
            // 在分支内应用吸收场次与平台过滤并直接产出完整命中列；UNION ALL 交给
            // SQLite 的 MERGE (UNION ALL) 按 (at, id) 有序归并，顶层 LIMIT 提前停止，
            // 不再需要外层临时排序或二次补齐元数据，稀疏/密集分布均无需新索引。
            let platform_clause = match platform_index {
                None => String::new(),
                Some(index) => {
                    format!("\n                AND (r.platform = ?{index} OR r.platform IS NULL)")
                }
            };
            let state_arm = |state: &str| {
                format!(
                    "{TASK_EVENT_HIT_SELECT}
                       FROM task_event e INDEXED BY idx_task_event_state_at_id
                       {TASK_EVENT_METADATA_JOINS}
                      WHERE e.state = '{state}'
                        AND {absorbed_filter}{platform_clause}"
                )
            };
            format!(
                "{}\n                       UNION ALL\n                       {}\n                       UNION ALL\n                       {}\n                  ORDER BY at DESC, id DESC\n                  LIMIT ?{limit_index}",
                state_arm("failed"),
                state_arm("interrupted"),
                state_arm("partial")
            )
        } else if platform_index.is_none() {
            // 先在事件表完成过滤/排序/LIMIT，再只为最终命中行补齐录像/任务/房间元数据。
            format!(
                "{TASK_EVENT_HIT_SELECT}
                   FROM (
                       SELECT e.id, e.task_id, e.run_id, e.kind, e.stage, e.state, e.percent, e.message, e.at
                         FROM task_event e{ordered_scan}
                         {base_filter}
                        ORDER BY e.at DESC, e.id DESC
                        LIMIT ?{limit_index}
                   ) e
                   {TASK_EVENT_METADATA_JOINS}
                  ORDER BY e.at DESC, e.id DESC"
            )
        } else {
            // 指定平台筛选依赖房间元数据；命中仍按 (at, id) 顺序扫描并提前 LIMIT。
            format!(
                "{TASK_EVENT_HIT_SELECT}
                   FROM task_event e{ordered_scan}
                   {TASK_EVENT_METADATA_JOINS}
                   {filter}
                  ORDER BY e.at DESC, e.id DESC
                  LIMIT ?{limit_index}"
            )
        };
        TaskEventSearchSql {
            count_sql,
            hits_sql,
            args,
            limit,
        }
    }

    fn query_task_events(
        conn: &Connection,
        query: &str,
        only_failed: bool,
        platform: Option<&str>,
        limit: usize,
        use_fts: bool,
    ) -> rusqlite::Result<omnirec_ipc::TaskEventSearch> {
        let built = Self::task_event_search_sql(query, only_failed, platform, limit, use_fts);
        let total: i64 = conn.query_row(
            &built.count_sql,
            rusqlite::params_from_iter(built.args.iter()),
            |row| row.get(0),
        )?;
        // COUNT 与命中 SQL 对同一过滤条件（三态、吸收、平台、文本与 NULL 归属）语义等价；
        // 总数为 0 时命中必为空，直接短路避免零命中平台/空结果再扫描并回填整段命中。
        // 此处仍在任务事件索引操作与 FTS/LIKE 降级路径内，异常时由外层正常切换 LIKE。
        if total == 0 {
            return Ok(omnirec_ipc::TaskEventSearch {
                total,
                hits: Vec::new(),
            });
        }
        let mut hit_args = built.args;
        hit_args.push(SqlValue::Integer(built.limit as i64));
        let mut stmt = conn.prepare(&built.hits_sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(hit_args.iter()),
            task_event_hit_from_row,
        )?;
        let hits = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(omnirec_ipc::TaskEventSearch { total, hits })
    }

    /// 一页事件：before 为 (at, id) 游标，只取更早的事件；返回是否还有更早页。
    pub fn task_event_page(
        &self,
        run_ids: &[String],
        before: Option<(i64, i64)>,
        limit: usize,
    ) -> Result<omnirec_ipc::TaskEventPage, AppError> {
        self.task_event_window(run_ids, before, None, limit)
    }

    /// 活动 Run 按追加 id 正向翻页，包含时钟回拨或延迟写入的事件。
    pub fn task_event_after(
        &self,
        run_ids: &[String],
        after_id: i64,
        limit: usize,
    ) -> Result<omnirec_ipc::TaskEventPage, AppError> {
        self.task_event_window(run_ids, None, Some(after_id), limit)
    }

    fn task_event_window(
        &self,
        run_ids: &[String],
        before: Option<(i64, i64)>,
        after_id: Option<i64>,
        limit: usize,
    ) -> Result<omnirec_ipc::TaskEventPage, AppError> {
        if run_ids.is_empty() {
            return Ok(omnirec_ipc::TaskEventPage {
                events: Vec::new(),
                has_more: false,
            });
        }
        let limit = limit.clamp(1, 1_000);
        let conn = self.lock();
        // SQLite 默认只有 999 个绑定变量；任务中心一次可能拿到上千条 Run，
        // 按 400 个一组查，避免 IN (...) 直接报 "too many SQL variables"。
        let mut events = Vec::new();
        for chunk in run_ids.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut where_sql = format!("run_id IN ({placeholders})");
            let mut values: Vec<SqlValue> =
                chunk.iter().map(|id| SqlValue::Text(id.clone())).collect();
            if let Some((at, id)) = before {
                where_sql.push_str(" AND (at < ? OR (at = ? AND id < ?))");
                values.push(SqlValue::Integer(at));
                values.push(SqlValue::Integer(at));
                values.push(SqlValue::Integer(id));
            }
            let order = if let Some(id) = after_id {
                where_sql.push_str(" AND id > ?");
                values.push(SqlValue::Integer(id));
                "id ASC"
            } else {
                "at DESC, id DESC"
            };
            let sql = format!(
                "SELECT id, task_id, run_id, kind, stage, state, percent, message, at
                   FROM task_event WHERE {where_sql}
                  ORDER BY {order} LIMIT ?"
            );
            values.push(SqlValue::Integer(limit as i64 + 1));
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(values), |row| {
                    Ok(omnirec_ipc::TaskEvent {
                        id: row.get(0)?,
                        task_id: row.get(1)?,
                        run_id: row.get(2)?,
                        kind: row.get(3)?,
                        stage: row.get(4)?,
                        state: row.get(5)?,
                        percent: row.get(6)?,
                        message: row.get(7)?,
                        at: row.get(8)?,
                    })
                })
                .map_err(db_err)?;
            for row in rows {
                events.push(row.map_err(db_err)?);
            }
        }
        if after_id.is_some() {
            events.sort_by_key(|event| event.id);
        } else {
            events.sort_by_key(|event| std::cmp::Reverse((event.at, event.id)));
        }
        let has_more = events.len() > limit;
        events.truncate(limit);
        if after_id.is_none() {
            events.reverse();
        }
        Ok(omnirec_ipc::TaskEventPage { events, has_more })
    }

    pub fn task_finish(
        &self,
        id: &str,
        state: &str,
        message: Option<&str>,
        finished_at: i64,
        final_percent: Option<i64>,
    ) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE task_history SET
                    state = ?2,
                    percent = CASE WHEN ?2 = 'done' THEN 100 ELSE COALESCE(?5, percent) END,
                    stage = CASE WHEN ?2 = 'done' THEN 'done' ELSE stage END,
                    message = ?3, finished_at = ?4
                  WHERE id = ?1",
                params![id, state, message, finished_at, final_percent],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 合并成功：同一事务把任务历史归属和该任务已有事件迁到合并产物 session，
    /// 最终事件直接写在合并结果的时间线上；其它任务（失败/取消/旧无关联）不碰。
    pub fn task_finish_merge(
        &self,
        id: &str,
        merged_session_id: &str,
        message: Option<&str>,
        finished_at: i64,
        final_event: Option<&omnirec_ipc::TaskEvent>,
    ) -> Result<(), AppError> {
        let run_id = format!("session:{merged_session_id}");
        self.with_task_event_index(|conn, _| {
            let tx = conn.transaction()?;
            let updated = tx.execute(
                "UPDATE task_history SET session_id = ?2, state = 'done', percent = 100,
                    stage = 'done', message = ?3, finished_at = ?4
                  WHERE id = ?1 AND kind = 'merge'",
                params![id, merged_session_id, message, finished_at],
            )?;
            if updated != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            tx.execute(
                "UPDATE task_event SET run_id = ?2 WHERE task_id = ?1",
                params![id, run_id],
            )?;
            if let Some(event) = final_event {
                tx.execute(
                    "INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        id,
                        run_id.as_str(),
                        event.kind,
                        event.stage,
                        event.state,
                        event.percent.clamp(0, 100),
                        event.message,
                        event.at,
                    ],
                )?;
            }
            tx.commit()
        })
    }

    /// 清理任务中心的历史数据：先按时间淘汰，再压到条数上限。
    ///
    /// 运行中/排队中的任务永远保留；`keep_recent` 保证长期不录制时最近
    /// 几百条记录不会因为一刀切的时间线而全部消失。事件不设独立时间策略，
    /// 只跟随已保留的任务，另外再加一道总条数上限，防止单任务事件异常膨胀。
    pub fn prune_task_data(
        &self,
        cutoff: i64,
        keep_recent: usize,
        max_history: usize,
        max_events: usize,
    ) -> Result<PrunedTaskData, AppError> {
        self.with_task_event_index(|conn, _| {
            Self::prune_task_data_in(conn, cutoff, keep_recent, max_history, max_events)
        })
    }

    fn prune_task_data_in(
        conn: &mut Connection,
        cutoff: i64,
        keep_recent: usize,
        max_history: usize,
        max_events: usize,
    ) -> rusqlite::Result<PrunedTaskData> {
        let tx = conn.transaction()?;
        let keep_recent = keep_recent.max(1) as i64;
        let max_history = max_history.max(1) as i64;
        let max_events = max_events.max(1) as i64;
        let mut pruned = PrunedTaskData::default();

        pruned.history += tx.execute(
            "DELETE FROM task_history
                  WHERE state NOT IN ('running', 'queued')
                    AND COALESCE(finished_at, started_at) < ?1
                    AND id NOT IN (
                        SELECT id FROM task_history
                         WHERE state NOT IN ('running', 'queued')
                         ORDER BY COALESCE(finished_at, started_at) DESC, id DESC
                         LIMIT ?2
                    )",
            params![cutoff, keep_recent],
        )?;
        pruned.history += tx.execute(
            "DELETE FROM task_history
                  WHERE state NOT IN ('running', 'queued')
                    AND id NOT IN (
                        SELECT id FROM task_history
                         WHERE state NOT IN ('running', 'queued')
                         ORDER BY COALESCE(finished_at, started_at) DESC, id DESC
                         LIMIT ?1
                    )",
            params![max_history],
        )?;
        pruned.events += tx.execute(
            // phase:* 是 Run 的阶段事件（缩略图、收尾等），按设计只挂在
            // run_id 上、不写 task_history；不能当成孤儿事件删掉，否则每次
            // 收尾都会把刚写入的时间线清空。真正孤儿的 phase 事件由下面的
            // 时间窗口兜底。录制和收尾提示按会话保留，已删会话的过期提示同样回收。
            "DELETE FROM task_event
                  WHERE task_id NOT IN (SELECT id FROM task_history)
                    AND task_id NOT LIKE 'phase:%'
                    AND task_id NOT LIKE 'record:notice:%'
                    AND task_id NOT LIKE 'finalize:notice:%'",
            [],
        )?;
        pruned.events += tx.execute(
            // 早于 cutoff 的事件若属于仍保留在 task_history 的任务（含 keep_recent
            // 刻意保留的 500 条历史任务），必须保留其时间线；只清理真正孤立的旧事件。
            "DELETE FROM task_event
                  WHERE at < ?1
                    AND NOT ((task_id LIKE 'finalize:notice:%' OR task_id LIKE 'record:notice:%')
                        AND run_id LIKE 'session:%' AND EXISTS (
                        SELECT 1 FROM record_session s
                         WHERE s.id = substr(task_event.run_id, 9)
                    ))
                    AND NOT EXISTS (
                        SELECT 1 FROM task_history h WHERE h.id = task_event.task_id
                    )",
            params![cutoff],
        )?;
        pruned.events += tx.execute(
            "DELETE FROM task_event
                  WHERE id NOT IN (
                      SELECT id FROM task_event ORDER BY at DESC, id DESC LIMIT ?1
                  )",
            params![max_events],
        )?;
        tx.commit()?;
        Ok(pruned)
    }

    /// 任务中心分页 + 近 24 小时失败/中断候选：普通分页保持原有限制，
    /// 额外候选按时间窗与状态过滤后合并到独立列表，不拉取全库历史。
    pub(crate) fn task_center_page_with_attention(
        &self,
        history: usize,
        active_ids: &[&str],
        since: i64,
    ) -> Result<TaskCenterPage, AppError> {
        let conn = self.lock();
        let active =
            serde_json::to_string(active_ids).map_err(|e| AppError::Internal(e.to_string()))?;
        let limit = history as i64 + 1;
        let sessions: Vec<RecordSession> = conn
            .prepare(&format!(
                "WITH groups AS (
                SELECT COALESCE(group_id,id) AS gid, MAX(COALESCE(ended_at,started_at)) AS ended,
                       MAX(status='recording' OR id IN (SELECT value FROM json_each(?1))) AS active
                FROM record_session WHERE status <> 'absorbed' GROUP BY COALESCE(group_id,id)
             ), activity AS (
                SELECT COALESCE(s.group_id,s.id) AS gid, MAX(t.finished_at) AS latest
                FROM task_history t JOIN record_session s ON s.id=t.session_id
                WHERE t.state NOT IN ('running','queued') AND s.status <> 'absorbed'
                GROUP BY COALESCE(s.group_id,s.id)
             ), page AS (
                SELECT g.gid FROM groups g LEFT JOIN activity a ON g.gid=a.gid WHERE NOT g.active
                ORDER BY MAX(g.ended, COALESCE(a.latest,g.ended)) DESC, g.gid LIMIT ?2
             )
             {SESSION_SELECT} WHERE status <> 'absorbed' AND COALESCE(group_id,id) IN
                (SELECT gid FROM page UNION ALL SELECT gid FROM groups WHERE active)
             ORDER BY started_at DESC, id DESC"
            ))
            .map_err(db_err)?
            .query_map(params![active, limit], map_session)
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?;
        let ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
        let ids = serde_json::to_string(&ids).map_err(|e| AppError::Internal(e.to_string()))?;
        let tasks: Vec<TaskRecord> = conn.prepare(
            "WITH standalone AS (
                SELECT t.id FROM task_history t WHERE t.state NOT IN ('running','queued')
                AND NOT EXISTS (SELECT 1 FROM record_session s WHERE s.id=t.session_id)
                ORDER BY COALESCE(t.finished_at,t.started_at) DESC, t.id LIMIT ?2
            )
            SELECT id, kind, title, detail, state, percent, stage, message,
                   session_id, room_id, started_at, queued_at, started_running_at, finished_at
            FROM task_history WHERE state NOT IN ('running','queued') AND
                (session_id IN (SELECT value FROM json_each(?1)) OR id IN (SELECT id FROM standalone))
            ORDER BY started_at DESC, rowid DESC"
        ).map_err(db_err)?.query_map(params![ids,limit], map_task).map_err(db_err)?
            .collect::<Result<_,_>>().map_err(db_err)?;
        let normal_gids: Vec<String> = sessions
            .iter()
            .map(|session| {
                session
                    .group_id
                    .clone()
                    .unwrap_or_else(|| session.id.clone())
            })
            .collect();
        let normal_gids =
            serde_json::to_string(&normal_gids).map_err(|e| AppError::Internal(e.to_string()))?;
        let attention_sessions: Vec<RecordSession> = conn
            .prepare(&format!(
                "WITH recent_task_groups AS (
                            SELECT DISTINCT COALESCE(s.group_id,s.id) AS gid
                            FROM task_history t JOIN record_session s ON s.id=t.session_id
                            WHERE t.state IN ('failed','interrupted')
                              AND COALESCE(t.finished_at,t.started_at) >= ?2
                              AND s.status <> 'absorbed'
                         ), recent_session_groups AS (
                            SELECT DISTINCT COALESCE(group_id,id) AS gid
                            FROM record_session
                            WHERE status <> 'absorbed' AND (
                                ((status = 'failed'
                                  OR (status = 'aborted' AND COALESCE(reason,'') <> 'app_exit'))
                                 AND COALESCE(ended_at,started_at) >= ?2)
                                OR (post_state = 'failed' AND file_size > 0
                                    AND COALESCE(reason,'') <> 'empty'
                                    AND COALESCE(ended_at,started_at) >= ?2)
                                OR (burn_state = 'failed'
                                    AND COALESCE(ended_at,started_at) >= ?2)
                                OR (split_manifest IS NOT NULL AND split_manifest <> ''
                                    AND COALESCE(ended_at,started_at) >= ?2)
                            )
                         ), attention_groups AS (
                            SELECT gid FROM recent_task_groups
                            UNION SELECT gid FROM recent_session_groups
                         )
                         {SESSION_SELECT}
                         WHERE status <> 'absorbed'
                           AND COALESCE(group_id,id) IN (SELECT gid FROM attention_groups)
                           AND COALESCE(group_id,id) NOT IN (SELECT value FROM json_each(?1))
                         ORDER BY started_at DESC, id DESC"
            ))
            .map_err(db_err)?
            .query_map(params![normal_gids, since], map_session)
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?;
        let attention_ids: Vec<_> = attention_sessions.iter().map(|s| s.id.as_str()).collect();
        let attention_ids =
            serde_json::to_string(&attention_ids).map_err(|e| AppError::Internal(e.to_string()))?;
        let normal_task_ids: Vec<_> = tasks.iter().map(|t| t.id.as_str()).collect();
        let normal_task_ids = serde_json::to_string(&normal_task_ids)
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let attention_tasks: Vec<TaskRecord> = conn
                    .prepare(
                        "SELECT id, kind, title, detail, state, percent, stage, message,
                               session_id, room_id, started_at, queued_at, started_running_at, finished_at
                        FROM task_history
                        WHERE state NOT IN ('running','queued')
                          AND (
                            session_id IN (SELECT value FROM json_each(?1))
                            OR (
                                state IN ('failed','interrupted')
                                AND COALESCE(finished_at, started_at) >= ?2
                                AND NOT EXISTS (
                                    SELECT 1 FROM record_session s WHERE s.id = task_history.session_id
                                )
                            )
                          )
                          AND id NOT IN (SELECT value FROM json_each(?3))
                        ORDER BY started_at DESC, rowid DESC",
                    )
                    .map_err(db_err)?
                    .query_map(params![attention_ids, since, normal_task_ids], map_task)
                    .map_err(db_err)?
                    .collect::<Result<_, _>>()
                    .map_err(db_err)?;
        // 重试中断时 session 仍保留旧结果。只为本页候选组核对登记，不逐片读盘。
        let interrupted: std::collections::HashSet<_> = tasks
            .iter()
            .chain(&attention_tasks)
            .filter(|task| {
                task.state == "interrupted" && matches!(task.kind.as_str(), "post" | "remux")
            })
            .filter_map(|task| task.session_id.as_deref())
            .collect();
        let stopped: std::collections::HashSet<_> = sessions
            .iter()
            .chain(&attention_sessions)
            .filter(|s| {
                s.post_state == "cancelled"
                    || interrupted.contains(s.id.as_str())
                    || (s.reason.as_deref() == Some("empty") && s.group_id.is_some())
            })
            .map(|s| s.group_id.as_deref().unwrap_or(&s.id))
            .collect();
        let registered_stopped_groups = if stopped.is_empty() {
            Default::default()
        } else {
            let groups =
                serde_json::to_string(&stopped).map_err(|e| AppError::Internal(e.to_string()))?;
            conn.prepare(
                "SELECT g.value FROM json_each(?1) g
                 WHERE NOT EXISTS (SELECT 1 FROM source_pending WHERE group_id=g.value)
                   AND NOT EXISTS (
                     SELECT 1 FROM record_session s
                     WHERE COALESCE(s.group_id,s.id)=g.value AND s.status <> 'absorbed'
                       AND (s.ended_at IS NULL OR COALESCE(s.split_manifest,'') <> ''
                            OR EXISTS (SELECT 1 FROM post_output_receipt WHERE session_id=s.id)
                            OR NOT (
                              (s.status='failed' AND COALESCE(s.reason,'')='empty' AND s.file_size=0)
                              OR (s.status='finished' AND s.post_state IN ('done','cancelled','failed')
                                  AND EXISTS (
                                    SELECT 1 FROM media_file m
                                    WHERE m.session_id=s.id AND m.role='main' AND m.state='present'
                                      AND m.deleted_at IS NULL AND m.path=s.file_path
                                      AND m.size=s.file_size AND m.size>0
                                  ))
                            )))",
            )
            .map_err(db_err)?
            .query_map([groups], |row| row.get(0))
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?
        };
        Ok(TaskCenterPage {
            sessions,
            tasks,
            attention_sessions,
            attention_tasks,
            registered_stopped_groups,
        })
    }

    #[cfg(test)]
    pub fn task_history(&self, limit: usize) -> Result<Vec<TaskRecord>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, title, detail, state, percent, stage, message,
                        session_id, room_id, started_at, queued_at, started_running_at,
                        finished_at
                   FROM task_history WHERE state NOT IN ('running', 'queued')
                   ORDER BY started_at DESC, rowid DESC LIMIT ?1",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![limit.clamp(1, 2_000) as i64], map_task)
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// 启动时把上次没来得及收尾的任务标成 interrupted；它们不会再继续跑。
    ///
    /// 排队中的任务也必须一起处理：它们已经不可能被本轮进程执行，但留在
    /// queued 会被 `task_history` 的过滤条件排除，Run 会被误判为「完成」。
    pub fn mark_tasks_interrupted(&self) -> Result<usize, AppError> {
        let changed = self
            .lock()
            .execute(
                "UPDATE task_history SET state = 'interrupted',
                    message = COALESCE(message, '应用上次退出时任务未完成'),
                    finished_at = ?1
                  WHERE state IN ('running', 'queued')",
                params![now_ts()],
            )
            .map_err(db_err)?;
        Ok(changed)
    }

    pub fn media_files(&self, session_id: &str) -> Result<Vec<MediaFile>, AppError> {
        let mut files = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT session_id, path, role, size, format, state, created_at, deleted_at
                       FROM media_file WHERE session_id = ?1
                      ORDER BY CASE role WHEN 'main' THEN 0 WHEN 'source' THEN 1 WHEN 'burn' THEN 2 ELSE 3 END,
                               created_at ASC, path ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![session_id], |row| {
                    Ok(MediaFile {
                        session_id: row.get(0)?,
                        path: row.get(1)?,
                        role: row.get(2)?,
                        size: row.get(3)?,
                        format: row.get(4)?,
                        state: row.get(5)?,
                        exists: false,
                        created_at: row.get(6)?,
                        deleted_at: row.get(7)?,
                    })
                })
                .map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        for file in &mut files {
            file.exists = Path::new(&file.path).is_absolute() && Path::new(&file.path).is_file();
            if file.state != "deleted" {
                file.state = if file.exists {
                    "present".to_string()
                } else {
                    "missing".to_string()
                };
            }
        }
        Ok(files)
    }

    pub(crate) fn register_recovery_copy(
        &self,
        session_id: &str,
        path: &Path,
        size: u64,
        sha256: &str,
    ) -> Result<(), AppError> {
        let size = i64::try_from(size)
            .map_err(|err| AppError::Internal(format!("恢复副本大小无法登记：{err}")))?;
        self.lock()
            .execute(
                "INSERT INTO recording_recovery_copy (session_id, path, size, sha256)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id, path) DO NOTHING",
                params![session_id, path.to_string_lossy(), size, sha256],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn recovery_copies(
        &self,
        session_id: &str,
    ) -> Result<Vec<(std::path::PathBuf, i64, String)>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT path, size, sha256 FROM recording_recovery_copy WHERE session_id=?1")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([session_id], |row| {
                Ok((
                    std::path::PathBuf::from(row.get::<_, String>(0)?),
                    row.get(1)?,
                    row.get(2)?,
                ))
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    fn media_paths(conn: &Connection) -> Result<Vec<Option<String>>, AppError> {
        let mut q = conn.prepare("SELECT file_path FROM record_session UNION SELECT source_path FROM record_session
                UNION SELECT danmaku_path FROM record_session UNION SELECT split_manifest FROM record_session
                UNION SELECT burn_path FROM record_session
                UNION SELECT path FROM media_file UNION SELECT path FROM recording_recovery_copy
                UNION SELECT raw_path FROM chat_archive UNION SELECT map_path FROM chat_archive").map_err(db_err)?;
        let rows = q
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
    }

    pub fn cache_overlaps_media(&self, cache: &Path, media: &Path) -> Result<bool, AppError> {
        if crate::paths::overlap(cache, media) {
            return Ok(true);
        }
        let conn = self.lock();
        let mut roots = conn
            .prepare("SELECT path FROM media_root_history")
            .map_err(db_err)?;
        for row in roots
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(db_err)?
        {
            if crate::paths::overlap(cache, Path::new(&row.map_err(db_err)?)) {
                return Ok(true);
            }
        }
        let cache_key = crate::paths::path_key(cache);
        Ok(Self::media_paths(&conn)?
            .iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .any(|p| crate::paths::path_key(Path::new(p)).starts_with(&cache_key)))
    }

    /// 收集所有已登记的媒体根目录与录像/弹幕/烧录/恢复文件路径，供卸载清理做路径重叠保护。
    /// 任一非空路径不是绝对路径时返回 `Ok(None)`（保守中止清理，避免误删历史相对路径录像）。
    pub fn protected_media_paths(
        &self,
        extra_media_root: &Path,
    ) -> Result<Option<Vec<std::path::PathBuf>>, AppError> {
        let mut out = Vec::new();
        if !extra_media_root.as_os_str().is_empty() {
            if !extra_media_root.is_absolute() {
                return Ok(None);
            }
            out.push(extra_media_root.to_path_buf());
        }
        let conn = self.lock();
        if let Some(root) = conn
            .query_row(
                "SELECT value FROM app_setting WHERE key = 'media.root'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_err)?
            .filter(|v| !v.is_empty())
        {
            let p = std::path::PathBuf::from(root);
            if !p.is_absolute() {
                return Ok(None);
            }
            out.push(p);
        }
        {
            let mut roots = conn
                .prepare("SELECT path FROM media_root_history")
                .map_err(db_err)?;
            for row in roots
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?
            {
                let value = row.map_err(db_err)?;
                if value.is_empty() {
                    continue;
                }
                let p = std::path::PathBuf::from(value);
                if !p.is_absolute() {
                    return Ok(None);
                }
                out.push(p);
            }
        }
        for value in Self::media_paths(&conn)?.into_iter().flatten() {
            if value.is_empty() {
                continue;
            }
            let p = std::path::PathBuf::from(value);
            if !p.is_absolute() {
                return Ok(None);
            }
            out.push(p);
        }
        Ok(Some(out))
    }

    /// 卸载清理数据目录前调用：把 WAL 刷回并切为 DELETE 模式，随后置为只读，
    /// 防止后台轮询或退出收尾在已清理目录重新创建 `omnirec.db-wal` / `-shm`。
    pub fn freeze_for_uninstall(&self) {
        let conn = self.lock();
        let _ = conn.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE; PRAGMA query_only = ON;",
        );
    }

    /// Locate legacy relative media paths under the selected library. Only adopt a
    /// unique existing file; unresolved rows can be retried when the user selects its volume.
    pub fn locate_legacy_media(
        &self,
        root: &Path,
        previous_root: Option<&Path>,
    ) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        Self::locate_legacy_paths_on(&tx, root, previous_root)?;
        tx.commit().map_err(db_err)
    }

    fn locate_legacy_paths_on(
        tx: &rusqlite::Transaction<'_>,
        root: &Path,
        previous_root: Option<&Path>,
    ) -> Result<(), AppError> {
        if !root.is_absolute() {
            return Ok(());
        }
        let paths = Self::media_paths(tx)?;
        for old in paths.into_iter().flatten() {
            let rel = Path::new(&old);
            if old.is_empty()
                || rel.components().any(|c| {
                    !matches!(
                        c,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
            {
                continue;
            }
            let mut candidates = vec![root.join(rel)];
            for prefix in [
                previous_root.filter(|p| p.is_relative()),
                previous_root.and_then(Path::file_name).map(Path::new),
                root.file_name().map(Path::new),
            ]
            .into_iter()
            .flatten()
            {
                if let Ok(tail) = rel.strip_prefix(prefix) {
                    candidates.push(root.join(tail));
                }
            }
            // Keep the directory entry itself (including symlinks) as the deletion target.
            candidates.retain(|p| p.is_file());
            candidates.sort();
            candidates.dedup();
            let [located] = candidates.as_slice() else {
                continue;
            };
            Self::replace_media_path(tx, &old, located)?;
        }
        Ok(())
    }

    fn replace_media_path(
        tx: &rusqlite::Transaction<'_>,
        old: &str,
        located: &Path,
    ) -> Result<(), AppError> {
        let new = located.to_string_lossy();
        for column in [
            "file_path",
            "source_path",
            "danmaku_path",
            "split_manifest",
            "burn_path",
        ] {
            tx.execute(
                &format!("UPDATE record_session SET {column}=?1 WHERE {column}=?2"),
                params![new, old],
            )
            .map_err(db_err)?;
        }
        for column in ["raw_path", "map_path"] {
            tx.execute(
                &format!("UPDATE chat_archive SET {column}=?1 WHERE {column}=?2"),
                params![new, old],
            )
            .map_err(db_err)?;
        }
        tx.execute("DELETE FROM media_file AS old WHERE path=?1 AND EXISTS
                (SELECT 1 FROM media_file current WHERE current.session_id=old.session_id AND current.path=?2)",params![old,new]).map_err(db_err)?;
        tx.execute(
            "UPDATE media_file SET path=?1 WHERE path=?2",
            params![new, old],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM recording_recovery_copy AS old WHERE path=?1 AND EXISTS
              (SELECT 1 FROM recording_recovery_copy current
               WHERE current.session_id=old.session_id AND current.path=?2)",
            params![old, new],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE recording_recovery_copy SET path=?1 WHERE path=?2",
            params![new, old],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// 老库回填：之前只记了 file_path/source_path，启动时补进登记表。
    pub fn backfill_media_files(&self) -> Result<usize, AppError> {
        let mut guard = self.lock();
        let conn = guard.transaction().map_err(db_err)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, file_path, source_path, source_deleted FROM record_session
                  WHERE ((file_path IS NOT NULL AND file_path <> '')
                     OR (source_path IS NOT NULL AND source_path <> '')) AND NOT EXISTS
                       (SELECT 1 FROM media_file WHERE session_id=record_session.id)",
            )
            .map_err(db_err)?;
        let rows: Vec<(String, Option<String>, Option<String>, i64)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(db_err)?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        let mut count = 0;
        for (id, main, source, deleted) in rows {
            sync_media_files_on(&conn, &id, main.as_deref(), source.as_deref(), deleted != 0)
                .map_err(db_err)?;
            count += 1;
        }
        conn.commit().map_err(db_err)?;
        Ok(count)
    }

    /// 早期分割录制只在后续片段写 group_id，首片段为空。任务中心用
    /// COALESCE(group_id, id) 已经能正确分组，但补上首片段自身 id 后，
    /// 所有按 group_id 精确查询的路径也能覆盖旧数据。
    ///
    /// 只处理「已有片段明确指向它」的行，不猜测哪些 session 属于同一场。
    /// 一次收集被片段引用的首段，再按主键更新，避免无分段的历史记录两两扫描。
    pub fn backfill_session_groups(&self) -> Result<usize, AppError> {
        self.lock()
            .execute(
                "UPDATE record_session
                    SET group_id = id
                  WHERE group_id IS NULL
                    AND id IN (
                        SELECT group_id FROM record_session
                         WHERE group_id IS NOT NULL AND group_id <> id
                    )",
                [],
            )
            .map_err(db_err)
    }

    /// 某场次待恢复的分割清单：片段 id 或同组任意片段上的清单都算。
    pub fn split_manifest_for(&self, session_id: &str) -> Result<Option<String>, AppError> {
        Ok(self.split_manifest_owner(session_id)?.map(|(_, path)| path))
    }

    /// 任务中心批量读取收尾清单，避免每个 Run 各跑一次 `split_manifest_for`。
    /// 同一组只保留一个非空清单；真正的恢复入口仍按组解析。
    pub fn split_manifest_groups(&self) -> Result<HashMap<String, String>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(group_id,id), MAX(split_manifest)
                   FROM record_session
                  WHERE split_manifest IS NOT NULL AND split_manifest <> ''
                    AND status <> 'absorbed'
                  GROUP BY COALESCE(group_id,id)",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        rows.collect::<Result<HashMap<_, _>, _>>().map_err(db_err)
    }

    pub fn split_manifest_owner(
        &self,
        session_id: &str,
    ) -> Result<Option<(String, String)>, AppError> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, split_manifest FROM record_session
              WHERE split_manifest IS NOT NULL AND split_manifest <> ''
                AND status <> 'absorbed'
                AND (id = ?1 OR COALESCE(group_id, id) = COALESCE(
                    (SELECT COALESCE(group_id, id) FROM record_session
                      WHERE id = ?1 AND status <> 'absorbed'), ?1))
              ORDER BY (id = ?1) DESC, started_at ASC, id LIMIT 1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_err)
    }
}

fn map_task(row: &Row<'_>) -> rusqlite::Result<TaskRecord> {
    Ok(TaskRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        title: row.get(2)?,
        detail: row.get(3)?,
        state: row.get(4)?,
        percent: row.get(5)?,
        stage: row.get(6)?,
        message: row.get(7)?,
        session_id: row.get(8)?,
        room_id: row.get(9)?,
        started_at: row.get(10)?,
        queued_at: row.get(11)?,
        started_running_at: row.get(12)?,
        finished_at: row.get(13)?,
    })
}

fn file_format(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn upsert_media_file(
    conn: &Connection,
    session_id: &str,
    path: &str,
    role: &str,
    state: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let size = std::fs::metadata(path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    let format = file_format(path);
    let deleted_at = (state == "deleted").then_some(now);
    conn.execute(
        "INSERT INTO media_file (session_id, path, role, size, format, state, created_at, deleted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(session_id, path) DO UPDATE SET
            role = excluded.role,
            size = CASE WHEN excluded.size > 0 THEN excluded.size ELSE media_file.size END,
            format = COALESCE(excluded.format, media_file.format),
            state = CASE
                WHEN excluded.state = 'deleted' OR media_file.state = 'deleted' THEN 'deleted'
                ELSE 'present'
            END,
            deleted_at = CASE
                WHEN excluded.state = 'deleted' THEN excluded.deleted_at
                WHEN media_file.state = 'deleted' THEN media_file.deleted_at
                ELSE NULL
            END",
        params![session_id, path, role, size, format, state, now, deleted_at],
    )?;
    Ok(())
}

fn sync_media_files_on(
    conn: &Connection,
    session_id: &str,
    main: Option<&str>,
    source: Option<&str>,
    source_deleted: bool,
) -> rusqlite::Result<()> {
    let now = now_ts();
    // 旧主文件可能已经变成源封装：先降级，随后 source upsert 会把它提回 source。
    if let Some(main) = main.filter(|path| !path.is_empty()) {
        conn.execute(
            "UPDATE media_file SET role = 'derived'
              WHERE session_id = ?1 AND role = 'main' AND path <> ?2",
            params![session_id, main],
        )?;
        upsert_media_file(conn, session_id, main, "main", "present", now)?;
    }
    if let Some(source) = source.filter(|path| !path.is_empty() && Some(*path) != main) {
        let state = if source_deleted { "deleted" } else { "present" };
        upsert_media_file(conn, session_id, source, "source", state, now)?;
    }
    Ok(())
}

/// 平台账号凭据（v1 单账号，account_id 预留给多账号）。
///
/// cookie 是明文：桌面端单用户，加密方案（Keychain / DPAPI）见 credential.rs 顶部说明。
#[derive(Debug, Clone)]
pub struct CredentialRow {
    pub platform: String,
    pub account_id: String,
    pub cookie: String,
    pub uid: String,
    pub account_name: String,
    pub avatar: Option<String>,
    pub status: String,
    pub updated_at: i64,
}

pub(crate) struct SoopVaultSnapshot {
    pub pending: Vec<String>,
    pub login: Option<String>,
    pub rooms: Vec<String>,
}

impl Db {
    pub fn credentials(&self) -> Result<Vec<CredentialRow>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT platform, account_id, cookie, uid, account_name, avatar, status, updated_at
                   FROM credential ORDER BY platform ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(CredentialRow {
                    platform: row.get(0)?,
                    account_id: row.get(1)?,
                    cookie: row.get(2)?,
                    uid: row.get(3)?,
                    account_name: row.get(4)?,
                    avatar: row.get(5)?,
                    status: row.get(6)?,
                    updated_at: row.get(7)?,
                })
            })
            .map_err(db_err)?;
        let rows: Vec<CredentialRow> = rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?;
        drop(stmt);
        let mut out = Vec::with_capacity(rows.len());
        for mut row in rows {
            match self.secret.open(&row.cookie) {
                Some(plain) => row.cookie = plain,
                None => {
                    tracing::warn!(platform = %row.platform, "凭据解密失败，已跳过（需要重新登录）");
                    continue;
                }
            }
            out.push(row);
        }
        Ok(out)
    }

    /// 把历史明文 Cookie 就地改成密文；返回改动了多少行。
    ///
    /// 只在启动时跑一次，幂等：已经带 enc:v1: 前缀的行会被跳过。
    pub fn reseal_credentials(&self) -> Result<usize, AppError> {
        let raw: Vec<(String, String)> = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare("SELECT platform, cookie FROM credential")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let mut changed = 0;
        for (platform, cookie) in raw {
            if crate::secret::Secret::is_sealed(&cookie) {
                continue;
            }
            let sealed = self.secret.seal(&cookie)?;
            self.lock()
                .execute(
                    "UPDATE credential SET cookie = ?1 WHERE platform = ?2",
                    params![sealed, platform],
                )
                .map_err(db_err)?;
            changed += 1;
        }
        if changed > 0 {
            tracing::info!(count = changed, "已把历史明文 Cookie 加密");
        }
        Ok(changed)
    }

    pub fn save_credential(&self, row: &CredentialRow) -> Result<(), AppError> {
        self.write_credential(&self.lock(), row)
    }

    fn write_credential(&self, conn: &Connection, row: &CredentialRow) -> Result<(), AppError> {
        let sealed = self.secret.seal(&row.cookie)?;
        conn.execute(
                "INSERT INTO credential (platform, account_id, cookie, uid, account_name, avatar, status, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (platform) DO UPDATE SET
                    account_id = excluded.account_id,
                    cookie = excluded.cookie,
                    uid = excluded.uid,
                    account_name = excluded.account_name,
                    avatar = excluded.avatar,
                    status = excluded.status,
                    updated_at = excluded.updated_at",
                params![
                    row.platform,
                    row.account_id,
                    sealed,
                    row.uid,
                    row.account_name,
                    row.avatar,
                    row.status,
                    row.updated_at,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 只更新账号展示信息与状态，不碰 cookie。
    ///
    /// 复验结果可能来自旧 cookie：用户在这期间重新登录/替换了 cookie 时，
    /// 不能再把整行写回去，否则新 cookie 会被旧值覆盖。
    pub fn update_credential_profile(
        &self,
        platform: &str,
        status: &str,
        account_name: &str,
        avatar: Option<&str>,
        updated_at: i64,
    ) -> Result<bool, AppError> {
        let changed = self
            .lock()
            .execute(
                "UPDATE credential SET status = ?2, account_name = ?3, avatar = ?4, updated_at = ?5
                  WHERE platform = ?1",
                params![platform, status, account_name, avatar, updated_at],
            )
            .map_err(db_err)?;
        Ok(changed > 0)
    }

    /// 调用方在凭据写锁内确认代次。只暂停注入，保留原登录时间、资料和续期凭证。
    pub(crate) fn suspend_credential(&self, platform: &str) -> Result<bool, AppError> {
        self.lock()
            .execute(
                "UPDATE credential SET status = 'suspended' WHERE platform = ?1 AND status = 'ok'",
                [platform],
            )
            .map(|n| n == 1)
            .map_err(db_err)
    }

    pub(crate) fn soop_vault_track(&self, reference: &str, profile: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO soop_vault_intent(reference,profile) VALUES (?1,?2)
            ON CONFLICT(reference) DO NOTHING",
                params![reference, profile],
            )
            .map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn soop_vault_done(&self, reference: &str, profile: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "DELETE FROM soop_vault_intent WHERE reference=?1 AND profile=?2",
                params![reference, profile],
            )
            .map_err(db_err)?;
        Ok(())
    }
    // Only SOOP's own sealed cell is needed. Never treat decryption failure as "no account".
    pub(crate) fn soop_vault_snapshot(&self, profile: &str) -> Result<SoopVaultSnapshot, AppError> {
        let conn = self.lock();
        let pending = conn
            .prepare("SELECT reference FROM soop_vault_intent WHERE profile=?1")
            .map_err(db_err)?
            .query_map([profile], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(db_err)?;
        if pending.is_empty() {
            return Ok(SoopVaultSnapshot {
                pending,
                login: None,
                rooms: Vec::new(),
            });
        }
        let sealed = conn
            .query_row(
                "SELECT cookie FROM credential WHERE platform='soop'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(db_err)?;
        let login = sealed
            .map(|s| {
                self.secret
                    .open(&s)
                    .ok_or_else(|| AppError::Internal("SOOP 凭据无法核对".into()))
            })
            .transpose()?;
        let rooms = conn
            .prepare("SELECT value FROM app_setting WHERE key GLOB 'soop.room.*' AND value<>''")
            .map_err(db_err)?
            .query_map([], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(db_err)?;
        Ok(SoopVaultSnapshot {
            pending,
            login,
            rooms,
        })
    }

    // Make a change of identity and the suspension of remembered room grants atomic.
    // Already rejected passwords stay locked. Never rewrite another platform's settings.
    fn suspend_soop_rooms(conn: &Connection, next_uid: &str) -> Result<(), AppError> {
        conn.execute(
            "UPDATE app_setting SET value = '?' || value, updated_at = ?1
             WHERE key GLOB 'soop.room.*' AND length(value) = 36
             AND COALESCE((SELECT uid FROM credential WHERE platform = 'soop'), '') <> ?2",
            params![now_ts(), next_uid],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn delete_credential(&self, platform: &str) -> Result<(), AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        if platform == "soop" {
            Self::suspend_soop_rooms(&tx, "")?;
        }
        tx.execute(
            "DELETE FROM credential WHERE platform = ?1",
            params![platform],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM credential_refresh WHERE platform = ?1",
            params![platform],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM credential_secret WHERE platform = ?1",
            params![platform],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 读取平台长期凭证（LTP0 / 设备号）；解密失败时当作没有，避免拿坏值去换票。
    pub fn credential_secret(
        &self,
        platform: &str,
    ) -> Result<Option<CredentialSecretRow>, AppError> {
        let raw = self
            .lock()
            .query_row(
                "SELECT platform, refresh_token, device_id, updated_at
                   FROM credential_secret WHERE platform = ?1",
                params![platform],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?;
        let Some((platform, refresh_token, device_id, updated_at)) = raw else {
            return Ok(None);
        };
        let refresh_token = match self.secret.open(&refresh_token) {
            Some(plain) => plain,
            None => {
                tracing::warn!(platform = %platform, "长期凭证解密失败，已跳过");
                return Ok(None);
            }
        };
        let device_id = if device_id.is_empty() {
            String::new()
        } else {
            match self.secret.open(&device_id) {
                Some(plain) => plain,
                None => {
                    tracing::warn!(platform = %platform, "设备号解密失败，已忽略");
                    String::new()
                }
            }
        };
        Ok(Some(CredentialSecretRow {
            platform,
            refresh_token,
            device_id,
            updated_at,
        }))
    }

    #[cfg(test)]
    pub fn save_credential_secret(&self, row: &CredentialSecretRow) -> Result<(), AppError> {
        self.write_secret(&self.lock(), row)
    }

    pub(crate) fn save_login(
        &self,
        row: &CredentialRow,
        secret: Option<&CredentialSecretRow>,
    ) -> Result<(), AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        if row.platform == "soop" {
            Self::suspend_soop_rooms(&tx, &row.uid)?;
        }
        self.write_credential(&tx, row)?;
        if let Some(secret) = secret {
            self.write_secret(&tx, secret)?;
        } else {
            tx.execute(
                "DELETE FROM credential_secret WHERE platform=?1",
                [&row.platform],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    fn write_secret(&self, conn: &Connection, row: &CredentialSecretRow) -> Result<(), AppError> {
        let seal = |value: &str| -> Result<String, AppError> {
            if value.is_empty() {
                Ok(String::new())
            } else {
                self.secret.seal(value)
            }
        };
        let refresh_token = seal(&row.refresh_token)?;
        let device_id = seal(&row.device_id)?;
        conn.execute(
            "INSERT INTO credential_secret (platform, refresh_token, device_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (platform) DO UPDATE SET
                    refresh_token = excluded.refresh_token,
                    device_id = excluded.device_id,
                    updated_at = excluded.updated_at",
            params![row.platform, refresh_token, device_id, row.updated_at],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// 最近一次续期检查结果；没有记录时返回 None（前端按 never 展示）。
    pub fn credential_refresh(
        &self,
        platform: &str,
    ) -> Result<Option<CredentialRefreshRow>, AppError> {
        self.lock()
            .query_row(
                "SELECT platform, checked_at, outcome, message, key_stale, last_refreshed_at
                   FROM credential_refresh WHERE platform = ?1",
                params![platform],
                |row| {
                    Ok(CredentialRefreshRow {
                        platform: row.get(0)?,
                        checked_at: row.get(1)?,
                        outcome: row.get(2)?,
                        message: row.get(3)?,
                        key_stale: row.get(4)?,
                        last_refreshed_at: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    /// 写入检查结果。last_refreshed_at 只在真正轮换时前进，普通检查不会把它清零。
    pub fn save_credential_refresh(&self, row: &CredentialRefreshRow) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO credential_refresh
                    (platform, checked_at, outcome, message, key_stale, last_refreshed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (platform) DO UPDATE SET
                    checked_at = excluded.checked_at,
                    outcome = excluded.outcome,
                    message = excluded.message,
                    key_stale = excluded.key_stale,
                    last_refreshed_at = CASE
                        WHEN excluded.last_refreshed_at > 0 THEN excluded.last_refreshed_at
                        ELSE credential_refresh.last_refreshed_at
                    END",
                params![
                    row.platform,
                    row.checked_at,
                    row.outcome,
                    row.message,
                    row.key_stale as i64,
                    row.last_refreshed_at,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn clear_credential_refresh(&self, platform: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "DELETE FROM credential_refresh WHERE platform = ?1",
                params![platform],
            )
            .map_err(db_err)?;
        Ok(())
    }
}

/// 平台长期凭证（目前只有斗鱼的 LTP0 与设备号）；字段在库里都是密文。
#[derive(Debug, Clone)]
pub struct CredentialSecretRow {
    pub platform: String,
    pub refresh_token: String,
    pub device_id: String,
    pub updated_at: i64,
}

/// Cookie 续期的检查结果（只用于持久化，不直接进 IPC）。
#[derive(Debug, Clone)]
pub struct CredentialRefreshRow {
    pub platform: String,
    pub checked_at: i64,
    pub outcome: String,
    pub message: Option<String>,
    pub key_stale: bool,
    pub last_refreshed_at: i64,
}

/// 轻量迁移：老库缺弹幕列时补上。
///
/// 不用 migration 框架——目前只有两张表，直接按 PRAGMA 检查足够，
/// 失败时保留旧数据比重建表更安全。
fn migrate(conn: &Connection) -> Result<(), AppError> {
    let tx = conn.unchecked_transaction().map_err(db_err)?;
    migrate_in(&tx)?;
    tx.commit().map_err(db_err)
}

/// 迁移主体，由 `migrate` 包在同一个事务里保证中途失败原子回滚。
fn migrate_in(conn: &Connection) -> Result<(), AppError> {
    // 一次性迁移标记独立于用户设置，不随设置导入或重置。
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS db_migration (
            key TEXT PRIMARY KEY,
            applied_at INTEGER NOT NULL
        );",
    )
    .map_err(db_err)?;
    let mut stmt = conn
        .prepare("PRAGMA table_info(record_session)")
        .map_err(db_err)?;
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_err)?
        .filter_map(Result::ok)
        .collect();
    if !columns.iter().any(|name| name == "danmaku_path") {
        conn.execute(
            "ALTER TABLE record_session ADD COLUMN danmaku_path TEXT",
            [],
        )
        .map_err(db_err)?;
        tracing::info!(column = "record_session.danmaku_path", "数据库迁移：新增列");
    }
    for (name, ddl) in [
        (
            "file_path",
            "ALTER TABLE record_session ADD COLUMN file_path TEXT",
        ),
        (
            "group_id",
            "ALTER TABLE record_session ADD COLUMN group_id TEXT",
        ),
        (
            "clip_index",
            "ALTER TABLE record_session ADD COLUMN clip_index INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "split_reason",
            "ALTER TABLE record_session ADD COLUMN split_reason TEXT",
        ),
        (
            "auto_ass",
            "ALTER TABLE record_session ADD COLUMN auto_ass INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "split_manifest",
            "ALTER TABLE record_session ADD COLUMN split_manifest TEXT",
        ),
        (
            "source_path",
            "ALTER TABLE record_session ADD COLUMN source_path TEXT",
        ),
        (
            "post_mode",
            "ALTER TABLE record_session ADD COLUMN post_mode TEXT NOT NULL DEFAULT 'source'",
        ),
        (
            "post_state",
            "ALTER TABLE record_session ADD COLUMN post_state TEXT NOT NULL DEFAULT 'done'",
        ),
        (
            "source_deleted",
            "ALTER TABLE record_session ADD COLUMN source_deleted INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "post_error",
            "ALTER TABLE record_session ADD COLUMN post_error TEXT",
        ),
        (
            "quality_history",
            "ALTER TABLE record_session ADD COLUMN quality_history TEXT",
        ),
        (
            "burn_options",
            "ALTER TABLE record_session ADD COLUMN burn_options TEXT",
        ),
        (
            "burn_task_id",
            "ALTER TABLE record_session ADD COLUMN burn_task_id TEXT",
        ),
        (
            "burn_receipt",
            "ALTER TABLE record_session ADD COLUMN burn_receipt TEXT",
        ),
        (
            "burn_path",
            "ALTER TABLE record_session ADD COLUMN burn_path TEXT",
        ),
        (
            "burn_state",
            "ALTER TABLE record_session ADD COLUMN burn_state TEXT NOT NULL DEFAULT 'none'",
        ),
        (
            "burn_error",
            "ALTER TABLE record_session ADD COLUMN burn_error TEXT",
        ),
        (
            "capture_closed_at",
            "ALTER TABLE record_session ADD COLUMN capture_closed_at INTEGER",
        ),
        (
            "video_width",
            "ALTER TABLE record_session ADD COLUMN video_width INTEGER",
        ),
        (
            "video_height",
            "ALTER TABLE record_session ADD COLUMN video_height INTEGER",
        ),
        (
            "output_mixed_dimensions",
            "ALTER TABLE record_session ADD COLUMN output_mixed_dimensions INTEGER",
        ),
    ] {
        if !columns.iter().any(|column| column == name) {
            conn.execute(ddl, []).map_err(db_err)?;
            tracing::info!(column = name, "数据库迁移：新增列");
        }
    }
    if !columns.iter().any(|name| name == "danmaku_count") {
        conn.execute(
            "ALTER TABLE record_session ADD COLUMN danmaku_count INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(db_err)?;
        tracing::info!(
            column = "record_session.danmaku_count",
            "数据库迁移：新增列"
        );
    }

    let mut stmt = conn
        .prepare("PRAGMA table_info(task_history)")
        .map_err(db_err)?;
    let task_columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_err)?
        .filter_map(Result::ok)
        .collect();
    for (name, ddl) in [
        (
            "queued_at",
            "ALTER TABLE task_history ADD COLUMN queued_at INTEGER",
        ),
        (
            "started_running_at",
            "ALTER TABLE task_history ADD COLUMN started_running_at INTEGER",
        ),
    ] {
        if !task_columns.iter().any(|column| column == name) {
            conn.execute(ddl, []).map_err(db_err)?;
            tracing::info!(column = name, "数据库迁移：新增列");
        }
    }

    let mut stmt = conn.prepare("PRAGMA table_info(room)").map_err(db_err)?;
    let room_columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_err)?
        .filter_map(Result::ok)
        .collect();
    if !room_columns.iter().any(|name| name == "soop_start_source") {
        conn.execute_batch("ALTER TABLE room ADD COLUMN soop_start_source TEXT;")
            .map_err(db_err)?;
    }
    if !room_columns.iter().any(|name| name == "record_line") {
        conn.execute("ALTER TABLE room ADD COLUMN record_line TEXT", [])
            .map_err(db_err)?;
        tracing::info!(column = "room.record_line", "数据库迁移：新增列");
    }
    if !room_columns.iter().any(|name| name == "monitor_paused") {
        conn.execute(
            "ALTER TABLE room ADD COLUMN monitor_paused INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(db_err)?;
        tracing::info!(column = "room.monitor_paused", "数据库迁移：新增列");
    }
    if !room_columns.iter().any(|name| name == "removed_at") {
        conn.execute("ALTER TABLE room ADD COLUMN removed_at INTEGER", [])
            .map_err(db_err)?;
        tracing::info!(column = "room.removed_at", "数据库迁移：新增列");
    }
    if !room_columns.iter().any(|name| name == "platform_uid") {
        conn.execute("ALTER TABLE room ADD COLUMN platform_uid TEXT", [])
            .map_err(db_err)?;
        tracing::info!(column = "room.platform_uid", "数据库迁移：新增列");
    }
    if !room_columns.iter().any(|name| name == "batch_follow") {
        conn.execute(
            "ALTER TABLE room ADD COLUMN batch_follow INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(db_err)?;
        tracing::info!(column = "room.batch_follow", "数据库迁移：新增列");
    }
    if !room_columns.iter().any(|name| name == "internal_room_id") {
        conn.execute("ALTER TABLE room ADD COLUMN internal_room_id TEXT", [])
            .map_err(db_err)?;
        tracing::info!(column = "room.internal_room_id", "数据库迁移：新增列");
    }
    if !room_columns.iter().any(|name| name == "online_written_at") {
        conn.execute("ALTER TABLE room ADD COLUMN online_written_at INTEGER", [])
            .map_err(db_err)?;
        // 老库原先共用 last_checked_at：升级时用它初始化人数节流基准，避免突然放开节流。
        if room_columns.iter().any(|name| name == "online")
            && room_columns.iter().any(|name| name == "last_checked_at")
        {
            conn.execute(
                "UPDATE room SET online_written_at = last_checked_at
                  WHERE online IS NOT NULL AND last_checked_at IS NOT NULL",
                [],
            )
            .map_err(db_err)?;
        }
        tracing::info!(column = "room.online_written_at", "数据库迁移：新增列");
    }
    let mut backfill_last_session = false;
    for (name, ddl) in [
        (
            "last_session_id",
            "ALTER TABLE room ADD COLUMN last_session_id TEXT",
        ),
        (
            "last_session_started_at",
            "ALTER TABLE room ADD COLUMN last_session_started_at INTEGER",
        ),
        (
            "last_session_duration_ms",
            "ALTER TABLE room ADD COLUMN last_session_duration_ms INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "last_session_status",
            "ALTER TABLE room ADD COLUMN last_session_status TEXT",
        ),
        (
            "last_session_reason",
            "ALTER TABLE room ADD COLUMN last_session_reason TEXT",
        ),
        (
            "last_session_file_size",
            "ALTER TABLE room ADD COLUMN last_session_file_size INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "last_session_quality",
            "ALTER TABLE room ADD COLUMN last_session_quality TEXT",
        ),
        (
            "note",
            "ALTER TABLE room ADD COLUMN note TEXT NOT NULL DEFAULT ''",
        ),
        (
            "tags",
            "ALTER TABLE room ADD COLUMN tags TEXT NOT NULL DEFAULT ''",
        ),
        (
            "title_include",
            "ALTER TABLE room ADD COLUMN title_include TEXT",
        ),
        (
            "title_exclude",
            "ALTER TABLE room ADD COLUMN title_exclude TEXT",
        ),
        (
            "split_max_duration_sec",
            "ALTER TABLE room ADD COLUMN split_max_duration_sec INTEGER",
        ),
        (
            "split_max_size_mb",
            "ALTER TABLE room ADD COLUMN split_max_size_mb INTEGER",
        ),
        (
            "notify_live",
            "ALTER TABLE room ADD COLUMN notify_live INTEGER",
        ),
        (
            "notify_error",
            "ALTER TABLE room ADD COLUMN notify_error INTEGER",
        ),
    ] {
        if !room_columns.iter().any(|column| column == name) {
            conn.execute(ddl, []).map_err(db_err)?;
            backfill_last_session = true;
            tracing::info!(column = name, "数据库迁移：新增列");
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_record_session_room_group
         ON record_session (room_id, COALESCE(group_id, id));",
    )
    .map_err(db_err)?;
    // 老库首次升级时按真实录制组回填摘要；独立标记保证之后启动不再全表重算。
    let migration_done = if backfill_last_session {
        false
    } else {
        conn.query_row(
            "SELECT 1 FROM db_migration WHERE key = ?1",
            [ROOM_LAST_SESSION_MIGRATION_KEY],
            |_| Ok(()),
        )
        .optional()
        .map_err(db_err)?
        .is_some()
    };
    if !migration_done {
        let rebuilt = rebuild_all_room_last_sessions(conn).map_err(db_err)?;
        conn.execute(
            "INSERT INTO db_migration (key, applied_at) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET applied_at = excluded.applied_at",
            params![ROOM_LAST_SESSION_MIGRATION_KEY, now_ts()],
        )
        .map_err(db_err)?;
        tracing::info!(rooms = rebuilt, "数据库迁移：回填 room 最近录制摘要");
    }
    Ok(())
}

/// 把用户输入转成 LIKE 模式，转义 `%`、`_` 和反斜杠本身。
fn like_pattern(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 2);
    out.push('%');
    for ch in query.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("\\%"),
            '_' => out.push_str("\\_"),
            other => out.push(other),
        }
    }
    out.push('%');
    out
}

/// 生成 `column IN ('a','b')` 片段；阶段/状态来自静态表，值里只需处理单引号。
fn enum_in_clause(column: &str, values: &[&str]) -> Option<String> {
    if values.is_empty() {
        return None;
    }
    let list = values
        .iter()
        .map(|value| format!("'{}'", value.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!("{column} IN ({list})"))
}

fn task_event_index_error(err: &rusqlite::Error) -> bool {
    let (code, message) = match err {
        rusqlite::Error::SqliteFailure(code, message) => (code, message.as_deref().unwrap_or("")),
        rusqlite::Error::SqlInputError { error, msg, .. } => (error, msg.as_str()),
        _ => return false,
    };
    if code.extended_code == rusqlite::ffi::SQLITE_CORRUPT_VTAB {
        return true;
    }
    // SQLite 对缺表、同名非 FTS 表等故障返回普通 SQLITE_ERROR。只匹配该索引
    // 的诊断，避免把基础事件表缺失、数据库锁或磁盘错误当成索引降级。
    if code.extended_code != rusqlite::ffi::SQLITE_ERROR {
        return false;
    }
    if let Some(table) = message.strip_prefix("no such table: ") {
        let table = table.strip_prefix("main.").unwrap_or(table);
        return table == "task_event_fts" || table.starts_with("task_event_fts_");
    }
    matches!(
        message,
        "no such column: task_event_fts"
            | "table task_event_fts has no column named body"
            | "no such module: fts5"
    )
}

fn db_err(err: rusqlite::Error) -> AppError {
    AppError::Db(err.to_string())
}

const ROOM_LAST_SESSION_MIGRATION_KEY: &str = "room_last_session_group_v1";

/// 最近一场按首片时间排序，避免旧场延迟登记的尾片或用户生成的合并副本抢占摘要。
/// 以最新有文件的片段定位；仅有异常记录时仍保留其 id，以便显示异常。
fn refresh_room_last_session(conn: &Connection, room_id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "WITH chosen AS (
            SELECT COALESCE(group_id, id) AS group_key
              FROM record_session
             WHERE room_id = ?1 AND reason IS NOT 'merge' AND status <> 'absorbed'
             GROUP BY COALESCE(group_id, id)
             ORDER BY MIN(started_at) DESC, MIN(rowid) DESC LIMIT 1
        ), members AS (
            SELECT rowid AS rid, id, started_at, status, reason, file_path, file_size, duration_ms, quality
              FROM record_session
             WHERE room_id = ?1 AND reason IS NOT 'merge' AND status <> 'absorbed'
               AND COALESCE(group_id, id) = (SELECT group_key FROM chosen)
        ), summary AS (
            SELECT MIN(started_at) AS start, SUM(MAX(0, duration_ms)) AS duration,
                   SUM(MAX(0, file_size)) AS bytes FROM members
        ), representative AS (
            SELECT status, reason FROM members
             ORDER BY CASE status WHEN 'recording' THEN 0 WHEN 'finished' THEN 2 ELSE 1 END,
                      started_at DESC, rid DESC LIMIT 1
        )
        UPDATE room SET (
            last_session_id, last_session_started_at, last_session_duration_ms,
            last_session_status, last_session_reason, last_session_file_size, last_session_quality
        ) = (
            SELECT (SELECT id FROM members
                     ORDER BY NULLIF(TRIM(file_path), '') IS NULL, started_at DESC, rid DESC LIMIT 1),
                   start, COALESCE(duration, 0), status, reason, COALESCE(bytes, 0),
                   (SELECT quality FROM members WHERE NULLIF(TRIM(quality), '') IS NOT NULL
                     ORDER BY started_at DESC, rid DESC LIMIT 1)
            FROM summary LEFT JOIN representative ON 1
        ) WHERE id = ?1",
    )?.execute([room_id])?;
    Ok(())
}

/// 按会话 id 找到所属房间并刷新摘要；会话不存在时保持无操作。
fn refresh_room_last_session_for_session(
    conn: &Connection,
    session_id: &str,
) -> rusqlite::Result<()> {
    let room_id: Option<String> = conn
        .query_row(
            "SELECT room_id FROM record_session WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(room_id) = room_id {
        refresh_room_last_session(conn, &room_id)?;
    }
    Ok(())
}

fn rebuild_all_room_last_sessions(conn: &Connection) -> rusqlite::Result<usize> {
    let room_ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM room")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let rebuilt = room_ids.len();
    for room_id in room_ids {
        refresh_room_last_session(conn, &room_id)?;
    }
    Ok(rebuilt)
}

pub fn now_ts() -> i64 {
    crate::clock::now_secs()
}

/// `touch_room_throttled` 的详细结果：人数是否实际写入、是否相对库中旧值变化。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RoomTouchOutcome {
    pub online_written: bool,
    pub online_changed: bool,
}

/// 仅剥离平台在档位名后追加的容器/编码尾缀（如「 · FLV · H.264」「 · HLS」），
/// 用于判断多段是否同档，避免仅因协议或编码尾缀不同误判为混合规格。
const QUALITY_SUFFIXES: &[&str] = &[
    "FLV",
    "HTTP-FLV",
    "HLS",
    "TS",
    "FMP4",
    "MP4",
    "MKV",
    "M3U8",
    "HLS/TS",
    "HLS/FMP4",
    "MPEG-TS",
    "MPEGTS",
    "H264",
    "H.264",
    "AVC",
    "H265",
    "H.265",
    "HEVC",
    "AV1",
    "VP9",
    "AAC",
    "未知编码",
    "UNKNOWN CODEC",
];

pub(crate) fn quality_tier_key(quality: Option<&str>) -> &str {
    let mut current = quality.unwrap_or_default().trim();
    while !current.is_empty() {
        let (head, tail) = current.rsplit_once('·').unwrap_or(("", current));
        let suffix = tail.trim();
        if !suffix.is_empty()
            && !QUALITY_SUFFIXES
                .iter()
                .any(|known| suffix.eq_ignore_ascii_case(known))
        {
            break;
        }
        current = head.trim_end();
    }
    current
}

/// 按半开区间 `[started_at, ended_at)` 从整场画质变更史筛出当前片段相关条目。
/// `ended_at` 为 None 表示仍在录制，保留起点之后的全部变更；时钟回拨等导致空集时按原逻辑回退全史。
pub(crate) fn clip_quality_segments(
    history: &[QualitySegment],
    started_at: i64,
    ended_at: Option<i64>,
) -> Vec<&QualitySegment> {
    if history.is_empty() {
        return Vec::new();
    }
    let window_end = ended_at.map(|end| end.max(started_at));
    let initial = history
        .iter()
        .filter(|seg| seg.at <= started_at)
        .max_by_key(|seg| seg.at);
    let mut relevant = Vec::new();
    if let Some(seg) = initial {
        relevant.push(seg);
    }
    for seg in history {
        let in_window = seg.at > started_at && window_end.is_none_or(|end| seg.at < end);
        if in_window {
            relevant.push(seg);
        }
    }
    if relevant.is_empty() {
        relevant.extend(history.iter());
    }
    relevant
}

/// 0 和「最高可用」只表示请求模式。虎牙等平台也有大于 40000 的实际档位。
pub(crate) fn trusted_quality_qn(qn: u32) -> Option<u32> {
    (!matches!(qn, 0 | crate::settings::RECORD_QN_HIGHEST)).then_some(qn)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QualityTier {
    Unnumbered,
    Known(u32),
    Mixed,
}

/// 片段内和跨片段都先检查所有可信编号。缺编号的记录只能凭基础档名匹配，
/// 允许匹配同一编号改名前后的任一名称。
fn common_quality_tier<'a>(
    mut entries: impl Iterator<Item = (QualityTier, &'a str)> + Clone,
) -> QualityTier {
    use QualityTier::{Known, Mixed, Unnumbered};
    let mut known = Unnumbered;
    let mut fallback_name = None;
    for (tier, name) in entries.clone() {
        match tier {
            Mixed => return Mixed,
            Known(_) if known != Unnumbered && known != tier => return Mixed,
            Known(_) => known = tier,
            Unnumbered => {
                let key = quality_tier_key(Some(name));
                if fallback_name.is_some_and(|old| old != key) {
                    return Mixed;
                }
                fallback_name = Some(key);
            }
        }
    }
    if let (Known(_), Some(key)) = (known, fallback_name) {
        if !entries.any(|(tier, name)| tier == known && quality_tier_key(Some(name)) == key) {
            return Mixed;
        }
    }
    known
}

pub(crate) fn clip_quality_tier(segments: &[&QualitySegment]) -> QualityTier {
    common_quality_tier(segments.iter().map(|seg| {
        let tier = trusted_quality_qn(seg.qn).map_or(QualityTier::Unnumbered, QualityTier::Known);
        (tier, seg.quality.as_str())
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QualitySpecIdentity {
    tier: QualityTier,
    label: String,
    video_width: Option<u32>,
    video_height: Option<u32>,
}

/// 单片段的规格身份：有可信 qn 时优先 qn，同时保留展示档位供部分缺 qn 的组对照。
pub(crate) fn clip_quality_identity(
    started_at: i64,
    ended_at: Option<i64>,
    quality: Option<&str>,
    history: &[QualitySegment],
    video_width: Option<u32>,
    video_height: Option<u32>,
) -> QualitySpecIdentity {
    let tier = clip_quality_tier(&clip_quality_segments(history, started_at, ended_at));
    let (video_width, video_height) = match (video_width, video_height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => (Some(width), Some(height)),
        _ => (None, None),
    };
    QualitySpecIdentity {
        tier,
        label: quality.unwrap_or_default().to_owned(),
        video_width,
        video_height,
    }
}

/// 组内规格是否混合。全段可用 qn 时只比 qn 与实测尺寸；部分缺 qn 时缺省片段回退展示档位，
/// 且其档位须与至少一个已带 qn 的片段一致，避免仅因历史格式不同误报。
pub(crate) fn quality_specs_mixed(identities: &[QualitySpecIdentity]) -> bool {
    let Some(first) = identities.first() else {
        return false;
    };
    if identities.len() == 1 {
        // 单文件内部发生档位变化也不等同于多段规格不一致，分辨率仍按该片段照常展示。
        return false;
    }
    if identities.iter().skip(1).any(|identity| {
        identity.video_width != first.video_width || identity.video_height != first.video_height
    }) {
        return true;
    }
    common_quality_tier(
        identities
            .iter()
            .map(|spec| (spec.tier, spec.label.as_str())),
    ) == QualityTier::Mixed
}

struct QualitySpecsMixedAgg;

#[cfg(test)]
thread_local! {
    static QUALITY_SPEC_AGG_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_quality_spec_agg_steps() {
    QUALITY_SPEC_AGG_STEPS.with(|steps| steps.set(0));
}

#[cfg(test)]
fn quality_spec_agg_steps() -> usize {
    QUALITY_SPEC_AGG_STEPS.with(|steps| steps.get())
}

impl Aggregate<Vec<QualitySpecIdentity>, i64> for QualitySpecsMixedAgg {
    fn init(&self, _ctx: &mut Context<'_>) -> rusqlite::Result<Vec<QualitySpecIdentity>> {
        Ok(Vec::new())
    }

    fn step(
        &self,
        ctx: &mut Context<'_>,
        acc: &mut Vec<QualitySpecIdentity>,
    ) -> rusqlite::Result<()> {
        #[cfg(test)]
        QUALITY_SPEC_AGG_STEPS.with(|steps| steps.set(steps.get() + 1));
        let started_at = ctx.get::<i64>(0)?;
        let ended_at = ctx.get::<Option<i64>>(1)?;
        let quality = ctx.get::<Option<String>>(2)?;
        let raw_history = ctx.get::<Option<String>>(3)?;
        let history: Vec<QualitySegment> = raw_history
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let video_width = ctx
            .get::<Option<i64>>(4)?
            .and_then(|value| u32::try_from(value).ok());
        let video_height = ctx
            .get::<Option<i64>>(5)?
            .and_then(|value| u32::try_from(value).ok());
        acc.push(clip_quality_identity(
            started_at,
            ended_at,
            quality.as_deref(),
            &history,
            video_width,
            video_height,
        ));
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut Context<'_>,
        acc: Option<Vec<QualitySpecIdentity>>,
    ) -> rusqlite::Result<i64> {
        Ok(i64::from(acc.as_deref().is_some_and(quality_specs_mixed)))
    }
}

fn soop_start(
    conn: &Connection,
    id: &str,
    info: &RoomInfo,
) -> Result<(Option<i64>, Option<String>), AppError> {
    if !info.is_live || !info.extra["soopId"].is_string() {
        return Ok((info.started_at, None));
    }
    let incoming = info.extra["soopStartSource"]
        .as_str()
        .filter(|_| info.started_at.is_some());
    let old = conn
        .query_row(
            "SELECT started_at,soop_start_source FROM room WHERE id=?1 AND platform='soop'
         AND is_live=1 AND (internal_room_id=?2 OR internal_room_id=?3)",
            params![
                id,
                internal_room_id_of(info),
                crate::platform::soop::rotation_from(info)
            ],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?;
    if let Some((start, source)) = old {
        if !crate::platform::soop::prefer_start(start, source.as_deref(), info.started_at, incoming)
        {
            return Ok((start, source));
        }
    }
    Ok((info.started_at, incoming.map(str::to_owned)))
}
fn room_select_sql() -> String {
    room_select_with_specs("CASE WHEN room.last_session_id IS NULL THEN NULL ELSE (
        SELECT CASE
            WHEN COUNT(*) = 0 THEN NULL
            WHEN quality_specs_mixed(
                x.started_at, x.ended_at, x.quality, x.quality_history,
                x.video_width, x.video_height
            ) != 0 THEN '1||'
            ELSE '0|'
                 || COALESCE(CAST(MAX(CASE WHEN x.video_width > 0 AND x.video_height > 0 THEN x.video_width ELSE NULL END) AS TEXT), '')
                 || '|'
                 || COALESCE(CAST(MAX(CASE WHEN x.video_width > 0 AND x.video_height > 0 THEN x.video_height ELSE NULL END) AS TEXT), '')
        END
          FROM record_session x
         WHERE x.room_id = room.id
           AND x.reason IS NOT 'merge'
           AND x.status <> 'absorbed'
           AND COALESCE(x.group_id, x.id) = (
               SELECT COALESCE(ls.group_id, ls.id)
                 FROM record_session ls
                WHERE ls.id = room.last_session_id
           )
    ) END")
}

fn room_select_with_specs(specs: &str) -> String {
    format!(
        "SELECT
    room.id, room.platform, room.room_key, room.canonical_url, room.title, room.host_name,
    room.avatar_url, room.cover_url, room.area_name, room.is_live, room.started_at, room.online,
    room.auto_record, room.monitor_paused, room.record_qn, room.view_qn, room.record_line,
    room.last_checked_at, room.last_session_id, room.last_session_started_at,
    room.last_session_duration_ms, room.last_session_status, room.last_session_reason,
    room.last_session_file_size, room.note, room.tags, room.title_include, room.title_exclude,
    room.split_max_duration_sec, room.split_max_size_mb, room.notify_live, room.notify_error,
    room.created_at, room.updated_at, room.last_session_quality, room.platform_uid,
    room.batch_follow, room.internal_room_id, room.removed_at,
    {specs}, room.soop_start_source
  FROM room"
    )
}

fn parse_room_spec_summary(raw: Option<String>) -> (Option<u32>, Option<u32>, bool) {
    let Some(raw) = raw else {
        return (None, None, false);
    };
    let mut parts = raw.splitn(3, '|');
    let mixed = parts.next() == Some("1");
    if mixed {
        return (None, None, true);
    }
    let width = parts.next().and_then(|s| s.parse::<i64>().ok());
    let height = parts.next().and_then(|s| s.parse::<i64>().ok());
    let (width, height) = read_dim_pair(width, height);
    (width, height, false)
}

/// 任务事件检索的录像关联：先严格匹配 8 字符小写 `session:` 前缀，再按剩余 id 查主键，
/// 让 `record_session.id` 索引可用于关联，同时保持大小写敏感与伪前缀不误命中语义。
const TASK_EVENT_METADATA_JOINS: &str = "LEFT JOIN record_session s
              ON substr(e.run_id, 1, 8) = 'session:'
             AND s.id = substr(e.run_id, 9)
            LEFT JOIN task_history th ON th.id = e.task_id
            LEFT JOIN room r ON r.id = COALESCE(s.room_id, th.room_id)";

const TASK_EVENT_HIT_SELECT: &str =
    "SELECT e.id AS id, e.task_id AS task_id, e.run_id AS run_id, e.kind AS kind,
                    e.stage AS stage, e.state AS state, e.percent AS percent,
                    e.message AS message, e.at AS at,
                    s.id AS session_id, s.group_id AS group_id,
                    COALESCE(s.room_id, th.room_id) AS room_id,
                    r.room_key AS room_key, r.platform AS platform,
                    r.host_name AS host_name, r.title AS room_title";

fn task_event_hit_from_row(row: &Row<'_>) -> rusqlite::Result<omnirec_ipc::TaskEventHit> {
    Ok(omnirec_ipc::TaskEventHit {
        id: row.get(0)?,
        task_id: row.get(1)?,
        run_id: row.get(2)?,
        kind: row.get(3)?,
        stage: row.get(4)?,
        state: row.get(5)?,
        percent: row.get(6)?,
        message: row.get(7)?,
        at: row.get(8)?,
        session_id: row.get(9)?,
        group_id: row.get(10)?,
        room_id: row.get(11)?,
        room_key: row.get(12)?,
        platform: row.get(13)?,
        host_name: row.get(14)?,
        room_title: row.get(15)?,
    })
}

/// 一次任务事件检索实际执行的计数/命中 SQL 与公共参数；独立出来便于测试执行计划。
struct TaskEventSearchSql {
    count_sql: String,
    hits_sql: String,
    args: Vec<SqlValue>,
    limit: usize,
}

const SESSION_SELECT: &str = "SELECT
    id, room_id, started_at, ended_at, status, reason, file_path, file_size,
    duration_ms, quality, line, error, danmaku_path, danmaku_count,
    source_path, post_mode, post_state, source_deleted, post_error,
    quality_history, group_id, clip_index, burn_path, burn_state, burn_error,
    video_width, video_height, output_mixed_dimensions
  FROM record_session";

pub(crate) fn valid_dim(value: Option<u32>) -> Option<i64> {
    value.filter(|&v| v > 0).map(i64::from)
}

fn valid_dim_pair(size: Option<(u32, u32)>) -> (Option<i64>, Option<i64>) {
    match size.filter(|&(w, h)| w > 0 && h > 0) {
        Some((w, h)) => (Some(i64::from(w)), Some(i64::from(h))),
        None => (None, None),
    }
}

fn read_dim_pair(width: Option<i64>, height: Option<i64>) -> (Option<u32>, Option<u32>) {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => match (u32::try_from(w), u32::try_from(h)) {
            (Ok(w), Ok(h)) => (Some(w), Some(h)),
            _ => (None, None),
        },
        _ => (None, None),
    }
}

pub(crate) fn media_kind_from_reason(reason: Option<&str>) -> MediaKind {
    if reason == Some("merge") {
        MediaKind::Merge
    } else {
        MediaKind::Recording
    }
}

/// SOOP 用直播编号识别场次，抖音 follow/feed 用 19 位 room_id 区分页面上的 web_rid。
pub(crate) fn internal_room_id_of(info: &RoomInfo) -> Option<String> {
    let value = info.extra.get("roomId")?;
    let text = match value {
        serde_json::Value::String(text) => text.trim().to_string(),
        serde_json::Value::Number(number) => number.to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// 从平台 extra 里取账号 UID；只有 B 站会填，其它平台为 None。
pub(crate) fn platform_uid_of(info: &RoomInfo) -> Option<String> {
    if let Some(id) = info
        .extra
        .get("soopId")
        .and_then(|v| v.as_str())
        .filter(|id| crate::platform::soop::valid_id(id))
    {
        return Some(id.to_owned());
    }
    let value = info.extra.get("uid")?;
    if let Some(uid) = value.as_i64() {
        return (uid > 0).then(|| uid.to_string());
    }
    // 批量导入把 uid 作为字符串放进 extra；如果只认数字，
    // 导入的房间会没有 platform_uid，首轮进不了批量状态接口。
    let text = value.as_str()?.trim();
    let uid = text.parse::<i64>().ok()?;
    (uid > 0).then(|| text.to_string())
}

/// B 站在主播资料接口失败时以「主播 UID」占位；占位只给没有历史昵称的新房。
pub(crate) fn is_placeholder_host(info: &RoomInfo) -> bool {
    let name = info.host_name.trim();
    let Some(rest) = name.strip_prefix("主播 ") else {
        return false;
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return false;
    }
    match platform_uid_of(info) {
        Some(uid) => rest == uid,
        None => rest.chars().all(|ch| ch.is_ascii_digit()),
    }
}

fn map_douyin_follow(row: &Row<'_>) -> rusqlite::Result<DouyinFollow> {
    Ok(DouyinFollow {
        uid: row.get(0)?,
        sec_uid: row.get(1)?,
        uname: row.get(2)?,
        avatar_url: row.get(3)?,
        web_rid: row.get(4)?,
        internal_room_id: row.get(5)?,
        is_live: row.get::<_, i64>(6)? != 0,
        title: row.get(7)?,
        cover_url: row.get(8)?,
        area_name: row.get(9)?,
        online: row
            .get::<_, Option<i64>>(10)?
            .map(|value| value.max(0) as u64),
        started_at: row.get(11)?,
        started_at_source: None,
        in_pool: true,
        monitor: row.get::<_, i64>(12)? != 0,
        auto_record: row.get::<_, i64>(13)? != 0,
        promoted_room_id: row.get(14)?,
    })
}

fn map_room(row: &Row<'_>) -> rusqlite::Result<RoomRecord> {
    let (last_session_video_width, last_session_video_height, last_session_specs_mixed) =
        parse_room_spec_summary(row.get(39)?);
    Ok(RoomRecord {
        soop_start_source: row.get(40)?,
        id: row.get(0)?,
        platform: row.get(1)?,
        room_key: row.get(2)?,
        canonical_url: row.get(3)?,
        title: row.get(4)?,
        host_name: row.get(5)?,
        avatar_url: row.get(6)?,
        cover_url: row.get(7)?,
        area_name: row.get(8)?,
        is_live: row.get::<_, i64>(9)? != 0,
        started_at: row.get(10)?,
        online: row
            .get::<_, Option<i64>>(11)?
            .map(|value| value.max(0) as u64),
        auto_record: row.get::<_, i64>(12)? != 0,
        monitor_paused: row.get::<_, i64>(13)? != 0,
        record_qn: row.get(14)?,
        view_qn: row.get(15)?,
        record_line: row.get(16)?,
        last_checked_at: row.get(17)?,
        last_session_id: row.get(18)?,
        last_session_started_at: row.get(19)?,
        last_session_duration_ms: row.get(20)?,
        last_session_status: row.get(21)?,
        last_session_reason: row.get(22)?,
        last_session_file_size: row.get(23)?,
        note: row.get(24)?,
        tags: row.get(25)?,
        title_include: row.get(26)?,
        title_exclude: row.get(27)?,
        split_max_duration_sec: row.get(28)?,
        split_max_size_mb: row.get(29)?,
        notify_live: row.get::<_, Option<i64>>(30)?.map(|value| value != 0),
        notify_error: row.get::<_, Option<i64>>(31)?.map(|value| value != 0),
        created_at: row.get(32)?,
        updated_at: row.get(33)?,
        last_session_quality: row.get(34)?,
        platform_uid: row.get(35)?,
        batch_follow: row.get::<_, i64>(36)? != 0,
        internal_room_id: row.get(37)?,
        removed_at: row.get(38)?,
        last_session_video_width,
        last_session_video_height,
        last_session_specs_mixed,
    })
}

/// 崩溃会话的结束时刻（I1）：优先用磁盘上最后一次写入的时间，没有文件才用 now。
/// 系统时钟回拨（started_at > now）时避免 clamp(min > max) panic，尽量保留不早于 started_at 的有效时间。
pub(crate) fn orphan_ended_at(started_at: i64, last_data: Option<i64>, now: i64) -> i64 {
    if started_at > now {
        return last_data.map_or(started_at, |ts| ts.max(started_at));
    }
    last_data.unwrap_or(now).clamp(started_at, now)
}

fn map_session(row: &Row<'_>) -> rusqlite::Result<RecordSession> {
    let reason: Option<String> = row.get(5)?;
    let (video_width, video_height) = read_dim_pair(row.get(25)?, row.get(26)?);
    let output_mixed_dimensions = row.get::<_, Option<i64>>(27)?.map(|value| value != 0);
    Ok(RecordSession {
        id: row.get(0)?,
        room_id: row.get(1)?,
        started_at: row.get(2)?,
        ended_at: row.get(3)?,
        status: row.get(4)?,
        media_kind: media_kind_from_reason(reason.as_deref()),
        reason,
        file_path: row.get(6)?,
        file_size: row.get(7)?,
        duration_ms: row.get(8)?,
        quality: row.get(9)?,
        video_width,
        video_height,
        output_mixed_dimensions,
        line: row.get(10)?,
        error: row.get(11)?,
        danmaku_path: row.get(12)?,
        danmaku_count: row.get(13)?,
        source_path: row.get(14)?,
        post_mode: row.get(15)?,
        post_state: row.get(16)?,
        source_deleted: row.get::<_, i64>(17)? != 0,
        post_error: row.get(18)?,
        quality_history: row
            .get::<_, Option<String>>(19)?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default(),
        group_id: row.get(20)?,
        clip_index: row.get(21)?,
        burn_path: row.get(22)?,
        burn_state: row.get(23)?,
        burn_error: row.get(24)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_db(tag: &str) -> (Db, PathBuf) {
        let dir = std::env::temp_dir().join(format!("omnirec-db-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        let path = dir.join("t.db");
        let db = Db::open(&path).expect("开库失败");
        (db, path)
    }

    fn seed_media(db: &Db) {
        db.lock()
            .execute_batch(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-a', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0),
                        ('rm-b', 'douyu', '2', 'https://www.douyu.com/2', '主播乙', '房间乙', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
                 VALUES ('s-a1', 'rm-a', 1000, 'finished', '/tmp/a1.flv', 100, 1000),
                        ('s-a2', 'rm-a', 3000, 'finished', '/tmp/a2.flv', 300, 2000),
                        ('s-b1', 'rm-b', 2000, 'finished', '/tmp/b1.flv', 50, 500),
                        ('s-a3', 'rm-a', 4000, 'recording', '/tmp/a3.flv', 999, 0);
                 UPDATE record_session SET quality = '2K · FLV · H.264' WHERE id = 's-a3';",
            )
            .expect("播种媒体库失败");
    }

    #[test]
    fn room_last_session_summary_refreshes() {
        let (db, _path) = temp_db("room-last-session");
        seed_media(&db);
        {
            let conn = db.lock();
            refresh_room_last_session(&conn, "rm-a").expect("刷新 rm-a 失败");
            refresh_room_last_session(&conn, "rm-b").expect("刷新 rm-b 失败");
        }
        let rooms = db.list_rooms().expect("读取房间失败");
        let a = rooms
            .iter()
            .find(|room| room.id == "rm-a")
            .expect("rm-a 缺失");
        assert_eq!(a.last_session_id.as_deref(), Some("s-a3"));
        assert_eq!(a.last_session_started_at, Some(4000));
        assert_eq!(a.last_session_duration_ms, 0);
        assert_eq!(a.last_session_quality.as_deref(), Some("2K · FLV · H.264"));
        let b = rooms
            .iter()
            .find(|room| room.id == "rm-b")
            .expect("rm-b 缺失");
        assert_eq!(b.last_session_id.as_deref(), Some("s-b1"));
        assert_eq!(b.last_session_started_at, Some(2000));
        assert_eq!(b.last_session_duration_ms, 500);
    }

    #[test]
    fn merging_alias_room_keeps_history_and_preferred_flags() {
        let (db, _path) = temp_db("merge-room");
        db.lock()
            .execute_batch(
                "INSERT INTO room
                    (id, platform, room_key, platform_uid, batch_follow, internal_room_id, canonical_url, host_name, title, note, tags, auto_record, monitor_paused,
                     record_qn, view_qn, record_line, title_include, title_exclude, split_max_duration_sec, split_max_size_mb, notify_live, notify_error,
                     created_at, updated_at)
                 VALUES
                    ('keep', 'bilibili', '6', NULL, 0, NULL, 'https://live.bilibili.com/6', '主播', '短号', '', 'LOL', 0, 1, 0, 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0, 0),
                    ('drop', 'bilibili', '7734200', '42', 1, '7708331906513767187', 'https://live.bilibili.com/7734200', '主播', '真号', '备注', '', 1, 0,
                     15000, 250, 'line-b', '仅标题', '排除', 3600, 2048, 1, 0, 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, quality)
                 VALUES ('s-drop', 'drop', 100, 'finished', '/tmp/drop.flv', 10, 1000, '原画 · FLV · H.264');",
            )
            .expect("播种房间失败");

        db.merge_room("keep", "drop").expect("合并失败");
        db.rekey_room("keep", "7734200", "https://live.bilibili.com/7734200")
            .expect("改键失败");

        let room = db
            .get_room("keep")
            .expect("读房间失败")
            .expect("保留行存在");
        assert_eq!(room.room_key, "7734200");
        assert_eq!(room.note, "备注", "保留行备注为空时继承被合并行");
        assert_eq!(room.tags, "LOL", "保留行已有标签不被覆盖");
        assert!(room.auto_record, "两边任一开启自动录制就保持开启");
        assert!(!room.monitor_paused, "两边任一在监控就保持监控");
        assert_eq!(room.last_session_id.as_deref(), Some("s-drop"));
        assert_eq!(
            room.last_session_quality.as_deref(),
            Some("原画 · FLV · H.264")
        );
        assert_eq!(room.platform_uid.as_deref(), Some("42"));
        assert!(room.batch_follow, "关注来源在合并后仍保留");
        assert_eq!(
            room.internal_room_id.as_deref(),
            Some("7708331906513767187"),
            "合并不能丢掉批量状态所需的内部 room_id"
        );
        assert_eq!(room.record_qn, 15000, "保留行未设置画质时继承被合并行");
        assert_eq!(room.view_qn, 250);
        assert_eq!(room.record_line.as_deref(), Some("line-b"));
        assert_eq!(room.title_include.as_deref(), Some("仅标题"));
        assert_eq!(room.title_exclude.as_deref(), Some("排除"));
        assert_eq!(room.split_max_duration_sec, Some(3600));
        assert_eq!(room.split_max_size_mb, Some(2048));
        assert_eq!(room.notify_live, Some(true));
        assert_eq!(room.notify_error, Some(false));
        assert!(db.get_room("drop").expect("查询失败").is_none());
    }

    #[test]
    fn find_room_by_uid_prefers_active_row() {
        let (db, _path) = temp_db("find-room-by-uid");
        db.lock()
            .execute_batch(
                "INSERT INTO room
                    (id, platform, room_key, platform_uid, canonical_url, host_name, title, removed_at, created_at, updated_at)
                 VALUES
                    ('removed', 'bilibili', '6', '42', 'https://live.bilibili.com/6', '主播', '已删', 100, 0, 0),
                    ('active', 'bilibili', '7734200', '42', 'https://live.bilibili.com/7734200', '主播', '在库', NULL, 1, 1);",
            )
            .expect("播种房间失败");
        let room = db
            .find_room_by_uid("bilibili", "42")
            .expect("查询失败")
            .expect("应命中");
        assert_eq!(room.id, "active", "同 UID 多条时优先仍在库的房间");
    }

    fn online_written_at(db: &Db, id: &str) -> Option<i64> {
        db.lock()
            .query_row(
                "SELECT online_written_at FROM room WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("读取人数写入时间失败")
    }

    fn seed_online_room(db: &Db, id: &str, online: u64, at: i64) {
        db.lock()
            .execute(
                "INSERT INTO room (id, platform, room_key, canonical_url, title, host_name, online,
                    last_checked_at, online_written_at, created_at, updated_at)
                 VALUES (?1, 'test', ?1, 'https://example.test/room', '旧标题', '旧主播', ?2, ?3, ?3, 0, 0)",
                params![id, online as i64, at],
            )
            .expect("插入房间失败");
    }

    #[test]
    fn room_touch_is_throttled_but_still_records_online() {
        let (db, _path) = temp_db("touch");
        seed_online_room(&db, "rm-t", 7, 100);
        db.lock()
            .execute(
                "UPDATE room SET online_written_at = NULL WHERE id = 'rm-t'",
                [],
            )
            .expect("清空人数写入时间失败");

        // 没有人数写入时间戳时第一次必须立刻写。
        let first = db
            .touch_room_throttled_at("rm-t", Some(7), 10, 100)
            .expect("首次节流写入失败");
        assert!(first.online_written);
        assert!(!first.online_changed, "人数与旧值相同，不需要广播");
        let room = db
            .find_room("test", "rm-t")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.online, Some(7));
        assert_eq!(online_written_at(&db, "rm-t"), Some(100));

        // 仅过 5 秒：人数不写、不广播，但有效房态的成功时间照常推进。
        let second = db
            .touch_room_throttled_at("rm-t", Some(8), 10, 105)
            .expect("第二次节流写入失败");
        assert!(!second.online_written);
        assert!(!second.online_changed);
        let room = db
            .find_room("test", "rm-t")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.online, Some(7), "节流时在线人数不该变");
        assert_eq!(
            room.last_checked_at,
            Some(105),
            "人数节流不能阻挡成功房态时间推进"
        );
        assert_eq!(online_written_at(&db, "rm-t"), Some(100));

        // min_interval=0 表示不节流：立刻写。
        let third = db
            .touch_room_throttled_at("rm-t", Some(9), 0, 105)
            .expect("不节流写入失败");
        assert!(third.online_written);
        assert!(third.online_changed);
        let room = db
            .find_room("test", "rm-t")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.online, Some(9));
        assert_eq!(online_written_at(&db, "rm-t"), Some(105));

        // 使用真实当前时间验证人数节流。
        let now = now_ts();
        db.lock()
            .execute(
                "UPDATE room SET online_written_at = ?2 WHERE id = ?1",
                params!["rm-t", now],
            )
            .expect("重置人数写入时间失败");
        assert!(
            !db.touch_room_throttled("rm-t", Some(10), 10)
                .expect("节流写入失败")
                .online_written
        );
    }

    #[test]
    fn short_interval_online_updates_follow_independent_ten_second_throttle() {
        let (db, _path) = temp_db("online-throttle-5s");
        seed_online_room(&db, "rm-5s", 7, 1000);

        // 每 5 秒送入 8、9、10、11、12：约每 10 秒落一次最新有效人数，其余只推进成功时间。
        // (时刻, 来值, 是否写人数, 是否广播/人数变化, 库内人数, 库内人数写入时间)
        let steps = [
            (1005, 8, false, false, 7, 1000),
            (1010, 9, true, true, 9, 1010),
            (1015, 10, false, false, 9, 1010),
            (1020, 11, true, true, 11, 1020),
            (1025, 12, false, false, 11, 1020),
            (1030, 12, true, true, 12, 1030),
            (1035, 12, false, false, 12, 1030),
            // 节流窗口到期但人数没变：仍落时间戳，但不广播。
            (1040, 12, true, false, 12, 1040),
        ];
        for (at, incoming, written, changed, expected_online, expected_ts) in steps {
            let outcome = db
                .touch_room_throttled_at("rm-5s", Some(incoming), 10, at)
                .expect("节流更新失败");
            assert_eq!(outcome.online_written, written, "t={at}");
            assert_eq!(outcome.online_changed, changed, "t={at}");
            let room = db
                .find_room("test", "rm-5s")
                .expect("读房间失败")
                .expect("房间存在");
            assert_eq!(room.online, Some(expected_online), "t={at}");
            assert_eq!(room.last_checked_at, Some(at), "每次有效房态都推进成功时间");
            assert_eq!(online_written_at(&db, "rm-5s"), Some(expected_ts), "t={at}");
        }
    }

    #[test]
    fn missing_online_preserves_old_value_and_skips_online_throttle_window() {
        let (db, _path) = temp_db("online-missing");
        seed_online_room(&db, "rm-none", 7, 1000);

        for at in [1005, 1008] {
            let outcome = db
                .touch_room_throttled_at("rm-none", None, 10, at)
                .expect("缺失人数更新失败");
            assert!(!outcome.online_written);
            assert!(!outcome.online_changed);
            let room = db
                .find_room("test", "rm-none")
                .expect("读房间失败")
                .expect("房间存在");
            assert_eq!(room.online, Some(7), "缺失人数不得覆盖旧值");
            assert_eq!(room.last_checked_at, Some(at), "有效房态仍推进成功时间");
            assert_eq!(online_written_at(&db, "rm-none"), Some(1000));
        }

        // 缺失人数没有占用人次节流窗口：距上次真实写人数满 10 秒即可写。
        let outcome = db
            .touch_room_throttled_at("rm-none", Some(8), 10, 1010)
            .expect("恢复人数更新失败");
        assert!(outcome.online_written);
        assert!(outcome.online_changed);
        let room = db
            .find_room("test", "rm-none")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.online, Some(8));
        assert_eq!(online_written_at(&db, "rm-none"), Some(1010));

        // 精确 9 秒仍节流，10 秒边界恢复写入。
        assert!(
            !db.touch_room_throttled_at("rm-none", Some(9), 10, 1019)
                .expect("9 秒边界更新失败")
                .online_written
        );
        assert_eq!(
            db.find_room("test", "rm-none")
                .expect("读房间失败")
                .expect("房间存在")
                .online,
            Some(8)
        );
        let boundary = db
            .touch_room_throttled_at("rm-none", Some(9), 10, 1020)
            .expect("10 秒边界更新失败");
        assert!(boundary.online_written);
        assert!(boundary.online_changed);
    }

    #[test]
    fn failed_check_does_not_advance_success_time_or_online_throttle() {
        let (db, _path) = temp_db("online-failure");
        seed_online_room(&db, "rm-fail", 7, 1000);

        assert!(
            db.touch_room_throttled_at("rm-fail", Some(8), 10, 1010)
                .expect("成功房态更新失败")
                .online_written
        );
        db.touch_room_at("rm-fail", 1014).expect("记录失败尝试失败");
        db.touch_room_at("rm-fail", 1018)
            .expect("记录第二次失败尝试失败");
        let failed = db
            .find_room("test", "rm-fail")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(failed.online, Some(8));
        assert_eq!(
            failed.last_checked_at,
            Some(1010),
            "真实失败只更新尝试时间，不推进成功房态时间"
        );
        assert_eq!(failed.updated_at, 1018);
        assert_eq!(online_written_at(&db, "rm-fail"), Some(1010));

        // 失败后恢复：节流仍按上次真实写人数的 1010 计算，不被失败尝试打断或提前。
        let throttled = db
            .touch_room_throttled_at("rm-fail", Some(9), 10, 1019)
            .expect("失败后节流更新失败");
        assert!(!throttled.online_written);
        assert_eq!(
            db.find_room("test", "rm-fail")
                .expect("读房间失败")
                .expect("房间存在")
                .last_checked_at,
            Some(1019)
        );
        let recovered = db
            .touch_room_throttled_at("rm-fail", Some(9), 10, 1020)
            .expect("失败后恢复更新失败");
        assert!(recovered.online_written);
        assert!(recovered.online_changed);
    }

    #[test]
    fn structural_update_writes_online_immediately_and_preserves_missing_fields() {
        let (db, _path) = temp_db("online-structural");
        seed_online_room(&db, "rm-struct", 7, 1000);
        db.lock()
            .execute(
                "UPDATE room SET cover_url = 'https://old/cover.jpg', avatar_url = 'https://old/a.jpg',
                    area_name = '旧分区', is_live = 1, started_at = 500
                  WHERE id = 'rm-struct'",
                [],
            )
            .expect("补充旧资料失败");
        let info = crate::platform::RoomInfo {
            host_name: String::new(),
            room_name: "新标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(500),
            online: Some(8),
            stable_id: None,
            extra: serde_json::Value::Null,
        };
        db.update_room_info_at("rm-struct", &info, 1002)
            .expect("结构变化写库失败");
        let room = db
            .find_room("test", "rm-struct")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.title, "新标题");
        assert_eq!(room.host_name, "旧主播", "缺失主播不得覆盖旧值");
        assert_eq!(
            room.cover_url.as_deref(),
            Some("https://old/cover.jpg"),
            "缺失封面不得覆盖旧值"
        );
        assert_eq!(room.avatar_url.as_deref(), Some("https://old/a.jpg"));
        assert_eq!(room.area_name.as_deref(), Some("旧分区"));
        assert_eq!(room.online, Some(8), "结构变化必须立即写入当前人数");
        assert_eq!(room.last_checked_at, Some(1002));
        assert_eq!(online_written_at(&db, "rm-struct"), Some(1002));

        // 结构写库重置人数节流基准：再过 5 秒不写，满 10 秒才写。
        assert!(
            !db.touch_room_throttled_at("rm-struct", Some(9), 10, 1007)
                .expect("结构后节流更新失败")
                .online_written
        );
        assert!(
            db.touch_room_throttled_at("rm-struct", Some(9), 10, 1012)
                .expect("结构后恢复更新失败")
                .online_written
        );

        // 结构变化但本次人数缺失：保留旧人数与旧人数写入时间。
        let info_missing = crate::platform::RoomInfo {
            room_name: "再改标题".into(),
            online: None,
            ..info
        };
        db.update_room_info_at("rm-struct", &info_missing, 1015)
            .expect("缺失人数结构写库失败");
        let room = db
            .find_room("test", "rm-struct")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.title, "再改标题");
        assert_eq!(room.online, Some(9));
        assert_eq!(room.last_checked_at, Some(1015));
        assert_eq!(online_written_at(&db, "rm-struct"), Some(1012));
    }

    #[test]
    fn concurrent_touch_at_same_boundary_writes_online_once() {
        use std::sync::{Arc, Barrier};
        let (db, _path) = temp_db("online-concurrent");
        seed_online_room(&db, "rm-concurrent", 7, 1000);
        let db = Arc::new(db);
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let db = db.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    db.touch_room_throttled_at("rm-concurrent", Some(8), 10, 1010)
                        .expect("并发更新失败")
                })
            })
            .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("并发线程失败"))
            .collect();
        assert_eq!(
            outcomes.iter().filter(|one| one.online_written).count(),
            1,
            "同一节流点并发只允许一次人数写入"
        );
        assert_eq!(
            outcomes.iter().filter(|one| one.online_changed).count(),
            1,
            "只有真正改变人数的那次才广播"
        );
        let room = db
            .find_room("test", "rm-concurrent")
            .expect("读房间失败")
            .expect("房间存在");
        assert_eq!(room.online, Some(8));
        assert_eq!(room.last_checked_at, Some(1010));
        assert_eq!(online_written_at(&db, "rm-concurrent"), Some(1010));
    }

    #[test]
    fn orphan_ended_at_prefers_the_last_write() {
        // 重启时刻是 10 小时后，但最后一片数据是 60 秒时写的：只该记 60 秒。
        assert_eq!(orphan_ended_at(1_000, Some(1_060), 37_000), 1_060);
        // 没有文件：只能按 now 收尾。
        assert_eq!(orphan_ended_at(1_000, None, 37_000), 37_000);
        // mtime 比开始还早（时钟回拨 / 复制过文件）：至少是 0 秒。
        assert_eq!(orphan_ended_at(1_000, Some(10), 37_000), 1_000);
        // mtime 在未来：不能超过 now。
        assert_eq!(orphan_ended_at(1_000, Some(99_999), 37_000), 37_000);
    }

    #[test]
    fn orphan_close_uses_part_mtime_for_duration() {
        use std::time::{Duration, UNIX_EPOCH};
        let (db, _path) = temp_db("orphan");
        let dir = std::env::temp_dir().join(format!("omnirec-orphan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建目录失败");
        let final_path = dir.join("崩溃场.mp4");
        let part = crate::segment::part_name(&final_path, 0);
        std::fs::write(&part, vec![0u8; 32_768]).expect("写分片失败");
        let file = std::fs::File::options()
            .write(true)
            .open(&part)
            .expect("开分片");
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_060))
            .expect("改 mtime");

        db.lock()
            .execute_batch(&format!(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-o', 'bilibili', '9', 'https://live.bilibili.com/9', '主播', '房间', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
                 VALUES ('s-o', 'rm-o', 1700000000, 'recording', '{}', 0, 0);",
                final_path.display()
            ))
            .expect("播种失败");

        assert_eq!(
            db.close_orphan_sessions(&Default::default())
                .expect("收尾失败"),
            1
        );
        let (status, reason, ended_at, duration_ms): (String, Option<String>, i64, i64) = db
            .lock()
            .query_row(
                "SELECT status, reason, ended_at, duration_ms FROM record_session WHERE id = 's-o'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("读会话失败");
        assert_eq!(status, "aborted");
        assert_eq!(reason.as_deref(), Some("app_exit"));
        assert_eq!(ended_at, 1_700_000_060);
        assert_eq!(duration_ms, 60_000, "只该按最后一片的写入时间算");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn capture_closed_handoff_is_idempotent_and_releases_room_guard() {
        let (db, _path) = temp_db("capture-closed-guard");
        seed_media(&db);
        assert_eq!(db.capture_closed_at("s-a3").unwrap(), None);
        assert_eq!(db.capture_closed_at("missing").unwrap(), None);
        assert!(db.room_has_unclosed_recording("rm-a", None).unwrap());
        assert!(!db
            .room_has_unclosed_recording("rm-a", Some("s-a3"))
            .unwrap());
        assert!(db
            .room_has_unclosed_recording("rm-a", Some("other"))
            .unwrap());

        db.mark_capture_closed("rm-a", "s-a3", 4_500)
            .expect("登记采集结束时刻失败");
        assert_eq!(db.capture_closed_at("s-a3").unwrap(), Some(4_500));
        let row = db.get_session("s-a3").unwrap().unwrap();
        assert_eq!(row.status, "recording", "交接证明不改最终状态");
        assert_eq!(row.started_at, 4_000);
        assert_eq!(row.ended_at, None);
        assert_eq!(row.duration_ms, 0);
        assert_eq!(row.file_size, 999);
        assert_eq!(row.file_path.as_deref(), Some("/tmp/a3.flv"));
        assert!(
            !db.room_has_unclosed_recording("rm-a", None).unwrap(),
            "已安全交接的记录不再占用房间开录位"
        );

        // 多份记录：已交接的那份不阻断，其他未交接的仍按原规则阻断或走指定会话例外。
        db.exec_batch_for_test(
            "INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('s-a4', 'rm-a', 4_100, 'recording', '/tmp/a4.flv', 0, 0);",
        )
        .unwrap();
        assert!(db.room_has_unclosed_recording("rm-a", None).unwrap());
        assert!(!db
            .room_has_unclosed_recording("rm-a", Some("s-a4"))
            .unwrap());
        assert!(db
            .room_has_unclosed_recording("rm-a", Some("s-a3"))
            .unwrap());
        db.mark_capture_closed("rm-a", "s-a4", 4_200).unwrap();
        assert!(!db.room_has_unclosed_recording("rm-a", None).unwrap());

        // 幂等：同房间、同会话、同结束时刻重复提交成功且不改值。
        db.mark_capture_closed("rm-a", "s-a3", 4_500).unwrap();
        assert_eq!(db.capture_closed_at("s-a3").unwrap(), Some(4_500));
        // 不同时刻、错误房间、未知会话、已收尾但从未交接的记录都拒绝。
        assert!(db.mark_capture_closed("rm-a", "s-a3", 4_600).is_err());
        assert_eq!(db.capture_closed_at("s-a3").unwrap(), Some(4_500));
        assert!(db.mark_capture_closed("rm-b", "s-a3", 4_500).is_err());
        assert!(db.mark_capture_closed("rm-a", "missing", 4_500).is_err());
        assert!(db.mark_capture_closed("rm-a", "s-a1", 4_500).is_err());
        assert_eq!(db.capture_closed_at("s-a1").unwrap(), None);
        // 最终状态登记后再重复同一交接提交仍幂等。
        db.exec_batch_for_test("UPDATE record_session SET status = 'finished' WHERE id = 's-a3'")
            .unwrap();
        db.mark_capture_closed("rm-a", "s-a3", 4_500).unwrap();
        assert_eq!(db.capture_closed_at("s-a3").unwrap(), Some(4_500));
    }

    #[test]
    fn orphan_close_uses_capture_closed_time_and_keeps_safe_groups() {
        use std::time::{Duration, UNIX_EPOCH};
        let (db, _path) = temp_db("orphan-captured");
        let dir = tempfile::tempdir().unwrap();
        let closed_path = dir.path().join("closed.mp4");
        let closed_part = crate::segment::part_name(&closed_path, 0);
        std::fs::write(&closed_part, [1u8; 16]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&closed_part)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_500))
            .unwrap();
        let open_path = dir.path().join("open.mp4");
        let open_part = crate::segment::part_name(&open_path, 0);
        std::fs::write(&open_part, [2u8; 16]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&open_part)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_200))
            .unwrap();

        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-closed', 'bilibili', '11', 'https://live.bilibili.com/11', '主播一', '已交接', 0, 0),
                    ('rm-open', 'douyu', '12', 'https://www.douyu.com/12', '主播二', '未交接', 0, 0);
             INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms, capture_closed_at)
             VALUES ('s-closed', 'rm-closed', 1700000000, 'recording', '{}', 16, 0, 1700000060),
                    ('s-open', 'rm-open', 1700000000, 'recording', '{}', 16, 0, NULL);",
            closed_part,
            open_part,
        ))
        .unwrap();

        assert_eq!(
            db.recording_sessions().unwrap(),
            vec![("s-open".to_string(), open_part.clone())],
            "已登记采集结束时刻的记录不再进入杀进程/整组暂缓查询"
        );
        assert!(!db.room_has_unclosed_recording("rm-closed", None).unwrap());
        assert!(db.room_has_unclosed_recording("rm-open", None).unwrap());

        // 安全组暂缓的会话保持原状，其余按原逻辑用分片 mtime 收尾。
        let deferred: std::collections::HashSet<String> =
            ["s-closed".to_string()].into_iter().collect();
        assert_eq!(db.close_orphan_sessions(&deferred).unwrap(), 1);
        let closed = db.get_session("s-closed").unwrap().unwrap();
        assert_eq!(closed.status, "recording");
        assert_eq!(
            db.capture_closed_at("s-closed").unwrap(),
            Some(1_700_000_060)
        );
        let open = db.get_session("s-open").unwrap().unwrap();
        assert_eq!(open.status, "aborted");
        assert_eq!(open.reason.as_deref(), Some("app_exit"));
        assert_eq!(open.ended_at, Some(1_700_000_200));
        assert_eq!(open.duration_ms, 200_000);

        // 解除暂缓后按已关闭时刻进入现有失败/中止恢复列表，不按分片 mtime 重算。
        assert_eq!(db.close_orphan_sessions(&Default::default()).unwrap(), 1);
        let closed = db.get_session("s-closed").unwrap().unwrap();
        assert_eq!(closed.status, "aborted");
        assert_eq!(closed.reason.as_deref(), Some("app_exit"));
        assert_eq!(closed.ended_at, Some(1_700_000_060), "保留原采集结束时刻");
        assert_eq!(closed.duration_ms, 60_000, "不得被更晚的分片 mtime 覆盖");
        assert_eq!(
            db.capture_closed_at("s-closed").unwrap(),
            Some(1_700_000_060)
        );
        assert!(!db.room_has_unclosed_recording("rm-closed", None).unwrap());
        let recoverable = db.unfinished_sessions(None).unwrap();
        let ids: Vec<_> = recoverable.iter().map(|(id, _)| id.as_str()).collect();
        assert!(ids.contains(&"s-closed") && ids.contains(&"s-open"));
        assert!(db.recording_sessions().unwrap().is_empty());
    }

    #[test]
    fn room_last_session_summary_same_second_uses_creation_order() {
        let (db, _path) = temp_db("summary-same-second");
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-same', 'bilibili', '21', 'https://live.bilibili.com/21', '主播', '同秒', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('z-old', 'rm-same', 1000, 'recording', '/tmp/z-old.flv', 0, 0),
                    ('a-new', 'rm-same', 1000, 'recording', '/tmp/a-new.flv', 0, 0);",
        )
        .unwrap();
        {
            let conn = db.lock();
            refresh_room_last_session(&conn, "rm-same").unwrap();
        }
        let room = db.get_room("rm-same").unwrap().unwrap();
        assert_eq!(
            room.last_session_id.as_deref(),
            Some("a-new"),
            "started_at 同秒时以实际创建顺序而非随机 id 决定摘要"
        );
        assert_eq!(room.last_session_started_at, Some(1000));
        assert_eq!(room.last_session_status.as_deref(), Some("recording"));

        db.finish_session_with_post(
            "z-old",
            "finished",
            "stream_ended",
            1_050,
            "/tmp/z-old.flv",
            10,
            None,
            "source",
            "done",
            false,
            None,
            None,
            0,
            None,
            Some(50_000),
        )
        .unwrap();
        let room = db.get_room("rm-same").unwrap().unwrap();
        assert_eq!(
            room.last_session_id.as_deref(),
            Some("a-new"),
            "旧场迟提交不能替换新场摘要"
        );
        assert_eq!(room.last_session_status.as_deref(), Some("recording"));
        assert_eq!(room.last_session_duration_ms, 0);
        assert_eq!(room.last_session_file_size, 0);

        db.finish_session_with_post(
            "a-new",
            "finished",
            "stream_ended",
            1_060,
            "/tmp/a-new.flv",
            20,
            None,
            "source",
            "done",
            false,
            None,
            None,
            0,
            None,
            Some(60_000),
        )
        .unwrap();
        let room = db.get_room("rm-same").unwrap().unwrap();
        assert_eq!(room.last_session_id.as_deref(), Some("a-new"));
        assert_eq!(room.last_session_status.as_deref(), Some("finished"));
        assert_eq!(room.last_session_duration_ms, 60_000);
        assert_eq!(room.last_session_file_size, 20);
    }

    #[test]
    fn legacy_record_session_migration_adds_nullable_capture_closed_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-capture.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE room (
                    id TEXT PRIMARY KEY,
                    platform TEXT NOT NULL,
                    room_key TEXT NOT NULL,
                    platform_uid TEXT,
                    batch_follow INTEGER NOT NULL DEFAULT 0,
                    internal_room_id TEXT,
                    canonical_url TEXT NOT NULL,
                    title TEXT NOT NULL DEFAULT '',
                    host_name TEXT NOT NULL DEFAULT '',
                    avatar_url TEXT,
                    cover_url TEXT,
                    area_name TEXT,
                    is_live INTEGER NOT NULL DEFAULT 0,
                    started_at INTEGER,
                    online INTEGER,
                    auto_record INTEGER NOT NULL DEFAULT 1,
                    monitor_paused INTEGER NOT NULL DEFAULT 0,
                    record_qn INTEGER NOT NULL DEFAULT 10000,
                    view_qn INTEGER NOT NULL DEFAULT 0,
                    record_line TEXT,
                    last_checked_at INTEGER,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    UNIQUE (platform, room_key)
                );
                CREATE TABLE record_session (
                    id TEXT PRIMARY KEY,
                    room_id TEXT NOT NULL,
                    started_at INTEGER NOT NULL,
                    ended_at INTEGER,
                    status TEXT NOT NULL,
                    reason TEXT,
                    file_path TEXT,
                    file_size INTEGER NOT NULL DEFAULT 0,
                    duration_ms INTEGER NOT NULL DEFAULT 0,
                    quality TEXT,
                    line TEXT,
                    error TEXT
                );
                INSERT INTO room (id, platform, room_key, canonical_url, title, host_name, created_at, updated_at)
                VALUES ('rm-legacy', 'bilibili', '31', 'https://live.bilibili.com/31', '老房间', '老主播', 900, 1000);
                INSERT INTO record_session (id, room_id, started_at, ended_at, status, file_path, file_size, duration_ms)
                VALUES ('z-old', 'rm-legacy', 1000, 1050, 'finished', '/tmp/z-old.flv', 10, 50000),
                       ('a-new', 'rm-legacy', 1000, NULL, 'recording', '/tmp/a-new.flv', 0, 0);",
            )
            .unwrap();
        }
        let db = Db::open(&path).expect("升级旧库失败");
        let col_count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('record_session') WHERE name = 'capture_closed_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(col_count, 1);
        assert_eq!(
            db.capture_closed_at("z-old").unwrap(),
            None,
            "旧记录默认 NULL"
        );
        assert_eq!(db.capture_closed_at("a-new").unwrap(), None);
        let old = db.get_session("z-old").unwrap().unwrap();
        assert_eq!(old.status, "finished");
        assert_eq!(old.ended_at, Some(1050));
        assert_eq!(old.file_size, 10);
        assert!(db.room_has_unclosed_recording("rm-legacy", None).unwrap());
        let room = db.get_room("rm-legacy").unwrap().unwrap();
        assert_eq!(
            room.last_session_id.as_deref(),
            Some("a-new"),
            "旧库回填摘要同秒按实际写入顺序"
        );
        assert_eq!(room.last_session_status.as_deref(), Some("recording"));
        // 升级后的旧 recording 记录仍可按旧逻辑补登交接。
        db.mark_capture_closed("rm-legacy", "a-new", 1100).unwrap();
        assert_eq!(db.capture_closed_at("a-new").unwrap(), Some(1100));
        assert!(!db.room_has_unclosed_recording("rm-legacy", None).unwrap());
    }

    #[test]
    fn unfinished_sessions_only_covers_failed_and_aborted() {
        let (db, _path) = temp_db("unfinished");
        seed_media(&db);
        db.lock()
            .execute(
                "UPDATE record_session SET status = 'failed' WHERE id = 's-a1'",
                [],
            )
            .expect("改成失败态失败");

        let rows = db.unfinished_sessions(None).expect("查询遗留分片失败");
        assert_eq!(rows.len(), 1, "只有 failed/aborted 算遗留：{rows:?}");
        assert_eq!(rows[0].0, "s-a1");
    }

    #[test]
    fn split_clips_form_one_session_in_library() {
        let (db, _path) = temp_db("clips");
        seed_media(&db);
        // 把 a2 挂到 a1 下，模拟一场直播切成两段。
        db.lock()
            .execute(
                "UPDATE record_session
                    SET group_id = 's-a1', clip_index = 1, split_reason = 'duration'
                  WHERE id = 's-a2'",
                [],
            )
            .expect("标记片段失败");

        let (items, total) = db.media_list(&MediaFilter::default()).expect("媒体库失败");
        assert_eq!(total, 4, "分页仍按片段计数");
        assert_eq!(items.len(), 4);

        let clips = db.media_group_items("s-a1").expect("整组查询失败");
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].id, "s-a1");
        assert_eq!(clips[1].split_reason.as_deref(), Some("duration"));
        assert_eq!(clips.iter().map(|one| one.clip_count).max(), Some(2));

        let counts = db
            .media_platform_counts(&MediaFilter::default())
            .expect("平台计数失败");
        let bilibili = counts
            .iter()
            .find(|one| one.platform == "bilibili")
            .expect("B 站计数");
        // 平台筛选条按“场”计数，和媒体库卡片一致：a1+a2 只算一场。
        assert_eq!(bilibili.count, 2);

        // create_clip 写入的片段同样能被整组查询与去重计数看到。
        let mut clip = db
            .get_session("s-b1")
            .expect("读会话失败")
            .expect("会话存在");
        clip.id = "s-b2".into();
        clip.started_at = 2500;
        clip.ended_at = Some(2600);
        clip.duration_ms = 100;
        clip.file_size = 50;
        db.create_clip(&clip, "s-b1", 1, Some("size"))
            .expect("写入片段失败");
        assert_eq!(db.session_group_size("s-b1").expect("场次大小"), 2);
        assert_eq!(db.session_group_size("s-b2").expect("片段大小"), 2);
        assert_eq!(db.media_group_items("s-b1").expect("整组查询失败").len(), 2);
    }

    #[test]
    fn new_database_schema_includes_burn_receipt() {
        let (db, _path) = temp_db("schema-burn-receipt");
        let count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('record_session') WHERE name='burn_receipt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn new_database_schema_includes_online_written_at() {
        let (db, _path) = temp_db("schema-online-written-at");
        let count: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('room') WHERE name='online_written_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn legacy_room_upgrade_adds_online_written_at_without_losing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-online.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE room (
                    id TEXT PRIMARY KEY,
                    platform TEXT NOT NULL,
                    room_key TEXT NOT NULL,
                    platform_uid TEXT,
                    batch_follow INTEGER NOT NULL DEFAULT 0,
                    internal_room_id TEXT,
                    canonical_url TEXT NOT NULL,
                    title TEXT NOT NULL DEFAULT '',
                    host_name TEXT NOT NULL DEFAULT '',
                    avatar_url TEXT,
                    cover_url TEXT,
                    area_name TEXT,
                    is_live INTEGER NOT NULL DEFAULT 0,
                    started_at INTEGER,
                    online INTEGER,
                    auto_record INTEGER NOT NULL DEFAULT 1,
                    monitor_paused INTEGER NOT NULL DEFAULT 0,
                    record_qn INTEGER NOT NULL DEFAULT 10000,
                    view_qn INTEGER NOT NULL DEFAULT 0,
                    record_line TEXT,
                    last_checked_at INTEGER,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    removed_at INTEGER,
                    last_session_id TEXT,
                    last_session_started_at INTEGER,
                    last_session_duration_ms INTEGER NOT NULL DEFAULT 0,
                    last_session_status TEXT,
                    last_session_reason TEXT,
                    last_session_file_size INTEGER NOT NULL DEFAULT 0,
                    last_session_quality TEXT,
                    note TEXT NOT NULL DEFAULT '',
                    tags TEXT NOT NULL DEFAULT '',
                    title_include TEXT,
                    title_exclude TEXT,
                    split_max_duration_sec INTEGER,
                    split_max_size_mb INTEGER,
                    notify_live INTEGER,
                    notify_error INTEGER,
                    UNIQUE (platform, room_key)
                );
                INSERT INTO room (id, platform, room_key, canonical_url, title, host_name,
                    online, last_checked_at, created_at, updated_at)
                VALUES ('rm-old', 'bilibili', '1', 'https://live.bilibili.com/1', '老标题', '老主播',
                    7, 1000, 900, 1000);",
            )
            .unwrap();
        }
        let db = Db::open(&path).expect("升级老库失败");
        let room = db
            .get_room("rm-old")
            .expect("读老房间失败")
            .expect("老房间丢失");
        assert_eq!(room.title, "老标题");
        assert_eq!(room.online, Some(7));
        assert_eq!(room.last_checked_at, Some(1000));
        assert_eq!(room.updated_at, 1000);
        assert_eq!(
            online_written_at(&db, "rm-old"),
            Some(1000),
            "老库升级沿用原成功时间作为人数节流基准"
        );

        assert!(
            !db.touch_room_throttled_at("rm-old", Some(8), 10, 1005)
                .expect("升级后节流失败")
                .online_written
        );
        let written = db
            .touch_room_throttled_at("rm-old", Some(9), 10, 1010)
            .expect("升级后恢复写人数失败");
        assert!(written.online_written);
        assert!(written.online_changed);
        let room = db.get_room("rm-old").unwrap().unwrap();
        assert_eq!(room.online, Some(9));
        assert_eq!(room.last_checked_at, Some(1010));
    }

    #[test]
    fn burn_registration_requires_matching_bytes_and_tolerates_timestamp_rounding() {
        let (db, _path) = temp_db("burn-mtime-tolerance");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("show.flv");
        std::fs::write(&source, b"source").unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('s', 'r', 1, 'finished', '{}', 6, 1000);",
            source.display()
        ))
        .unwrap();
        db.begin_session_burn("s", &Default::default(), "attempt")
            .unwrap();
        db.exec_batch_for_test(
            "CREATE TRIGGER deny_burn BEFORE UPDATE OF burn_path ON record_session
             BEGIN SELECT RAISE(ABORT,'injected'); END;",
        )
        .unwrap();
        let staged = dir.path().join("staged.mp4");
        std::fs::write(&staged, b"burned").unwrap();
        assert!(db
            .publish_burn_output("s", "attempt", &source, &staged)
            .is_err());
        db.exec_batch_for_test("DROP TRIGGER deny_burn").unwrap();

        let output = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("show.danmaku") && name.ends_with(".mp4"))
            })
            .expect("发布的烧录文件");
        let receipt = || {
            db.lock()
                .query_row(
                    "SELECT burn_receipt FROM record_session WHERE id='s'",
                    [],
                    |r| r.get::<_, Option<String>>(0),
                )
                .unwrap()
        };
        let journal = receipt().unwrap();
        let mut legacy: serde_json::Value = serde_json::from_str(&journal).unwrap();
        legacy.as_object_mut().unwrap().remove("sha256");
        let legacy = legacy.to_string();
        db.lock()
            .execute(
                "UPDATE record_session SET burn_receipt=?1 WHERE id='s'",
                [&legacy],
            )
            .unwrap();
        assert!(db
            .recover_burn_output("s")
            .unwrap_err()
            .to_string()
            .contains("缺少内容校验值"));
        assert_eq!(receipt(), Some(legacy));
        db.lock()
            .execute(
                "UPDATE record_session SET burn_receipt=?1 WHERE id='s'",
                [&journal],
            )
            .unwrap();

        let modified = output.metadata().unwrap().modified().unwrap();
        std::fs::write(&output, b"damage").unwrap();
        let set_modified = |at| {
            std::fs::File::options()
                .write(true)
                .open(&output)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        set_modified(modified);
        assert!(db
            .recover_burn_output("s")
            .unwrap_err()
            .to_string()
            .contains("内容已改变"));
        assert_eq!(receipt(), Some(journal));
        assert_eq!(std::fs::read(&output).unwrap(), b"damage");
        assert_eq!(db.get_session("s").unwrap().unwrap().burn_state, "failed");
        assert!(db.get_session("s").unwrap().unwrap().burn_path.is_none());

        std::fs::write(&output, b"burned").unwrap();
        set_modified(modified + std::time::Duration::from_secs(1));
        let recovered = db.recover_burn_output("s").unwrap();
        assert_eq!(recovered.as_deref(), Some(output.as_path()));
        assert_eq!(db.get_session("s").unwrap().unwrap().burn_state, "done");
        assert!(receipt().is_none());
    }

    #[test]
    fn corrupt_burn_receipt_is_cleared_instead_of_blocking_the_session() {
        let (db, _path) = temp_db("corrupt-burn-receipt");
        seed_media(&db);
        db.lock()
            .execute(
                "UPDATE record_session SET burn_receipt='{bad-json', burn_state='failed' WHERE id='s-b1'",
                [],
            )
            .unwrap();
        assert!(db.recover_burn_output("s-b1").unwrap().is_none());
        let receipt: Option<String> = db
            .lock()
            .query_row(
                "SELECT burn_receipt FROM record_session WHERE id='s-b1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(receipt.is_none());
        assert_eq!(
            db.get_session("s-b1").unwrap().unwrap().burn_state,
            "failed"
        );
    }

    #[test]
    fn create_clip_inherits_auto_ass_from_the_first_clip() {
        let (db, _path) = temp_db("clip-auto-ass");
        seed_media(&db);
        db.lock()
            .execute("UPDATE record_session SET auto_ass=1 WHERE id='s-b1'", [])
            .unwrap();
        let mut clip = db.get_session("s-b1").unwrap().unwrap();
        clip.id = "s-b2".into();
        db.create_clip(&clip, "s-b1", 1, Some("duration")).unwrap();
        assert!(db.session_auto_ass("s-b2").unwrap());
    }

    #[test]
    fn saved_notice_requires_nonempty_interrupted_session_and_unchanged_failure() {
        let (db, _path) = temp_db("saved-interruption");
        seed_media(&db);
        for (status, reason, bytes, msg, expected) in [
            ("failed", "error", 128, "denied", "saved"),
            ("failed", "error", 0, "denied", "denied"),
            ("failed", "error", 128, "other", "other"),
            ("failed", "finalize_failed", 128, "denied", "denied"),
            ("finished", "error", 128, "denied", "denied"),
        ] {
            db.lock().execute("UPDATE record_session SET status=?1, reason=?2, file_size=?3, error=?4 WHERE id='s-a1'", params![status,reason,bytes,msg]).unwrap();
            db.confirm_interrupted_recording_saved("s-a1", "denied", "saved")
                .unwrap();
            let row = db.get_session("s-a1").unwrap().unwrap();
            assert_eq!(row.error.as_deref(), Some(expected));
            assert_eq!(row.status, status);
        }
    }

    #[test]
    fn session_quality_history_roundtrips() {
        let (db, _path) = temp_db("quality-history");
        seed_media(&db);
        let history = vec![
            QualitySegment {
                at: 1000,
                qn: 250,
                quality: "超清".into(),
                line: "线路1".into(),
            },
            QualitySegment {
                at: 1600,
                qn: 150,
                quality: "高清".into(),
                line: "线路2".into(),
            },
        ];
        db.update_session_quality("s-a1", "高清", "线路2", &history)
            .expect("写画质历史失败");
        let session = db
            .get_session("s-a1")
            .expect("读会话失败")
            .expect("会话存在");
        assert_eq!(session.quality.as_deref(), Some("高清"));
        assert_eq!(session.line.as_deref(), Some("线路2"));
        assert_eq!(session.quality_history, history);
    }

    #[test]
    fn post_fields_roundtrip_and_source_flag_reaches_media_library() {
        let (db, db_path) = temp_db("post");
        seed_media(&db);
        let dir = db_path.parent().expect("库目录").join("media");
        std::fs::create_dir_all(&dir).expect("建媒体目录失败");
        let source = dir.join("live.flv");
        let derived = dir.join("live.mp4");
        std::fs::write(&source, b"source-bytes").expect("写源文件失败");
        std::fs::write(&derived, b"derived-bytes").expect("写派生文件失败");

        let mut session = db
            .get_session("s-a1")
            .expect("读会话失败")
            .expect("会话存在");
        session.id = "s-post".into();
        session.file_path = Some(derived.display().to_string());
        session.file_size = 13;
        session.source_path = Some(source.display().to_string());
        session.post_mode = "convert".into();
        session.post_state = "done".into();
        session.source_deleted = false;
        db.create_session(&session).expect("写入后处理会话失败");

        let loaded = db
            .get_session("s-post")
            .expect("读后处理会话失败")
            .expect("后处理会话存在");
        assert_eq!(
            loaded.source_path.as_deref(),
            Some(source.to_str().unwrap())
        );
        assert_eq!(loaded.post_mode, "convert");
        assert_eq!(loaded.post_state, "done");
        assert!(!loaded.source_deleted);

        // 手动转封装：主文件切到派生文件，源封装保留且不标记删除。
        db.update_session_post_file(
            "s-post",
            &derived.display().to_string(),
            13,
            Some(&source.display().to_string()),
            "convert",
            "done",
            false,
            None,
        )
        .expect("写入手动转封装结果失败");
        let switched = db
            .get_session("s-post")
            .expect("读手动转封装结果失败")
            .expect("手动转封装结果存在");
        assert_eq!(
            switched.file_path.as_deref(),
            Some(derived.to_str().unwrap())
        );
        assert_eq!(
            switched.source_path.as_deref(),
            Some(source.to_str().unwrap())
        );
        assert_eq!(switched.file_size, 13);
        assert_eq!(switched.post_mode, "convert");
        assert_eq!(switched.post_state, "done");
        assert!(!switched.source_deleted);
        assert_eq!(switched.post_error, None);

        let items = db.media_group_items("s-post").expect("整组查询失败");
        assert_eq!(items.len(), 1);
        assert!(items[0].has_source, "源文件存在且未标记删除时应可见");
        assert_eq!(items[0].post_mode, "convert");

        db.finish_session_with_post(
            "s-post",
            "finished",
            "stream_ended",
            1_100,
            &derived.display().to_string(),
            13,
            Some(&source.display().to_string()),
            "convert",
            "done",
            true,
            None,
            None,
            0,
            None,
            None,
        )
        .expect("提交后处理结果失败");
        let committed = db
            .get_session("s-post")
            .expect("读提交结果失败")
            .expect("提交结果存在");
        assert!(committed.source_deleted, "移入回收站后应标记源已删");
        assert_eq!(committed.status, "finished");
        assert_eq!(committed.duration_ms, 100_000);
        // 显式传入容器真实毫秒时长时应覆盖墙钟估算，且 update_session_duration 可独立校准（R-01）。
        db.finish_session_with_post(
            "s-post",
            "finished",
            "stream_ended",
            1_100,
            &derived.display().to_string(),
            13,
            Some(&source.display().to_string()),
            "convert",
            "done",
            true,
            None,
            None,
            0,
            None,
            Some(104_567),
        )
        .expect("提交真实时长失败");
        assert_eq!(
            db.get_session("s-post").unwrap().unwrap().duration_ms,
            104_567
        );
        db.update_session_duration("s-post", 108_900)
            .expect("校准时长失败");
        assert_eq!(
            db.get_session("s-post").unwrap().unwrap().duration_ms,
            108_900
        );
        let items = db.media_group_items("s-post").expect("整组查询失败");
        assert!(!items[0].has_source, "源已删标记要同步到媒体库");
    }

    #[test]
    fn source_equal_to_main_is_not_reported_as_a_second_file() {
        let (db, db_path) = temp_db("sourcedup");
        seed_media(&db);
        let dir = db_path.parent().expect("库目录").join("media-dup");
        std::fs::create_dir_all(&dir).expect("建媒体目录失败");
        let main = dir.join("live.flv");
        std::fs::write(&main, b"one-file").expect("写源文件失败");
        let mut session = db
            .get_session("s-a1")
            .expect("读会话失败")
            .expect("会话存在");
        session.id = "s-dup".into();
        session.file_path = Some(main.display().to_string());
        session.source_path = Some(main.display().to_string());
        session.post_mode = "source".into();
        session.post_state = "done".into();
        session.source_deleted = false;
        db.create_session(&session).expect("写入会话失败");
        let items = db.media_group_items("s-dup").expect("整组查询失败");
        assert!(!items[0].has_source, "主文件与源相同时不应显示第二个文件");
    }

    #[test]
    fn media_list_can_be_scoped_to_one_room() {
        let (db, _path) = temp_db("roomfilter");
        seed_media(&db);
        let (items, total) = db
            .media_list(&MediaFilter {
                room_id: Some("rm-a".into()),
                ..MediaFilter::default()
            })
            .expect("按房间筛选失败");
        assert_eq!(total, 3);
        assert!(items.iter().all(|one| one.room_id == "rm-a"));
    }

    #[test]
    fn removing_a_room_keeps_its_history_and_readding_revives_it() {
        let (db, _path) = temp_db("softdelete");
        seed_media(&db);

        db.delete_room("rm-a").expect("移除房间失败");
        // 软删除：监控列表看不到，但房间行、录像历史都还在。
        assert!(db.room_removed("rm-a").expect("读标记失败"));
        assert!(db.get_room("rm-a").expect("读房间失败").is_some());
        assert_eq!(db.list_rooms().expect("列表失败").len(), 1);
        let (items, total) = db.media_list(&MediaFilter::default()).expect("媒体库失败");
        assert_eq!(total, 4);
        assert!(items.iter().any(|one| one.room_id == "rm-a"));
        let removed = db.list_removed_rooms().expect("已移除列表失败");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].room.id, "rm-a");
        assert!(removed[0].session_count > 0);
        assert!(removed[0].total_bytes > 0);

        db.restore_room("rm-a").expect("恢复房间失败");
        assert!(!db.room_removed("rm-a").expect("读标记失败"));
        assert_eq!(db.list_rooms().expect("恢复后列表失败").len(), 2);
        assert!(db
            .list_removed_rooms()
            .expect("恢复后已移除列表失败")
            .is_empty());
        db.delete_room("rm-a").expect("再次移除失败");

        // 重新添加同一个房间：insert_room 的 ON CONFLICT 分支要清掉软删除标记。
        let existing = db.get_room("rm-a").expect("读失败").expect("房间还在");
        let info = crate::platform::RoomInfo {
            host_name: "主播甲".into(),
            room_name: "房间甲".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(5000),
            online: Some(1),
            stable_id: None,
            extra: serde_json::Value::Null,
        };
        db.insert_room(&existing, &info).expect("恢复房间失败");
        assert!(!db.room_removed("rm-a").expect("读标记失败"));
        assert_eq!(db.list_rooms().expect("列表失败").len(), 2);
    }

    #[test]
    fn platform_uid_accepts_numeric_and_string_forms() {
        let mut info = crate::platform::RoomInfo {
            host_name: String::new(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: None,
            extra: serde_json::json!({ "uid": "42" }),
        };
        assert_eq!(platform_uid_of(&info).as_deref(), Some("42"));
        info.extra = serde_json::json!({ "uid": 42 });
        assert_eq!(platform_uid_of(&info).as_deref(), Some("42"));
        info.extra = serde_json::json!({ "uid": " 43 " });
        assert_eq!(platform_uid_of(&info).as_deref(), Some("43"));
        info.extra = serde_json::json!({ "uid": "0" });
        assert_eq!(platform_uid_of(&info), None);
        info.extra = serde_json::json!({ "uid": "" });
        assert_eq!(platform_uid_of(&info), None);
    }

    #[test]
    fn insert_room_uses_string_uid_then_draft_fallback() {
        let (db, _path) = temp_db("insert-uid");
        seed_media(&db);
        let room = db.get_room("rm-a").expect("读失败").expect("房间缺失");
        let mut info = crate::platform::RoomInfo {
            host_name: "主播甲".into(),
            room_name: "房间甲".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(5000),
            online: Some(1),
            stable_id: None,
            extra: serde_json::json!({ "uid": "123" }),
        };
        db.insert_room(&room, &info).expect("写入失败");
        let saved = db.get_room("rm-a").expect("读失败").expect("房间缺失");
        assert_eq!(saved.platform_uid.as_deref(), Some("123"));

        // 平台信息里没有 uid 时，至少要用调用方已经解析好的 draft uid。
        info.extra = serde_json::Value::Null;
        let mut fallback = saved;
        fallback.platform_uid = Some("456".into());
        db.insert_room(&fallback, &info).expect("写入失败");
        let saved = db.get_room("rm-a").expect("读失败").expect("房间缺失");
        assert_eq!(saved.platform_uid.as_deref(), Some("456"));
    }

    #[test]
    fn update_room_info_persists_uid_for_a_legacy_row() {
        let (db, _path) = temp_db("update-uid");
        seed_media(&db);
        db.exec_batch_for_test("UPDATE room SET platform_uid = NULL WHERE id = 'rm-a'")
            .expect("清空 UID 失败");
        assert_eq!(
            db.get_room("rm-a")
                .expect("读失败")
                .expect("房间缺失")
                .platform_uid,
            None
        );

        let info = crate::platform::RoomInfo {
            host_name: "主播甲".into(),
            room_name: "房间甲".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(5000),
            online: Some(1),
            stable_id: None,
            extra: serde_json::json!({ "uid": 50329118 }),
        };
        db.update_room_info("rm-a", &info).expect("更新失败");
        assert_eq!(
            db.get_room("rm-a")
                .expect("读失败")
                .expect("房间缺失")
                .platform_uid
                .as_deref(),
            Some("50329118")
        );

        let mut no_uid = info;
        no_uid.extra = serde_json::json!({});
        db.update_room_info("rm-a", &no_uid)
            .expect("无 UID 更新失败");
        assert_eq!(
            db.get_room("rm-a")
                .expect("读失败")
                .expect("房间缺失")
                .platform_uid
                .as_deref(),
            Some("50329118"),
            "平台这次没给 UID 时不能把已有值清空"
        );
    }

    #[test]
    fn internal_room_id_is_written_from_platform_info_and_never_cleared() {
        let (db, _path) = temp_db("internal-room-id");
        seed_media(&db);
        let mut info = crate::platform::RoomInfo {
            host_name: "主播甲".into(),
            room_name: "房间甲".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: None,
            extra: serde_json::json!({ "roomId": 7708331906513767187i64 }),
        };
        db.update_room_info("rm-a", &info).expect("更新失败");
        assert_eq!(
            db.get_room("rm-a")
                .expect("读失败")
                .expect("房间缺失")
                .internal_room_id
                .as_deref(),
            Some("7708331906513767187")
        );

        // 平台后续只返回普通房间字段时，不能把已经拿到的内部 room_id 清空。
        info.extra = serde_json::json!({});
        db.update_room_info("rm-a", &info)
            .expect("无内部 ID 更新失败");
        assert_eq!(
            db.get_room("rm-a")
                .expect("读失败")
                .expect("房间缺失")
                .internal_room_id
                .as_deref(),
            Some("7708331906513767187")
        );
    }

    fn row(platform: &str, cookie: &str) -> CredentialRow {
        CredentialRow {
            platform: platform.into(),
            account_id: String::new(),
            cookie: cookie.into(),
            uid: "1".into(),
            account_name: "测试".into(),
            avatar: None,
            status: "ok".into(),
            updated_at: 0,
        }
    }

    fn raw_cookie(db: &Db, platform: &str) -> String {
        db.lock()
            .query_row(
                "SELECT cookie FROM credential WHERE platform = ?1",
                params![platform],
                |r| r.get(0),
            )
            .expect("读不到 cookie")
    }

    #[test]
    fn soop_source_and_precision_survive_restart_and_midnight() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("qa.db");
        let db = Db::open(&path).unwrap();
        seed_media(&db);
        db.exec_batch_for_test("UPDATE room SET platform='soop',internal_room_id='123',is_live=1,started_at=NULL WHERE id='rm-a'").unwrap();
        let sample = |raw: &str, station: bool, no: u32| {
            let value = serde_json::json!(raw);
            let mut info = crate::platform::soop::info(
                "test",
                "Test",
                &serde_json::json!({"broad_no":no}),
                crate::platform::soop::kst(&value),
            )
            .unwrap();
            info.extra["soopStartSource"] =
                serde_json::json!(crate::platform::soop::start_source(&value, station));
            info
        };
        let minute = sample("2026-01-01 23:59", false, 123);
        let second = sample("2026-01-01T14:59:17Z", true, 123);
        assert_eq!(minute.started_at.map(|v| v + 17), second.started_at);
        db.update_room_info("rm-a", &minute).unwrap();
        assert_eq!(
            db.get_room("rm-a")
                .unwrap()
                .unwrap()
                .soop_start_source
                .as_deref(),
            Some("favorite_minute")
        );
        db.update_room_info("rm-a", &second).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        let mut readded = db.get_room("rm-a").unwrap().unwrap();
        readded.id = "other-attempt".into();
        db.insert_room(&readded, &minute).unwrap();
        for next in [minute, sample("2026-01-02 00:00:00", true, 123)] {
            db.update_room_info("rm-a", &next).unwrap();
            let room = db.get_room("rm-a").unwrap().unwrap();
            assert_eq!(room.started_at, second.started_at);
            assert_eq!(room.soop_start_source.as_deref(), Some("station_second"));
        }
        db.update_room_info("rm-a", &sample("2026-01-02 00:00", false, 124))
            .unwrap();
        assert_eq!(
            db.get_room("rm-a")
                .unwrap()
                .unwrap()
                .soop_start_source
                .as_deref(),
            Some("favorite_minute")
        );
    }

    #[test]
    fn soop_rotation_preserves_stop_start_and_notice() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_media(&db);
        db.exec_batch_for_test("UPDATE room SET platform='soop', internal_room_id='123',is_live=1,started_at=123456,auto_record=1,monitor_paused=0,notify_error=1 WHERE id='rm-a'").unwrap();
        db.save_soop_manual_stop("rm-a").unwrap();
        assert!(db.claim_soop_access_notice("rm-a", "123").unwrap());
        let info=crate::platform::soop::info("test","Test",&serde_json::json!({"broad_no":124,"user_id":"test","is_rotation":true,"previous_broad_no":123}),Some(200000)).unwrap();
        db.update_room_info("rm-a", &info).unwrap();
        let room = db.get_room("rm-a").unwrap().unwrap();
        assert_eq!(room.started_at, Some(123456));
        assert_eq!(room.internal_room_id.as_deref(), Some("124"));
        assert_eq!(db.soop_manual_stops().unwrap(), vec!["rm-a"]);
        assert!(!db.claim_soop_access_notice("rm-a", "124").unwrap());
    }
    #[test]
    fn soop_automatic_access_notice_is_per_broadcast_and_respects_room_preferences() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_media(&db);
        db.exec_batch_for_test(
            "UPDATE room SET platform='soop', internal_room_id='123', is_live=1,
            auto_record=1, monitor_paused=0, notify_error=NULL WHERE id='rm-a'",
        )
        .unwrap();
        let claim = |n: &str| db.claim_soop_access_notice("rm-a", n).unwrap();
        assert!(claim("123"));
        assert!(!claim("123"));
        db.exec_batch_for_test(
            "UPDATE room SET internal_room_id='124', notify_error=0 WHERE id='rm-a'",
        )
        .unwrap();
        assert!(!claim("124"));
        db.exec_batch_for_test("UPDATE room SET notify_error=1, auto_record=0 WHERE id='rm-a'")
            .unwrap();
        assert!(!claim("124"));
        db.exec_batch_for_test("UPDATE room SET auto_record=1 WHERE id='rm-a'")
            .unwrap();
        assert!(claim("124"));
        assert!(!claim("123"));
        assert!(!claim("124"));
    }

    #[test]
    fn soop_room_permissions_survive_renewal_but_require_consent_after_account_changes() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let mut login = row("soop", "test");
        login.uid = "one".into();
        db.save_login(&login, None).unwrap();
        let grant = uuid::Uuid::new_v4().to_string();
        let suspended = format!("?{grant}");
        let locked = format!("!{grant}");
        let key = "soop.room.example";
        db.set_setting(key, &grant).unwrap();
        db.set_setting("soop.room.rejected", &locked).unwrap();
        db.set_setting("other.room.example", &grant).unwrap();
        db.save_login(&login, None).unwrap();
        assert_eq!(db.get_setting(key).unwrap().as_ref(), Some(&grant));
        login.uid = "two".into();
        db.save_login(&login, None).unwrap();
        login.uid = "one".into();
        db.save_login(&login, None).unwrap();
        assert_eq!(db.get_setting(key).unwrap().as_ref(), Some(&suspended));
        db.set_setting(key, &grant).unwrap();
        db.delete_credential("soop").unwrap();
        assert_eq!(db.get_setting(key).unwrap().as_ref(), Some(&suspended));
        assert_eq!(db.get_setting("soop.room.rejected").unwrap(), Some(locked));
        assert_eq!(db.get_setting("other.room.example").unwrap(), Some(grant));
    }

    #[test]
    fn save_login_rolls_back_failed_secret_then_replaces_account_and_clears_old_secret() {
        let (db, _path) = temp_db("login-tx");
        let old = row("douyu", "old");
        let new = row("douyu", "new");
        let secret = CredentialSecretRow {
            platform: "douyu".into(),
            refresh_token: "old-token".into(),
            device_id: "test".into(),
            updated_at: 0,
        };
        db.save_login(&old, Some(&secret)).unwrap();
        db.exec_batch_for_test("CREATE TRIGGER fail_secret BEFORE INSERT ON credential_secret BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
        assert!(db.save_login(&new, Some(&secret)).is_err());
        assert_eq!(db.credentials().unwrap()[0].cookie, "old");
        assert_eq!(
            db.credential_secret("douyu")
                .unwrap()
                .unwrap()
                .refresh_token,
            "old-token"
        );
        db.save_login(&new, None).unwrap();
        assert_eq!(db.credentials().unwrap()[0].cookie, "new");
        assert!(db.credential_secret("douyu").unwrap().is_none());
    }

    #[test]
    fn credential_is_sealed_at_rest_and_decrypted_on_read() {
        let (db, _path) = temp_db("seal");
        db.save_credential(&row("bilibili", "SESSDATA=secret; bili_jct=abc"))
            .expect("写凭据失败");
        let stored = raw_cookie(&db, "bilibili");
        assert!(crate::secret::Secret::is_sealed(&stored));
        assert!(!stored.contains("SESSDATA"));
        let rows = db.credentials().expect("读凭据失败");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cookie, "SESSDATA=secret; bili_jct=abc");
    }

    #[test]
    fn credential_secret_is_sealed_and_deleted_with_the_credential() {
        let (db, _path) = temp_db("secret");
        db.save_credential(&row("douyu", "acf_uid=1"))
            .expect("写凭据失败");
        db.save_credential_secret(&crate::db::CredentialSecretRow {
            platform: "douyu".into(),
            refresh_token: "LTP0-plain".into(),
            device_id: "dy-did-plain".into(),
            updated_at: 7,
        })
        .expect("写长期凭证失败");
        let raw: String = db
            .lock()
            .query_row(
                "SELECT refresh_token || '|' || device_id FROM credential_secret WHERE platform = 'douyu'",
                [],
                |r| r.get(0),
            )
            .expect("读原始长期凭证失败");
        assert!(crate::secret::Secret::is_sealed(
            raw.split('|').next().unwrap()
        ));
        assert!(!raw.contains("plain"));
        let secret = db
            .credential_secret("douyu")
            .expect("读长期凭证失败")
            .expect("长期凭证不存在");
        assert_eq!(secret.refresh_token, "LTP0-plain");
        assert_eq!(secret.device_id, "dy-did-plain");
        db.delete_credential("douyu").expect("删凭据失败");
        assert!(db.credential_secret("douyu").expect("读失败").is_none());
    }

    #[test]
    fn reseals_legacy_plaintext_once() {
        let (db, _path) = temp_db("legacy");
        db.lock()
            .execute(
                "INSERT INTO credential (platform, cookie, updated_at) VALUES ('douyu', 'dy_did=1', 0)",
                [],
            )
            .expect("插明文失败");
        assert_eq!(raw_cookie(&db, "douyu"), "dy_did=1");
        assert_eq!(db.reseal_credentials().expect("迁移失败"), 1);
        let stored = raw_cookie(&db, "douyu");
        assert!(crate::secret::Secret::is_sealed(&stored));
        // 幂等：第二次跑没有可迁移的行。
        assert_eq!(db.reseal_credentials().expect("二次迁移失败"), 0);
        assert_eq!(db.credentials().expect("读失败")[0].cookie, "dy_did=1");
    }

    #[test]
    fn profile_update_keeps_the_existing_cookie() {
        let (db, _path) = temp_db("profile");
        db.save_credential(&row("bilibili", "SESSDATA=old"))
            .expect("写凭据失败");
        let raw_before = raw_cookie(&db, "bilibili");
        assert!(db
            .update_credential_profile("bilibili", "expired", "新名字", Some("http://a"), 99)
            .expect("更新资料失败"));
        // 复验只能改状态与展示信息，不能把旧 cookie 写回去覆盖新登录。
        assert_eq!(raw_cookie(&db, "bilibili"), raw_before);
        let rows = db.credentials().expect("读凭据失败");
        assert_eq!(rows[0].cookie, "SESSDATA=old");
        assert_eq!(rows[0].status, "expired");
        assert_eq!(rows[0].account_name, "新名字");
        assert_eq!(rows[0].avatar.as_deref(), Some("http://a"));
        assert_eq!(rows[0].updated_at, 99);
        assert!(!db
            .update_credential_profile("douyu", "ok", "x", None, 1)
            .expect("更新不存在行失败"));
    }

    #[test]
    fn undecryptable_row_is_skipped_instead_of_failing() {
        let (db, _path) = temp_db("broken");
        db.lock()
            .execute(
                "INSERT INTO credential (platform, cookie, updated_at) VALUES ('huya', 'enc:v1:AAAA', 0)",
                [],
            )
            .expect("插坏密文失败");
        assert!(db.credentials().expect("读失败").is_empty());
    }

    #[test]
    fn douyin_follow_upsert_keeps_promotion_and_flags() {
        let (db, _path) = temp_db("douyin-follow");
        let mut item = DouyinFollow {
            uid: "u-1".into(),
            sec_uid: "MS4wLjAB".into(),
            uname: "离线主播".into(),
            avatar_url: None,
            is_live: false,
            web_rid: None,
            internal_room_id: None,
            title: String::new(),
            cover_url: None,
            area_name: None,
            online: None,
            started_at: None,
            started_at_source: None,
            in_pool: false,
            monitor: true,
            auto_record: false,
            promoted_room_id: None,
        };
        db.upsert_douyin_follow(&item, true, false)
            .expect("写入关注池失败");
        let rows = db.list_douyin_follows().expect("读取关注池失败");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].in_pool);
        assert!(rows[0].monitor);
        assert!(!rows[0].auto_record);
        assert!(rows[0].promoted_room_id.is_none());
        assert_eq!(db.douyin_follow_membership(&rows).unwrap()["u-1"], None);

        db.mark_douyin_follow_promoted("u-1", "room-1")
            .expect("标记转正失败");
        assert!(db
            .pending_douyin_follows()
            .expect("读取待开播失败")
            .is_empty());

        // 再次导入同一 uid：展示字段刷新，但 monitor/auto_record 采用新选择，
        // promoted_room_id 不被覆盖。
        item.is_live = true;
        item.web_rid = Some("938611933111".into());
        item.internal_room_id = Some("7708331906513767187".into());
        db.upsert_douyin_follow(&item, false, true)
            .expect("更新关注池失败");
        let rows = db.list_douyin_follows().expect("读取关注池失败");
        let saved = &rows[0];
        assert_eq!(saved.web_rid.as_deref(), Some("938611933111"));
        assert_eq!(
            saved.internal_room_id.as_deref(),
            Some("7708331906513767187")
        );
        assert!(!saved.monitor);
        assert!(saved.auto_record);
        assert_eq!(saved.promoted_room_id.as_deref(), Some("room-1"));
        let mut other = item.clone();
        other.uid = "u-2".into();
        db.upsert_douyin_follow(&other, true, false).unwrap();
        let mut page = vec![other; 500];
        page.push(item.clone());
        page[0].uid = "not-in-pool".into();
        let members = db.douyin_follow_membership(&page).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members["u-2"], None);
        assert_eq!(members["u-1"].as_deref(), Some("room-1"));
        assert!(db.douyin_follow_membership(&[]).unwrap().is_empty());
        assert!(db.douyin_follow_membership(&page[..1]).unwrap().is_empty());
        db.remove_douyin_follows(&["u-2".into()]).unwrap();

        // 用户移除房间时关注池项一并删除：只解绑 promoted_room_id 会让池扫描
        // 在下一轮把刚删掉的房间重新转正。
        assert_eq!(
            db.delete_douyin_follow_for_room("room-1")
                .expect("删除关注池项失败"),
            1
        );
        assert!(db.list_douyin_follows().expect("读取关注池失败").is_empty());
        assert!(db.pending_douyin_follows().expect("读取失败").is_empty());
        assert_eq!(
            db.delete_douyin_follow_for_room("room-1")
                .expect("重复删除失败"),
            0
        );
    }

    #[test]
    fn douyin_follow_update_and_remove_only_touch_pending_rows() {
        let (db, _path) = temp_db("douyin-follow-pool-manage");
        let item = |uid: &str| DouyinFollow {
            uid: uid.into(),
            sec_uid: String::new(),
            uname: format!("主播-{uid}"),
            avatar_url: None,
            is_live: false,
            web_rid: None,
            internal_room_id: None,
            title: String::new(),
            cover_url: None,
            area_name: None,
            online: None,
            started_at: None,
            started_at_source: None,
            in_pool: true,
            monitor: true,
            auto_record: true,
            promoted_room_id: None,
        };
        db.upsert_douyin_follow(&item("pending"), true, true)
            .expect("写入待首播项失败");
        db.upsert_douyin_follow(&item("promoted"), true, true)
            .expect("写入已转正项失败");
        db.mark_douyin_follow_promoted("promoted", "room-1")
            .expect("标记转正失败");

        assert!(db
            .update_douyin_follow_flags("pending", false, true)
            .expect("更新待首播开关失败"));
        let rows = db.list_douyin_follows().expect("读取关注池失败");
        let pending = rows
            .iter()
            .find(|row| row.uid == "pending")
            .expect("待首播项缺失");
        assert!(!pending.monitor);
        assert!(!pending.auto_record, "关闭监控时必须同时关闭自动录制");

        assert!(
            !db.update_douyin_follow_flags("promoted", false, false)
                .expect("更新已转正项失败"),
            "已转正项不能被待首播开关修改"
        );
        let rows = db.list_douyin_follows().expect("读取关注池失败");
        let promoted = rows
            .iter()
            .find(|row| row.uid == "promoted")
            .expect("已转正项缺失");
        assert!(promoted.monitor);
        assert!(promoted.auto_record);

        let removed = db
            .remove_douyin_follows(&["pending".to_string(), "promoted".to_string()])
            .expect("移除待首播项失败");
        assert_eq!(removed, 1, "只能删除未转正的关注项");
        let rows = db.list_douyin_follows().expect("读取关注池失败");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].uid, "promoted");
        assert_eq!(rows[0].promoted_room_id.as_deref(), Some("room-1"));
    }

    #[test]
    fn has_pending_douyin_follows_tracks_unpromoted_rows() {
        let (db, _path) = temp_db("douyin-has-pending");
        assert!(
            !db.has_pending_douyin_follows().expect("查询失败"),
            "空表应为 false"
        );
        db.lock()
            .execute(
                "INSERT INTO douyin_follow (uid, created_at, updated_at) VALUES ('u-1', 0, 0)",
                [],
            )
            .expect("写入关注池失败");
        assert!(
            db.has_pending_douyin_follows().expect("查询失败"),
            "有待转正项应为 true"
        );
        db.mark_douyin_follow_promoted("u-1", "room-1")
            .expect("标记转正失败");
        assert!(
            !db.has_pending_douyin_follows().expect("查询失败"),
            "全部转正后应为 false"
        );
    }

    #[test]
    fn stale_follow_cannot_restore_deleted_room_but_reimport_can() {
        let (db, _path) = temp_db("follow-reimport");
        seed_media(&db);
        db.exec_batch_for_test(
            "UPDATE room SET platform='douyin',platform_uid='owner' WHERE id='rm-a'",
        )
        .unwrap();
        let draft = db.get_room("rm-a").unwrap().unwrap();
        let info = RoomInfo {
            host_name: "host".into(),
            room_name: "live".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            stable_id: None,
            extra: serde_json::Value::Null,
        };
        let import = || {
            db.exec_batch_for_test("INSERT INTO douyin_follow(uid,monitor,auto_record,created_at,updated_at) VALUES('owner',1,1,0,0)").unwrap()
        };
        import();
        assert_eq!(db.delete_room("rm-a").unwrap(), 1);
        let promote = || {
            db.promote_douyin_follow("owner", draft.clone(), &info)
                .unwrap()
        };
        assert_eq!(promote(), None);
        assert!(db.room_removed("rm-a").unwrap());
        import();
        assert_eq!(promote().as_deref(), Some("rm-a"));
        assert_eq!(promote(), None);
        let room = db.get_room("rm-a").unwrap().unwrap();
        assert!(room.removed_at.is_none() && room.auto_record && !room.monitor_paused);
    }

    #[test]
    fn manual_douyin_room_can_join_batch_and_removal_drops_follow() {
        let (db, _path) = temp_db("douyin-batch-upgrade");
        seed_media(&db);
        db.lock()
            .execute("UPDATE room SET platform = 'douyin' WHERE id = 'rm-a'", [])
            .expect("改平台失败");
        db.lock()
            .execute(
                "INSERT INTO douyin_follow (uid, promoted_room_id, created_at, updated_at)
                 VALUES ('u-9', 'rm-a', 0, 0)",
                [],
            )
            .expect("写入关注池失败");

        db.mark_douyin_batch_room("rm-a", Some("u-9"), Some("7708331906513767187"))
            .expect("标记批量失败");
        let rooms = db.list_rooms().expect("读取房间失败");
        let room = rooms
            .iter()
            .find(|room| room.id == "rm-a")
            .expect("rm-a 缺失");
        assert!(room.batch_follow);
        assert_eq!(room.platform_uid.as_deref(), Some("u-9"));
        assert_eq!(
            room.internal_room_id.as_deref(),
            Some("7708331906513767187")
        );

        assert_eq!(
            db.delete_douyin_follow_for_room("rm-a")
                .expect("删除关注池项失败"),
            1
        );
        assert!(db.list_douyin_follows().expect("读取关注池失败").is_empty());
    }

    #[test]
    fn task_events_and_running_start_are_persisted_in_order() {
        let (db, _path) = temp_db("task-events");
        let record = omnirec_ipc::TaskRecord {
            id: "finalize:s1".into(),
            kind: "finalize".into(),
            title: "a.flv".into(),
            detail: None,
            state: "running".into(),
            percent: 0,
            stage: Some("queued".into()),
            message: None,
            session_id: Some("s1".into()),
            room_id: None,
            started_at: 100,
            queued_at: Some(100),
            started_running_at: None,
            finished_at: None,
        };
        db.task_start(&record).expect("写任务失败");
        // 仍在 queued 阶段：不能把入队时间当成真正开始执行。
        db.task_progress("finalize:s1", 0, Some("queued"), "running", None, 150)
            .expect("更新队列进度失败");
        db.task_progress(
            "finalize:s1",
            5,
            Some("merging"),
            "running",
            Some("合并分片"),
            160,
        )
        .expect("更新运行进度失败");
        for (at, stage, state, percent) in [
            (100, "queued", "queued", 0),
            (160, "merging", "running", 5),
            (200, "done", "done", 100),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: "finalize:s1".into(),
                run_id: Some("session:s1".into()),
                kind: "finalize".into(),
                stage: stage.into(),
                state: state.into(),
                percent,
                message: None,
                at,
            })
            .expect("写事件失败");
        }
        db.task_finish("finalize:s1", "done", None, 200, None)
            .expect("写结束失败");

        let events = db
            .task_event_page(&["session:s1".into()], None, 10)
            .expect("读事件失败")
            .events;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].stage, "queued");
        assert_eq!(events[1].stage, "merging");
        assert_eq!(events[2].state, "done");
        assert!(db
            .task_event_page(&["session:other".into()], None, 10)
            .expect("读事件失败")
            .events
            .is_empty());

        let history = db.task_history(10).expect("读历史失败");
        assert_eq!(history[0].queued_at, Some(100));
        assert_eq!(history[0].started_running_at, Some(160));
        assert_eq!(history[0].finished_at, Some(200));
    }

    #[test]
    fn merge_event_failure_rolls_back_history_and_prior_events() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO task_history(id,kind,title,state,started_at,session_id)
             VALUES ('m','merge','merge','running',1,'merge:key');
             INSERT INTO task_event(task_id,run_id,kind,stage,state,at)
             VALUES ('m','task:m','merge','queued','queued',1);
             CREATE TRIGGER refuse_merge_event BEFORE INSERT ON task_event
             BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
        )
        .unwrap();
        let done = omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "m".into(),
            run_id: Some("session:out".into()),
            kind: "merge".into(),
            stage: "done".into(),
            state: "done".into(),
            percent: 100,
            message: None,
            at: 2,
        };
        assert!(db
            .task_finish_merge("m", "out", None, 2, Some(&done))
            .is_err());
        let unchanged: bool = db
            .lock()
            .query_row(
                "SELECT state = 'running' AND session_id = 'merge:key' AND finished_at IS NULL
             FROM task_history WHERE id = 'm'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(unchanged);
        assert_eq!(
            db.task_event_page(&["task:m".into()], None, 10)
                .unwrap()
                .events
                .len(),
            1
        );
        assert!(db
            .task_event_page(&["session:out".into()], None, 10)
            .unwrap()
            .events
            .is_empty());
    }

    #[test]
    fn soop_record_notice_survives_finalize_and_restart_until_session_expires() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("test.db");
        let db = Db::open(&path).unwrap();
        seed_media(&db);
        let event = omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "record:notice:s-a1:soop_identity".into(),
            run_id: Some("session:s-a1".into()),
            kind: "record".into(),
            stage: "recording".into(),
            state: "running".into(),
            percent: 0,
            message: Some("SOOP 授权已变更，已在同场另起分片".into()),
            at: 100,
        };
        assert!(db.task_event_once(&event).unwrap());
        db.prune_task_data(50, 1, 10, 10).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert!(!db.task_event_once(&event).unwrap());
        let mut orphan = event.clone();
        orphan.task_id = "record:notice:removed:soop_identity".into();
        orphan.run_id = Some("session:removed".into());
        db.task_event_once(&orphan).unwrap();
        db.prune_task_data(1_000_000, 1, 10, 10).unwrap();
        let ids = ["session:s-a1".into(), "session:removed".into()];
        let page = db.task_event_page(&ids, None, 10).unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].task_id, event.task_id);
        assert_eq!(page.events[0].message, event.message);
    }

    #[test]
    fn stable_finalize_notice_event_is_deduplicated_and_survives_pruning() {
        let (db, _path) = temp_db("finalize-notice-dedup");
        seed_media(&db);
        let event = omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "finalize:notice:s-a1:fallback".into(),
            run_id: Some("session:s-a1".into()),
            kind: "finalize".into(),
            stage: "fallback".into(),
            state: "done".into(),
            percent: 100,
            message: Some("notice".into()),
            at: 100,
        };
        assert!(db.task_event_once(&event).unwrap());
        assert!(!db.task_event_once(&event).unwrap());
        let page = db
            .task_event_page(&["session:s-a1".into()], None, 10)
            .unwrap();
        assert_eq!(page.events.len(), 1);
        // 提示事件不挂 task_history，也不能按普通孤儿事件清理。
        db.prune_task_data(1_000_000, 1, 10, 10).unwrap();
        let page = db
            .task_event_page(&["session:s-a1".into()], None, 10)
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].stage, "fallback");
        let mut orphan = event;
        orphan.run_id = Some("session:removed".into());
        orphan.task_id = "finalize:notice:removed:fallback".into();
        db.task_event_once(&orphan).unwrap();
        db.prune_task_data(1_000_000, 1, 10, 10).unwrap();
        assert!(db
            .task_event_page(&["session:removed".into()], None, 10)
            .unwrap()
            .events
            .is_empty());
    }

    #[test]
    fn session_group_ids_expands_every_clip_in_the_group() {
        let (db, _path) = temp_db("session-group-ids");
        seed_media(&db);
        db.lock()
            .execute(
                "UPDATE record_session SET group_id = 's-a1' WHERE id IN ('s-a1', 's-a2')",
                [],
            )
            .expect("写分组失败");

        assert_eq!(
            db.session_group_ids("s-a1").expect("展开分组失败"),
            vec!["s-a1".to_string(), "s-a2".to_string()]
        );
        assert_eq!(
            db.session_group_ids("s-a2").expect("按片段展开失败"),
            vec!["s-a1".to_string(), "s-a2".to_string()]
        );
        assert_eq!(
            db.session_group_ids("s-b1").expect("单场展开失败"),
            vec!["s-b1".to_string()]
        );
        assert!(db
            .session_group_ids("missing")
            .expect("未知场次应返回空")
            .is_empty());
    }

    #[test]
    fn task_event_search_joins_rooms_and_escapes_like_wildcards() {
        let (db, _path) = temp_db("task-event-search");
        seed_media(&db);
        db.lock()
            .execute(
                "UPDATE record_session SET group_id = 's-a1' WHERE id IN ('s-a1', 's-a2')",
                [],
            )
            .expect("写分组失败");
        for (task, run, stage, state, message, at) in [
            (
                "post:s-a1",
                "session:s-a1",
                "postprocessing",
                "failed",
                "磁盘写入失败 100%",
                100,
            ),
            ("merge:x", "task:x", "merging", "failed", "合并失败", 150),
            (
                "record:s-b1",
                "session:s-b1",
                "recording",
                "done",
                "1000 完成",
                200,
            ),
            (
                "post:s-a2",
                "session:s-a2",
                "postprocessing",
                "done",
                "普通完成",
                300,
            ),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task.into(),
                run_id: Some(run.into()),
                kind: "post".into(),
                stage: stage.into(),
                state: state.into(),
                percent: 100,
                message: Some(message.into()),
                at,
            })
            .expect("写事件失败");
        }

        let failed = db
            .task_event_search("失败", false, None, 100)
            .expect("检索失败");
        assert_eq!(failed.total, 2);
        assert_eq!(failed.hits[0].message.as_deref(), Some("合并失败"));
        assert_eq!(failed.hits[1].room_title.as_deref(), Some("房间甲"));
        assert_eq!(failed.hits[1].group_id.as_deref(), Some("s-a1"));
        assert_eq!(failed.hits[1].room_key.as_deref(), Some("1"));
        assert_eq!(failed.hits[0].room_key, None, "任务级事件没有房间");

        // 界面显示的是「后处理 / 录制中」，检索输入中文标签也必须命中。
        let localized = db
            .task_event_search("后处理", false, None, 100)
            .expect("检索失败");
        assert_eq!(localized.total, 2);
        let recording = db
            .task_event_search("录制中", false, None, 100)
            .expect("检索失败");
        assert_eq!(recording.total, 1);
        assert_eq!(recording.hits[0].stage, "recording");

        // `%` 是 LIKE 的通配符，必须按字面量匹配，不能把 1000 也命中。
        let literal = db
            .task_event_search("100%", false, None, 100)
            .expect("检索失败");
        assert_eq!(literal.total, 1);
        assert_eq!(literal.hits[0].run_id.as_deref(), Some("session:s-a1"));

        let only = db.task_event_search("", true, None, 100).expect("检索失败");
        assert_eq!(only.total, 2);
        let bilibili = db
            .task_event_search("", false, Some("bilibili"), 100)
            .expect("检索失败");
        // 没有房间的合并/导出独立 Run 在平台筛选下仍然可见：它不属于任何平台，
        // 隐藏它会让用户选完平台后以为那场合并失败消失了。
        assert_eq!(bilibili.total, 3);
        assert!(
            bilibili.hits.iter().any(|hit| hit.task_id == "merge:x"),
            "无房间的独立 Run 不应被平台筛选隐藏"
        );
        let limited = db.task_event_search("", false, None, 1).expect("检索失败");
        assert_eq!(limited.total, 4);
        assert_eq!(limited.hits.len(), 1);
        assert_eq!(limited.hits[0].at, 300);
    }

    #[test]
    fn task_event_search_session_join_is_exact_for_prefix_case_and_absorbed_rows() {
        let (db, _path) = temp_db("task-event-join-exact");
        seed_media(&db);
        db.exec_batch_for_test(
            "UPDATE record_session SET group_id = 's-a1' WHERE id IN ('s-a1', 's-a2');
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES
                ('s-absorbed', 'rm-a', 5000, 'absorbed', '/tmp/absorbed.flv', 10, 0),
                ('Case-S', 'rm-a', 6000, 'finished', '/tmp/case-upper.flv', 10, 100),
                ('case-s', 'rm-b', 7000, 'finished', '/tmp/case-lower.flv', 10, 100);",
        )
        .unwrap();
        let events: Vec<(&str, Option<&str>, &str, i64)> = vec![
            ("post:s-a1", Some("session:s-a1"), "done", 100),
            ("post:s-a2", Some("session:s-a2"), "done", 120),
            ("merge:orphan", Some("task:orphan"), "done", 110),
            ("post:absorbed", Some("session:s-absorbed"), "done", 130),
            ("post:pseudo", Some("sessionX:s-a1"), "done", 140),
            ("post:xpseudo", Some("xsession:s-a1"), "done", 145),
            ("post:tail", Some("session:s-a1:tail"), "done", 150),
            ("post:up1", Some("Session:Case-S"), "done", 160),
            ("post:up2", Some("SESSION:Case-S"), "done", 161),
            ("post:case-upper", Some("session:Case-S"), "failed", 170),
            ("post:case-lower", Some("session:case-s"), "done", 175),
            ("post:nullrun", None, "done", 180),
            ("post:tie", Some("session:s-a1"), "done", 120),
        ];
        for (task_id, run_id, state, at) in events {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task_id.into(),
                run_id: run_id.map(str::to_string),
                kind: "post".into(),
                stage: "post".into(),
                state: state.into(),
                percent: 100,
                message: Some(format!("joincase {task_id}")),
                at,
            })
            .expect("写事件失败");
        }
        let expected_order = vec![
            "post:nullrun",
            "post:case-lower",
            "post:case-upper",
            "post:up2",
            "post:up1",
            "post:tail",
            "post:xpseudo",
            "post:pseudo",
            "post:tie",
            "post:s-a2",
            "merge:orphan",
            "post:s-a1",
        ];
        let fts = db
            .task_event_search("joincase", false, None, 100)
            .expect("FTS 检索失败");
        assert_eq!(fts.total, 12);
        assert_eq!(
            fts.hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            expected_order,
            "FTS 检索按时间与 id 倒序；缺失 run_id 的历史事件保留，已吸收与伪前缀不误入"
        );
        fn hit<'a>(
            result: &'a omnirec_ipc::TaskEventSearch,
            task_id: &str,
        ) -> &'a omnirec_ipc::TaskEventHit {
            result
                .hits
                .iter()
                .find(|hit| hit.task_id == task_id)
                .unwrap_or_else(|| panic!("missing hit {task_id}"))
        }

        // 同组片段都关联到同一 group_id/房间；任务级无归属事件保持无房间。
        let a1 = hit(&fts, "post:s-a1");
        assert_eq!(a1.session_id.as_deref(), Some("s-a1"));
        assert_eq!(a1.group_id.as_deref(), Some("s-a1"));
        assert_eq!(a1.room_id.as_deref(), Some("rm-a"));
        assert_eq!(a1.room_key.as_deref(), Some("1"));
        assert_eq!(a1.platform.as_deref(), Some("bilibili"));
        assert_eq!(a1.host_name.as_deref(), Some("主播甲"));
        assert_eq!(a1.room_title.as_deref(), Some("房间甲"));
        let a2 = hit(&fts, "post:s-a2");
        assert_eq!(a2.session_id.as_deref(), Some("s-a2"));
        assert_eq!(a2.group_id.as_deref(), Some("s-a1"));
        assert_eq!(a2.room_id.as_deref(), Some("rm-a"));
        let orphan = hit(&fts, "merge:orphan");
        assert_eq!(orphan.session_id, None);
        assert_eq!(orphan.room_id, None);
        assert_eq!(orphan.platform, None);

        // 仅严格小写 session: 前缀且完整 id 精确匹配才关联；大小写与伪前缀不得串房/串平台。
        let upper = hit(&fts, "post:case-upper");
        assert_eq!(upper.session_id.as_deref(), Some("Case-S"));
        assert_eq!(upper.room_id.as_deref(), Some("rm-a"));
        assert_eq!(upper.platform.as_deref(), Some("bilibili"));
        let lower = hit(&fts, "post:case-lower");
        assert_eq!(lower.session_id.as_deref(), Some("case-s"));
        assert_eq!(lower.room_id.as_deref(), Some("rm-b"));
        assert_eq!(lower.platform.as_deref(), Some("douyu"));
        for plain in [
            "post:pseudo",
            "post:xpseudo",
            "post:tail",
            "post:up1",
            "post:up2",
        ] {
            let row = hit(&fts, plain);
            assert_eq!(row.session_id, None, "{plain} 不得关联录像");
            assert_eq!(row.group_id, None, "{plain} 不得继承分组");
            assert_eq!(row.room_id, None, "{plain} 不得继承房间");
            assert_eq!(row.platform, None, "{plain} 不得继承平台");
            assert_eq!(row.room_key, None, "{plain} 不得继承房间号");
        }
        assert!(fts.hits.iter().all(|row| row.task_id != "post:absorbed"));
        assert_eq!(
            hit(&fts, "post:nullrun").run_id,
            None,
            "缺少 run_id 的历史事件保留但无房间归属"
        );

        // 2 字短词走 LIKE 回退，结果集合、排序与元数据与 FTS 一致。
        let like = db
            .task_event_search("jo", false, None, 100)
            .expect("LIKE 检索失败");
        assert_eq!(like.total, fts.total);
        assert_eq!(
            like.hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            expected_order
        );
        assert_eq!(
            like.hits
                .iter()
                .find(|row| row.task_id == "post:case-lower")
                .and_then(|row| row.platform.as_deref()),
            Some("douyu")
        );

        // 平台筛选保留无房间独立 Run 与无 run_id 历史事件，排除已吸收及另一平台录像。
        let bili = db
            .task_event_search("joincase", false, Some("bilibili"), 100)
            .expect("平台筛选失败");
        assert_eq!(bili.total, 11);
        assert!(bili.hits.iter().all(|row| row.task_id != "post:case-lower"));
        assert!(bili.hits.iter().all(|row| row.task_id != "post:absorbed"));
        assert!(bili.hits.iter().any(|row| row.task_id == "merge:orphan"));
        assert!(bili.hits.iter().any(|row| row.task_id == "post:nullrun"));
        let douyu = db
            .task_event_search("joincase", false, Some("douyu"), 100)
            .expect("平台筛选失败");
        assert_eq!(douyu.total, 8);
        assert!(douyu
            .hits
            .iter()
            .any(|row| row.task_id == "post:case-lower"));
        assert!(douyu.hits.iter().any(|row| row.task_id == "post:pseudo"));
        assert!(douyu.hits.iter().any(|row| row.task_id == "post:nullrun"));

        // 失效记录不会因 join 可命中而泄露进结果；无标识历史事件保留。
        assert_eq!(
            db.task_event_search("absorbed", false, None, 100)
                .unwrap()
                .total,
            0
        );
        assert_eq!(
            db.task_event_search("nullrun", false, None, 100)
                .unwrap()
                .total,
            1
        );
        // 仅失败筛选、总数与分页顺序保持一致。
        let failed = db
            .task_event_search("joincase", true, None, 100)
            .expect("失败筛选失败");
        assert_eq!(failed.total, 1);
        assert_eq!(failed.hits[0].task_id, "post:case-upper");
        assert_eq!(failed.hits[0].platform.as_deref(), Some("bilibili"));
        let all = db
            .task_event_search("", false, None, 100)
            .expect("空查询失败");
        assert_eq!(all.total, 12);
        let limited = db
            .task_event_search("joincase", false, None, 2)
            .expect("分页失败");
        assert_eq!(limited.total, 12);
        assert_eq!(
            limited
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["post:nullrun", "post:case-lower"]
        );
        // CSV 导出走同一检索入口的 50k 上限路径，仍拿到完整排序集合与总数。
        let export = db
            .task_event_search("joincase", false, Some("douyu"), 50_000)
            .expect("导出检索失败");
        assert_eq!(export.total, 8);
        assert_eq!(export.hits.len(), 8);

        // FTS 索引不可用时自动回退 LIKE，关联与排序语义保持不变。
        db.exec_batch_for_test("DROP TABLE task_event_fts;")
            .unwrap();
        let fallback = db
            .task_event_search("joincase", false, None, 100)
            .expect("FTS 回退检索失败");
        assert_eq!(fallback.total, 12);
        assert_eq!(
            fallback
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            expected_order
        );
        assert_eq!(
            hit(&fallback, "post:case-upper").session_id.as_deref(),
            Some("Case-S")
        );
    }

    #[test]
    fn task_event_search_retains_null_run_id_with_or_without_absorbed_rows() {
        let (db, _path) = temp_db("task-event-null-run");
        for (task_id, run_id, at) in [
            ("post:null-empty", None, 100),
            ("post:orphan-task", Some("task:orphan"), 200),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task_id.into(),
                run_id: run_id.map(str::to_string),
                kind: "post".into(),
                stage: "post".into(),
                state: "done".into(),
                percent: 100,
                message: Some("nullcheck".into()),
                at,
            })
            .unwrap();
        }
        let empty = db.task_event_search("nullcheck", false, None, 10).unwrap();
        assert_eq!(empty.total, 2);
        assert_eq!(
            empty
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["post:orphan-task", "post:null-empty"]
        );
        let platform = db
            .task_event_search("nullcheck", false, Some("bilibili"), 10)
            .unwrap();
        assert_eq!(platform.total, 2);
        assert_eq!(
            platform
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["post:orphan-task", "post:null-empty"]
        );

        // 存在任意已吸收会话及其事件时，缺失 run_id 的历史事件仍保留，已吸收场次事件排除。
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r-abs', 'bilibili', '9', 'https://live.bilibili.com/9', 'h', 't', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('abs1', 'r-abs', 1000, 'absorbed', '/tmp/abs.flv', 10, 100);
             INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
             VALUES ('post:absorbed', 'session:abs1', 'post', 'post', 'done', 100, 'nullcheck', 300);"
        )
        .unwrap();
        let absorbed = db.task_event_search("nullcheck", false, None, 10).unwrap();
        assert_eq!(absorbed.total, 2);
        assert_eq!(
            absorbed
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["post:orphan-task", "post:null-empty"]
        );
        let absorbed_platform = db
            .task_event_search("nullcheck", false, Some("bilibili"), 10)
            .unwrap();
        assert_eq!(absorbed_platform.total, 2);
        assert_eq!(
            absorbed_platform
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["post:orphan-task", "post:null-empty"]
        );
    }

    #[test]
    fn task_event_search_only_failed_empty_query_keeps_states_platforms_and_order() {
        let (db, _path) = temp_db("task-event-search-failed-empty");
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES
                ('rm-bili', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0),
                ('rm-douyu', 'douyu', '2', 'https://www.douyu.com/2', '主播乙', '房间乙', 0, 0),
                ('rm-huya', 'huya', '3', 'https://www.huya.com/3', '主播丙', '房间丙', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES
                ('s-bili', 'rm-bili', 1000, 'finished', '/tmp/b.flv', 10, 1000),
                ('s-douyu', 'rm-douyu', 2000, 'finished', '/tmp/d.flv', 10, 1000),
                ('s-absorbed', 'rm-bili', 3000, 'absorbed', '/tmp/a.flv', 10, 1000);
             INSERT INTO task_history (id, kind, title, state, started_at, room_id)
             VALUES
                ('ev-task-bili', 'post', 'x', 'done', 1, 'rm-bili'),
                ('ev-task-douyu', 'post', 'x', 'done', 1, 'rm-douyu'),
                ('ev-null-room', 'post', 'x', 'done', 1, NULL);",
        )
        .unwrap();
        // 顺序中同 at 的两条按 id 倒序稳定排列；含三态失败、取消/完成/运行中边界、
        // 已吸收场次、无 run_id、任务回退房间与平台缺失事件。
        for (task_id, run_id, state, at) in [
            ("ev-b-fail", Some("session:s-bili"), "failed", 100),
            ("ev-b-int", Some("session:s-bili"), "interrupted", 200),
            ("ev-b-partial", Some("session:s-bili"), "partial", 300),
            ("ev-b-cancelled", Some("session:s-bili"), "cancelled", 400),
            ("ev-b-done", Some("session:s-bili"), "done", 500),
            ("ev-b-running", Some("session:s-bili"), "running", 600),
            ("ev-d-fail", Some("session:s-douyu"), "failed", 250),
            ("ev-absorbed", Some("session:s-absorbed"), "failed", 700),
            ("ev-null-run", None, "failed", 350),
            ("ev-null-room", Some("task:payload"), "interrupted", 150),
            ("ev-task-bili", Some("Session:s-bili"), "partial", 360),
            ("ev-task-douyu", Some("task:payload"), "failed", 370),
            ("ev-null-tie", None, "failed", 100),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task_id.into(),
                run_id: run_id.map(str::to_string),
                kind: "post".into(),
                stage: "post".into(),
                state: state.into(),
                percent: 0,
                message: Some(format!("only-failed {task_id}")),
                at,
            })
            .expect("写事件失败");
        }

        let no_platform = db.task_event_search("", true, None, 100).unwrap();
        assert_eq!(no_platform.total, 9);
        assert_eq!(
            no_platform
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "ev-task-douyu",
                "ev-task-bili",
                "ev-null-run",
                "ev-b-partial",
                "ev-d-fail",
                "ev-b-int",
                "ev-null-room",
                "ev-null-tie",
                "ev-b-fail",
            ],
            "三类失败按 (at, id) 倒序合并，排除已吸收/取消/完成/运行中"
        );
        assert!(no_platform
            .hits
            .iter()
            .all(|hit| !matches!(hit.state.as_str(), "cancelled" | "done" | "running")));
        assert_eq!(
            no_platform
                .hits
                .iter()
                .find(|hit| hit.task_id == "ev-b-fail")
                .unwrap()
                .platform
                .as_deref(),
            Some("bilibili")
        );
        assert_eq!(
            no_platform
                .hits
                .iter()
                .find(|hit| hit.task_id == "ev-null-run")
                .unwrap()
                .platform,
            None
        );

        let limited = db.task_event_search("", true, None, 2).unwrap();
        assert_eq!(limited.total, 9);
        assert_eq!(
            limited
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ev-task-douyu", "ev-task-bili"]
        );

        let bili = db
            .task_event_search("", true, Some("bilibili"), 50_000)
            .unwrap();
        assert_eq!(bili.total, 7);
        assert_eq!(
            bili.hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "ev-task-bili",
                "ev-null-run",
                "ev-b-partial",
                "ev-b-int",
                "ev-null-room",
                "ev-null-tie",
                "ev-b-fail",
            ],
            "平台筛选保留平台缺失/任务回退事件，排除已吸收及另一平台"
        );
        let douyu = db.task_event_search("", true, Some("douyu"), 100).unwrap();
        assert_eq!(douyu.total, 5);
        assert_eq!(
            douyu
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "ev-task-douyu",
                "ev-null-run",
                "ev-d-fail",
                "ev-null-room",
                "ev-null-tie",
            ]
        );
        let huya = db.task_event_search("", true, Some("huya"), 100).unwrap();
        assert_eq!(huya.total, 3);
        assert_eq!(
            huya.hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ev-null-run", "ev-null-room", "ev-null-tie"],
            "零命中平台仍保留无归属/平台缺失历史事件"
        );
        assert!(huya.hits.iter().all(|hit| hit.session_id.is_none()
            && hit.room_id.is_none()
            && hit.platform.is_none()));

        // 未勾选仅失败时保持旧分支语义：包含取消/完成/运行中，仍排除已吸收。
        let all_bili = db
            .task_event_search("", false, Some("bilibili"), 100)
            .unwrap();
        assert_eq!(all_bili.total, 10);
        assert!(all_bili
            .hits
            .iter()
            .any(|hit| hit.task_id == "ev-b-cancelled"));
        assert!(all_bili.hits.iter().all(|hit| hit.task_id != "ev-absorbed"));
    }

    #[test]
    fn task_event_search_only_failed_count_hits_and_legacy_match_across_run_and_platform_matrix() {
        let (db, _path) = temp_db("task-event-search-failed-parity");
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES
                ('r-bili', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0),
                ('r-douyu', 'douyu', '2', 'https://www.douyu.com/2', '主播乙', '房间乙', 0, 0),
                ('r-huya', 'huya', '3', 'https://www.huya.com/3', '主播丙', '房间丙', 0, 0),
                ('r-douyin', 'douyin', '4', 'https://live.douyin.com/4', '主播丁', '房间丁', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES
                ('s-bili', 'r-bili', 1, 'finished', '/tmp/b.flv', 10, 1000),
                ('s-douyu', 'r-douyu', 1, 'finished', '/tmp/d.flv', 10, 1000),
                ('s-huya', 'r-huya', 1, 'finished', '/tmp/h.flv', 10, 1000),
                ('s-douyin', 'r-douyin', 1, 'finished', '/tmp/dy.flv', 10, 1000),
                ('s-abs', 'r-bili', 1, 'absorbed', '/tmp/a.flv', 10, 1000),
                ('Case-S', 'r-bili', 1, 'finished', '/tmp/c.flv', 10, 1000);
             INSERT INTO task_history (id, kind, title, state, started_at, room_id)
             VALUES
                ('t-bili', 'post', 'x', 'done', 1, 'r-bili'),
                ('t-douyu', 'post', 'x', 'done', 1, 'r-douyu'),
                ('t-huya', 'post', 'x', 'done', 1, 'r-huya'),
                ('t-noroom', 'post', 'x', 'done', 1, NULL);",
        )
        .unwrap();
        for (task_id, run_id, state, at) in [
            ("t-bili", Some("session:s-bili"), "failed", 100),
            ("t-bili", Some("session:s-bili"), "interrupted", 200),
            ("t-bili", Some("session:s-bili"), "partial", 300),
            ("t-douyu", Some("session:s-douyu"), "failed", 150),
            ("t-huya", Some("session:s-huya"), "partial", 250),
            ("t-douyu", Some("session:s-douyu"), "cancelled", 350),
            ("t-bili", Some("session:s-abs"), "failed", 400),
            ("missing-task", Some("session:s-bili"), "failed", 120),
            ("missing-task", Some("Session:s-bili"), "failed", 130),
            ("t-douyu", Some("session:Case-S"), "interrupted", 140),
            ("t-douyu", Some("session:missing"), "partial", 160),
            ("missing-task", Some("session:missing"), "failed", 170),
            ("t-noroom", Some("task:payload"), "failed", 180),
            ("missing-task", None, "failed", 190),
            ("t-bili", Some("session:s-bili:tail"), "interrupted", 210),
            ("t-huya", Some("session:s-bili"), "failed", 220),
            ("t-douyu", Some("session:s-abs"), "failed", 230),
            ("t-huya", Some("session:s-huya"), "failed", 240),
            ("missing-task", None, "failed", 240),
            ("t-douyu", Some("session:s-douyu"), "running", 360),
            ("t-bili", Some("session:s-bili"), "done", 370),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task_id.into(),
                run_id: run_id.map(str::to_string),
                kind: "post".into(),
                stage: "post".into(),
                state: state.into(),
                percent: 0,
                message: Some(format!("parity {task_id} {at}")),
                at,
            })
            .expect("写事件失败");
        }

        let mut totals = Vec::new();
        for platform in [
            None,
            Some("bilibili"),
            Some("douyu"),
            Some("huya"),
            Some("douyin"),
            Some("missing-platform"),
        ] {
            let count_built = Db::task_event_search_sql("", true, platform, 50_000, false);
            let (count, _) = run_task_event_count(&db, &count_built);
            let full = db
                .task_event_search("", true, platform, 50_000)
                .expect("全量计数检索失败");
            assert_eq!(full.total, count, "platform={platform:?}");
            assert_eq!(full.hits.len(), count as usize, "platform={platform:?}");
            totals.push(count);
            let legacy_full = legacy_failed_empty_hits_sql(platform, 50_000);
            let (legacy_ids, _) = run_task_event_hit_ids(&db, &legacy_full);
            assert_eq!(
                full.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                legacy_ids,
                "platform={platform:?} 全量顺序与旧 SQL 一致"
            );
            for limit in [1usize, 2, 5, 17, 100] {
                let result = db
                    .task_event_search("", true, platform, limit)
                    .expect("限量检索失败");
                assert_eq!(result.total, count, "platform={platform:?} limit={limit}");
                assert_eq!(
                    result.hits.len(),
                    (count as usize).min(limit),
                    "platform={platform:?} limit={limit}"
                );
                let legacy = legacy_failed_empty_hits_sql(platform, limit);
                let (legacy_ids, _) = run_task_event_hit_ids(&db, &legacy);
                assert_eq!(
                    result.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                    legacy_ids,
                    "platform={platform:?} limit={limit} 顺序与旧 SQL 一致"
                );
            }
        }
        assert!(
            totals[0] > totals[1] && totals[1] > totals[2],
            "夹具应覆盖不同平台的不同统计规模：{totals:?}"
        );
        assert!(totals[0] >= 10, "夹具应覆盖足够多 run_id/状态形态");
    }

    #[test]
    fn task_event_search_only_failed_zero_total_short_circuits_empty_hits() {
        let (db, _path) = temp_db("task-event-search-zero-total");
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r-bili', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0),
                    ('r-douyu', 'douyu', '2', 'https://www.douyu.com/2', '主播乙', '房间乙', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('s-bili', 'r-bili', 1, 'finished', '/tmp/b.flv', 10, 1000);
             INSERT INTO task_history (id, kind, title, state, started_at, room_id)
             VALUES ('t-bili', 'post', 'x', 'done', 1, 'r-bili');",
        )
        .unwrap();
        for at in 1..=5 {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: "t-bili".into(),
                run_id: Some("session:s-bili".into()),
                kind: "post".into(),
                stage: "post".into(),
                state: "failed".into(),
                percent: 0,
                message: Some(format!("zero-total {at}")),
                at,
            })
            .unwrap();
        }
        for (platform, limit) in [
            (Some("douyu"), 200usize),
            (Some("douyu"), 50_000),
            (Some("missing-platform"), 200),
        ] {
            let result = db.task_event_search("", true, platform, limit).unwrap();
            assert_eq!(result.total, 0, "platform={platform:?} limit={limit}");
            assert!(result.hits.is_empty(), "零命中平台应直接返回空命中");
            let legacy = legacy_failed_empty_hits_sql(platform, limit);
            let (legacy_ids, _) = run_task_event_hit_ids(&db, &legacy);
            assert!(legacy_ids.is_empty(), "旧 SQL 命中同样为空");
        }
        let bili = db
            .task_event_search("", true, Some("bilibili"), 50_000)
            .unwrap();
        assert_eq!((bili.total, bili.hits.len()), (5, 5));
        assert!(bili
            .hits
            .iter()
            .all(|hit| hit.platform.as_deref() == Some("bilibili")));
    }

    fn task_event_plan_has_step(plan: &[String], step: &str, alias: &str) -> bool {
        plan.iter().any(|line| {
            line.split_whitespace()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| pair == [step, alias])
        })
    }

    fn task_event_plan_uses_session_index(plan: &[String]) -> bool {
        task_event_plan_has_step(plan, "SEARCH", "s")
            && plan.iter().any(|line| {
                line.contains("SEARCH s USING INDEX")
                    || line.contains("SEARCH s USING COVERING INDEX")
            })
    }

    fn explain_task_event_sql(conn: &Connection, sql: &str, args: &[SqlValue]) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("准备执行计划失败");
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                row.get::<_, String>(3)
            })
            .expect("读取执行计划失败");
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .expect("收集执行计划失败")
    }

    #[test]
    fn task_event_search_plans_use_covering_or_primary_key_index() {
        let (db, _path) = temp_db("task-event-search-plan");
        let conn = db.lock();
        for use_fts in [false, true] {
            let built = Db::task_event_search_sql("perf", true, None, 50, use_fts);
            let mut hit_args = built.args.clone();
            hit_args.push(SqlValue::Integer(built.limit as i64));
            let hits_plan = explain_task_event_sql(&conn, &built.hits_sql, &hit_args);
            assert!(
                task_event_plan_uses_session_index(&hits_plan),
                "use_fts={use_fts} session 关联必须走索引或覆盖索引，实际计划：{hits_plan:?}"
            );
            assert!(
                !task_event_plan_has_step(&hits_plan, "SCAN", "s"),
                "use_fts={use_fts} session 关联不得退化为逐事件全表扫描，实际计划：{hits_plan:?}"
            );
            let count_plan = explain_task_event_sql(&conn, &built.count_sql, &built.args);
            assert!(
                !count_plan.iter().any(|line| line.contains("LEFT-JOIN")),
                "use_fts={use_fts} 未指定平台时 COUNT 不应连接外部元数据表，实际计划：{count_plan:?}"
            );
            for alias in ["s", "th", "r"] {
                assert!(
                    !task_event_plan_has_step(&count_plan, "SEARCH", alias)
                        && !task_event_plan_has_step(&count_plan, "SCAN", alias),
                    "use_fts={use_fts} 未指定平台时 COUNT 不应访问别名 {alias}，实际计划：{count_plan:?}"
                );
            }
        }

        // 指定平台需要房间元数据筛选，保留必要关联，但 session 仍必须走索引/覆盖索引。
        let platform = Db::task_event_search_sql("perf", true, Some("bilibili"), 50, true);
        let mut hit_args = platform.args.clone();
        hit_args.push(SqlValue::Integer(platform.limit as i64));
        let hits_plan = explain_task_event_sql(&conn, &platform.hits_sql, &hit_args);
        assert!(
            task_event_plan_uses_session_index(&hits_plan),
            "指定平台也必须使用 session 索引，实际计划：{hits_plan:?}"
        );
        assert!(
            !task_event_plan_has_step(&hits_plan, "SCAN", "s"),
            "指定平台不得退化为逐事件扫描 session，实际计划：{hits_plan:?}"
        );
        let count_plan = explain_task_event_sql(&conn, &platform.count_sql, &platform.args);
        assert!(
            count_plan
                .iter()
                .any(|line| line.contains("MATERIALIZE mismatch_session_runs"))
                && count_plan
                    .iter()
                    .any(|line| line.contains("MATERIALIZE all_session_runs"))
                && count_plan
                    .iter()
                    .any(|line| line.contains("MATERIALIZE mismatch_task_ids")),
            "指定平台 COUNT 应物化平台归属集合，避免逐事件三路关联，实际计划：{count_plan:?}"
        );
        assert!(
            !count_plan.iter().any(|line| line.contains("LEFT-JOIN")),
            "指定平台 COUNT 不应再逐事件 LEFT JOIN 三张元数据表，实际计划：{count_plan:?}"
        );

        // 空查询：非仅失败命中仍走 (at, id) 排序索引并提前 LIMIT；仅失败命中按三态
        // 分别走 idx_task_event_state_at_id 并由 SQLite 有序归并，不得有全表扫描或临时排序。
        for (label, only_failed, platform) in
            [("all", false, None), ("platform", false, Some("bilibili"))]
        {
            let built = Db::task_event_search_sql("", only_failed, platform, 200, false);
            let mut hit_args = built.args.clone();
            hit_args.push(SqlValue::Integer(built.limit as i64));
            let plan = explain_task_event_sql(&conn, &built.hits_sql, &hit_args);
            assert!(
                plan.iter()
                    .any(|line| line.contains("idx_task_event_at_id")),
                "{label} 命中应使用 (at, id) 排序索引，实际计划：{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
                "{label} 命中不应全量临时排序，实际计划：{plan:?}"
            );
        }
        for (label, platform) in [("failed", None), ("platform+failed", Some("bilibili"))] {
            let built = Db::task_event_search_sql("", true, platform, 200, false);
            let mut hit_args = built.args.clone();
            hit_args.push(SqlValue::Integer(built.limit as i64));
            let plan = explain_task_event_sql(&conn, &built.hits_sql, &hit_args);
            assert!(
                plan.iter()
                    .filter(|line| line.contains("idx_task_event_state_at_id"))
                    .count()
                    >= 3,
                "{label} 命中应按 failed/interrupted/partial 分别使用状态排序索引，实际计划：{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|line| line.contains("idx_task_event_at_id")),
                "{label} 仅失败命中不得再强制完整时间索引扫描，实际计划：{plan:?}"
            );
            assert!(
                !plan.iter().any(|line| {
                    let tokens: Vec<_> = line.split_whitespace().collect();
                    tokens.windows(2).any(|pair| pair == ["SCAN", "task_event"])
                }),
                "{label} 不得全表扫描事件表，实际计划：{plan:?}"
            );
            assert!(
                plan.iter().any(|line| line.contains("MERGE (UNION ALL)")),
                "{label} 仅失败命中应由有序分支归并，实际计划：{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
                "{label} 仅失败命中不应再有临时排序，实际计划：{plan:?}"
            );
        }
    }

    fn seed_task_event_benchmark_fixture(db: &Db) {
        seed_task_event_benchmark_fixture_with_events(db, 100_000);
    }

    fn seed_task_event_benchmark_fixture_with_events(db: &Db, events: usize) {
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-perf', 'bilibili', '1', 'https://example.org/1', '主播', '房间', 1, 1);
             INSERT INTO task_history (id, kind, title, state, started_at)
             VALUES ('job:perf', 'post', 'perf', 'done', 1);
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 1000)
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             SELECT 's-' || x, 'rm-perf', x, 'finished', '/tmp/' || x || '.flv', 10, 1000 FROM n;
             DROP TRIGGER task_event_fts_ai;
             DROP TRIGGER task_event_fts_au;
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < {events})
             INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
             SELECT 'job:perf', 'session:s-' || (x % 1000 + 1), 'post', 'post', 'failed', 0,
                    'perf ' || x, x
               FROM n;"
        ))
        .unwrap();
    }

    /// 20 万事件跨平台分布夹具：`done` 全无失败、`sparse` 仅 16 条三态失败
    /// （含 huya 极稀有与 douyin 零命中失败）、`mixed` 约 1.38 万条三态混合失败。
    fn seed_task_event_distribution_fixture(db: &Db, events: usize, mode: &str) {
        assert_eq!(events, 200_000, "分布基准按 20 万事件构造");
        let updates = match mode {
            "done" => "",
            "sparse" => {
                "UPDATE task_event SET state = 'failed' WHERE at IN
                     (100000,100200,110000,110200,100400,100600,120400,150700);
                 UPDATE task_event SET state = 'interrupted' WHERE at IN
                     (130000,130200,140000,130400,140600);
                 UPDATE task_event SET state = 'partial' WHERE at IN
                     (160000,160200,160400);"
            }
            "mixed" => {
                "UPDATE task_event
                    SET state = CASE
                        WHEN at % 40 = 0 THEN 'failed'
                        WHEN at % 40 = 1 THEN 'interrupted'
                        WHEN at % 40 = 2 THEN 'partial'
                        ELSE 'done'
                    END
                  WHERE (at % 1000 + 1) <= 900;"
            }
            other => panic!("未知分布夹具 {other}"),
        };
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES
                ('rm-bili', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 1, 1),
                ('rm-douyu', 'douyu', '2', 'https://www.douyu.com/2', '主播乙', '房间乙', 1, 1),
                ('rm-huya', 'huya', '3', 'https://www.huya.com/3', '主播丙', '房间丙', 1, 1),
                ('rm-douyin', 'douyin', '4', 'https://live.douyin.com/4', '主播丁', '房间丁', 1, 1);
             INSERT INTO task_history (id, kind, title, state, started_at)
             VALUES ('job:perf', 'post', 'perf', 'done', 1);
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 1000)
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             SELECT 's-' || x,
                    CASE
                        WHEN x <= 400 THEN 'rm-bili'
                        WHEN x <= 700 THEN 'rm-douyu'
                        WHEN x <= 900 THEN 'rm-huya'
                        ELSE 'rm-douyin'
                    END,
                    x, 'finished', '/tmp/' || x || '.flv', 10, 1000 FROM n;
             DROP TRIGGER task_event_fts_ai;
             DROP TRIGGER task_event_fts_au;
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < {events})
             INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
             SELECT 'job:perf', 'session:s-' || (x % 1000 + 1), 'post', 'post', 'done', 0,
                    'perf ' || x, x
               FROM n;
             {updates}"
        ))
        .unwrap();
    }

    /// 旧版仅失败空查询命中 SQL（强制 idx_task_event_at_id），只用于基准对比计划/耗时与结果等价验证。
    fn legacy_failed_empty_hits_sql(platform: Option<&str>, limit: usize) -> TaskEventSearchSql {
        let limit = limit.clamp(1, 50_000);
        let mut args = Vec::new();
        let platform_index = platform.map(|value| {
            args.push(SqlValue::Text(value.trim().to_string()));
            args.len()
        });
        let limit_index = args.len() + 1;
        let base_filter = "WHERE e.state IN ('failed', 'interrupted', 'partial')
              AND (e.run_id IS NULL OR e.run_id NOT IN (
                  SELECT 'session:' || sa.id FROM record_session sa
                   WHERE sa.status = 'absorbed'
              ))";
        let hits_sql = if let Some(index) = platform_index {
            format!(
                "{TASK_EVENT_HIT_SELECT}
                   FROM task_event e INDEXED BY idx_task_event_at_id
                   {TASK_EVENT_METADATA_JOINS}
                   {base_filter}
                  AND (r.platform = ?{index} OR r.platform IS NULL)
                  ORDER BY e.at DESC, e.id DESC
                  LIMIT ?{limit_index}"
            )
        } else {
            format!(
                "{TASK_EVENT_HIT_SELECT}
                   FROM (
                       SELECT e.id, e.task_id, e.run_id, e.kind, e.stage, e.state, e.percent, e.message, e.at
                         FROM task_event e INDEXED BY idx_task_event_at_id
                         {base_filter}
                        ORDER BY e.at DESC, e.id DESC
                        LIMIT ?{limit_index}
                   ) e
                   {TASK_EVENT_METADATA_JOINS}
                  ORDER BY e.at DESC, e.id DESC"
            )
        };
        TaskEventSearchSql {
            count_sql: String::new(),
            hits_sql,
            args,
            limit,
        }
    }

    #[test]
    #[ignore = "20 万条事件及 5 万行导出计时基准，按需 --ignored --nocapture 运行"]
    fn task_event_search_200k_and_export_benchmark_prints_timings() {
        let (db, _path) = temp_db("task-event-search-perf-200k");
        let setup = std::time::Instant::now();
        seed_task_event_benchmark_fixture_with_events(&db, 200_000);
        eprintln!("200k fixture setup: {:?}", setup.elapsed());
        for (label, only_failed, platform, limit) in [
            ("all limit=200", false, None, 200),
            ("failed limit=200", true, None, 200),
            ("platform=bilibili limit=200", false, Some("bilibili"), 200),
            (
                "platform=bilibili+failed limit=200",
                true,
                Some("bilibili"),
                200,
            ),
            (
                "export platform=bilibili+failed limit=50000",
                true,
                Some("bilibili"),
                50_000,
            ),
        ] {
            let attempts = if limit > 200 { 2 } else { 3 };
            for attempt in 1..=attempts {
                let started = std::time::Instant::now();
                let result = db
                    .task_event_search("", only_failed, platform, limit)
                    .expect("基准检索失败");
                let elapsed = started.elapsed();
                assert_eq!(result.total, 200_000);
                assert_eq!(result.hits.len(), limit.min(200_000));
                assert_eq!(result.hits[0].task_id, "job:perf");
                assert_eq!(result.hits[0].session_id.as_deref(), Some("s-1"));
                assert_eq!(result.hits[0].platform.as_deref(), Some("bilibili"));
                eprintln!("{label} #{attempt}: {elapsed:?}");
            }
        }
    }

    fn run_task_event_count(db: &Db, built: &TaskEventSearchSql) -> (i64, std::time::Duration) {
        let started = std::time::Instant::now();
        let count = {
            let conn = db.lock();
            conn.query_row(
                &built.count_sql,
                rusqlite::params_from_iter(built.args.iter()),
                |row| row.get(0),
            )
            .expect("计数基准失败")
        };
        (count, started.elapsed())
    }

    fn run_task_event_hit_ids(
        db: &Db,
        built: &TaskEventSearchSql,
    ) -> (Vec<i64>, std::time::Duration) {
        let mut args = built.args.clone();
        args.push(SqlValue::Integer(built.limit as i64));
        let started = std::time::Instant::now();
        let ids = {
            let conn = db.lock();
            let mut stmt = conn.prepare(&built.hits_sql).expect("准备命中基准失败");
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    row.get::<_, i64>(0)
                })
                .expect("命中基准查询失败");
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .expect("收集命中基准失败")
        };
        (ids, started.elapsed())
    }

    fn run_real_task_event_query(
        db: &Db,
        platform: Option<&str>,
        limit: usize,
    ) -> (omnirec_ipc::TaskEventSearch, std::time::Duration) {
        let started = std::time::Instant::now();
        let result = db
            .with_task_event_index(|conn, ready| {
                Db::query_task_events(conn, "", true, platform, limit, ready)
            })
            .expect("真实 query_task_events 基准失败");
        (result, started.elapsed())
    }

    fn run_legacy_task_event_query(
        db: &Db,
        platform: Option<&str>,
        limit: usize,
    ) -> (omnirec_ipc::TaskEventSearch, std::time::Duration) {
        let started = std::time::Instant::now();
        let built = Db::task_event_search_sql("", true, platform, limit, false);
        let legacy = legacy_failed_empty_hits_sql(platform, limit);
        let result = {
            let conn = db.lock();
            let total: i64 = conn
                .query_row(
                    &built.count_sql,
                    rusqlite::params_from_iter(built.args.iter()),
                    |row| row.get(0),
                )
                .expect("旧路径计数基准失败");
            let mut args = legacy.args.clone();
            args.push(SqlValue::Integer(legacy.limit as i64));
            let mut stmt = conn
                .prepare(&legacy.hits_sql)
                .expect("准备旧路径命中基准失败");
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(args.iter()),
                    task_event_hit_from_row,
                )
                .expect("旧路径命中基准查询失败");
            let hits = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("收集旧路径命中基准失败");
            omnirec_ipc::TaskEventSearch { total, hits }
        };
        (result, started.elapsed())
    }

    #[test]
    #[ignore = "稀疏/混合/无失败/全失败与零命中平台的可重跑用时基准，按需 --ignored --nocapture 运行"]
    fn task_event_search_distribution_benchmark_prints_timings() {
        for mode in ["done", "sparse", "mixed"] {
            let (db, _path) = temp_db(&format!("task-event-search-dist-{mode}"));
            let setup = std::time::Instant::now();
            seed_task_event_distribution_fixture(&db, 200_000, mode);
            eprintln!("\n[{mode}] fixture setup: {:?}", setup.elapsed());
            for (label, platform) in [
                ("no-platform", None),
                ("platform=bilibili", Some("bilibili")),
                ("platform=douyu", Some("douyu")),
                ("platform=huya (rare)", Some("huya")),
                ("platform=douyin (zero-hit)", Some("douyin")),
            ] {
                let built = Db::task_event_search_sql("", true, platform, 200, false);
                let (count, count_elapsed) = run_task_event_count(&db, &built);
                let (new_ids, new_hits_elapsed) = run_task_event_hit_ids(&db, &built);
                let legacy = legacy_failed_empty_hits_sql(platform, 200);
                let (legacy_ids, legacy_hits_elapsed) = run_task_event_hit_ids(&db, &legacy);
                assert_eq!(
                    legacy_ids, new_ids,
                    "[{mode}] {label} 优化前后 200 命中 ID 顺序一致"
                );
                let (result, real_query200_elapsed) = run_real_task_event_query(&db, platform, 200);
                let (legacy_result, legacy_query200_elapsed) =
                    run_legacy_task_event_query(&db, platform, 200);
                assert_eq!(result.total, count);
                assert_eq!(legacy_result.total, count);
                assert_eq!(
                    result.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                    new_ids,
                    "[{mode}] {label} 真实 200 命中与 SQL 结果一致"
                );
                assert_eq!(
                    legacy_result
                        .hits
                        .iter()
                        .map(|hit| hit.id)
                        .collect::<Vec<_>>(),
                    legacy_ids,
                    "[{mode}] {label} 旧真实 200 命中与旧 SQL 结果一致"
                );
                assert_eq!(result.hits.len(), new_ids.len().min(200));
                assert_eq!(result.hits.len(), (count as usize).min(200));
                if mode == "done" {
                    assert_eq!(result.total, 0);
                }
                if mode == "sparse" {
                    let expected_total = match platform {
                        None => 16,
                        Some("bilibili") => 9,
                        Some("douyu") => 6,
                        Some("huya") => 1,
                        _ => 0,
                    };
                    assert_eq!(result.total, expected_total, "[sparse] {label}");
                }
                if platform == Some("douyin") {
                    assert_eq!(result.total, 0, "[{mode}] douyin 零命中失败");
                }
                if mode == "mixed" && platform.is_some() && platform != Some("douyin") {
                    assert!(result.total > 0 && result.total < 200_000);
                }
                let export_built = Db::task_event_search_sql("", true, platform, 50_000, false);
                let (export_ids, new_hits50k_elapsed) = run_task_event_hit_ids(&db, &export_built);
                let legacy_export = legacy_failed_empty_hits_sql(platform, 50_000);
                let (legacy_export_ids, legacy_hits50k_elapsed) =
                    run_task_event_hit_ids(&db, &legacy_export);
                assert_eq!(
                    legacy_export_ids, export_ids,
                    "[{mode}] {label} 优化前后 5 万导出行一致"
                );
                assert_eq!(export_ids.len(), (result.total as usize).min(50_000));
                let (export_result, real_query50k_elapsed) =
                    run_real_task_event_query(&db, platform, 50_000);
                let (legacy_export_result, legacy_query50k_elapsed) =
                    run_legacy_task_event_query(&db, platform, 50_000);
                assert_eq!(export_result.total, result.total);
                assert_eq!(legacy_export_result.total, result.total);
                assert_eq!(
                    export_result
                        .hits
                        .iter()
                        .map(|hit| hit.id)
                        .collect::<Vec<_>>(),
                    export_ids,
                    "[{mode}] {label} 真实 5 万命中与 SQL 结果一致"
                );
                assert_eq!(
                    legacy_export_result
                        .hits
                        .iter()
                        .map(|hit| hit.id)
                        .collect::<Vec<_>>(),
                    legacy_export_ids,
                    "[{mode}] {label} 旧真实 5 万命中与旧 SQL 结果一致"
                );
                eprintln!(
                    "[{mode}] {label}: count={count_elapsed:?} newHits200={new_hits_elapsed:?} legacyHits200={legacy_hits_elapsed:?} newHits50k={new_hits50k_elapsed:?} legacyHits50k={legacy_hits50k_elapsed:?} newQuery200={real_query200_elapsed:?} legacyQuery200={legacy_query200_elapsed:?} newQuery50k={real_query50k_elapsed:?} legacyQuery50k={legacy_query50k_elapsed:?} total={}",
                    result.total
                );
                if (mode == "sparse" || mode == "mixed")
                    && (platform.is_none() || platform == Some("douyin"))
                {
                    let conn = db.lock();
                    let new_plan = explain_task_event_sql(&conn, &built.hits_sql, &{
                        let mut args = built.args.clone();
                        args.push(SqlValue::Integer(built.limit as i64));
                        args
                    });
                    let legacy_plan = explain_task_event_sql(&conn, &legacy.hits_sql, &{
                        let mut args = legacy.args.clone();
                        args.push(SqlValue::Integer(legacy.limit as i64));
                        args
                    });
                    eprintln!("  new hits plan: {new_plan:?}");
                    eprintln!("  legacy hits plan: {legacy_plan:?}");
                }
            }
        }
        // 全失败单平台夹具补充零命中平台对照（其余同旧基准测试）。
        let (db, _path) = temp_db("task-event-search-dist-all-failed");
        let setup = std::time::Instant::now();
        seed_task_event_benchmark_fixture_with_events(&db, 200_000);
        eprintln!("\n[all_failed] fixture setup: {:?}", setup.elapsed());
        for (label, platform, expected_total) in [
            ("no-platform", None, 200_000i64),
            ("platform=bilibili", Some("bilibili"), 200_000),
            ("platform=douyu (zero-hit)", Some("douyu"), 0),
        ] {
            let built = Db::task_event_search_sql("", true, platform, 200, false);
            let (count, count_elapsed) = run_task_event_count(&db, &built);
            let (new_ids, new_hits_elapsed) = run_task_event_hit_ids(&db, &built);
            let legacy = legacy_failed_empty_hits_sql(platform, 200);
            let (legacy_ids, legacy_hits_elapsed) = run_task_event_hit_ids(&db, &legacy);
            assert_eq!(count, expected_total);
            assert_eq!(legacy_ids, new_ids);
            assert_eq!(new_ids.len(), expected_total.min(200) as usize);
            let (result, real_query200_elapsed) = run_real_task_event_query(&db, platform, 200);
            let (legacy_result, legacy_query200_elapsed) =
                run_legacy_task_event_query(&db, platform, 200);
            assert_eq!(result.total, expected_total);
            assert_eq!(legacy_result.total, expected_total);
            assert_eq!(result.hits.len(), expected_total.min(200) as usize);
            assert_eq!(
                result.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                new_ids
            );
            assert_eq!(
                legacy_result
                    .hits
                    .iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>(),
                legacy_ids
            );
            let export_built = Db::task_event_search_sql("", true, platform, 50_000, false);
            let (export_ids, new_hits50k_elapsed) = run_task_event_hit_ids(&db, &export_built);
            let legacy_export = legacy_failed_empty_hits_sql(platform, 50_000);
            let (legacy_export_ids, legacy_hits50k_elapsed) =
                run_task_event_hit_ids(&db, &legacy_export);
            assert_eq!(legacy_export_ids, export_ids);
            assert_eq!(export_ids.len(), expected_total.min(50_000) as usize);
            let (export_result, real_query50k_elapsed) =
                run_real_task_event_query(&db, platform, 50_000);
            let (legacy_export_result, legacy_query50k_elapsed) =
                run_legacy_task_event_query(&db, platform, 50_000);
            assert_eq!(export_result.total, expected_total);
            assert_eq!(legacy_export_result.total, expected_total);
            assert_eq!(
                export_result
                    .hits
                    .iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>(),
                export_ids
            );
            assert_eq!(
                legacy_export_result
                    .hits
                    .iter()
                    .map(|hit| hit.id)
                    .collect::<Vec<_>>(),
                legacy_export_ids
            );
            eprintln!(
                "[all_failed] {label}: count={count_elapsed:?} newHits200={new_hits_elapsed:?} legacyHits200={legacy_hits_elapsed:?} newHits50k={new_hits50k_elapsed:?} legacyHits50k={legacy_hits50k_elapsed:?} newQuery200={real_query200_elapsed:?} legacyQuery200={legacy_query200_elapsed:?} newQuery50k={real_query50k_elapsed:?} legacyQuery50k={legacy_query50k_elapsed:?} total={}",
                result.total
            );
            if platform.is_none() {
                let conn = db.lock();
                let new_plan = explain_task_event_sql(&conn, &built.hits_sql, &{
                    let mut args = built.args.clone();
                    args.push(SqlValue::Integer(built.limit as i64));
                    args
                });
                let legacy_plan = explain_task_event_sql(&conn, &legacy.hits_sql, &{
                    let mut args = legacy.args.clone();
                    args.push(SqlValue::Integer(legacy.limit as i64));
                    args
                });
                eprintln!("  new hits plan: {new_plan:?}");
                eprintln!("  legacy hits plan: {legacy_plan:?}");
            }
        }
    }

    #[test]
    #[ignore = "本地合成并发基准：稀疏失败与零命中平台检索和写入争用同一连接，按需 --ignored --nocapture 运行"]
    fn task_event_search_sparse_lock_contention_benchmark_prints_timings() {
        let (db, _path) = temp_db("task-event-search-sparse-lock-contention");
        let db = std::sync::Arc::new(db);
        seed_task_event_distribution_fixture(&db, 200_000, "sparse");
        for (label, platform, expected_total) in [
            ("solo sparse failed", None, 16i64),
            ("solo zero-hit failed", Some("douyin"), 0),
        ] {
            let started = std::time::Instant::now();
            let result = db.task_event_search("", true, platform, 200).unwrap();
            assert_eq!(result.total, expected_total);
            assert_eq!(result.hits.len(), expected_total.min(200) as usize);
            eprintln!("{label}: {:?}", started.elapsed());
        }

        let writer_db = db.clone();
        let writer = std::thread::spawn(move || {
            for n in 0..300 {
                writer_db
                    .task_event(&omnirec_ipc::TaskEvent {
                        id: 0,
                        task_id: "job:perf".into(),
                        run_id: Some(format!("session:s-{}", n % 1000 + 1)),
                        kind: "post".into(),
                        stage: "post".into(),
                        state: "failed".into(),
                        percent: 0,
                        message: Some(format!("concurrent sparse write {n}")),
                        at: 200_000 + n,
                    })
                    .unwrap();
            }
        });
        let mut no_platform_timings = Vec::new();
        let mut zero_hit_timings = Vec::new();
        for round in 0..40 {
            let expected_platform_total = 0;
            let zero_start = std::time::Instant::now();
            let zero = db
                .task_event_search("", true, Some("douyin"), 200)
                .expect("零命中并发检索失败");
            zero_hit_timings.push(zero_start.elapsed());
            assert_eq!(zero.total, expected_platform_total);
            assert!(zero.hits.is_empty());

            let no_start = std::time::Instant::now();
            let no_platform = db
                .task_event_search("", true, None, 200)
                .expect("稀疏并发检索失败");
            no_platform_timings.push(no_start.elapsed());
            assert!(no_platform.total >= 16);
            assert_eq!(
                no_platform.hits.len(),
                (no_platform.total as usize).min(200)
            );
            if round == 39 {
                let export_start = std::time::Instant::now();
                let export = db.task_event_search("", true, None, 50_000).unwrap();
                assert_eq!(export.total, no_platform.total);
                assert_eq!(export.hits.len(), export.total as usize);
                eprintln!(
                    "concurrent sparse export50k: {:?} total={}",
                    export_start.elapsed(),
                    export.total
                );
            }
            std::thread::yield_now();
        }
        writer.join().expect("并发写入线程异常");
        for (label, mut timings) in [
            ("solo/failed no-platform", no_platform_timings),
            ("zero-hit platform", zero_hit_timings),
        ] {
            timings.sort();
            let avg = timings.iter().sum::<std::time::Duration>() / timings.len() as u32;
            eprintln!(
                "under concurrent writes {label}: avg={avg:?} p95={:?} max={:?}",
                timings[timings.len() * 95 / 100],
                timings.last().unwrap()
            );
        }
    }

    #[test]
    #[ignore = "本地合成并发基准：写入与检索争用同一连接时记录等待，按需 --ignored --nocapture 运行"]
    fn task_event_search_lock_contention_benchmark_prints_timings() {
        let (db, _path) = temp_db("task-event-search-lock-contention");
        let db = std::sync::Arc::new(db);
        seed_task_event_benchmark_fixture(&db);
        let reader_db = db.clone();
        let baseline_start = std::time::Instant::now();
        let baseline = reader_db
            .task_event_search("", false, Some("bilibili"), 200)
            .unwrap();
        assert_eq!(baseline.total, 100_000);
        eprintln!("solo search: {:?}", baseline_start.elapsed());

        let writer_db = db.clone();
        let writer = std::thread::spawn(move || {
            for n in 0..300 {
                writer_db
                    .task_event(&omnirec_ipc::TaskEvent {
                        id: 0,
                        task_id: "job:perf".into(),
                        run_id: Some(format!("session:s-{}", n % 1000 + 1)),
                        kind: "post".into(),
                        stage: "post".into(),
                        state: "failed".into(),
                        percent: 0,
                        message: Some(format!("concurrent write {n}")),
                        at: 200_000 + n,
                    })
                    .unwrap();
            }
        });
        let mut timings = Vec::new();
        for _ in 0..40 {
            let started = std::time::Instant::now();
            let result = db
                .task_event_search("", true, Some("bilibili"), 200)
                .expect("并发检索失败");
            timings.push(started.elapsed());
            assert!(result.total >= 100_000);
            assert_eq!(result.hits.len(), 200);
            std::thread::yield_now();
        }
        writer.join().expect("并发写入线程异常");
        timings.sort();
        let avg = timings.iter().sum::<std::time::Duration>() / timings.len() as u32;
        eprintln!(
            "under concurrent writes: avg={:?} p95={:?} max={:?}",
            avg,
            timings[timings.len() * 95 / 100],
            timings.last().unwrap()
        );
    }

    #[test]
    #[ignore = "输出任务事件检索真实 SQL 的 EXPLAIN QUERY PLAN，按需 --ignored --nocapture 运行"]
    fn task_event_search_explain_plans_prints_plans() {
        let (db, _path) = temp_db("task-event-search-explain");
        let conn = db.lock();
        for (label, query, only_failed, platform) in [
            ("all", "", false, None),
            ("failed", "", true, None),
            ("platform=bilibili", "", false, Some("bilibili")),
            ("platform=bilibili+failed", "", true, Some("bilibili")),
            ("like-query", "perf", false, Some("bilibili")),
        ] {
            let built = Db::task_event_search_sql(query, only_failed, platform, 200, true);
            let count_plan = explain_task_event_sql(&conn, &built.count_sql, &built.args);
            let mut hit_args = built.args.clone();
            hit_args.push(SqlValue::Integer(built.limit as i64));
            let hits_plan = explain_task_event_sql(&conn, &built.hits_sql, &hit_args);
            eprintln!("[{label}] COUNT PLAN:");
            for line in count_plan {
                eprintln!("  {line}");
            }
            eprintln!("[{label}] HITS PLAN:");
            for line in hits_plan {
                eprintln!("  {line}");
            }
        }
    }

    #[test]
    #[ignore = "1000 组/100000 条事件检索计时基准，按需 --ignored --nocapture 运行"]
    fn task_event_search_performance_benchmark_prints_timings() {
        let (db, _path) = temp_db("task-event-search-perf-benchmark");
        let setup = std::time::Instant::now();
        seed_task_event_benchmark_fixture(&db);
        eprintln!("fixture setup: {:?}", setup.elapsed());
        for (label, platform, only_failed) in [
            ("all", None, false),
            ("failed", None, true),
            ("platform=bilibili", Some("bilibili"), false),
            ("platform=bilibili+failed", Some("bilibili"), true),
        ] {
            for attempt in 1..=3 {
                let started = std::time::Instant::now();
                let result = db
                    .task_event_search("", only_failed, platform, 200)
                    .expect("基准检索失败");
                let elapsed = started.elapsed();
                assert_eq!(result.total, 100_000);
                assert_eq!(result.hits.len(), 200);
                assert_eq!(result.hits[0].task_id, "job:perf");
                assert_eq!(result.hits[0].session_id.as_deref(), Some("s-1"));
                assert_eq!(result.hits[0].room_id.as_deref(), Some("rm-perf"));
                assert_eq!(result.hits[0].platform.as_deref(), Some("bilibili"));
                eprintln!("{label} #{attempt}: {elapsed:?}");
            }
        }
    }

    #[test]
    fn task_event_search_matches_english_labels_and_short_chinese() {
        let (db, _path) = temp_db("task-event-search-labels");
        for (stage, state, message, at) in [
            ("thumbnail", "done", "封面生成完成", 10),
            ("postprocessing", "failed", "transcode failed", 20),
            ("recording", "done", "录制开始", 30),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: format!("task:{at}"),
                run_id: Some(format!("task:{at}")),
                kind: "post".into(),
                stage: stage.into(),
                state: state.into(),
                percent: 100,
                message: Some(message.into()),
                at,
            })
            .expect("写事件失败");
        }

        let cover = db
            .task_event_search("Cover", false, None, 100)
            .expect("检索失败");
        assert_eq!(cover.total, 1);
        assert_eq!(cover.hits[0].stage, "thumbnail");

        let post = db
            .task_event_search("Post-processing", false, None, 100)
            .expect("检索失败");
        assert_eq!(post.total, 1);
        assert_eq!(post.hits[0].stage, "postprocessing");

        // 中文两个字低于 trigram 下限，必须靠阶段/状态枚举命中。
        let short = db
            .task_event_search("录制", false, None, 100)
            .expect("检索失败");
        assert_eq!(short.total, 1);
        assert_eq!(short.hits[0].stage, "recording");
    }

    #[test]
    fn task_event_search_matches_localized_media_repair_stages_fts_and_like() {
        let (db, _path) = temp_db("task-event-search-media-repair");
        seed_media(&db);
        for (task_id, run_id, stage, state, message, at) in [
            (
                "phase:check",
                Some("session:s-a1"),
                "checking_media",
                "failed",
                "alpha body",
                100,
            ),
            (
                "phase:repair-douyu",
                Some("session:s-b1"),
                "internal_repair",
                "done",
                "beta body",
                200,
            ),
            (
                "phase:repair-bili",
                Some("session:s-a1"),
                "internal_repair",
                "failed",
                "gamma body",
                300,
            ),
            (
                "phase:repair-orphan",
                None,
                "internal_repair",
                "failed",
                "delta body",
                400,
            ),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task_id.into(),
                run_id: run_id.map(str::to_string),
                kind: "record".into(),
                stage: stage.into(),
                state: state.into(),
                percent: 100,
                message: Some(message.into()),
                at,
            })
            .expect("写事件失败");
        }

        let find = |query: &str, only_failed: bool, platform: Option<&str>, limit: usize| {
            db.task_event_search(query, only_failed, platform, limit)
                .expect("检索失败")
        };
        // 阶段名通过中英文标签命中，事件正文不包含检索词；长词走 FTS。
        let zh_check = find("检查录像", false, None, 100);
        assert_eq!((zh_check.total, zh_check.hits.len()), (1, 1));
        assert_eq!(zh_check.hits[0].stage, "checking_media");
        let zh_repair = find("录像修复", false, None, 100);
        assert_eq!((zh_repair.total, zh_repair.hits.len()), (3, 3));
        assert!(zh_repair
            .hits
            .iter()
            .all(|hit| hit.stage == "internal_repair"));
        let en_check = find("Checking recording", false, None, 100);
        assert_eq!((en_check.total, en_check.hits.len()), (1, 1));
        assert_eq!(en_check.hits[0].stage, "checking_media");
        let en_repair = find("Recording repair", false, None, 100);
        assert_eq!((en_repair.total, en_repair.hits.len()), (3, 3));
        assert!(en_repair
            .hits
            .iter()
            .all(|hit| hit.stage == "internal_repair"));

        // 两字中文低于 trigram 下限，走 LIKE 回退 + 阶段枚举，同样不依赖正文。
        let like_check = find("检查", false, None, 100);
        assert_eq!((like_check.total, like_check.hits.len()), (1, 1));
        assert_eq!(like_check.hits[0].stage, "checking_media");
        let like_repair = find("修复", false, None, 100);
        assert_eq!((like_repair.total, like_repair.hits.len()), (3, 3));
        assert!(like_repair
            .hits
            .iter()
            .all(|hit| hit.stage == "internal_repair"));

        // 平台筛选沿用房间归属，并保留无平台归属的历史事件。
        let bili_repair = find("录像修复", false, Some("bilibili"), 100);
        assert_eq!(bili_repair.total, 2);
        assert_eq!(
            bili_repair
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["phase:repair-orphan", "phase:repair-bili"]
        );
        let douyu_repair = find("录像修复", false, Some("douyu"), 100);
        assert_eq!(douyu_repair.total, 2);
        assert_eq!(
            douyu_repair
                .hits
                .iter()
                .map(|hit| hit.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["phase:repair-orphan", "phase:repair-douyu"]
        );
        let bili_failed = find("录像修复", true, Some("bilibili"), 100);
        assert_eq!(bili_failed.total, 2);
        assert!(bili_failed.hits.iter().all(|hit| hit.state == "failed"));

        // FTS 缺失时自动退回 LIKE，阶段映射命中语义保持一致。
        db.exec_batch_for_test("DROP TABLE task_event_fts;")
            .unwrap();
        let fallback = find("Recording repair", false, None, 100);
        assert_eq!((fallback.total, fallback.hits.len()), (3, 3));
        assert!(fallback
            .hits
            .iter()
            .all(|hit| hit.stage == "internal_repair"));
        let fallback_platform = find("检查录像", true, Some("bilibili"), 100);
        assert_eq!(fallback_platform.total, 1);
        assert_eq!(fallback_platform.hits[0].task_id.as_str(), "phase:check");
    }

    #[test]
    fn task_event_fts_backfills_old_events_once() {
        let (db, _path) = temp_db("task-event-fts-backfill");
        db.task_event(&omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "post:s-a1".into(),
            run_id: Some("session:s-a1".into()),
            kind: "post".into(),
            stage: "thumbnail".into(),
            state: "done".into(),
            percent: 100,
            message: Some("封面回填".into()),
            at: 10,
        })
        .expect("写事件失败");
        // 模拟升级前的老库：事件已经在，但索引为空且没有回填标记。
        db.lock()
            .execute(
                "DELETE FROM app_setting WHERE key = 'db.task_event_fts_v1'",
                [],
            )
            .expect("清标记失败");
        db.lock()
            .execute("DELETE FROM task_event_fts", [])
            .expect("清索引失败");
        // 索引不可用时退回 LIKE，不能因为 FTS 缺失就返回 0 条。
        db.fts_ready
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            db.task_event_search("封面回填", false, None, 100)
                .expect("检索失败")
                .total,
            1
        );
        db.fts_ready
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            db.task_event_search("封面回填", false, None, 100)
                .expect("检索失败")
                .total,
            0
        );

        assert_eq!(db.ensure_task_event_fts().expect("回填失败"), 1);
        assert_eq!(
            db.task_event_search("封面回填", false, None, 100)
                .expect("检索失败")
                .total,
            1
        );
        // 标记写入后再次打开不再重复扫全表。
        assert_eq!(db.ensure_task_event_fts().expect("回填失败"), 0);
    }

    #[test]
    fn broken_task_event_index_allows_startup_writes_and_later_backfill() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("omnirec.db");
        let db = Db::open(&path).unwrap();
        db.lock()
            .execute_batch(
                "DROP TABLE task_event_fts;
                 CREATE TABLE task_event_fts (unrelated TEXT);",
            )
            .unwrap();
        drop(db);

        let db = Db::open(&path).unwrap();
        assert!(!db.fts_ready.load(std::sync::atomic::Ordering::Relaxed));
        db.task_event(&omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "post:legacy".into(),
            run_id: Some("session:legacy".into()),
            kind: "post".into(),
            stage: "thumbnail".into(),
            state: "failed".into(),
            percent: 0,
            message: Some("fallback evidence".into()),
            at: 10,
        })
        .unwrap();
        assert_eq!(
            db.task_event_search("fallback evidence", true, None, 10)
                .unwrap()
                .total,
            1
        );
        db.lock().execute("DROP TABLE task_event_fts", []).unwrap();
        drop(db);

        let db = Db::open(&path).unwrap();
        assert!(db.fts_ready.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            db.task_event_search("fallback evidence", true, None, 10)
                .unwrap()
                .total,
            1
        );
    }

    #[test]
    fn task_event_search_recovers_from_a_missing_index_without_restart() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("omnirec.db");
        let db = Db::open(&path).unwrap();
        let mut event = omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "phase:recovery".into(),
            run_id: Some("session:recovery".into()),
            kind: "post".into(),
            stage: "thumbnail".into(),
            state: "failed".into(),
            percent: 0,
            message: Some("before index outage".into()),
            at: 10,
        };
        db.task_event(&event).unwrap();
        let before = db
            .task_event_search("index outage", true, None, 10)
            .unwrap();
        assert_eq!(before.total, 1);

        // 保留三个触发器，检索降级也要解除它们对后续事件写入的影响。
        db.exec_batch_for_test("DROP TABLE task_event_fts").unwrap();
        let fallback = db
            .task_event_search("index outage", true, None, 10)
            .unwrap();
        assert_eq!(fallback.total, 1);
        assert_eq!(fallback.hits[0].id, before.hits[0].id);
        assert!(!db.fts_ready.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(db.get_setting("db.task_event_fts_v1").unwrap(), None);

        event.message = Some("after index outage".into());
        event.at = 11;
        db.task_event(&event).unwrap();
        let fallback = db.task_event_search("index outage", true, None, 1).unwrap();
        assert_eq!(fallback.total, 2);
        assert_eq!(
            fallback.hits[0].message.as_deref(),
            Some("after index outage")
        );
        drop(db);

        let db = Db::open(&path).unwrap();
        assert!(db.fts_ready.load(std::sync::atomic::Ordering::Relaxed));
        let restored = db
            .task_event_search("index outage", true, None, 10)
            .unwrap();
        assert_eq!(restored.total, 2);
        assert_eq!(restored.hits[1].id, before.hits[0].id);
    }

    #[test]
    fn task_event_writes_recover_when_the_index_fails_before_any_search() {
        let folder = tempfile::tempdir().unwrap();
        let db = Db::open(&folder.path().join("omnirec.db")).unwrap();
        let event = omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "phase:retry".into(),
            run_id: Some("session:retry".into()),
            kind: "post".into(),
            stage: "thumbnail".into(),
            state: "done".into(),
            percent: 100,
            message: Some("runtime index retry".into()),
            at: 10,
        };
        db.exec_batch_for_test(
            "CREATE TRIGGER reject_event BEFORE INSERT ON task_event BEGIN
                 SELECT RAISE(ABORT, 'event constraint');
             END;",
        )
        .unwrap();
        assert!(db.task_event(&event).is_err());
        assert!(db.fts_ready.load(std::sync::atomic::Ordering::Relaxed));
        db.exec_batch_for_test(
            "DROP TRIGGER reject_event;
             DROP TABLE task_event_fts;
             CREATE TABLE task_event_fts (unrelated TEXT);",
        )
        .unwrap();
        db.task_event(&event).unwrap();
        assert!(!db.fts_ready.load(std::sync::atomic::Ordering::Relaxed));
        let result = db
            .task_event_search("index retry", false, None, 10)
            .unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(result.hits[0].message.as_deref(), event.message.as_deref());
    }

    #[test]
    fn task_event_pruning_retries_the_transaction_after_index_failure() {
        let folder = tempfile::tempdir().unwrap();
        let db = Db::open(&folder.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO task_event (task_id, kind, stage, state, percent, message, at)
             VALUES ('phase:old', 'post', 'thumbnail', 'done', 100, 'old event', 10),
                    ('phase:new', 'post', 'thumbnail', 'done', 100, 'new event', 30);
             DROP TABLE task_event_fts;",
        )
        .unwrap();
        let pruned = db.prune_task_data(20, 2, 2, 2).unwrap();
        assert_eq!(pruned.events, 1);
        let remaining = db.task_event_search("event", false, None, 10).unwrap();
        assert_eq!(remaining.total, 1);
        assert_eq!(remaining.hits[0].message.as_deref(), Some("new event"));
    }

    #[test]
    fn task_events_keeps_the_newest_events_when_capped() {
        let (db, _path) = temp_db("task-event-newest");
        for at in 1..=5 {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: "post:s1".into(),
                run_id: Some("session:s1".into()),
                kind: "post".into(),
                stage: "postprocessing".into(),
                state: "running".into(),
                percent: at * 10,
                message: None,
                at,
            })
            .expect("写事件失败");
        }
        let events = db
            .task_event_page(&["session:s1".into()], None, 3)
            .expect("读事件失败")
            .events;
        assert_eq!(events.len(), 3);
        assert_eq!(events.first().map(|event| event.at), Some(3));
        assert_eq!(events.last().map(|event| event.at), Some(5));
    }

    #[test]
    fn task_event_page_walks_older_with_a_stable_cursor() {
        let (db, _path) = temp_db("task-event-page");
        for at in 1..=5 {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: "post:s1".into(),
                run_id: Some("session:s1".into()),
                kind: "post".into(),
                stage: "postprocessing".into(),
                state: "running".into(),
                percent: at * 10,
                message: None,
                at,
            })
            .expect("写事件失败");
        }
        let first = db
            .task_event_page(&["session:s1".into()], None, 2)
            .expect("读第一页失败");
        assert!(first.has_more);
        assert_eq!(
            first
                .events
                .iter()
                .map(|event| event.at)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );

        let oldest = first.events.first().expect("第一页为空");
        let second = db
            .task_event_page(&["session:s1".into()], Some((oldest.at, oldest.id)), 2)
            .expect("读第二页失败");
        assert!(second.has_more);
        assert_eq!(
            second
                .events
                .iter()
                .map(|event| event.at)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );

        let oldest = second.events.first().expect("第二页为空");
        let last = db
            .task_event_page(&["session:s1".into()], Some((oldest.at, oldest.id)), 2)
            .expect("读最后一页失败");
        assert!(!last.has_more);
        assert_eq!(
            last.events.iter().map(|event| event.at).collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn task_event_after_fills_a_burst_and_keeps_backdated_insertions() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let ids: Vec<String> = vec!["session:parent".into(), "session:clip".into()];
        let append = |sequence: i64| {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: "post:fixture".into(),
                run_id: Some(ids[sequence as usize % ids.len()].clone()),
                kind: "post".into(),
                stage: "postprocessing".into(),
                state: "running".into(),
                percent: 0,
                message: Some(sequence.to_string()),
                at: 500 - sequence,
            })
            .unwrap();
        };
        for seq in 1..=200 {
            append(seq);
        }
        let initial = db.task_event_page(&ids, None, 200).unwrap();
        let watermark = initial.events.iter().map(|event| event.id).max().unwrap();
        for seq in 201..=450 {
            append(seq);
        }
        let page = db.task_event_after(&ids, watermark, 200).unwrap();
        assert_eq!(page.events.len(), 200);
        assert!(page.has_more);
        let next = db
            .task_event_after(&ids, page.events.last().unwrap().id, 200)
            .unwrap();
        assert_eq!(next.events.len(), 50);
        assert!(!next.has_more);
        let received: Vec<i64> = page
            .events
            .iter()
            .chain(&next.events)
            .map(|event| event.message.as_deref().unwrap().parse().unwrap())
            .collect();
        assert_eq!(received, (201..=450).collect::<Vec<_>>());
    }

    #[test]
    fn task_events_batches_run_ids_under_the_bind_limit() {
        let (db, _path) = temp_db("task-event-chunks");
        let ids: Vec<String> = (0..1_200).map(|i| format!("session:{i}")).collect();
        // 只给最后一个 Run 写事件；1200 个 IN 绑定必须自动分组，不能直接报错。
        db.task_event(&omnirec_ipc::TaskEvent {
            id: 0,
            task_id: "phase:thumbnail:1199".into(),
            run_id: Some("session:1199".into()),
            kind: "thumbnail".into(),
            stage: "thumbnail".into(),
            state: "done".into(),
            percent: 100,
            message: None,
            at: 1,
        })
        .expect("写事件失败");
        let events = db
            .task_event_page(&ids, None, 100)
            .expect("分批读事件失败")
            .events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].run_id.as_deref(), Some("session:1199"));
    }

    #[test]
    fn task_history_keeps_more_than_five_hundred_for_task_center() {
        let (db, _path) = temp_db("task-history-cap");
        {
            let conn = db.lock();
            let mut stmt = conn
                .prepare(
                    "INSERT INTO task_history (id, kind, title, state, started_at, finished_at)
                     VALUES (?1, 'post', 'clip', 'done', ?2, ?2)",
                )
                .expect("prepare");
            for i in 0..600 {
                stmt.execute(params![format!("t{i}"), i])
                    .expect("insert task");
            }
        }
        let history = db.task_history(600).expect("read history");
        assert_eq!(history.len(), 600);
        assert_eq!(history[0].started_at, 599);
    }

    #[test]
    fn queued_tasks_are_interrupted_on_startup() {
        let (db, _path) = temp_db("task-queued-interrupted");
        db.lock()
            .execute_batch(
                "INSERT INTO task_history (id, kind, title, state, started_at, queued_at)
                 VALUES ('running-1', 'post', 'a', 'running', 10, 10),
                        ('queued-1', 'post', 'b', 'queued', 20, 20),
                        ('done-1', 'post', 'c', 'done', 30, 30);",
            )
            .expect("播种任务失败");

        assert_eq!(db.mark_tasks_interrupted().expect("标记中断失败"), 2);
        let history = db.task_history(10).expect("读任务历史失败");
        let state = |id: &str| {
            history
                .iter()
                .find(|task| task.id == id)
                .map(|task| task.state.as_str())
        };
        assert_eq!(state("running-1"), Some("interrupted"));
        assert_eq!(state("queued-1"), Some("interrupted"));
        assert_eq!(state("done-1"), Some("done"));
    }

    #[test]
    fn prunes_old_tasks_but_never_running_ones() {
        let (db, _path) = temp_db("task-prune");
        db.lock()
            .execute_batch(
                "INSERT INTO task_history (id, kind, title, state, started_at, finished_at)
                 VALUES ('old', 'post', 'old', 'done', 100, 100),
                        ('running', 'post', 'running', 'running', 100, NULL),
                        ('recent', 'post', 'recent', 'done', 2_000, 2_000);",
            )
            .expect("seed tasks");
        for (task, run, at) in [
            ("old", "session:1", 100),
            ("running", "session:2", 100),
            ("recent", "session:3", 2_000),
            ("gone", "session:4", 100),
        ] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task.into(),
                run_id: Some(run.into()),
                kind: "post".into(),
                stage: "post".into(),
                state: "done".into(),
                percent: 100,
                message: None,
                at,
            })
            .expect("seed event");
        }

        let pruned = db
            .prune_task_data(1_000, 1, 10, 2)
            .expect("prune task data");
        assert_eq!(pruned.history, 1);
        assert_eq!(pruned.events, 2);

        let history = db.task_history(10).expect("read history");
        let ids: Vec<&str> = history.iter().map(|task| task.id.as_str()).collect();
        assert_eq!(ids, vec!["recent"]);
        let running: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM task_history WHERE id = 'running'",
                [],
                |row| row.get(0),
            )
            .expect("read running");
        assert_eq!(running, 1);
        let events: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM task_event", [], |row| row.get(0))
            .expect("read events");
        assert_eq!(events, 2, "保留任务的旧事件线不能被时间窗口误删");
    }

    #[test]
    fn prune_keeps_five_hundred_recent_history_task_timelines() {
        let (db, _path) = temp_db("task-prune-keep-500");
        let conn = db.lock();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 1..=501 {
            tx.execute(
                "INSERT INTO task_history (id, kind, title, state, started_at, finished_at)
                 VALUES (?1, 'post', 'clip', 'done', ?2, ?2)",
                params![format!("t{i}"), i],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
                 VALUES (?1, 'session:1', 'post', 'post', 'done', 100, NULL, ?2)",
                params![format!("t{i}"), i],
            )
            .unwrap();
        }
        // 真孤儿事件（已不在 task_history 且早于 cutoff）仍应清掉。
        tx.execute(
            "INSERT INTO task_event (task_id, run_id, kind, stage, state, percent, message, at)
             VALUES ('gone', 'session:1', 'post', 'post', 'done', 100, NULL, 10)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(conn);

        let pruned = db
            .prune_task_data(1_000, 500, 1_000, 1_000)
            .expect("prune task data");
        assert_eq!(pruned.history, 1);
        let conn = db.lock();
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_event WHERE task_id LIKE 't%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 500, "keep_recent 保留历史任务的事件线必须完整保留");
        let oldest_removed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_event WHERE task_id = 't1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(oldest_removed, 0);
        let newest_kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_event WHERE task_id = 't501'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(newest_kept, 1);
        let gone: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_event WHERE task_id = 'gone'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gone, 0, "孤立旧事件仍应清理");
    }

    #[test]
    fn migrate_rolls_back_all_columns_when_backfill_fails() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE record_session (
                id TEXT PRIMARY KEY,
                room_id TEXT,
                started_at INTEGER,
                duration_ms INTEGER,
                status TEXT,
                reason TEXT,
                file_size INTEGER,
                quality TEXT
             );
             CREATE TABLE task_history (id TEXT PRIMARY KEY);
             CREATE TABLE room (id TEXT PRIMARY KEY);
             INSERT INTO room (id) VALUES ('rm');
             CREATE TRIGGER block_backfill BEFORE UPDATE ON room BEGIN
                 SELECT RAISE(ABORT, 'boom');
             END;",
        )
        .unwrap();
        let err = migrate(&conn).expect_err("回填失败应回滚全部迁移");
        assert!(err.to_string().contains("boom"), "{err}");
        let has_column = |table: &str, column: &str| {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            names.iter().any(|name| name == column)
        };
        assert!(!has_column("record_session", "danmaku_path"));
        assert!(!has_column("record_session", "burn_state"));
        assert!(!has_column("record_session", "capture_closed_at"));
        assert!(!has_column("task_history", "queued_at"));
        assert!(!has_column("room", "last_session_id"));
        assert!(!has_column("room", "title_include"));
        assert!(!has_column("room", "online_written_at"));
    }

    #[test]
    fn delete_credential_rolls_back_all_tables_on_failure() {
        let (db, _path) = temp_db("credential-delete-tx");
        db.lock()
            .execute_batch(
                "INSERT INTO credential (platform, cookie, updated_at)
                 VALUES ('douyu', 'cookie', 1);
                 INSERT INTO credential_refresh (platform, checked_at, outcome)
                 VALUES ('douyu', 1, 'ok');
                 INSERT INTO credential_secret (platform, refresh_token, device_id, updated_at)
                 VALUES ('douyu', 'rt', 'did', 1);
                 CREATE TRIGGER block_secret_delete BEFORE DELETE ON credential_secret
                 WHEN OLD.platform = 'douyu' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();
        let err = db
            .delete_credential("douyu")
            .expect_err("删除长期凭据失败时整个删除必须回滚");
        assert!(err.to_string().contains("boom"), "{err}");
        let count = |table: &str| -> i64 {
            db.lock()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        assert_eq!(count("credential"), 1);
        assert_eq!(count("credential_refresh"), 1);
        assert_eq!(count("credential_secret"), 1);

        db.lock()
            .execute_batch("DROP TRIGGER block_secret_delete;")
            .unwrap();
        db.delete_credential("douyu").unwrap();
        assert_eq!(count("credential"), 0);
        assert_eq!(count("credential_refresh"), 0);
        assert_eq!(count("credential_secret"), 0);
    }

    #[test]
    fn keeps_phase_events_while_pruning_orphan_events() {
        let (db, _path) = temp_db("task-prune-phase");
        db.lock()
            .execute(
                "INSERT INTO task_history (id, kind, title, state, started_at, finished_at)
                 VALUES ('job:1', 'post', 'clip', 'done', 2_000, 2_000)",
                [],
            )
            .expect("seed task");
        for (task, at) in [("job:1", 2_000), ("phase:post:s1", 2_000), ("gone", 2_000)] {
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: task.into(),
                run_id: Some("session:s1".into()),
                kind: "post".into(),
                stage: "post".into(),
                state: "done".into(),
                percent: 100,
                message: None,
                at,
            })
            .expect("seed event");
        }

        let pruned = db
            .prune_task_data(1_000, 10, 10, 10)
            .expect("prune task data");
        assert_eq!(pruned.history, 0);
        assert_eq!(pruned.events, 1);
        let phases: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM task_event WHERE task_id LIKE 'phase:%'",
                [],
                |row| row.get(0),
            )
            .expect("count phase events");
        assert_eq!(phases, 1);
    }

    #[test]
    fn prunes_task_history_and_events_to_hard_caps() {
        let (db, _path) = temp_db("task-prune-caps");
        for i in 0..5 {
            db.lock()
                .execute(
                    "INSERT INTO task_history (id, kind, title, state, started_at, finished_at)
                     VALUES (?1, 'post', 'clip', 'done', ?2, ?2)",
                    params![format!("t{i}"), 1_000 + i],
                )
                .expect("seed task");
            db.task_event(&omnirec_ipc::TaskEvent {
                id: 0,
                task_id: format!("t{i}"),
                run_id: Some(format!("session:{i}")),
                kind: "post".into(),
                stage: "post".into(),
                state: "done".into(),
                percent: 100,
                message: None,
                at: 1_000 + i,
            })
            .expect("seed event");
        }

        let pruned = db.prune_task_data(0, 100, 3, 2).expect("prune task data");
        assert_eq!(pruned.history, 2);
        assert_eq!(pruned.events, 3);

        let history: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM task_history", [], |row| row.get(0))
            .expect("count history");
        assert_eq!(history, 3);
        let events: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM task_event", [], |row| row.get(0))
            .expect("count events");
        assert_eq!(events, 2);
    }

    #[test]
    fn backfills_group_of_a_legacy_first_clip_only() {
        let (db, _path) = temp_db("backfill-groups");
        db.lock()
            .execute_batch(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-a', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, group_id, clip_index)
                 VALUES ('s1', 'rm-a', 100, 'finished', '/tmp/s1.flv', 10, 100, NULL, 0),
                        ('s2', 'rm-a', 200, 'finished', '/tmp/s2.flv', 10, 100, 's1', 1),
                        ('s3', 'rm-a', 300, 'finished', '/tmp/s3.flv', 10, 100, NULL, 0);",
            )
            .expect("播种场次失败");

        assert_eq!(db.backfill_session_groups().expect("回填失败"), 1);
        let conn = db.lock();
        let group = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT group_id FROM record_session WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("读分组失败")
        };
        assert_eq!(group("s1").as_deref(), Some("s1"));
        assert_eq!(group("s2").as_deref(), Some("s1"));
        assert_eq!(group("s3"), None, "没有片段指向的旧场次不能猜分组");
        drop(conn);
        // 幂等：再跑一次不会改任何行。
        assert_eq!(db.backfill_session_groups().expect("再次回填失败"), 0);
    }

    #[test]
    fn split_manifest_falls_back_to_any_clip_in_the_group() {
        let (db, _path) = temp_db("split-manifest-group");
        db.lock()
            .execute_batch(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-a', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, group_id, clip_index)
                 VALUES ('s1', 'rm-a', 100, 'failed', '/tmp/s1.flv', 10, 100, 'g1', 0),
                        ('s2', 'rm-a', 200, 'finished', '/tmp/s2.flv', 10, 100, 'g1', 1);",
            )
            .expect("播种场次失败");
        db.set_split_manifest("s1", Some("/tmp/s1.json"))
            .expect("写清单失败");

        assert_eq!(
            db.split_manifest_for("s2").expect("读清单失败").as_deref(),
            Some("/tmp/s1.json"),
            "从任意片段都能找到整组的收尾清单"
        );
        assert_eq!(
            db.split_manifest_for("s1").unwrap().as_deref(),
            Some("/tmp/s1.json")
        );
    }

    #[test]
    fn all_settings_returns_every_key_in_one_snapshot() {
        let (db, _path) = temp_db("settings-all");
        db.set_settings(&[
            ("a", "1".to_string()),
            ("b", "2".to_string()),
            ("c", "3".to_string()),
        ])
        .expect("写设置失败");
        let all = db.all_settings().expect("读设置失败");
        assert_eq!(all.get("a").map(String::as_str), Some("1"));
        assert_eq!(all.get("b").map(String::as_str), Some("2"));
        assert_eq!(all.get("c").map(String::as_str), Some("3"));
    }

    #[test]
    fn set_settings_rolls_back_every_key_when_one_write_fails() {
        let (db, _path) = temp_db("settings-transaction");
        db.set_setting("keep", "old").expect("写初始值失败");
        db.lock()
            .execute_batch(
                "CREATE TRIGGER reject_boom BEFORE INSERT ON app_setting
                 WHEN NEW.key = 'boom' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .expect("建触发器失败");

        let err = db
            .set_settings(&[
                ("keep", "new".to_string()),
                ("boom", "x".to_string()),
                ("after", "y".to_string()),
            ])
            .expect_err("中途失败应返回错误");
        assert!(err.to_string().contains("boom"), "应保留底层错误: {err}");
        assert_eq!(db.get_setting("keep").unwrap().as_deref(), Some("old"));
        assert_eq!(
            db.get_setting("after").unwrap(),
            None,
            "失败后不能留下后续键"
        );
    }

    #[test]
    fn proxy_blocks_roundtrip_and_stay_out_of_settings() {
        let (db, _path) = temp_db("proxy-blocks");
        assert_eq!(db.proxy_blocks().unwrap(), None);
        db.set_proxy_blocks(r#"{"endpoint":"http://127.0.0.1:7890"}"#)
            .unwrap();
        assert_eq!(
            db.proxy_blocks().unwrap().as_deref(),
            Some(r#"{"endpoint":"http://127.0.0.1:7890"}"#)
        );
        db.set_proxy_blocks("{}").unwrap();
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some("{}"));
        let settings = db.all_settings().unwrap();
        assert!(
            settings
                .keys()
                .all(|key| !key.contains("proxy") && !key.contains("block")),
            "暂停记录不能混入设置表"
        );
        assert!(
            settings.values().all(|value| value != "{}"),
            "暂停记录内容不能出现在设置表中"
        );
    }

    #[test]
    fn settings_and_proxy_block_reset_commit_or_rollback_together() {
        let (db, _path) = temp_db("proxy-blocks-tx");
        db.set_proxy_blocks("old-blocks").unwrap();

        db.set_settings_with_proxy_reset(&[("k", "v".to_string())], false)
            .unwrap();
        assert_eq!(
            db.proxy_blocks().unwrap().as_deref(),
            Some("old-blocks"),
            "未清理标记时保留记录"
        );

        db.set_settings_with_proxy_reset(&[("k", "v2".to_string())], true)
            .unwrap();
        assert_eq!(db.proxy_blocks().unwrap(), None, "配置变动时同事务清理");
        assert_eq!(db.get_setting("k").unwrap().as_deref(), Some("v2"));

        db.set_proxy_blocks("keep").unwrap();
        db.lock()
            .execute_batch(
                "CREATE TRIGGER reject_proxy_boom BEFORE INSERT ON app_setting
                 WHEN NEW.key = 'boom' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();
        assert!(db
            .set_settings_with_proxy_reset(&[("boom", "x".to_string())], true)
            .is_err());
        assert_eq!(
            db.proxy_blocks().unwrap().as_deref(),
            Some("keep"),
            "设置写入失败时暂停记录不能被清掉"
        );
    }

    #[test]
    fn burn_result_is_a_derived_file_and_keeps_main_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("live.mp4");
        let source = dir.path().join("live.flv");
        let burn = dir.path().join("live.danmaku.mp4");
        for path in [&main, &source, &burn] {
            std::fs::write(path, b"x").unwrap();
        }
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, source_path, post_mode, post_state)
             VALUES ('s', 'r', 1, 'finished', '{}', 1, 1000, '{}', 'source', 'done');",
            main.display(),
            source.display()
        ))
        .unwrap();

        db.finish_session_burn("s", &burn.display().to_string())
            .unwrap();

        let session = db.get_session("s").unwrap().unwrap();
        assert_eq!(session.file_path.as_deref(), Some(main.to_str().unwrap()));
        assert_eq!(
            session.source_path.as_deref(),
            Some(source.to_str().unwrap())
        );
        assert_eq!(session.post_mode, "source");
        assert_eq!(session.post_state, "done");
        assert_eq!(session.burn_path.as_deref(), Some(burn.to_str().unwrap()));
        assert_eq!(session.burn_state, "done");
        assert!(session.burn_error.is_none());
        let files = db.media_files("s").unwrap();
        assert!(files
            .iter()
            .any(|file| file.role == "burn" && file.path == burn.to_string_lossy()));
    }

    #[test]
    fn repeated_burn_demotes_old_media_file_role() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("live.mp4");
        let source = dir.path().join("live.flv");
        let first = dir.path().join("live.danmaku.mp4");
        let second = dir.path().join("live.danmaku.1.mp4");
        for path in [&main, &source, &first, &second] {
            std::fs::write(path, b"x").unwrap();
        }
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, source_path, post_mode, post_state)
             VALUES ('s', 'r', 1, 'finished', '{}', 1, 1000, '{}', 'source', 'done');",
            main.display(),
            source.display()
        ))
        .unwrap();

        db.finish_session_burn("s", &first.display().to_string())
            .unwrap();
        db.finish_session_burn("s", &second.display().to_string())
            .unwrap();

        let files = db.media_files("s").unwrap();
        let burns: Vec<_> = files.iter().filter(|file| file.role == "burn").collect();
        assert_eq!(burns.len(), 1, "只保留最新烧录版为 burn");
        assert_eq!(burns[0].path, second.to_string_lossy());
        assert!(files
            .iter()
            .any(|file| file.path == first.to_string_lossy() && file.role == "derived"));
    }

    #[test]
    fn failed_burn_keeps_previous_burn_and_post_state() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, source_path, post_mode, post_state, burn_path, burn_state)
             VALUES ('s', 'r', 1, 'finished', '/tmp/main.mp4', 1, 1000, '/tmp/source.flv', 'convert', 'done', '/tmp/old.danmaku.mp4', 'done');",
        )
        .unwrap();

        db.set_session_burn_state("s", "failed", Some("ffmpeg 失败"))
            .unwrap();

        let session = db.get_session("s").unwrap().unwrap();
        assert_eq!(session.post_mode, "convert");
        assert_eq!(session.post_state, "done");
        assert_eq!(session.burn_path.as_deref(), Some("/tmp/old.danmaku.mp4"));
        assert_eq!(session.burn_state, "failed");
        assert_eq!(session.burn_error.as_deref(), Some("ffmpeg 失败"));
    }

    #[test]
    fn cancelled_burn_task_wins_over_interrupted_fallback() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, burn_state)
             VALUES ('s', 'r', 1, 'finished', '/tmp/main.mp4', 1, 1000, 'running');
             INSERT INTO task_history (id, kind, title, state, started_at, session_id)
             VALUES ('manual:burn:s', 'burn', '烧录', 'cancelled', 1, 's');
             UPDATE record_session SET burn_task_id = 'manual:burn:s' WHERE id = 's';",
        )
        .unwrap();

        assert_eq!(db.recover_interrupted_burns().unwrap(), 1);
        let session = db.get_session("s").unwrap().unwrap();
        assert_eq!(session.burn_state, "cancelled");
        assert_eq!(session.burn_error.as_deref(), Some("上次烧录已取消"));
        // A new attempt may crash before even writing its task_history row.
        // The earlier cancellation must not win that race at the next launch.
        db.begin_session_burn("s", &BurnOptions::default(), "new-attempt")
            .unwrap();
        assert_eq!(db.recover_interrupted_burns().unwrap(), 1);
        assert_eq!(db.get_session("s").unwrap().unwrap().burn_state, "failed");
    }

    #[test]
    fn interrupted_burn_is_marked_failed_on_restart() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, burn_state)
             VALUES ('s', 'r', 1, 'finished', '/tmp/main.mp4', 1, 1000, 'running');",
        )
        .unwrap();

        assert_eq!(db.recover_interrupted_burns().unwrap(), 1);
        let session = db.get_session("s").unwrap().unwrap();
        assert_eq!(session.burn_state, "failed");
        assert_eq!(session.burn_error.as_deref(), Some("上次烧录被中断"));
    }

    #[cfg(unix)]
    #[test]
    fn failed_burn_publication_clears_the_receipt() {
        let (db, _path) = temp_db("burn-rollback");
        let dir =
            std::env::temp_dir().join(format!("omnirec-burn-rollback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("show.flv");
        std::fs::write(&source, b"source").unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
             VALUES ('s', 'r', 1, 'finished', '{}', 6, 1000);",
            source.display()
        ))
        .unwrap();
        db.begin_session_burn("s", &Default::default(), "attempt")
            .unwrap();
        let staged = dir.join("staged.mp4");
        std::fs::write(&staged, b"burned").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let result = db.publish_burn_output("s", "attempt", &source, &staged);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(result.is_err(), "只读目录下发布必须失败");
        let receipt: Option<String> = db
            .lock()
            .query_row(
                "SELECT burn_receipt FROM record_session WHERE id='s'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(receipt.is_none(), "发布失败后不能留下悬空 burn_receipt");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn orphan_ended_at_handles_clock_rollback_without_panicking() {
        // 正常时间推进仍按 [started_at, now] 钳位。
        assert_eq!(orphan_ended_at(1000, Some(1050), 1100), 1050);
        assert_eq!(orphan_ended_at(1000, None, 1100), 1100);
        assert_eq!(orphan_ended_at(1000, Some(900), 1100), 1000);
        // 时钟回拨（started_at > now）：绝不 panic。
        assert_eq!(orphan_ended_at(5000, None, 1000), 5000);
        assert_eq!(orphan_ended_at(5000, Some(4800), 1000), 5000);
        assert_eq!(orphan_ended_at(5000, Some(5120), 1000), 5120);
    }

    #[test]
    fn explicit_effective_duration_is_kept_apart_from_wall_clock_end() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','bilibili','6','https://live.bilibili.com/6',1,1);
             INSERT INTO record_session(id,room_id,started_at,status)
             VALUES('s-gap','r',1000,'recording');",
        )
        .unwrap();
        // 实际结束在 1180（墙钟 180s），但中间有 90s 缺口，有效时长只有 90s。
        let finish = |duration| {
            db.finish_session_with_post(
                "s-gap",
                "finished",
                "network_wait_timeout",
                1180,
                "/tmp/gap.flv",
                10,
                Some("/tmp/gap.flv"),
                "source",
                "done",
                false,
                None,
                None,
                0,
                None,
                duration,
            )
            .unwrap();
            db.get_session("s-gap").unwrap().unwrap()
        };
        let session = finish(Some(90_000));
        assert_eq!(session.ended_at, Some(1180));
        assert_eq!(session.duration_ms, 90_000);
        assert_eq!(session.reason.as_deref(), Some("network_wait_timeout"));
        assert_eq!(db.session_summary("r").unwrap().total_duration_ms, 90_000);
        assert_eq!(
            db.get_room("r").unwrap().unwrap().last_session_duration_ms,
            90_000
        );
        // 显式 0 也是明确的有效时长，不能再被墙钟差 180s 覆盖。
        assert_eq!(finish(Some(0)).duration_ms, 0);
        assert_eq!(db.session_summary("r").unwrap().total_duration_ms, 0);
    }

    #[test]
    fn session_summary_counts_split_task_once_and_keeps_merged_copy_as_file_only() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let recent = now_ts() - 60;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','douyu','1','https://www.douyu.com/1',1,1);
             INSERT INTO record_session
                (id,room_id,started_at,status,reason,file_path,file_size,duration_ms,group_id,clip_index)
             VALUES
                ('a0','r',{recent},'finished','stopped','/tmp/a0.mp4',100,1000,NULL,0),
                ('a1','r',{recent},'finished','stopped','/tmp/a1.mp4',200,1100,'a0',1),
                ('a2','r',{recent},'finished','stopped','/tmp/a2.mp4',300,900,'a0',2),
                ('merged','r',{recent},'finished','merge','/tmp/merged.mp4',600,3000,NULL,0);"
        ))
        .unwrap();

        let summary = db.session_summary("r").unwrap();
        assert_eq!(summary.total, 1, "三片分片和合并副本只算一次原任务");
        assert_eq!(summary.total_duration_ms, 3000, "合并副本不重复累计时长");
        assert_eq!(summary.recent_count, 1);
        assert_eq!(summary.recent_duration_ms, 3000);
        assert_eq!(summary.failed_count, 0);
        assert_eq!(summary.total_bytes, 1200, "磁盘体积按实际文件累计");
        assert_eq!(summary.file_count, 4);
        assert_eq!(summary.recent_bytes, 1200);
        assert_eq!(summary.mergeable, 3, "合并产物不能再参与合并");

        assert_eq!(db.list_sessions(Some("r"), 2, 0).unwrap().len(), 2);
        assert_eq!(
            db.list_sessions(Some("r"), 2, 2).unwrap().len(),
            2,
            "分页仍按原始文件行返回"
        );
        let (media, total) = db
            .media_list(&MediaFilter {
                room_id: Some("r".into()),
                ..MediaFilter::default()
            })
            .unwrap();
        assert_eq!(total, 4);
        assert_eq!(media.len(), 4);
        assert_eq!(db.media_group_items("a0").unwrap().len(), 3);
    }

    #[test]
    fn session_summary_counts_files_without_inventing_finished_sessions() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','douyu','1','https://www.douyu.com/1',1,1);
             INSERT INTO record_session(id,room_id,started_at,status,reason,file_path,file_size,duration_ms)
             VALUES ('m1','r',1,'finished','merge','/tmp/m1.mp4',700,4000);"
        ).unwrap();
        for _ in 0..2 {
            let s = db.session_summary("r").unwrap();
            assert_eq!((s.total, s.failed_count, s.total_duration_ms), (0, 0, 0));
            assert_eq!((s.file_count, s.total_bytes, s.mergeable), (1, 700, 0));
            db.exec_batch_for_test(
                "INSERT OR IGNORE INTO record_session(id,room_id,started_at,status,file_path)
                 VALUES ('live','r',2,'recording','/tmp/work.mp4');",
            )
            .unwrap();
        }
    }

    #[test]
    fn session_summary_groups_failed_and_recent_by_original_task() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let now = now_ts();
        let recent = now - 60;
        let stale = now - 7 * 86_400 - 60;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','douyu','1','https://www.douyu.com/1',1,1);
             INSERT INTO record_session
                (id,room_id,started_at,status,reason,file_path,file_size,duration_ms,group_id,clip_index)
             VALUES
                ('f0','r',{recent},'failed','error','/tmp/f0.mp4',10,200,NULL,0),
                ('f1','r',{recent},'aborted','app_exit','/tmp/f1.mp4',20,300,'f0',1),
                ('o0','r',{stale},'finished','stopped','/tmp/o0.mp4',100,1000,NULL,0),
                ('o1','r',{stale},'finished','stopped','/tmp/o1.mp4',200,2000,'o0',1),
                ('n0','r',{recent},'finished','stopped','/tmp/n0.mp4',70,700,NULL,0),
                ('n1','r',{recent},'finished','stopped','/tmp/n1.mp4',80,800,'n0',1);"
        ))
        .unwrap();

        let summary = db.session_summary("r").unwrap();
        assert_eq!(summary.total, 3);
        assert_eq!(summary.total_duration_ms, 5000);
        assert_eq!(summary.recent_count, 2);
        assert_eq!(summary.recent_duration_ms, 2000);
        assert_eq!(summary.recent_bytes, 180);
        assert_eq!(summary.failed_count, 1, "同组多个失败片段只记一场失败");
        assert_eq!(summary.total_bytes, 480);
        assert_eq!(summary.mergeable, 6);
    }

    #[test]
    fn session_summary_does_not_guess_groups_for_legacy_rows_without_group_id() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let recent = now_ts() - 60;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','douyu','1','https://www.douyu.com/1',1,1);
             INSERT INTO record_session
                (id,room_id,started_at,status,reason,file_path,file_size,duration_ms,group_id)
             VALUES
                ('p','r',{recent},'finished','stopped','/tmp/p.mp4',111,100,NULL),
                ('q','r',{recent},'finished','stopped','/tmp/q.mp4',222,200,NULL);"
        ))
        .unwrap();

        let summary = db.session_summary("r").unwrap();
        assert_eq!(summary.total, 2, "缺少 group_id 的旧行按各自原任务统计");
        assert_eq!(summary.total_duration_ms, 300);
        assert_eq!(summary.recent_count, 2);
        assert_eq!(summary.recent_duration_ms, 300);
        assert_eq!(summary.total_bytes, 333);
        assert_eq!(summary.mergeable, 2);
    }

    #[test]
    fn removed_room_session_count_uses_original_tasks_and_actual_bytes() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let recent = now_ts() - 60;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at,removed_at)
             VALUES('r','douyu','1','https://www.douyu.com/1',1,1,100);
             INSERT INTO record_session
                (id,room_id,started_at,status,reason,file_path,file_size,duration_ms,group_id,clip_index)
             VALUES
                ('a0','r',{recent},'finished','stopped','/tmp/a0.mp4',100,1000,NULL,0),
                ('a1','r',{recent},'finished','stopped','/tmp/a1.mp4',200,1100,'a0',1),
                ('a2','r',{recent},'finished','stopped','/tmp/a2.mp4',300,900,'a0',2),
                ('merged','r',{recent},'finished','merge','/tmp/merged.mp4',600,3000,NULL,0);"
        ))
        .unwrap();

        let removed = db.list_removed_rooms().unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].session_count, 1);
        assert_eq!(removed[0].total_bytes, 1200);

        db.exec_batch_for_test("DELETE FROM record_session WHERE id IN ('a0','a1','a2');")
            .unwrap();
        let removed = db.list_removed_rooms().unwrap();
        assert_eq!(
            removed[0].session_count, 0,
            "单独保留的成片不凭空新增录制任务"
        );
        assert_eq!(removed[0].total_bytes, 600);
    }

    #[test]
    fn removed_totals_separate_rooms_active_groups_and_absorbed_files() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at,removed_at)
             VALUES ('a','soop','a','test',1,1,3),('b','soop','b','test',1,1,2),
                    ('c','soop','c','test',1,1,1),('d','soop','d','test',1,1,NULL);
             INSERT INTO record_session(id,room_id,started_at,status,reason,file_size,group_id)
             VALUES ('1','a',1,'finished',NULL,10,'g'),('2','a',2,'recording',NULL,12,'g'),
                    ('3','a',3,'absorbed',NULL,50,NULL),('4','b',4,'finished',NULL,4,'g'),
                    ('5','b',5,'finished','merge',5,'g'),('6','d',6,'finished',NULL,8,NULL);",
        )
        .unwrap();
        let sums: Vec<_> = db
            .list_removed_rooms()
            .unwrap()
            .into_iter()
            .map(|r| (r.room.id, r.session_count, r.total_bytes))
            .collect();
        assert_eq!(
            sums,
            [("a".into(), 0, 22), ("b".into(), 1, 9), ("c".into(), 0, 0)]
        );
    }

    #[test]
    fn empty_and_disk_lost_finish_do_not_register_present_media_file() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','bilibili','6','https://live.bilibili.com/6',1,1);
             INSERT INTO record_session(id,room_id,started_at,status)
             VALUES('s-empty','r',10,'recording'),('s-lost','r',20,'recording');",
        )
        .unwrap();
        db.finish_session_with_post(
            "s-empty",
            "failed",
            "empty",
            11,
            "/tmp/empty.flv",
            0,
            Some("/tmp/empty.flv"),
            "source",
            "skipped",
            false,
            None,
            None,
            0,
            Some("录制没有产生任何数据"),
            None,
        )
        .unwrap();
        db.finish_session_with_post(
            "s-lost",
            "aborted",
            "disk_lost",
            21,
            "/Volumes/gone/lost.flv",
            0,
            Some("/Volumes/gone/lost.flv"),
            "source",
            "skipped",
            false,
            None,
            None,
            0,
            None,
            None,
        )
        .unwrap();
        assert!(db.media_files("s-empty").unwrap().is_empty());
        assert!(db.media_files("s-lost").unwrap().is_empty());
    }

    #[test]
    fn group_clip_index_shift_prevents_v2_upgrade_collision_and_is_idempotent() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','bilibili','6','https://live.bilibili.com/6',1,1);
             INSERT INTO record_session(id,room_id,started_at,status,group_id,clip_index)
             VALUES('old','r',10,'finished','old',0),
                   ('new','r',20,'recording','old',1);",
        )
        .unwrap();
        assert_eq!(db.next_group_clip_index("old").unwrap(), 2);

        // old 收尾产出 3 段（extra = 2）：new 必须从 1 顺延到 3，避免和 old 的 clip 1/2 撞号。
        let old_ids = vec![
            "old".to_string(),
            "old-c1".to_string(),
            "old-c2".to_string(),
        ];
        db.shift_group_clip_indices_if_needed("old", 0, 2, &old_ids)
            .unwrap();
        assert_eq!(db.get_session("new").unwrap().unwrap().clip_index, 3);

        // 重复调用保持幂等，不再继续偏移。
        db.shift_group_clip_indices_if_needed("old", 0, 2, &old_ids)
            .unwrap();
        assert_eq!(db.get_session("new").unwrap().unwrap().clip_index, 3);
    }

    #[test]
    fn update_room_info_preserves_metadata_when_offline_response_omits_it() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,avatar_url,cover_url,area_name,is_live,started_at,created_at,updated_at)
             VALUES('r-dy','douyin','938611933111','https://live.douyin.com/938611933111','正在直播','原始主播','https://a.jpg','https://c.jpg','颜值',1,1700000000,1,1);",
        )
        .unwrap();
        let offline = RoomInfo {
            host_name: String::new(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: Some("938611933111".into()),
            extra: serde_json::json!({}),
        };
        db.update_room_info("r-dy", &offline).unwrap();
        let row = db.get_room("r-dy").unwrap().unwrap();
        assert!(!row.is_live, "下播状态必须落库");
        assert_eq!(row.started_at, None, "下播应清空开播时间");
        assert_eq!(row.title, "正在直播", "空离线响应不得清空历史标题");
        assert_eq!(row.host_name, "原始主播", "空离线响应不得清空历史主播名");
        assert_eq!(row.avatar_url.as_deref(), Some("https://a.jpg"));
        assert_eq!(row.cover_url.as_deref(), Some("https://c.jpg"));
        assert_eq!(row.area_name.as_deref(), Some("颜值"));
        let mut live = RoomInfo {
            is_live: true,
            started_at: Some(1700000100),
            ..offline
        };
        db.update_room_info("r-dy", &live).unwrap();
        assert_eq!(db.get_room("r-dy").unwrap().unwrap().cover_url, None);
        live.cover_url = Some("https://new.jpg".into());
        db.update_room_info("r-dy", &live).unwrap();
        live.cover_url = None;
        let current = db.get_room("r-dy").unwrap().unwrap();
        let same = db.insert_room(&current, &live).unwrap();
        assert_eq!(same.cover_url.as_deref(), Some("https://new.jpg"));
        live.started_at = Some(1700000200);
        assert_eq!(
            db.insert_room(&same, &live).unwrap().cover_url,
            same.cover_url
        );
        db.exec_batch_for_test("UPDATE room SET internal_room_id='100' WHERE id='r-dy'")
            .unwrap();
        live.extra = serde_json::json!({"roomId":"101"});
        assert_eq!(db.insert_room(&same, &live).unwrap().cover_url, None);
    }

    #[test]
    fn live_cover_respects_broadcast_rotation_and_normalized_scene_times() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,is_live,started_at,cover_url,internal_room_id,created_at,updated_at)
             VALUES('s','soop','a','test',1,1700000000,'old','100',1,1),
                   ('b','bilibili','1','test',1,1700000000,'old','1',1,1);"
        ).unwrap();
        let mut info = RoomInfo {
            host_name: String::new(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1700000000000),
            online: None,
            stable_id: None,
            extra: serde_json::json!({}),
        };
        let snapshot = |id| read_room_snapshot_fields(&db.lock(), id).unwrap().unwrap();
        assert_eq!(room_cover(Some(&snapshot("b")), &info), Some("old"));
        info.started_at = Some(1700001000);
        assert_eq!(room_cover(Some(&snapshot("b")), &info), None);
        info.extra = serde_json::json!({"soopId":"a","roomId":"101","soopRotatedFrom":"100"});
        assert_eq!(room_cover(Some(&snapshot("s")), &info), Some("old"));
        info.extra = serde_json::json!({"soopId":"a","roomId":"101"});
        assert_eq!(room_cover(Some(&snapshot("s")), &info), None);
    }

    #[test]
    fn session_updates_sync_room_last_metrics() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at,last_session_id)
             VALUES('r-sync','bilibili','100','https://live.bilibili.com/100',1,1,'s-sync');
             INSERT INTO record_session(id,room_id,started_at,status,duration_ms,file_size)
             VALUES('s-sync','r-sync',100,'finished',1000,100);",
        )
        .unwrap();
        db.update_session_duration("s-sync", 9_500).unwrap();
        db.update_session_post_file(
            "s-sync",
            "/tmp/remuxed.mp4",
            4096,
            None,
            "remux",
            "done",
            false,
            None,
        )
        .unwrap();
        let room = db.get_room("r-sync").unwrap().unwrap();
        assert_eq!(room.last_session_duration_ms, 9_500);
        assert_eq!(room.last_session_file_size, 4096);
    }

    #[test]
    fn failure_touch_keeps_last_success_and_placeholder_name_keeps_history() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,started_at,platform_uid,created_at,updated_at)
             VALUES('r-p3m','bilibili','100','https://live.bilibili.com/100','旧标题','历史昵称',1,1700000000,'42',1,1);",
        )
        .unwrap();
        let live_missing_start = RoomInfo {
            host_name: "主播 42".into(),
            room_name: "旧标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            stable_id: Some("100".into()),
            extra: serde_json::json!({ "uid": 42 }),
        };
        db.update_room_info("r-p3m", &live_missing_start).unwrap();
        let row = db.get_room("r-p3m").unwrap().unwrap();
        assert_eq!(row.host_name, "历史昵称", "占位名不得覆盖历史昵称");
        assert_eq!(
            row.started_at,
            Some(1700000000),
            "在播缺开播时间保留本场证据"
        );
        let success = row.last_checked_at.expect("有效房态需记录成功时间");

        db.touch_room("r-p3m").unwrap();
        let after_failure = db.get_room("r-p3m").unwrap().unwrap();
        assert_eq!(
            after_failure.last_checked_at,
            Some(success),
            "失败尝试不得覆盖上次成功时间"
        );
        assert!(after_failure.updated_at >= success);

        let offline = RoomInfo {
            host_name: String::new(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: Some("100".into()),
            extra: serde_json::json!({}),
        };
        db.update_room_info("r-p3m", &offline).unwrap();
        let ended = db.get_room("r-p3m").unwrap().unwrap();
        assert!(!ended.is_live);
        assert_eq!(ended.started_at, None, "确认下播后旧开播时间不得带给下一场");
        assert_eq!(ended.host_name, "历史昵称");
    }

    #[test]
    fn video_spec_migration_and_group_queries_never_guess_or_mix_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-spec.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE room (
                    id TEXT PRIMARY KEY,
                    platform TEXT NOT NULL,
                    room_key TEXT NOT NULL,
                    canonical_url TEXT NOT NULL,
                    title TEXT NOT NULL DEFAULT '',
                    host_name TEXT NOT NULL DEFAULT '',
                    avatar_url TEXT,
                    cover_url TEXT,
                    area_name TEXT,
                    is_live INTEGER NOT NULL DEFAULT 0,
                    started_at INTEGER,
                    online INTEGER,
                    auto_record INTEGER NOT NULL DEFAULT 1,
                    monitor_paused INTEGER NOT NULL DEFAULT 0,
                    record_qn INTEGER NOT NULL DEFAULT 10000,
                    view_qn INTEGER NOT NULL DEFAULT 0,
                    record_line TEXT,
                    last_checked_at INTEGER,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    UNIQUE (platform, room_key)
                );
                CREATE TABLE record_session (
                    id TEXT PRIMARY KEY,
                    room_id TEXT NOT NULL REFERENCES room(id) ON DELETE CASCADE,
                    started_at INTEGER NOT NULL,
                    ended_at INTEGER,
                    status TEXT NOT NULL,
                    reason TEXT,
                    file_path TEXT,
                    file_size INTEGER NOT NULL DEFAULT 0,
                    duration_ms INTEGER NOT NULL DEFAULT 0,
                    quality TEXT,
                    line TEXT,
                    error TEXT
                );
                INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                VALUES ('rm-old', 'bilibili', '10', 'https://live.bilibili.com/10', '主播', '旧场', 1, 1);
                INSERT INTO record_session (id, room_id, started_at, ended_at, status, reason, file_path, file_size, duration_ms, quality)
                VALUES ('old-1', 'rm-old', 100, 200, 'finished', 'stopped', '/tmp/old.mp4', 100, 1000, '超清');",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let old = db.get_session("old-1").unwrap().unwrap();
        assert_eq!(old.media_kind, MediaKind::Recording);
        assert_eq!(old.video_width, None);
        assert_eq!(old.video_height, None);
        assert_eq!(old.output_mixed_dimensions, None);
        let old_room = db.get_room("rm-old").unwrap().unwrap();
        assert_eq!(old_room.last_session_video_width, None);
        assert_eq!(old_room.last_session_video_height, None);
        assert!(!old_room.last_session_specs_mixed);

        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-same', 'douyu', '1', 'https://www.douyu.com/1', '同规格', 't1', 2, 2),
                    ('rm-mix', 'douyin', '2', 'https://live.douyin.com/2', '混规格', 't2', 3, 3),
                    ('rm-live', 'huya', '3', 'https://www.huya.com/3', '实时', 't3', 4, 4),
                    ('rm-empty', 'bilibili', '4', 'https://live.bilibili.com/4', '空房间', 't4', 5, 5);
             INSERT INTO record_session (id, room_id, started_at, ended_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index, video_width, video_height, output_mixed_dimensions)
             VALUES ('s-same-0', 'rm-same', 100, 150, 'finished', 'stopped', '/tmp/s0.mp4', 100, 5000, '蓝光', 's-same-0', 0, 1920, 1080, NULL),
                    ('s-same-1', 'rm-same', 150, 200, 'finished', 'stopped', '/tmp/s1.mp4', 100, 5000, '蓝光', 's-same-0', 1, 1920, 1080, NULL),
                    ('s-same-merge', 'rm-same', 300, 310, 'finished', 'merge', '/tmp/s-merge.mp4', 200, 10000, NULL, NULL, 0, 1920, 1080, 1),
                    ('s-mix-0', 'rm-mix', 100, 150, 'finished', 'stopped', '/tmp/m0.mp4', 100, 5000, '蓝光', 's-mix-0', 0, 1920, 1080, NULL),
                    ('s-mix-1', 'rm-mix', 150, 200, 'finished', 'stopped', '/tmp/m1.mp4', 100, 5000, '超清', 's-mix-0', 1, 1280, 720, NULL),
                    ('s-live', 'rm-live', 200, NULL, 'recording', NULL, '/tmp/live.flv', 0, 0, '超清', 's-live', 0, 1920, 1080, NULL);",
        )
        .unwrap();
        {
            let conn = db.lock();
            for room_id in ["rm-same", "rm-mix", "rm-live", "rm-empty"] {
                refresh_room_last_session(&conn, room_id).unwrap();
            }
        }

        // 单次 list_rooms 查询返回所有房间的最近一场实际规格；合并成片不顶替原组。
        let rooms = db.list_rooms().unwrap();
        let scheduled = db.list_monitor_rooms().unwrap();
        assert_eq!(scheduled.len(), rooms.len());
        for (schedule, full) in scheduled.iter().zip(&rooms) {
            let mut expected = full.clone();
            expected.last_session_video_width = None;
            expected.last_session_video_height = None;
            expected.last_session_specs_mixed = false;
            assert_eq!(
                serde_json::to_value(schedule).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
        let find_room = |id: &str| rooms.iter().find(|r| r.id == id).unwrap();
        let same = find_room("rm-same");
        assert_eq!(same.last_session_video_width, Some(1920));
        assert_eq!(same.last_session_video_height, Some(1080));
        assert!(!same.last_session_specs_mixed);
        let mixed = find_room("rm-mix");
        assert_eq!(mixed.last_session_video_width, None);
        assert_eq!(mixed.last_session_video_height, None);
        assert!(mixed.last_session_specs_mixed);
        let empty = find_room("rm-empty");
        assert_eq!(empty.last_session_video_width, None);
        assert_eq!(empty.last_session_video_height, None);
        assert!(!empty.last_session_specs_mixed);

        // 仅拉取分页第 1 条（limit=1），仍须按整组识别规格不一致与合并成片类型。
        let (page, total) = db
            .media_list(&MediaFilter {
                room_id: Some("rm-mix".into()),
                limit: 1,
                offset: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].media_kind, MediaKind::Recording);
        assert_eq!(page[0].clip_count, 2);
        assert!(page[0].group_spec_mixed);

        let (same_page, _) = db
            .media_list(&MediaFilter {
                room_id: Some("rm-same".into()),
                limit: 1,
                offset: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(same_page[0].media_kind, MediaKind::Recording);
        assert_eq!(same_page[0].video_width, Some(1920));
        assert_eq!(same_page[0].video_height, Some(1080));
        assert!(!same_page[0].group_spec_mixed);

        let (merge_page, _) = db
            .media_list(&MediaFilter {
                room_id: Some("rm-same".into()),
                limit: 1,
                offset: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(merge_page[0].id, "s-same-merge");
        assert_eq!(merge_page[0].media_kind, MediaKind::Merge);
        assert_eq!(merge_page[0].quality, None);
        assert_eq!(merge_page[0].video_width, Some(1920));
        assert_eq!(merge_page[0].video_height, Some(1080));
        assert_eq!(merge_page[0].output_mixed_dimensions, Some(true));

        // 切流清空并重新探测；终态会话忽略晚到的 live 尺寸更新。
        db.update_session_quality_with_video_reset("s-live", "高清", "线路2", &[], true)
            .unwrap();
        let cleared = db.get_session("s-live").unwrap().unwrap();
        assert_eq!(cleared.video_width, None);
        assert_eq!(cleared.video_height, None);
        db.update_recording_video_size("s-live", Some((0, 720)))
            .unwrap();
        assert_eq!(db.get_session("s-live").unwrap().unwrap().video_width, None);
        db.update_recording_video_size("s-live", Some((1280, 720)))
            .unwrap();
        let live_after = db.get_session("s-live").unwrap().unwrap();
        assert_eq!(
            (live_after.video_width, live_after.video_height),
            (Some(1280), Some(720))
        );
        // replace_video_size=false 保留已有尺寸；true 明确清空；终态忽略 live 更新。
        db.finish_session_with_post_and_video(
            "s-live",
            "finished",
            "stopped",
            300,
            "/tmp/live.mp4",
            100,
            Some("/tmp/live.flv"),
            "source",
            "done",
            false,
            None,
            None,
            0,
            None,
            Some(1000),
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            db.get_session("s-live").unwrap().unwrap().video_width,
            Some(1280)
        );
        db.update_recording_video_size("s-live", Some((640, 360)))
            .unwrap();
        assert_eq!(
            db.get_session("s-live").unwrap().unwrap().video_width,
            Some(1280)
        );
        db.finish_session_with_post_and_video(
            "s-live",
            "finished",
            "stopped",
            300,
            "/tmp/live.mp4",
            100,
            Some("/tmp/live.flv"),
            "custom",
            "done",
            false,
            None,
            None,
            0,
            None,
            Some(1000),
            None,
            true,
        )
        .unwrap();
        assert_eq!(db.get_session("s-live").unwrap().unwrap().video_width, None);

        // 同档位仅 FLV/HLS/编码尾缀不同时不得误判为混合规格；分辨率或基础档位不同仍须判混合。
        assert_eq!(quality_tier_key(Some("原画 · FLV · H.264")), "原画");
        assert_eq!(quality_tier_key(Some("原画 · HLS · H.265")), "原画");
        assert_eq!(quality_tier_key(Some("蓝光 4M · flv")), "蓝光 4M");
        assert_eq!(quality_tier_key(Some("2K · 60fps · FLV")), "2K · 60fps");
        assert_eq!(quality_tier_key(Some(" · FLV")), "");
        assert_eq!(quality_tier_key(Some("HLS · H.264")), "");
        assert_eq!(
            quality_tier_key(Some("高清·HTTP-FLV · H.264 · AAC")),
            "高清"
        );
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-suffix', 'bilibili', '9', 'https://live.bilibili.com/9', '同档换封装', 't9', 6, 6),
                    ('rm-suffix-px', 'douyin', '10', 'https://live.douyin.com/10', '同档异分辨率', 't10', 7, 7);
             INSERT INTO record_session (id, room_id, started_at, ended_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index, video_width, video_height)
             VALUES ('sf-0', 'rm-suffix', 100, 150, 'finished', 'stopped', '/tmp/sf0.flv', 100, 5000, '原画 · FLV · H.264', 'sf-0', 0, 1920, 1080),
                    ('sf-1', 'rm-suffix', 150, 200, 'finished', 'stopped', '/tmp/sf1.mp4', 100, 5000, '原画 · HLS · H.265', 'sf-0', 1, 1920, 1080),
                    ('sp-0', 'rm-suffix-px', 100, 150, 'finished', 'stopped', '/tmp/sp0.flv', 100, 5000, '蓝光 · FLV', 'sp-0', 0, 720, 1270),
                    ('sp-1', 'rm-suffix-px', 150, 200, 'finished', 'stopped', '/tmp/sp1.mp4', 100, 5000, '蓝光 · HLS', 'sp-0', 1, 1088, 1920);",
        )
        .unwrap();
        {
            let conn = db.lock();
            refresh_room_last_session(&conn, "rm-suffix").unwrap();
            refresh_room_last_session(&conn, "rm-suffix-px").unwrap();
        }
        let suffix_room = db.get_room("rm-suffix").unwrap().unwrap();
        assert_eq!(suffix_room.last_session_video_width, Some(1920));
        assert_eq!(suffix_room.last_session_video_height, Some(1080));
        assert!(!suffix_room.last_session_specs_mixed);
        let (suffix_page, _) = db
            .media_list(&MediaFilter {
                room_id: Some("rm-suffix".into()),
                limit: 1,
                offset: 0,
                ..Default::default()
            })
            .unwrap();
        assert!(!suffix_page[0].group_spec_mixed);

        let suffix_px_room = db.get_room("rm-suffix-px").unwrap().unwrap();
        assert_eq!(suffix_px_room.last_session_video_width, None);
        assert_eq!(suffix_px_room.last_session_video_height, None);
        assert!(suffix_px_room.last_session_specs_mixed);
        let (suffix_px_page, _) = db
            .media_list(&MediaFilter {
                room_id: Some("rm-suffix-px".into()),
                limit: 1,
                offset: 0,
                ..Default::default()
            })
            .unwrap();
        assert!(suffix_px_page[0].group_spec_mixed);

        // set_session_quality_label 校正分段实际档位且同步房间摘要。
        db.set_session_quality_label("sf-1", Some("超清 · HLS"))
            .unwrap();
        let after_label = db.get_room("rm-suffix").unwrap().unwrap();
        assert!(after_label.last_session_specs_mixed);
        assert_eq!(after_label.last_session_video_width, None);

        // get_room 必须走主键和 idx_record_session_room_group 局部查询，不得全表扫 record_session 或 room。
        let plan: Vec<String> = {
            let conn = db.lock();
            let mut stmt = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {} WHERE id = ?1",
                    room_select_sql()
                ))
                .unwrap();
            stmt.query_map(["rm-same"], |row| row.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let joined = plan.join(" | ");
        assert!(joined.contains("idx_record_session_room_group"), "{joined}");
        assert!(!joined.contains("SCAN record_session"), "{joined}");
        assert!(!joined.contains("SCAN room"), "{joined}");
    }

    #[test]
    fn room_snapshot_versions_change_only_after_real_snapshot_writes() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let id = "rm-db-snapshot-version";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-db-snapshot-version', 'bilibili', '8831', 'U8831',
                     'https://example.org/8831', '主播', '旧标题', 0, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let room = db.get_room(id).unwrap().unwrap();
        let version = || crate::monitor::room_snapshot_room_revision(id);

        // 只改 updated_at 的失败记录不清缓存版本。
        let initial = version();
        db.touch_room_at(id, 1_000).unwrap();
        assert_eq!(version(), initial);
        // 无变化的质量/规则/批次标记不制造新版本。
        db.set_quality(id, Some(room.record_qn), Some(400)).unwrap();
        assert_eq!(version(), initial);
        db.set_record_line(id, room.record_line.as_deref()).unwrap();
        assert_eq!(version(), initial);
        db.set_room_rules(id, "备注", "标签", None, None, None, None, None, None)
            .unwrap();
        assert_eq!(version(), initial);
        db.set_monitor_paused(id, true).unwrap();
        let paused_version = version();
        db.set_monitor_paused(id, true).unwrap();
        assert_eq!(version(), paused_version, "重复同值暂停不得刷新快照");
        let paused_generation = crate::monitor::room_check_generation(id);
        db.set_monitor_paused(id, true).unwrap();
        assert_eq!(crate::monitor::room_check_generation(id), paused_generation);

        // 实际会影响监控快照的写入推进版本。
        let before_quality = version();
        db.set_quality(id, Some(150), None).unwrap();
        assert!(version() > before_quality);
        let before_line = version();
        db.set_record_line(id, Some("B")).unwrap();
        assert!(version() > before_line);
        let before_rules = version();
        db.set_room_rules(
            id,
            "备注",
            "标签",
            None,
            None,
            Some(120),
            Some(64),
            None,
            None,
        )
        .unwrap();
        assert!(version() > before_rules);
        let before_shape = version();
        db.mark_platform_batch_room(id, "bilibili", Some("U8831"))
            .unwrap();
        assert!(version() > before_shape);
        let before_touch = version();
        db.touch_room_throttled_at(id, Some(8), 10, 2_000).unwrap();
        assert!(version() > before_touch);
        let same_touch = version();
        db.touch_room_throttled_at(id, Some(8), 10, 2_000).unwrap();
        assert_eq!(version(), same_touch, "同秒同人数的重复触达不得刷新快照");
        let before_info = version();
        let info = RoomInfo {
            host_name: "主播".into(),
            room_name: "新标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(200),
            online: Some(9),
            stable_id: Some("8831".into()),
            extra: serde_json::json!({}),
        };
        db.update_room_info(id, &info).unwrap();
        assert!(version() > before_info);
    }

    #[test]
    fn update_room_info_same_snapshot_with_only_updated_at_change_is_not_invalidated() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let id = "rm-db-snapshot-only-updated";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, last_checked_at,
                               created_at, updated_at)
             VALUES ('rm-db-snapshot-only-updated', 'bilibili', '8851', 'U8851',
                     'https://example.org/8851', '主播', '标题', 0, 1, 0, 0, 100, 100, 50)",
        )
        .unwrap();
        let version = || crate::monitor::room_snapshot_room_revision(id);
        let info = RoomInfo {
            host_name: "主播".into(),
            room_name: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: Some("8851".into()),
            extra: serde_json::json!({}),
        };
        let initial = version();
        // 同秒同值 UPDATE 只把 updated_at 从 50 改到 100：快照字段与成功时间完全一致。
        db.update_room_info_at(id, &info, 100).unwrap();
        let unchanged = db.get_room(id).unwrap().unwrap();
        assert_eq!(unchanged.updated_at, 100);
        assert_eq!(unchanged.last_checked_at, Some(100));
        assert_eq!(version(), initial, "仅 updated_at 变化不得作废监控快照");

        db.update_room_info_at(id, &info, 101).unwrap();
        assert!(version() > initial, "成功房态时间推进必须刷新快照");
        let after_success = version();
        db.update_room_info_at(
            id,
            &RoomInfo {
                room_name: "新标题".into(),
                ..info
            },
            101,
        )
        .unwrap();
        assert!(version() > after_success, "标题变化必须刷新快照");
    }
}
