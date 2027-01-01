//! 前后端共享的 IPC 数据契约。
//!
//! 这里的类型由 ts-rs 导出成 TypeScript（`pnpm gen:bindings`），
//! 因此任何字段变更都会同步反映到 `src/lib/bindings/`，避免手写两份定义漂移。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// 应用与运行环境信息，用于前端环境自检面板。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub platform: String,
    pub arch: String,
    /// 当前实际生效的 ffmpeg（手动配置优先，其次 PATH 与常见目录）；未找到时为 None。
    pub ffmpeg_path: Option<String>,
    pub data_dir: String,
    pub cache_dir: String,
    /// 本地回环流服务的端口（每个进程随机）。
    pub loopback_port: u16,
}

/// 一次可播放的流会话描述。
///
/// 注意：这里是「租约」的快照，消费者拿到后不应期望它随别人的操作变化。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct StreamDescriptor {
    pub url: String,
    pub session_id: String,
    pub kind: String,
    pub quality: String,
    pub format: String,
}

/// 结构化 IPC 错误：前端只依赖 code 做分支，message 仅用于展示。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct IpcError {
    pub code: String,
    pub message: String,
}

/// 房间：用户在监控页看到的一行。
///
/// 平台侧的展示信息会被轮询刷新；auto_record / record_qn / view_qn 是本地设置，
/// 轮询不会覆盖它们。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RoomRecord {
    /// SOOP 开播时间的来源、原始精度。无依据的旧数据不推断秒数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub soop_start_source: Option<String>,
    pub id: String,
    pub platform: String,
    pub room_key: String,
    pub canonical_url: String,
    pub title: String,
    pub host_name: String,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    pub area_name: Option<String>,
    pub is_live: bool,
    #[ts(type = "number | null")]
    pub started_at: Option<i64>,
    #[ts(type = "number | null")]
    pub online: Option<u64>,
    /// 开播后是否自动录制
    pub auto_record: bool,
    /// 是否暂停监控：暂停后不再定时刷新直播间信息
    pub monitor_paused: bool,
    /// 录制清晰度（qn 数值，10000 = 原画）
    pub record_qn: u32,
    /// 观看清晰度（0 = 跟随自动降级）
    pub view_qn: u32,
    /// 录制线路偏好（线路组名，None = 自动选最优）
    pub record_line: Option<String>,
    #[ts(type = "number | null")]
    pub last_checked_at: Option<i64>,
    /// 最近一场录制的摘要；由 session 写入/收尾时刷新，监控列表不再单独查 sessions。
    pub last_session_id: Option<String>,
    #[ts(type = "number | null")]
    pub last_session_started_at: Option<i64>,
    #[ts(type = "number")]
    pub last_session_duration_ms: i64,
    /// 最近一场录制的最终状态、原因与文件大小；详情抽屉用来显示结果。
    pub last_session_status: Option<String>,
    pub last_session_reason: Option<String>,
    #[ts(type = "number")]
    pub last_session_file_size: i64,
    /// 最近一场录制实际拿到的清晰度描述（如「2K · FLV · H.264」）；None 表示还没有录制。
    pub last_session_quality: Option<String>,
    /// 最近一场分组规格一致时的实际视频显示宽度（像素）；多段不一致或未确认时为 None。
    #[serde(default)]
    pub last_session_video_width: Option<u32>,
    /// 最近一场分组规格一致时的实际视频显示高度（像素）；多段不一致或未确认时为 None。
    #[serde(default)]
    pub last_session_video_height: Option<u32>,
    /// 最近一场分组内各段的实际画质或分辨率是否不一致（含部分已知部分未知）。
    #[serde(default)]
    pub last_session_specs_mixed: bool,
    /// 主播本地备注（可当成本地 ID）与标签（逗号分隔）。
    pub note: String,
    pub tags: String,
    /// 单房间自动录制规则：标题必须包含 / 不能包含的关键词（逗号分隔）。
    pub title_include: Option<String>,
    pub title_exclude: Option<String>,
    /// 单房间分片覆盖；None = 跟随全局设置，0 = 关闭该项。
    #[ts(type = "number | null")]
    pub split_max_duration_sec: Option<i64>,
    #[ts(type = "number | null")]
    pub split_max_size_mb: Option<i64>,
    /// 单房间通知覆盖；None = 跟随全局设置。
    pub notify_live: Option<bool>,
    pub notify_error: Option<bool>,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
    /// 平台账号 UID；B 站批量状态接口按 UID 查询，关注导入时写入。
    pub platform_uid: Option<String>,
    /// 是否来自关注导入：抖音关注房走 follow/feed 批量状态，手动房仍单房检查。
    #[serde(default)]
    pub batch_follow: bool,
    /// 平台内部房间号：抖音 follow/feed 批量状态必须用它（19 位），
    /// room_key 是页面 URL 上的 web_rid（12 位），两者不能混用。
    #[serde(default)]
    pub internal_room_id: Option<String>,
    /// 软删除时间；仅在「已移除」列表里有值。
    #[ts(type = "number | null")]
    pub removed_at: Option<i64>,
}

/// 已移除的直播间：房间信息 + 仍在磁盘上的录像汇总。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RemovedRoom {
    pub room: RoomRecord,
    /// 这个房间的录像场次（按 group 去重）。
    #[ts(type = "number")]
    pub session_count: i64,
    /// 这些录像的体积之和（字节）。
    #[ts(type = "number")]
    pub total_bytes: i64,
}

/// 正在进行的录制快照。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RecordingInfo {
    pub room_id: String,
    pub session_id: String,
    pub file_path: String,
    #[ts(type = "number")]
    pub started_at: i64,
    pub quality: String,
    pub line: String,
    /// 本次已确认写入的实际视频编码（h264 / h265）；未知时为 None，不按设置反推。
    #[serde(default)]
    pub codec: Option<String>,
    /// 本次已确认写入的源流格式（flv / hls / ts）；未知时为 None。
    #[serde(default)]
    pub source_format: Option<String>,
    /// 当前进程已确认落盘的实际视频显示宽度（像素，已按 SAR 与旋转展开）；未确认时为 None。
    #[serde(default)]
    pub video_width: Option<u32>,
    /// 当前进程已确认落盘的实际视频显示高度（像素，已按 SAR 与旋转展开）；未确认时为 None。
    #[serde(default)]
    pub video_height: Option<u32>,
    /// 本场目标档位与展示名（实际 quality 可能因匿名/Cookie 失效而降档）
    #[ts(type = "number")]
    pub target_qn: u32,
    pub target_quality: String,
    /// 当前连接使用的偏好，和已保存、下次重连生效的设置分开。
    #[serde(default)]
    pub saved_line: Option<String>,
    /// 最近成功连接采用的编码、源格式偏好。实际媒体可能因候选不足与偏好不同。
    #[serde(default)]
    pub saved_codec: Option<String>,
    #[serde(default)]
    pub saved_source_format: Option<String>,
    /// lower / higher / deferred / alternate，实际录制结果确认后才提交。
    #[serde(default)]
    pub quality_state: Option<String>,
    /// 录制阶段：starting | recording | waiting_network | finalizing 等
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub waiting_reason: Option<String>,
    /// 进入等待的 Unix 毫秒
    #[serde(default)]
    #[ts(type = "number | null")]
    pub waiting_since_ms: Option<i64>,
    /// 等待截止的 Unix 毫秒
    #[serde(default)]
    #[ts(type = "number | null")]
    pub deadline_ms: Option<i64>,
    /// 已写入的媒体时长（毫秒）
    #[serde(default)]
    #[ts(type = "number | null")]
    pub media_duration_ms: Option<i64>,
    /// 主动恢复阶段：checking | retrying | deferred | paused | restored | checked_once。
    #[serde(default)]
    pub restore_stage: Option<String>,
    /// 最近一次未能恢复或暂停主动升档的原因：unavailable | lag | temporary | unsafe | limit | unstable | credential | quick_fallback。
    /// quick_fallback 表示主动升档后短时间内两次退档，本场已暂停该目标的主动升档。
    #[serde(default)]
    pub restore_reason: Option<String>,
    /// 当前连接已尝试的试录次数（含首次，最多 3 次）。
    #[serde(default)]
    pub restore_attempts: u32,
    /// 当前会话前累计的有效时长，已扣除新段的交接重复量（毫秒）。
    /// 仅用于任务/监控进行中的显示，不改文件时长。
    #[serde(default)]
    #[ts(type = "number")]
    pub task_elapsed_base_ms: i64,
    /// 本任务首段会话标识；同任务换文件后保持不变。
    #[serde(default)]
    pub task_id: Option<String>,
}

/// 单个房间的录制历史汇总；详情抽屉的合计/可合并数不依赖分页结果。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct SessionSummary {
    /// 已登记的录像文件数，含合并成片。场次与时长只统计已结束的原录制任务。
    #[ts(type = "number")]
    pub file_count: i64,
    #[ts(type = "number")]
    pub total: i64,
    #[ts(type = "number")]
    pub total_bytes: i64,
    #[ts(type = "number")]
    pub mergeable: i64,
    #[ts(type = "number")]
    pub total_duration_ms: i64,
    /// 最近 7 天的场次、时长与体积。
    #[ts(type = "number")]
    pub recent_count: i64,
    #[ts(type = "number")]
    pub recent_duration_ms: i64,
    #[ts(type = "number")]
    pub recent_bytes: i64,
    /// 失败/中断场次，用于成功率。
    #[ts(type = "number")]
    pub failed_count: i64,
}

/// 正在录制的文件大小与所在磁盘剩余空间；详情抽屉轮询显示。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RecordingUsage {
    #[ts(type = "number")]
    pub bytes: i64,
    #[ts(type = "number")]
    pub disk_free: i64,
}

/// 监控排期快照：详情抽屉显示下次检查、退避与失败计数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct MonitorStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub soop_base_secs: Option<i64>,
    pub room_id: String,
    #[ts(type = "number")]
    pub next_check_in_secs: i64,
    /// 等待单房检查时在本平台的排队位置，从 1 开始。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub queue_position: Option<usize>,
    /// 最近一次成功采样确定的正常排期。重试、退避和在途等待不续期。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub planned_interval_secs: Option<i64>,
    pub inflight: bool,
    pub backoff: bool,
    #[ts(type = "number")]
    pub throttle_streak: u32,
    #[ts(type = "number")]
    pub error_count: u32,
    #[ts(type = "number | null")]
    pub last_checked_at: Option<i64>,
    pub last_outcome: Option<String>,
}

/// 监控页列表项 = 房间 + 实时录制状态 + 最近的错误。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RoomView {
    /// SOOP 最近的观看与录制权限证据，按当前身份和直播编号隔离。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub soop_access: Option<[String; 2]>,
    pub room: RoomRecord,
    pub recording: Option<RecordingInfo>,
    /// 无活动快照时的过渡阶段（starting / finalizing）。仅供展示，不代表正在采集。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub recording_transition: Option<String>,
    pub error: Option<String>,
    /// 标题过滤及误录处理状态，与网络或磁盘错误分开。
    pub title_state: Option<String>,
    /// 数据库可能保留上次标题，不能把它显示成本场标题。
    pub title_missing: bool,
}

/// 添加房间的结果：`created=false` 表示本地已有同一直播间，本次没有新增。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct AddRoomResult {
    pub title_state: Option<String>,
    pub title_missing: bool,
    pub room: RoomRecord,
    pub recording: Option<RecordingInfo>,
    pub error: Option<String>,
    pub created: bool,
}

/// B 站关注列表中的一位主播。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct FollowingUser {
    pub uid: String,
    pub uname: String,
    pub avatar_url: Option<String>,
}

/// 关注列表的一页；B 站每页最多返回 50 条。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct FollowingPage {
    #[ts(type = "number")]
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub items: Vec<FollowingUser>,
}

/// 斗鱼关注列表的一页。
///
/// 斗鱼接口没有独立的主播 UID，房间号就是稳定键；`items` 直接带直播状态，
/// 导入弹窗不需要再逐房间请求 betard。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DouyuFollowingPage {
    #[ts(type = "number")]
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub page_count: u32,
    pub items: Vec<LiveStatus>,
}

/// 虎牙关注列表的一页。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct HuyaFollowingPage {
    #[ts(type = "number")]
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub page_count: u32,
    pub items: Vec<LiveStatus>,
}

/// SOOP 的关注快照。账号令牌、媒体授权地址和房间密码不参与序列化。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct SoopFollowingPage {
    pub invalid_identities: u32,
    pub groups: std::collections::BTreeMap<String, String>,
    pub start_sources: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub resumable: bool,
    pub batch: String,
    pub total: u32,
    pub complete: bool,
    pub groups_known: bool,
    pub memberships: std::collections::BTreeMap<String, Vec<String>>,
    pub unknown: Vec<String>,
    pub items: Vec<LiveStatus>,
}

/// 抖音关注列表中的一位主播。
///
/// `web_rid` 是直播间页面号，能直接建房/取流；`internal_room_id` 是 follow/feed
/// 批量状态用的 19 位内部号。离线关注通常两者都没有，需要留在关注池里等开播。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DouyinFollow {
    pub uid: String,
    #[serde(default)]
    pub sec_uid: String,
    pub uname: String,
    pub avatar_url: Option<String>,
    pub is_live: bool,
    pub web_rid: Option<String>,
    pub internal_room_id: Option<String>,
    pub title: String,
    pub cover_url: Option<String>,
    pub area_name: Option<String>,
    #[ts(type = "number | null")]
    pub online: Option<u64>,
    #[ts(type = "number | null")]
    pub started_at: Option<i64>,
    /// 仅随本次平台响应传递，历史关注池中的时间来源未知。
    #[serde(default)]
    pub started_at_source: Option<String>,
    /// 已在关注池里（含已转成正式房间的项）。
    #[serde(default)]
    pub in_pool: bool,
    /// 转成正式房间后是否继续监控。
    #[serde(default = "default_true")]
    pub monitor: bool,
    /// 转成正式房间后是否自动录制。
    #[serde(default)]
    pub auto_record: bool,
    /// 关注池项转成的正式房间 ID；为空表示还在等开播。
    pub promoted_room_id: Option<String>,
}

fn default_true() -> bool {
    true
}

/// 抖音关注列表的一页。分页游标是上一页的 `min_time`，不是页码。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DouyinFollowingPage {
    pub items: Vec<DouyinFollow>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// 一批关注项加入关注池的结果。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DouyinPoolAddResult {
    pub added: u32,
    pub updated: u32,
}

/// 一位关注主播的直播状态；room_id 为空表示该用户没有直播间。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct LiveStatus {
    pub uid: String,
    pub room_id: Option<String>,
    pub short_id: Option<String>,
    pub uname: String,
    pub title: String,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    pub area_name: Option<String>,
    pub is_live: bool,
    /// 斗鱼轮播录像：show_status 可能是 1，但 videoLoop=1 不算真正开播。
    #[serde(default)]
    pub video_loop: bool,
    /// 平台给出的本场开播时间（Unix 秒）；0/缺失表示平台没有可用的开播时间。
    #[ts(type = "number | null")]
    pub started_at: Option<i64>,
    #[ts(type = "number | null")]
    pub online: Option<u64>,
}

/// 导入一条关注主播所需的快照；由前端从关注列表与批量状态拼出来。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ImportRoomInput {
    /// 关注来源平台；缺省按 B 站处理，兼容旧调用方。
    #[serde(default)]
    pub platform: Option<String>,
    pub uid: String,
    pub room_id: String,
    pub short_id: Option<String>,
    pub uname: String,
    pub title: String,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    pub area_name: Option<String>,
    pub is_live: bool,
    /// 平台给出的本场开播时间；导入时带上，避免沿用上一次的开播时间。
    #[serde(default)]
    #[ts(type = "number | null")]
    pub started_at: Option<i64>,
    /// 开播时间来源（抖音区分 start_time / create_time）；旧调用方可缺失，未知不当作 start_time。
    #[serde(default)]
    pub started_at_source: Option<String>,
    #[ts(type = "number | null")]
    pub online: Option<u64>,
    /// 斗鱼轮播标志；导入时写进房间 extra，避免刷新后误判。
    #[serde(default)]
    pub video_loop: Option<bool>,
    /// 抖音内部 19 位 room_id（follow/feed 批量状态用）；web_rid 才是 room_key。
    #[serde(default)]
    pub internal_room_id: Option<String>,
}

/// 单条导入失败的原因；不阻断其他条目。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ImportFailure {
    pub uid: String,
    pub uname: String,
    pub message: String,
}

/// 批量导入结果：新增、已存在与失败分开计数，前端可逐条提示。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ImportRoomsResult {
    pub added: u32,
    pub existing: u32,
    pub failed: Vec<ImportFailure>,
}

/// 一场录制内的一个实际画质区间。
///
/// 断流续录可能拿到不同档位：起点 `at` 是这一档开始生效的 Unix 秒，
/// 最后一段的终点取会话结束时间。只在档位真的变化时追加，避免同档重复。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct QualitySegment {
    #[ts(type = "number")]
    pub at: i64,
    pub qn: u32,
    pub quality: String,
    pub line: String,
}

/// 录像条目来源类型：原始录制或合并成片。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub enum MediaKind {
    #[default]
    Recording,
    Merge,
}

/// 一次录制记录（历史页数据源）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RecordSession {
    pub id: String,
    pub room_id: String,
    #[ts(type = "number")]
    pub started_at: i64,
    #[ts(type = "number | null")]
    pub ended_at: Option<i64>,
    /// recording | finished | failed | aborted
    pub status: String,
    /// stream_ended 表示已确认下播，stream_interrupted 表示中断且未确认下播。
    /// 其他常见值包括 stopped、error、app_exit、network_wait_timeout、proxy_repair_timeout。
    pub reason: Option<String>,
    /// 录像条目来源类型：recording（原录制）或 merge（合并成片）。
    #[serde(default)]
    pub media_kind: MediaKind,
    pub file_path: Option<String>,
    #[ts(type = "number")]
    pub file_size: i64,
    #[ts(type = "number")]
    pub duration_ms: i64,
    pub quality: Option<String>,
    /// 已确认的实际视频显示宽度（像素）；合并成片为实际输出宽度；未确认时为 None。
    #[serde(default)]
    pub video_width: Option<u32>,
    /// 已确认的实际视频显示高度（像素）；合并成片为实际输出高度；未确认时为 None。
    #[serde(default)]
    pub video_height: Option<u32>,
    /// 仅合并成片有意义：输入各段分辨率是否不一致；普通录像或旧记录未知时为 None。
    #[serde(default)]
    pub output_mixed_dimensions: Option<bool>,
    /// 本场各时段的实际画质；空数组表示旧记录只有单值 quality
    pub quality_history: Vec<QualitySegment>,
    /// 实际使用的线路组名
    pub line: Option<String>,
    pub error: Option<String>,
    /// 与视频同名的弹幕存档（JSONL），未开启弹幕时为空
    pub danmaku_path: Option<String>,
    /// 本场落盘的弹幕条数
    #[ts(type = "number")]
    pub danmaku_count: i64,
    /// 源封装母带路径；后处理删源后仍保留，便于追溯
    pub source_path: Option<String>,
    /// 后处理模式：source | convert | custom
    pub post_mode: String,
    /// 后处理状态：recording | sealed | posting | validating | committing | done | failed
    pub post_state: String,
    /// 源封装母带是否已移入回收站
    pub source_deleted: bool,
    /// 后处理失败原因；失败时 file_path 仍指向可播放的源文件
    pub post_error: Option<String>,
    /// 最近一次成功烧录的派生文件；不占用主文件 file_path
    pub burn_path: Option<String>,
    /// 烧录状态：none | running | done | failed | cancelled
    pub burn_state: String,
    /// 最近一次烧录失败原因
    pub burn_error: Option<String>,
    /// 分割录制：同一场直播的片段共享 group_id（首片段 id）；普通录制为空
    pub group_id: Option<String>,
    /// 分割录制：片段序号，从 0 递增
    #[ts(type = "number")]
    pub clip_index: i64,
}

/// 本地后处理的产物：转封装 / 截图 / 弹幕 ASS / 合并。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct PostResult {
    /// 跨文件去重结果，独立于弹幕、字幕警告。
    #[serde(default)]
    pub overlap_message: Option<String>,
    /// mp4 | screenshot | ass | merge
    pub kind: String,
    pub path: String,
    #[ts(type = "number")]
    pub size: i64,
    /// 合并成品实测时长。
    #[ts(type = "number | null")]
    pub duration_ms: Option<u64>,
    /// 实际输出视频显示宽度（像素）；无视频产物或未确认时为 None。
    #[serde(default)]
    pub video_width: Option<u32>,
    /// 实际输出视频显示高度（像素）；无视频产物或未确认时为 None。
    #[serde(default)]
    pub video_height: Option<u32>,
    /// 仅合并产物有意义：输入各段分辨率是否不一致；其他产物或旧记录未知时为 None。
    #[serde(default)]
    pub mixed_dimensions: Option<bool>,
    /// 达到提醒阈值的合并时长差。
    #[ts(type = "number | null")]
    pub shortfall_ms: Option<u64>,
    /// 已保存视频，但弹幕或附属文件出现可定位的错误。
    pub warning: Option<String>,
    /// 额外说明（例如合并了几段）
    pub message: Option<String>,
}

/// 后处理进度：task 是任务 id，session_id 用来对应媒体库条目。
///
/// stage 取值：queued | preparing | converting | validating | done | failed | cancelled。
/// state 是粗粒度状态：queued | running | done | failed | cancelled。
/// 转换阶段按 ffmpeg 的 out_time 计算百分比；算不出时保持 5%，
/// 任务结束由 done/failed/cancelled 事件收口。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct PostProgress {
    pub task: String,
    pub session_id: String,
    #[ts(type = "number")]
    pub percent: i64,
    pub stage: String,
    pub state: String,
    pub message: Option<String>,
}

/// 应用级播报：前端据此弹系统通知（文案在前端 i18n，后端不硬编码）。
///
/// kind 取值：started | ended | failed | disk_full | disk_lost（录制）、
/// quality_fallback（所选画质不可用，已降档开录）、view_failed（观看槽位放弃重连）、
/// credential_expired（登录态复验失败）。
/// 非录制类的 room_id 为空串，host_name 放房间名或账号名。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct AppNotice {
    pub kind: String,
    pub room_id: String,
    pub host_name: String,
    pub detail: Option<String>,
    /// 单房间通知关闭时为 true；前端据此静默本条通知。
    pub suppress: bool,
    /// 代理双路故障归并事件 ID（仅 proxy_unavailable 汇总使用）
    #[serde(default)]
    pub incident_id: Option<String>,
    #[serde(default)]
    pub platforms: Option<Vec<String>>,
    #[serde(default)]
    pub purposes: Option<Vec<String>>,
    #[serde(default)]
    pub waiting_count: Option<u32>,
    #[serde(default)]
    pub code: Option<String>,
}

/// 观看槽位快照：每个槽位一条独立的转封装管道。
///
/// url 为空表示还没起播（starting / reconnecting / error），前端据此显示占位。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ViewSlotInfo {
    /// 0..3
    pub slot: u8,
    pub room_id: String,
    /// 本次打开的观看标识，重连、换画质与换线不变。
    #[serde(default)]
    pub view_generation: Option<String>,
    /// starting | playing | reconnecting | error
    pub status: String,
    pub url: Option<String>,
    /// 请求的画质（qn 数值，0 表示跟随平台自动）
    pub requested_qn: u32,
    /// 平台实际给的画质
    pub actual_qn: u32,
    pub quality: Option<String>,
    /// 实际使用的线路组名
    pub line: Option<String>,
    /// 用户手选的线路组名；None 表示自动
    pub preferred_line: Option<String>,
    pub error: Option<String>,
    /// 断线重连的锚点（epoch 毫秒）；None 表示当前不在等待重连
    #[ts(type = "number | null")]
    pub retry_at: Option<i64>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub waiting_reason: Option<String>,
    /// 媒体源发布时分配的唯一标识，未发布或已清除时为空。首帧反馈须匹配此标识。
    #[serde(default)]
    pub source_generation: Option<String>,
    /// 随当前源发布的画质与线路摘要。SOOP 观看不另行发起媒体授权。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_options: Option<StreamOptions>,
    /// 当前媒体源的完整档名，发布源时即可提供。播放器须在确认该源首帧后才显示为当前播放。
    #[serde(default)]
    pub actual_label: Option<String>,
    /// 用户目标档位的展示名；未知时为 None。
    #[serde(default)]
    pub target_label: Option<String>,
    /// same / lower / higher / unknown / pending
    #[serde(default)]
    pub quality_relation: Option<String>,
    /// 档位比较原因短码；无依据时为 None。
    #[serde(default)]
    pub quality_reason: Option<String>,
    /// 实际播放编码；未知时为 None。
    #[serde(default)]
    pub actual_codec: Option<String>,
    /// 实际封装格式；未知时为 None。
    #[serde(default)]
    pub actual_format: Option<String>,
    /// 实际播放管线模式：light_flv | light_hls | ffmpeg_hls；未发布或未知时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub playback_mode: Option<String>,
    /// 当前是否与其他消费端（如录制）共享同一路上游媒体流；未发布或未知时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stream_shared: Option<bool>,
    /// 从轻量播放回退到 FFmpeg 或未能走轻量时的非敏感原因短码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub fallback_reason: Option<String>,
}

/// 当前 WebView 可播放的视频编码能力；None 表示缺失或未知。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ViewCodecSupport {
    #[serde(default)]
    pub h264: Option<bool>,
    #[serde(default)]
    pub h265: Option<bool>,
    #[serde(default)]
    pub av1: Option<bool>,
    /// 浏览器是否支持 MSE 实时 HTTP-FLV 播放（mpegts.js mseLivePlayback）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mse_flv: Option<bool>,
    /// 浏览器 MSE 是否明确支持 H.264。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mse_h264: Option<bool>,
    /// 浏览器 MSE 是否明确支持 H.265/HEVC（mpegts.js 仅走 MSE hvc1，不能借原生 HLS）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mse_h265: Option<bool>,
    /// 浏览器 MSE 是否明确支持 AV1。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mse_av1: Option<bool>,
    /// 浏览器是否支持 hls.js MSE 或原生 HLS 直播。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub hls_light: Option<bool>,
}

/// 一条可用线路（来自取流结果的分组），用于手动指定录制线路。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct LineInfo {
    /// 稳定的选择标识。显示名称不唯一，旧版客户端可以忽略此字段。
    #[serde(default)]
    pub line_id: Option<String>,
    pub name: String,
    pub priority: u32,
    /// 该线路首选的画质名（用于在选择器里给用户一点判断依据）
    pub quality: String,
    /// 按当前录制设置预计新开录会优先选择的视频编码（h264 / h265）；无证据时 None。
    #[serde(default)]
    pub codec: Option<String>,
    /// 按当前录制设置预计新开录会优先选择的源流格式（flv / hls / ts）；无证据时 None。
    #[serde(default)]
    pub source_format: Option<String>,
    /// 明确不可录时的原因短码；None 表示可用或能力仍待确认。
    #[serde(default)]
    pub unavailable_reason: Option<String>,
    pub candidates: usize,
}

/// 一档画质：qn 是应用内请求用的统一值。
///
/// label 是完整平台展示名（含高帧率等标签），hint 只补充编码、码率等，不重复标签。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct QualityInfo {
    pub qn: u32,
    pub label: String,
    /// 补充编码、码率等；不重复 label 里的标签。
    pub hint: Option<String>,
    /// 当前房间 / 账号是否真的可选。
    pub available: bool,
    /// h264 / h265 / av1 / unknown
    pub codec: Option<String>,
    /// 无标签短名；未知时为 None。
    #[serde(default)]
    pub short_label: Option<String>,
    /// 可播放编码列表：h264 / h265 / av1 / unknown；为空时回看 codec。
    #[serde(default)]
    pub codecs: Vec<String>,
    /// 有具体依据的不可用原因：permission / unavailable；不确定时为 None。
    #[serde(default)]
    pub unavailable_reason: Option<String>,
    /// 明确可比较的码率（kbps）；未知时为 None。
    #[serde(default)]
    pub rank_kbps: Option<u32>,
}

/// 当前房间的画质与线路能力清单。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct StreamOptions {
    pub qualities: Vec<QualityInfo>,
    pub lines: Vec<LineInfo>,
}

/// 平台表情（目前只有 B 站直播表情）。
///
/// 一条带表情的弹幕仍然保留 `content` 作为占位/回退文字；每个表情在正文里
/// 用 `[alt]` 占位，可以出现在开头、中间或结尾，客户端按占位符拆成文字/表情片段。
/// 同一条弹幕可以携带多个不同表情（B 站内联小表情），顺序以正文占位符为准。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DanmakuEmote {
    /// 图片地址（B 站 CDN 的 https 地址）。
    pub url: String,
    /// 平台声明的原始像素宽高，用于按比例计算画布尺寸；0 表示平台未提供。
    pub width: u32,
    pub height: u32,
    /// 无障碍/图片加载失败时的替代文字，不含外层方括号。
    pub alt: String,
    /// B 站 is_dynamic：GIF/WebP 动图。
    pub animated: bool,
    /// 是否是 B 站大表情/表情包（info[0][13]）。前端按 1.8em 绘制；
    /// 内联小表情（extra.emots）为 false，按 1em 绘制。
    #[serde(default)]
    pub large: bool,
}

fn default_danmaku_position() -> String {
    "scroll".into()
}

/// B 站醒目留言（Super Chat）的卡片数据。
///
/// 只有 B 站会下发这些字段；其他平台即使有「超级弹幕」也仍然按普通滚动文字展示。
/// 颜色/图片是平台原始字段，保留用于 JSONL 兼容；当前 Canvas 与 ASS 只用
/// `price` 选 blivechat classic 价格档、用 `message` 排正文，不渲染头像/背景图。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct SuperChatInfo {
    /// 价格（元）。
    #[ts(type = "number")]
    pub price: u64,
    /// 去掉价格前缀后的正文，供卡片直接排版。
    pub message: String,
    pub background_image: String,
    pub background_color: String,
    pub background_color_start: String,
    pub background_color_end: String,
    pub background_bottom_color: String,
    pub background_price_color: String,
    pub background_icon: String,
    pub message_font_color: String,
    pub face: String,
    pub face_frame: String,
    pub name_color: String,
}

/// 回放表情帧图集。durations 为各帧的毫秒时长，loops 为空表示循环播放。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct EmoteFrames {
    pub image: String,
    pub width: u32,
    pub height: u32,
    pub columns: u32,
    pub durations: Vec<u32>,
    pub loops: Option<u32>,
}

/// 一条弹幕（已归一化，平台差异在客户端层消化）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DanmakuMessage {
    /// 相对连接建立（或录制开始）的毫秒偏移
    #[ts(type = "number")]
    pub offset_ms: i64,
    /// chat | gift | super_chat | guard
    pub kind: String,
    /// scroll | top | bottom。B 站 DANMU_MSG 的 mode 4/5 分别映射到 top/bottom，
    /// 其他平台和旧录像默认 scroll；回放/录制时也要保留这个位置语义。
    #[serde(default = "default_danmaku_position")]
    pub position: String,
    /// 仅礼物、SC、上舰携带；四平台普通聊天在服务端归一化时已清空。
    pub user: Option<String>,
    pub content: String,
    /// 0xRRGGBB
    pub color: u32,
    /// 本条弹幕携带的所有表情；普通文本为空数组。
    ///
    /// 纯文字、Unicode emoji 不需要图片，仍直接放在 `content` 里由 Canvas 字体绘制；
    /// 只有平台下发了图片地址的 B 站大表情/内联小表情才进入这里。
    #[serde(default)]
    pub emotes: Vec<DanmakuEmote>,
    /// B 站 SC 原始样式；普通弹幕、礼物和其他平台为 None。渲染只消费 price/message。
    #[serde(default)]
    pub super_chat: Option<SuperChatInfo>,
}

/// 搜索命中的时间始终相对于所属片段，跨段时按 sessionId 定位。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ReplayChatHit {
    pub session_id: String,
    #[ts(type = "number")]
    pub clip_index: i64,
    pub message: DanmakuMessage,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ReplayChatPage {
    pub hits: Vec<ReplayChatHit>,
    pub total: usize,
    pub failed_clips: usize,
}

/// 批量推送：每 200ms 合并一次，避免高频事件把 webview 打满。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DanmakuBatch {
    pub room_id: String,
    /// 以接收消息时的观看标识为准，避免同房重开接到旧消息。
    #[serde(default)]
    pub view_generation: Option<String>,
    pub messages: Vec<DanmakuMessage>,
}

/// 弹幕外观默认值：设置页保存到 `app_setting`，录制开始快照到旁挂文件。
///
/// 观看/回放使用「全局默认 + 会话临时覆盖」；录制、ASS 和后续烧录
/// 只使用录制开始时的全局快照，避免中途改设置导致同一场录像前后不一致。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct DanmakuProfile {
    /// 不透明度 0.3 – 1
    pub opacity: f64,
    /// 字号倍率 0.75 – 1.6
    pub font_scale: f64,
    /// 滚动速度倍率 0.5 – 2（越大越快）
    pub speed: f64,
    /// 弹幕占画面高度的比例；只允许 25%、50%、75%、100%
    pub area: f64,
    /// 轨道全满时是否允许叠加显示
    pub overlap: bool,
    /// 字号是否随播放器尺寸缩放
    pub scale_with_screen: bool,
    /// sans | serif | kai
    pub font_family: String,
    /// 是否使用粗体
    pub bold: bool,
    /// heavy | outline | shadow45
    pub outline: String,
    /// scroll | card
    pub sc_mode: String,
    /// left | right
    pub sc_side: String,
}

impl Default for DanmakuProfile {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            font_scale: 1.0,
            speed: 1.0,
            area: 1.0,
            overlap: true,
            scale_with_screen: true,
            font_family: "sans".into(),
            bold: true,
            outline: "heavy".into(),
            sc_mode: "card".into(),
            sc_side: "left".into(),
        }
    }
}

fn clamp_profile(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

impl DanmakuProfile {
    /// 夹紧所有可手改的字段；DB/前端/旧文件都先经过这里。
    pub fn sanitized(&self) -> Self {
        let defaults = Self::default();
        let area = if self.area.is_finite() {
            [0.25, 0.5, 0.75, 1.0]
                .into_iter()
                .min_by(|a, b| {
                    (a - self.area)
                        .abs()
                        .partial_cmp(&(b - self.area).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(1.0)
        } else {
            defaults.area
        };
        Self {
            opacity: clamp_profile(self.opacity, 0.3, 1.0, defaults.opacity),
            font_scale: clamp_profile(self.font_scale, 0.75, 1.6, defaults.font_scale),
            speed: clamp_profile(self.speed, 0.5, 2.0, defaults.speed),
            area,
            overlap: self.overlap,
            scale_with_screen: self.scale_with_screen,
            font_family: if matches!(self.font_family.as_str(), "sans" | "serif" | "kai") {
                self.font_family.clone()
            } else {
                defaults.font_family
            },
            bold: self.bold,
            outline: if matches!(self.outline.as_str(), "heavy" | "outline" | "shadow45") {
                self.outline.clone()
            } else {
                defaults.outline
            },
            sc_mode: if matches!(self.sc_mode.as_str(), "scroll" | "card") {
                self.sc_mode.clone()
            } else {
                defaults.sc_mode
            },
            sc_side: if matches!(self.sc_side.as_str(), "left" | "right") {
                self.sc_side.clone()
            } else {
                defaults.sc_side
            },
        }
    }
}

/// 弹幕烧录参数。
///
/// 全局默认保存在 `app_setting`；单次烧录可以覆盖；失败重试读取
/// `record_session.burn_options` 里的快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct BurnOptions {
    /// source | 2160p | 1440p | 1080p | 720p | 480p
    pub resolution: String,
    /// 18–28；越小越清晰、文件越大
    pub crf: u32,
    /// veryfast | fast | medium | slow
    pub preset: String,
    /// aac192 | aac128 | copy | none
    pub audio: String,
}

pub const BURN_RESOLUTIONS: [&str; 6] = ["source", "2160p", "1440p", "1080p", "720p", "480p"];
pub const BURN_PRESETS: [&str; 4] = ["veryfast", "fast", "medium", "slow"];
pub const BURN_AUDIOS: [&str; 4] = ["aac192", "aac128", "copy", "none"];
pub const BURN_CRF_MIN: u32 = 18;
pub const BURN_CRF_MAX: u32 = 28;

impl Default for BurnOptions {
    fn default() -> Self {
        Self {
            resolution: "source".into(),
            crf: 20,
            preset: "medium".into(),
            audio: "aac192".into(),
        }
    }
}

impl BurnOptions {
    /// 夹紧所有可手改/旧数据库字段；UI 与后端共用同一套合法值。
    pub fn sanitized(&self) -> Self {
        let defaults = Self::default();
        Self {
            resolution: if BURN_RESOLUTIONS.contains(&self.resolution.as_str()) {
                self.resolution.clone()
            } else {
                defaults.resolution
            },
            crf: self.crf.clamp(BURN_CRF_MIN, BURN_CRF_MAX),
            preset: if BURN_PRESETS.contains(&self.preset.as_str()) {
                self.preset.clone()
            } else {
                defaults.preset
            },
            audio: if BURN_AUDIOS.contains(&self.audio.as_str()) {
                self.audio.clone()
            } else {
                defaults.audio
            },
        }
    }

    /// 任务中心与完成文案用的短摘要。
    pub fn summary(&self) -> String {
        let resolution = match self.resolution.as_str() {
            "2160p" => "4K",
            "1440p" => "2K",
            "1080p" => "1080p",
            "720p" => "720p",
            "480p" => "480p",
            _ => "跟随源",
        };
        let audio = match self.audio.as_str() {
            "aac128" => "AAC128k",
            "copy" => "复制音频",
            "none" => "无音频",
            _ => "AAC192k",
        };
        let preset = match self.preset.as_str() {
            "veryfast" => "极速",
            "fast" => "快速",
            "medium" => "均衡",
            "slow" => "慢速",
            other => other,
        };
        format!("{resolution} · CRF{} · {preset} · {audio}", self.crf)
    }
}

/// 烧录前预检：前端弹窗用它显示目标文件、磁盘、libass 与阻塞原因。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct BurnPreflight {
    pub source_path: String,
    pub target_path: String,
    #[ts(type = "number")]
    pub duration_ms: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    #[ts(type = "number")]
    pub source_size: i64,
    #[ts(type = "number | null")]
    pub free_bytes: Option<u64>,
    #[ts(type = "number")]
    pub required_bytes: u64,
    #[ts(type = "number")]
    pub estimated_ms: u64,
    pub libass_ready: bool,
    pub has_video: bool,
    pub audio_codec: Option<String>,
    pub audio_copy_ok: bool,
    /// no_source | already_burned | recording | no_jsonl | probe_failed |
    /// no_video | no_libass | audio_not_aac | low_disk
    pub blocked_code: Option<String>,
    pub blocked_detail: Option<String>,
}

/// 全局设置（v1 只有一个作用域，即「全局」）。
///
/// 为什么不用 docs/19 里的四级作用域表：v1 只有单账号单库，
/// 四级覆盖没有真实使用场景；等会话级覆盖真正出现时再拆表。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct Settings {
    /// 新房间的默认录制画质（qn；0 = 跟随平台，40000 = 最高可用，10000 = 原画）
    pub default_record_qn: u32,
    /// 新房间的默认观看画质（0 = 自动）
    pub default_view_qn: u32,
    /// 拉流源格式偏好：auto | flv | hls | ts
    pub record_source_format: String,
    /// 拉流编码偏好：auto | h264 | h265
    pub record_codec: String,
    /// 房间标题变化时切分录像
    pub split_on_title: bool,
    /// 单片最大时长（秒）；0 = 不限
    pub split_max_duration_sec: u32,
    /// 单片最大体积（MB，1 MB = 1024 × 1024 字节）；0 = 不限
    pub split_max_size_mb: u32,
    /// 媒体库根目录
    pub media_root: String,
    /// 手动指定的 ffmpeg 可执行文件（绝对路径）；空串表示自动检测
    pub ffmpeg_path: String,
    /// 录制开始/结束时是否发系统通知
    pub notify_enabled: bool,
    /// 播放与录制异常（取流失败、磁盘写满）是否发系统通知
    pub notify_error: bool,
    /// 登录失效是否发系统通知
    pub notify_auth: bool,
    /// zh-CN | en-US | system
    pub language: String,
    /// light | dark | system（默认 light）
    pub theme: String,
    /// 录像保留天数（0 = 不按天删除）
    pub retention_days: u32,
    /// 媒体库总容量上限 GB（0 = 不限）
    pub max_total_gb: u32,
    /// 后处理模式：source（只保留源封装）| convert（转成指定封装）| custom（自定义 ffmpeg 参数）
    pub post_mode: String,
    /// convert 模式的目标封装：mp4 | mkv | ts
    pub post_convert_format: String,
    /// convert 成功后是否把源封装移入系统回收站
    pub post_delete_source: bool,
    /// custom 模式的完整 ffmpeg 参数模板，必须包含 {input} 与 {output}
    pub post_custom_command: String,
    /// custom 模式的输出扩展名（不含点）
    pub post_custom_output_ext: String,
    /// custom 模式的超时时间（秒）
    pub post_custom_timeout_sec: u32,
    /// 弹幕烧录默认分辨率：source | 2160p | 1440p | 1080p | 720p | 480p
    pub burn_resolution: String,
    /// 弹幕烧录默认 CRF：18–28
    pub burn_crf: u32,
    /// 弹幕烧录默认编码预设：veryfast | fast | medium | slow
    pub burn_preset: String,
    /// 弹幕烧录默认音频：aac192 | aac128 | copy | none
    pub burn_audio: String,
    /// 点击烧录时是否先弹出参数确认
    pub burn_confirm: bool,
    /// 关闭主窗口时的行为：tray = 最小化到托盘，quit = 退出程序
    pub close_action: String,
    /// 阻止系统空闲休眠（录制/观看期间保持唤醒）
    pub prevent_sleep: bool,
    /// 监控检测间隔（秒）；0 = 关闭自动检测，只能手动刷新
    pub monitor_interval_sec: u32,
    /// 连续失败（限流/网络）时是否自动加大检测间隔
    pub monitor_backoff_enabled: bool,
    /// 自动回退的间隔上限（秒）
    pub monitor_backoff_cap_sec: u32,
    /// 录制文件名模板（不含目录与扩展名）
    pub media_filename_template: String,
    /// 去掉文件名里的 emoji 与特殊符号
    pub media_strip_emoji: bool,
    /// 按「平台/主播」建子目录
    pub media_group_dirs: bool,
    /// 日志目录；空串表示使用平台默认目录
    pub log_dir: String,
    /// 日志保留天数（0 = 不按天清理，磁盘占用只受日志量与保留窗口影响）
    pub log_retention_days: u32,
    /// 录像是否保存弹幕（关闭后不生成 JSONL/ASS，观看端实时弹幕不受影响）
    pub record_danmaku: bool,
    /// 正常录制结束后是否自动导出同名 ASS；已有字幕不覆盖
    pub record_danmaku_auto_ass: bool,
    /// 录像弹幕是否保存礼物事件
    pub record_danmaku_gift: bool,
    /// 录像弹幕是否保存醒目留言（B 站 SC）
    pub record_danmaku_super_chat: bool,
    /// 录像弹幕是否保存舰长开通（B 站）
    pub record_danmaku_guard: bool,
    /// 分平台代理总开关（默认关闭）
    pub proxy_enabled: bool,
    /// 规范化后的代理地址（无凭据、保留显式端口）
    pub proxy_url: String,
    /// 启用代理的平台 ID 列表（排序去重）
    pub proxy_platforms: Vec<String>,
    /// 同场连播（默认关闭）：看完当前段后自动播放同一场的下一段。仅影响本地录像回放，不修改录像文件。
    #[serde(default)]
    pub auto_play_same_group: bool,
    /// 自动无损合并跨画质录像（默认关闭）：整场结束后把兼容分段另存为成片，原段保留；启用时长或大小分割的录像只支持手动合并。
    #[serde(default)]
    pub auto_merge_quality: bool,
}

/// 代理草稿：测试连接或保存前由前端提交的地址与平台，不改动生效配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ProxyDraft {
    pub url: String,
    pub platforms: Vec<String>,
}

/// 代理测试的单项结果；platform 为空串表示只检查代理地址本身。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ProxyTestResult {
    pub platform: String,
    pub ok: bool,
    #[ts(type = "number")]
    pub elapsed_ms: u32,
    pub stage: String,
    pub code: Option<String>,
    #[ts(type = "number | null")]
    pub status: Option<u16>,
}

/// 代理运行快照；不含原始地址、令牌或错误详情。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ProxyRuntime {
    #[ts(type = "number")]
    pub revision: u32,
    #[ts(type = "number")]
    pub config_revision: u32,
    pub enabled: bool,
    pub platforms: Vec<String>,
    pub error: Option<String>,
    pub entries: Vec<ProxyEntry>,
}

/// 平台 × 用途的代理运行项。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ProxyEntry {
    pub platform: String,
    pub purpose: String,
    /// direct | unknown | proxy | trying_direct | temporary_direct | unavailable | config_error | restricted
    pub state: String,
    pub code: Option<String>,
    pub target_id: Option<String>,
    pub host: Option<String>,
    #[ts(type = "number | null")]
    pub port: Option<u16>,
    #[ts(type = "number | null")]
    pub next_check_ms: Option<i64>,
    #[ts(type = "number | null")]
    pub checked_at_ms: Option<i64>,
    #[ts(type = "number")]
    pub active_proxy: u32,
    #[ts(type = "number")]
    pub active_direct: u32,
    #[ts(type = "number")]
    pub active_old: u32,
}

/// ffmpeg 探测状态：设置页用它显示实际使用的路径与来源。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct FfmpegStatus {
    /// 手动配置的路径；空串表示自动检测
    pub configured: String,
    /// 当前实际生效的绝对路径；未找到时为 None
    pub path: Option<String>,
    /// manual | path | candidate | missing
    pub source: String,
    /// ffmpeg -version 的首行（截断到 160 字符）
    pub version: Option<String>,
    /// 是否存在带 libass 的 ffmpeg（弹幕烧录需要）
    pub ass: bool,
}

/// 日志运行状态：设置页用它显示「实际写到哪里、有没有降级」。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct LogStatus {
    /// 当前实际生效的目录
    pub dir: String,
    /// 平台默认目录（设置里清空时用它）
    pub default_dir: String,
    /// 设置里保存的目录；空串表示跟随默认
    pub configured: String,
    /// 生效的保留天数
    pub retention_days: u32,
    /// 当前正在写的文件（没有则为空）
    pub current_file: Option<String>,
    /// 目录里的日志文件数（含分段）
    #[ts(type = "number")]
    pub file_count: u64,
    /// 日志文件总字节数
    #[ts(type = "number")]
    pub total_bytes: u64,
    /// 因队列满/pending 溢出/写失败被丢弃的日志片段数（按写入批次计，不是行数）
    #[ts(type = "number")]
    pub dropped: u64,
    /// 最近一次写失败原因
    pub last_error: Option<String>,
    /// 最近一次运行中降级：从哪个目录回落到哪个目录
    pub fallback: Option<String>,
}

/// 文件名模板预览：用示例房间渲染一次，前端直接展示。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct FilenamePreview {
    /// 渲染出的文件名（不含扩展名与目录）
    pub name: String,
    /// 完整路径（示例根目录 + 目录结构 + 文件名 + .mp4）
    pub path: String,
    /// 模板是否可用
    pub valid: bool,
    /// 不可用时的原因
    pub error: Option<String>,
}

/// 关闭程序时还没结束的任务（录制、转封装、合并、弹幕导出）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ActiveTask {
    /// 稳定标识，前端用它做列表 key
    pub id: String,
    /// record | remux | burn | merge | danmaku
    pub kind: String,
    /// 房间标题或文件名，直接展示
    pub title: String,
    /// 次要说明（画质、来源文件），可为空
    pub detail: Option<String>,
}

/// 任务中心的一条记录：运行中的任务来自内存，结束后的任务来自数据库。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskRecord {
    /// 稳定标识；录制是 record:{session}，后处理沿用 post::run 的 task id
    pub id: String,
    /// record | post | remux | burn | merge | danmaku
    pub kind: String,
    pub title: String,
    pub detail: Option<String>,
    /// running | done | failed | cancelled | interrupted
    pub state: String,
    #[ts(type = "number")]
    pub percent: i64,
    /// queued / preparing / running / validating / committing / done / failed / cancelled
    pub stage: Option<String>,
    pub message: Option<String>,
    pub session_id: Option<String>,
    pub room_id: Option<String>,
    #[ts(type = "number")]
    pub started_at: i64,
    /// 进入队列的时刻；与 started_at 分开，排队等待时长才准确。
    #[ts(type = "number | null")]
    pub queued_at: Option<i64>,
    /// 真正开始执行（离开 queued）的时刻；排队中被取消时为空。
    #[ts(type = "number | null")]
    pub started_running_at: Option<i64>,
    #[ts(type = "number | null")]
    pub finished_at: Option<i64>,
}

/// 一条阶段事件：只记录阶段/状态转换与进度里程碑，不按秒存进度。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskEvent {
    #[ts(type = "number")]
    pub id: i64,
    pub task_id: String,
    pub run_id: Option<String>,
    /// record | finalize | post | remux | merge | danmaku | thumbnail | commit
    pub kind: String,
    pub stage: String,
    /// queued | running | done | failed | cancelled | interrupted
    pub state: String,
    #[ts(type = "number")]
    pub percent: i64,
    pub message: Option<String>,
    #[ts(type = "number")]
    pub at: i64,
}

/// 一页阶段事件：按 (at, id) 游标向更早翻页。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskEventPage {
    pub events: Vec<TaskEvent>,
    pub has_more: bool,
}

/// 跨 Run 检索到的一条阶段事件。带房间信息，结果不依赖任务页当前已加载的历史。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskEventHit {
    #[ts(type = "number")]
    pub id: i64,
    pub task_id: String,
    pub run_id: Option<String>,
    pub kind: String,
    pub stage: String,
    pub state: String,
    #[ts(type = "number")]
    pub percent: i64,
    pub message: Option<String>,
    #[ts(type = "number")]
    pub at: i64,
    pub session_id: Option<String>,
    pub group_id: Option<String>,
    pub room_id: Option<String>,
    /// 平台房间号；room_id 是本地房间主键，导出给人看时优先用这个。
    pub room_key: Option<String>,
    pub platform: Option<String>,
    pub host_name: Option<String>,
    pub room_title: Option<String>,
}

/// 跨 Run 事件检索结果。total 是过滤后的总条数，hits 只返回一页。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskEventSearch {
    #[ts(type = "number")]
    pub total: i64,
    pub hits: Vec<TaskEventHit>,
}

/// 任务事件 CSV 导出结果：total 是匹配总数，written 是实际写入行数。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskEventExport {
    #[ts(type = "number")]
    pub written: i64,
    #[ts(type = "number")]
    pub total: i64,
}

/// 任务中心首页：运行中 + 最近历史。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskBoard {
    pub running: Vec<TaskRecord>,
    pub history: Vec<TaskRecord>,
}

/// 任务中心的一条 Run：从监控/开录到后处理入库的一条完整链路。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskCenter {
    #[ts(type = "number")]
    pub generated_at: i64,
    pub summary: TaskSummary,
    pub platforms: Vec<PlatformHealth>,
    pub system: SystemHealth,
    /// 正在录制或正在后处理的 Run（按开始时间倒序）
    pub running: Vec<RunView>,
    /// 正在等后处理槽位的任务（不伪造队列序号）
    pub queued: Vec<TaskView>,
    /// 最近完成的 Run（按结束时间倒序）
    pub history: Vec<RunView>,
    /// 普通 history 之外的全部额外近 24 小时失败或待处理关联场次；与 history 按 id 去重即完整可定位清单。
    #[serde(default)]
    pub attention_runs: Vec<RunView>,
    /// 当前 history 之外是否还有更早的已结束分组
    pub history_has_more: bool,
    pub incidents: Vec<Incident>,
}

/// 系统行：ffmpeg 是否可用，以及媒体库磁盘剩余。P1 只读，不单独建表。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct SystemHealth {
    pub ffmpeg_ok: bool,
    #[ts(type = "number | null")]
    pub disk_free_bytes: Option<i64>,
    pub disk_low: bool,
    pub media_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskSummary {
    #[ts(type = "number")]
    pub rooms: i64,
    #[ts(type = "number")]
    pub live: i64,
    #[ts(type = "number")]
    pub recording: i64,
    #[ts(type = "number")]
    pub queued: i64,
    #[ts(type = "number")]
    pub running: i64,
    /// 最近 24 小时失败的 Run 数
    #[ts(type = "number")]
    pub failed: i64,
    #[ts(type = "number")]
    pub incidents: i64,
}

/// Run 关联的直播间；房间被移除后历史 Run 仍然保留标题。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RunRoom {
    pub id: String,
    pub platform: String,
    pub room_key: String,
    pub host_name: String,
    pub title: String,
    pub avatar_url: Option<String>,
    /// 当前是否直播中；用于筛选单个直播间后的统计卡。
    pub is_live: bool,
}

/// 一条 Run 的阶段快照；只有可量化阶段才带 percent。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct StageView {
    /// record | finalize | post | burn | commit，或 merging / exporting
    pub key: String,
    /// pending | active | queued | running | done | partial | failed | interrupted | cancelled | skipped
    pub state: String,
    pub detail: Option<String>,
    #[ts(type = "number | null")]
    pub percent: Option<i64>,
}

/// Run 内单个片段的实际媒体规格，供任务详情按段展示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RunClipSpec {
    pub session_id: String,
    /// 从 1 开始的片段序号（与 TaskView.clipIndex 一致）。
    pub clip_index: u32,
    pub quality: Option<String>,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
    pub status: String,
    /// 当前正在采集的片段为 true。
    #[serde(default)]
    pub active: bool,
}

/// 一条 Run 展示所需的全部信息。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RunView {
    /// session:{id} 或 task:{id}，前端做 key 与详情选择
    pub id: String,
    pub room: Option<RunRoom>,
    /// Run 的来源类型：recording（原录制）或 merge（合并成片）；独立任务为 None。
    #[serde(default)]
    pub media_kind: Option<MediaKind>,
    /// recording | finalizing | running | queued | done | failed | partial | cancelled | interrupted
    pub state: String,
    /// recording / starting / finalizing / postprocessing / merging / exporting / queued / done / failed / cancelled / interrupted
    pub stage: String,
    #[ts(type = "number")]
    pub started_at: i64,
    /// 全组最后活动时间，包含后处理和导出，用于历史排序；独立任务和合并成片沿用此结束时间。
    #[ts(type = "number | null")]
    pub ended_at: Option<i64>,
    /// 原录制全组实际停录时间。采集未结束、时间未知、独立任务和合并成片均为 None。
    #[serde(default)]
    #[ts(type = "number | null")]
    pub capture_ended_at: Option<i64>,
    /// 与任务中心汇总使用同一快照和 24 小时失败判据。
    pub failed_recently: bool,
    #[ts(type = "number")]
    pub duration_ms: i64,
    #[ts(type = "number")]
    pub bytes: i64,
    pub quality: Option<String>,
    /// 单段或全组规格一致时的实际视频显示宽度；合并成片为实际输出宽度；多段不一致或未知时为 None。
    #[serde(default)]
    pub video_width: Option<u32>,
    /// 单段或全组规格一致时的实际视频显示高度；合并成片为实际输出高度；多段不一致或未知时为 None。
    #[serde(default)]
    pub video_height: Option<u32>,
    /// 多段原录制中各段的实际画质或分辨率是否不一致（含部分已知部分未知）。
    #[serde(default)]
    pub specs_mixed: bool,
    /// 仅合并成片有意义：输入各段分辨率是否不一致；普通录制或旧记录未知时为 None。
    #[serde(default)]
    pub output_mixed_dimensions: Option<bool>,
    /// 本条 Run 包含的各段实际媒体规格（按 clipIndex 升序）；合并成片与独立任务为空数组。
    #[serde(default)]
    pub clips: Vec<RunClipSpec>,
    pub tasks: Vec<TaskView>,
    pub stages: Vec<StageView>,
    /// 收尾阶段失败/中断且还有可恢复的分片清单，才允许「重试收尾」。
    pub finalize_retry_ready: bool,
}

/// Run 下的一个可执行任务（录制、转封装、合并、弹幕导出）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TaskView {
    pub id: String,
    /// record | post | remux | burn | merge | danmaku | finalize
    pub kind: String,
    pub title: String,
    pub detail: Option<String>,
    /// running | queued | done | failed | cancelled | interrupted
    pub state: String,
    /// queued / preparing / running / validating / committing / done / failed / cancelled
    pub stage: Option<String>,
    #[ts(type = "number")]
    pub percent: i64,
    pub message: Option<String>,
    pub session_id: Option<String>,
    pub room_id: Option<String>,
    #[ts(type = "number")]
    pub started_at: i64,
    #[ts(type = "number | null")]
    pub finished_at: Option<i64>,
    /// 多片段收尾时的片段序号（从 1 开始）；单片段或非分片任务为 null。
    #[ts(type = "number | null")]
    pub clip_index: Option<u32>,
    /// 同一条 Run 的片段总数；0 表示未知/不适用。
    #[ts(type = "number")]
    pub clip_count: u32,
    /// auto | manual | merge | record
    pub queue: String,
    #[ts(type = "number | null")]
    pub queued_at: Option<i64>,
    /// post/remux 任务按目标 session 判断是否满足 post_retry 的后端条件；其它任务不返回。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub post_retry_eligible: Option<bool>,
}

/// 单个房间的监控/直播快照；录制字段独立来自活动录制快照，不反推房态或检查结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct PlatformRoomState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub soop_monitor: Option<MonitorStatus>,
    pub room_id: String,
    /// live | offline | unknown
    pub live_state: String,
    /// 已知房态为 None；未知时为 paused / disabled / unavailable / pending / stale /
    /// throttled / failed / retry / network / unknown。
    #[serde(default)]
    pub reason: Option<String>,
    /// batch | single | fallback | snapshot | unknown；记录最近一次有效派发的实际检查路径。
    #[serde(default = "default_unknown_route")]
    pub route: String,
    /// 与平台 recording 计数使用同一份本次活动录制快照。
    pub recording: bool,
    pub checking: bool,
    pub backoff: bool,
}

fn default_unknown_route() -> String {
    "unknown".to_string()
}

/// 平台运行态势：登录态、房间/直播/录制数、批量关注与监控退避。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct PlatformHealth {
    pub platform: String,
    /// ok | suspended | expired | none | unknown
    pub auth: String,
    #[ts(type = "number")]
    pub rooms: i64,
    #[ts(type = "number")]
    pub live: i64,
    #[ts(type = "number")]
    pub recording: i64,
    #[ts(type = "number")]
    pub paused: i64,
    #[ts(type = "number")]
    pub batch_rooms: i64,
    pub checking: bool,
    pub backoff: bool,
    #[ts(type = "number | null")]
    pub last_checked_at: Option<i64>,
    #[ts(type = "number | null")]
    pub next_check_in_secs: Option<i64>,
    /// ok | warn | error | idle
    pub level: String,
    pub message: Option<String>,
    /// 全局自动监控开关；无法读取时为 None。
    #[serde(default)]
    pub monitor_enabled: Option<bool>,
    /// 本次运行近 24 小时内落入调度器的有效房间检查数（暂停不计）。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_count_24h: i64,
    /// 上述有效检查中结果为 Ok 的次数。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_ok_24h: i64,
    /// 有效且带派发起点的检查平均耗时（毫秒）；无样本时为 None。
    #[serde(default)]
    #[ts(type = "number | null")]
    pub check_latency_ms: Option<i64>,
    /// 上述有效检查中的异常结果次数（Throttled/Failed/Retry/RetryAt/Unknown）。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_alerts_24h: i64,
    /// 本次采集统计起始 Unix 秒，最早限近 24 小时；未知时为 None。
    #[serde(default)]
    #[ts(type = "number | null")]
    pub metrics_since: Option<i64>,
    /// 活动房间最近检查最需要关注的结果：ok | throttled | failed | retry | paused | unknown | stale；无结果为 None。
    #[serde(default)]
    pub monitor_outcome: Option<String>,
    /// 未确认当前直播状态的房间 ID（暂停、检测关闭、初次未检查、过期或失败等）。
    #[serde(default)]
    pub unconfirmed_room_ids: Vec<String>,
    /// 各活动房间的房态、未知原因、最近实际检查路径与活动录制/检查状态。
    #[serde(default)]
    pub room_states: Vec<PlatformRoomState>,
    /// 近 24 小时限流检查次数。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_throttled_24h: i64,
    /// 近 24 小时失败检查次数。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_failed_24h: i64,
    /// 近 24 小时重试检查次数。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_retry_24h: i64,
    /// 近 24 小时未知结果检查次数。
    #[serde(default)]
    #[ts(type = "number")]
    pub check_unknown_24h: i64,
}

/// 需要处理的一条异常；id 稳定，前端可去重。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct Incident {
    pub id: String,
    /// task_failed | record_failed | monitor_backoff | login_expired | ffmpeg_missing | disk_low
    pub code: String,
    /// error | warn
    pub severity: String,
    /// task | record | monitor | platform | system
    pub scope: String,
    pub platform: Option<String>,
    pub room_id: Option<String>,
    pub task_id: Option<String>,
    pub title: String,
    pub detail: Option<String>,
    #[ts(type = "number")]
    pub at: i64,
    /// retry_post | open_room | open_account | open_storage | open_task
    pub action: String,
}
/// 一条录像登记在册的文件（主文件、源封装母带、派生文件）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct MediaFile {
    pub session_id: String,
    pub path: String,
    /// main | source | burn | derived
    pub role: String,
    #[ts(type = "number")]
    pub size: i64,
    /// 扩展名（不含点），未知为 null
    pub format: Option<String>,
    /// present | deleted | missing
    pub state: String,
    /// 此刻磁盘上是否还能找到
    pub exists: bool,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number | null")]
    pub deleted_at: Option<i64>,
}

/// 当前平台的回收站能力，用于设置页和删源确认文案。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct TrashInfo {
    /// macos | windows | linux
    pub platform: String,
    /// system | freedesktop | plain
    pub mode: String,
    /// 系统文件管理器里能否直接还原
    pub can_restore: bool,
    /// 回收站目录（文件实际被移动到的位置）
    pub location: String,
    /// 给用户看的平台差异说明
    pub note: String,
}

/// 媒体库里的一条录像（会话 + 房间展示信息的扁平快照）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct MediaItem {
    pub id: String,
    pub room_id: String,
    pub platform: String,
    pub title: String,
    pub host_name: String,
    /// 视频文件绝对路径（可能已不存在，配合 has_file 判断）
    pub path: String,
    #[ts(type = "number")]
    pub size: i64,
    #[ts(type = "number")]
    pub duration_ms: i64,
    #[ts(type = "number")]
    pub started_at: i64,
    pub status: String,
    /// 录像条目来源类型：recording（原录制）或 merge（合并成片）。
    #[serde(default)]
    pub media_kind: MediaKind,
    /// 当前片段已确认的实际录制画质；合并成片或未知时为 None。
    #[serde(default)]
    pub quality: Option<String>,
    /// 当前片段已确认的实际视频显示宽度（像素）；合并成片为实际输出宽度；未知时为 None。
    #[serde(default)]
    pub video_width: Option<u32>,
    /// 当前片段已确认的实际视频显示高度（像素）；合并成片为实际输出高度；未知时为 None。
    #[serde(default)]
    pub video_height: Option<u32>,
    /// 仅合并成片有意义：输入各段分辨率是否不一致；普通录像或旧记录未知时为 None。
    #[serde(default)]
    pub output_mixed_dimensions: Option<bool>,
    /// 整组统计：同组全部非 absorbed 片段的实际画质或分辨率是否不一致（不受分页影响）。
    #[serde(default)]
    pub group_spec_mixed: bool,
    #[ts(type = "number")]
    pub danmaku_count: i64,
    /// 弹幕 JSONL 的绝对路径；没有弹幕时为 null
    pub danmaku_path: Option<String>,
    /// 磁盘上还能不能找到这个文件
    pub has_file: bool,
    /// 九宫格缩略图的回环地址；还没生成时为 null
    pub thumbnail_url: Option<String>,
    /// 同一场直播的分组：首片段的会话 id；老数据等于自己的 id
    pub group_id: String,
    /// 片段序号，从 0 开始
    #[ts(type = "number")]
    pub clip_index: i64,
    /// 这一场直播一共有多少个片段
    #[ts(type = "number")]
    pub clip_count: i64,
    /// 为什么从这里切开：title / duration / size；未分割为 null
    pub split_reason: Option<String>,
    /// 源封装母带路径；源被删除后仍保留
    pub source_path: Option<String>,
    /// 后处理模式：source | convert | custom
    pub post_mode: String,
    /// 后处理状态：recording | sealed | posting | validating | committing | done | failed
    pub post_state: String,
    /// 源封装母带是否已移入回收站
    pub source_deleted: bool,
    /// 后处理失败原因
    pub post_error: Option<String>,
    /// 磁盘上是否还有源封装母带
    pub has_source: bool,
    /// 最近一次成功烧录的派生文件；不占用主文件 path
    pub burn_path: Option<String>,
    /// 烧录状态：none | running | done | failed | cancelled
    pub burn_state: String,
    /// 最近一次烧录失败原因
    pub burn_error: Option<String>,
    /// 磁盘上是否还有可播放的烧录版
    pub has_burn: bool,
}

/// 媒体库一页数据：items 是本页，total 是当前筛选条件下的总条数。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct MediaPage {
    pub items: Vec<MediaItem>,
    #[ts(type = "number")]
    pub total: i64,
    /// 当前筛选条件下各平台的条数（不受平台筛选本身影响），给下拉菜单显示计数。
    pub platform_counts: Vec<PlatformCount>,
}

/// 媒体库里某个平台的条数。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct PlatformCount {
    pub platform: String,
    #[ts(type = "number")]
    pub count: i64,
}

/// 本地回放的地址与标题。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct Playback {
    pub url: String,
    pub session_id: String,
    pub title: String,
    #[ts(type = "number")]
    pub duration_ms: i64,
    /// 本次窗口从录像的第几毫秒开始（M13 滑窗回放）
    #[ts(type = "number")]
    pub start_ms: i64,
    /// 本次窗口的长度（毫秒）
    #[ts(type = "number")]
    pub window_ms: i64,
    /// 窗口起点比播放点提前的毫秒数（用于「继续往后看」时无缝衔接）
    #[ts(type = "number")]
    pub lead_ms: i64,
    /// 起播时刻在窗口内的偏移（毫秒）：新窗口应该从这里开始播
    #[ts(type = "number")]
    pub offset_ms: i64,
}

/// 最近一次 B 站 Cookie 自动续期检查的持久化结果。
///
/// 只记录「检查」本身，不包含 Cookie 内容；时间戳为 0 表示从未发生。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct RefreshStatus {
    /// 最近一次检查完成时间（Unix 秒）；0 表示尚未检查
    #[ts(type = "number")]
    pub checked_at: i64,
    /// never | fresh | refreshed | failed | not_refreshable | key_stale
    pub outcome: String,
    /// 失败时的可读原因；成功或未检查时为 None
    pub message: Option<String>,
    /// 续期公钥/页面结构疑似变更：需要重新扫码登录
    pub key_stale: bool,
    /// 最近一次真正轮换 Cookie 的时间（Unix 秒）；0 表示从未轮换
    #[ts(type = "number")]
    pub last_refreshed_at: i64,
}

impl Default for RefreshStatus {
    fn default() -> Self {
        Self {
            checked_at: 0,
            outcome: "never".into(),
            message: None,
            key_stale: false,
            last_refreshed_at: 0,
        }
    }
}

/// 已保存的平台账号（v1 单账号，account_id 预留）。
///
/// 不返回 Cookie 本身，只给条目名：设置页只需要展示「带了哪些字段」。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct CredentialInfo {
    pub platform: String,
    pub account_id: String,
    pub account_name: String,
    pub uid: String,
    pub avatar: Option<String>,
    /// Cookie 里的 name 列表（有序、去重），用于确认导入内容
    pub cookie_names: Vec<String>,
    /// ok | expired
    pub status: String,
    /// 是否具备自动续期条件（B 站：Cookie 里有 ac_time_value + bili_jct）
    pub refreshable: bool,
    /// 最近一次自动续期检查的时间与结果（非 B 站恒为 never）
    pub refresh_status: RefreshStatus,
    #[ts(type = "number")]
    pub updated_at: i64,
}

/// 扫码登录的起点：二维码 SVG 由后端渲染，前端直接 innerHTML。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct QrTicket {
    pub qrcode_key: String,
    /// 二维码承载的内容（B 站登录页 URL）
    pub url: String,
    pub svg: String,
    /// 二维码有效期（秒），从生成时刻算起
    #[ts(type = "number")]
    pub expires_in: i64,
}

/// 一次扫码轮询的结果。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct QrPoll {
    /// pending | scanned | confirmed | expired | error
    pub state: String,
    pub message: String,
    /// 还剩多少秒失效（服务端给出的剩余时间，0 表示未知）
    #[ts(type = "number")]
    pub expires_in: i64,
    /// 只有 confirmed 时才有
    pub credential: Option<CredentialInfo>,
}

/// 单条结构化更新日志项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ChangelogNote {
    /// feat | fix | perf | other
    pub kind: String,
    pub text: String,
}

/// 单个官方发布安装包附件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ReleaseAsset {
    pub name: String,
    #[ts(type = "number")]
    pub size: u64,
    #[serde(alias = "url", alias = "browser_download_url")]
    pub download_url: String,
}

/// 单个发布版本的摘要与更新条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct ReleaseEntry {
    pub version: String,
    pub published_at: String,
    pub url: String,
    pub prerelease: bool,
    pub notes: Vec<ChangelogNote>,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// 版本更新检查结果（优先走 jsDelivr CDN，回退 GitHub Pages 与 GitHub API）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
    pub download_url: String,
    pub changelog_url: String,
    /// jsdelivr | gh-pages | github-api | offline
    pub source: String,
    pub error: Option<String>,
    pub releases: Vec<ReleaseEntry>,
    /// 匹配当前操作系统与架构的官方安装包附件；不可用时为 None，前端回退到 GitHub Releases 页面。
    #[serde(default)]
    pub installer_asset: Option<ReleaseAsset>,
}

/// 应用内下载官方安装包的实时进度事件（事件名 `app://update-download-progress`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct UpdateDownloadProgress {
    pub file_name: String,
    #[ts(type = "number")]
    pub downloaded_bytes: u64,
    #[ts(type = "number | null")]
    pub total_bytes: Option<u64>,
    pub route: String,
    /// downloading | verifying | preparing
    pub stage: String,
}

/// 应用内下载安装包完成后的本地文件结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct UpdateDownloadResult {
    pub ticket: String,
}

/// macOS 应用内「卸载与数据清理助手」预检快照。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct UninstallPreview {
    pub supported: bool,
    pub data_dir: String,
    pub cache_dir: String,
    pub log_dir: String,
    pub media_root: String,
    pub app_bundle_path: Option<String>,
    #[ts(type = "number")]
    pub cache_bytes: u64,
    #[ts(type = "number")]
    pub log_bytes: u64,
    #[ts(type = "number")]
    pub profile_bytes: u64,
    pub active_tasks: Vec<ActiveTask>,
}

/// macOS 卸载前数据清理执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/lib/bindings/")]
pub struct UninstallResult {
    #[ts(type = "number")]
    pub freed_bytes: u64,
    pub purged_profile: bool,
    pub revealed_app: bool,
    pub app_bundle_path: Option<String>,
}
