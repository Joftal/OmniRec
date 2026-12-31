import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { invoke } from "./invoke";
import { viewCodecSupport } from "./codecSupport.ts";
import { normalizeSettingsUpdateResult, type SettingsUpdateResult } from "../features/settings/settingsUndo.ts";
import type { ActiveTask } from "./bindings/ActiveTask";
import type { AddRoomResult } from "./bindings/AddRoomResult";
import type { AppInfo } from "./bindings/AppInfo";
import type { ChangelogNote } from "./bindings/ChangelogNote";
import type { CredentialInfo } from "./bindings/CredentialInfo";
import type { FfmpegStatus } from "./bindings/FfmpegStatus";
import type { FilenamePreview } from "./bindings/FilenamePreview";
import type { DouyinFollow } from "./bindings/DouyinFollow";
import type { DouyinFollowingPage } from "./bindings/DouyinFollowingPage";
import type { DouyinPoolAddResult } from "./bindings/DouyinPoolAddResult";
import type { DouyuFollowingPage } from "./bindings/DouyuFollowingPage";
import type { SoopFollowingPage } from "./bindings/SoopFollowingPage";
import type { HuyaFollowingPage } from "./bindings/HuyaFollowingPage";
import type { FollowingPage } from "./bindings/FollowingPage";
import type { FollowingUser } from "./bindings/FollowingUser";
import type { ImportRoomInput } from "./bindings/ImportRoomInput";
import type { ImportRoomsResult } from "./bindings/ImportRoomsResult";
import type { LiveStatus } from "./bindings/LiveStatus";
import type { QrPoll } from "./bindings/QrPoll";
import type { QrTicket } from "./bindings/QrTicket";
import type { RefreshStatus } from "./bindings/RefreshStatus";
import type { ReleaseAsset } from "./bindings/ReleaseAsset";
import type { ReleaseEntry } from "./bindings/ReleaseEntry";
import type { BurnOptions } from "./bindings/BurnOptions";
import type { BurnPreflight } from "./bindings/BurnPreflight";
import type { EmoteFrames } from "./bindings/EmoteFrames";
import type { DanmakuBatch } from "./bindings/DanmakuBatch";
import type { ReplayChatPage } from "./bindings/ReplayChatPage";
import type { DanmakuMessage } from "./bindings/DanmakuMessage";
import type { DanmakuProfile } from "./bindings/DanmakuProfile";
import type { LineInfo } from "./bindings/LineInfo";
import type { LogStatus } from "./bindings/LogStatus";
import type { MediaFile } from "./bindings/MediaFile";
import type { MediaItem } from "./bindings/MediaItem";
import type { MediaPage } from "./bindings/MediaPage";
import type { RemovedRoom } from "./bindings/RemovedRoom";
import type { RoomRecord } from "./bindings/RoomRecord";
import type { PlatformCount } from "./bindings/PlatformCount";
import type { Playback } from "./bindings/Playback";
import type { QualityInfo } from "./bindings/QualityInfo";
import type { Settings } from "./bindings/Settings";
import type { PostProgress } from "./bindings/PostProgress";
import type { Incident } from "./bindings/Incident";
import type { PlatformHealth } from "./bindings/PlatformHealth";
import type { RunRoom } from "./bindings/RunRoom";
import type { RunView } from "./bindings/RunView";
import type { StageView } from "./bindings/StageView";
import type { TaskCenter } from "./bindings/TaskCenter";
import type { TaskEvent } from "./bindings/TaskEvent";
import type { TaskEventHit } from "./bindings/TaskEventHit";
import type { TaskEventPage } from "./bindings/TaskEventPage";
import type { TaskEventExport } from "./bindings/TaskEventExport";
import type { TaskEventSearch } from "./bindings/TaskEventSearch";
import type { TaskSummary } from "./bindings/TaskSummary";
import type { SystemHealth } from "./bindings/SystemHealth";
import type { TaskView } from "./bindings/TaskView";
import type { TaskRecord } from "./bindings/TaskRecord";
import type { TrashInfo } from "./bindings/TrashInfo";
import type { UninstallPreview } from "./bindings/UninstallPreview";
import type { UninstallResult } from "./bindings/UninstallResult";
import type { UpdateCheckResult } from "./bindings/UpdateCheckResult";
import type { UpdateDownloadProgress } from "./bindings/UpdateDownloadProgress";
import type { UpdateDownloadResult } from "./bindings/UpdateDownloadResult";
import type { PostResult } from "./bindings/PostResult";
import type { AppNotice } from "./bindings/AppNotice";
import type { RecordingInfo } from "./bindings/RecordingInfo";
import type { SessionSummary } from "./bindings/SessionSummary";
import type { MonitorStatus } from "./bindings/MonitorStatus";
import type { RecordingUsage } from "./bindings/RecordingUsage";
import type { RoomView } from "./bindings/RoomView";
import type { StreamOptions } from "./bindings/StreamOptions";
import type { ViewCodecSupport } from "./bindings/ViewCodecSupport";
import type { ViewSlotInfo } from "./bindings/ViewSlotInfo";
import type { ProxyDraft } from "./bindings/ProxyDraft";
import type { ProxyEntry } from "./bindings/ProxyEntry";
import type { ProxyRuntime } from "./bindings/ProxyRuntime";
import type { ProxyTestResult } from "./bindings/ProxyTestResult";

export type {
  ActiveTask,
  AppInfo,
  CredentialInfo,
  FfmpegStatus,
  FilenamePreview,
  DouyinFollow,
  DouyinFollowingPage,
  DouyinPoolAddResult,
  DouyuFollowingPage,
  FollowingPage,
  FollowingUser,
  ImportRoomInput,
  ImportRoomsResult,
  LiveStatus,
  QrPoll,
  QrTicket,
  RefreshStatus,
  BurnOptions,
  BurnPreflight,
  DanmakuBatch,
  DanmakuMessage,
  DanmakuProfile,
  LineInfo,
  LogStatus,
  MediaFile,
  MediaItem,
  MediaPage,
  RemovedRoom,
  RoomRecord,
  PlatformCount,
  Playback,
  PostProgress,
  PostResult,
  QualityInfo,
  TaskCenter,
  TaskEvent,
  TaskEventHit,
  TaskEventPage,
  TaskEventExport,
  TaskEventSearch,
  TaskRecord,
  TaskSummary,
  SystemHealth,
  TaskView,
  RunRoom,
  RunView,
  StageView,
  PlatformHealth,
  Incident,
  TrashInfo,
  AppNotice,
  RecordingInfo,
  RoomView,
  SessionSummary,
  MonitorStatus,
  RecordingUsage,
  Settings,
  StreamOptions,
  ChangelogNote,
  ReleaseAsset,
  ReleaseEntry,
  UninstallPreview,
  UninstallResult,
  UpdateCheckResult,
  UpdateDownloadProgress,
  UpdateDownloadResult,
  ViewCodecSupport,
  ViewSlotInfo,
  ProxyDraft,
  ProxyEntry,
  ProxyRuntime,
  ProxyTestResult,
};

// 浏览器里跑 Vite 预览时没有 Tauri 运行时，界面上要给出明确提示而不是空白。
export function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export async function appInfo(): Promise<AppInfo> {
  return invoke<AppInfo>("app_info");
}

export async function appOpenDataDir(): Promise<void> {
  return invoke<void>("app_open_data_dir");
}

export type UpdateRoute = "github" | "auto" | "proxy";

export async function appCheckUpdate(route: UpdateRoute): Promise<UpdateCheckResult> {
  return invoke<UpdateCheckResult>("app_check_update", { route });
}

export const EVENT_UPDATE_DOWNLOAD_PROGRESS = "app://update-download-progress";

export async function appDownloadUpdate(version: string, route: UpdateRoute): Promise<UpdateDownloadResult> {
  return invoke<UpdateDownloadResult>("app_download_update", { version, route });
}

export async function appDiscardUpdate(): Promise<void> {
  return invoke<void>("app_discard_update");
}

export async function appCachedUpdate(): Promise<UpdateCheckResult | null> {
  return invoke<UpdateCheckResult | null>("app_cached_update");
}

export async function appCancelUpdate(): Promise<void> {
  return invoke<void>("app_cancel_update");
}

export async function appInstallUpdate(ticket: string): Promise<void> {
  return invoke<void>("app_install_update", { ticket });
}

export async function appUpdateReady(): Promise<string> {
  return invoke<string>("app_update_ready");
}

export async function onUpdateDownloadProgress(
  handler: (progress: UpdateDownloadProgress) => void,
): Promise<UnlistenFn> {
  return listen<UpdateDownloadProgress>(EVENT_UPDATE_DOWNLOAD_PROGRESS, (event) =>
    handler(event.payload),
  );
}

export async function appUninstallPreview(): Promise<UninstallPreview> {
  return invoke<UninstallPreview>("app_uninstall_preview");
}

export async function appUninstallExecute(
  purgeData: boolean,
  revealApp: boolean,
): Promise<UninstallResult> {
  return invoke<UninstallResult>("app_uninstall_execute", { purgeData, revealApp });
}

export { describeError } from "./describeError";

// ---- M1 监控 ----

export const EVENT_ROOMS_CHANGED = "rooms://changed";
/** 单房间增量事件：payload 是完整 RoomView，监控/观看页只替换这一行。 */
export const EVENT_ROOM_CHANGED = "room://changed";

export async function roomsList(): Promise<RoomView[]> {
  return invoke<RoomView[]>("rooms_list");
}

/** [已移除房间数, 抖音待首播数] */
export function roomAuxCounts(): Promise<[number, number]> {
  return invoke<[number, number]>("room_aux_counts");
}

// input 支持房间号、直播间链接、主播主页链接；解析在 Rust 侧完成。
export async function roomAdd(
  input: string,
  monitor = true,
  autoRecord = true,
): Promise<AddRoomResult> {
  return invoke<AddRoomResult>("room_add", { input, monitor, autoRecord });
}

/** B 站关注列表；关注列表每页最多 50 条。 */
export async function bilibiliFollowings(page = 1): Promise<FollowingPage> {
  return invoke<FollowingPage>("bilibili_followings", { page });
}

/** B 站批量状态的完整批次：成功项、失败 UID、因冷却未请求 UID 及冷却秒数。 */
export type BilibiliFollowStatusBatch = {
  statuses: LiveStatus[];
  failedUids: string[];
  unrequestedUids: string[];
  cooldown: number | null;
};

/** 按 UID 批量查询直播状态；完整响应中未返回的 UID 表示该用户没有直播间。 */
export async function bilibiliFollowStatuses(uids: string[]): Promise<BilibiliFollowStatusBatch> {
  return invoke<BilibiliFollowStatusBatch>("bilibili_follow_statuses", { uids });
}

/** 斗鱼关注列表；每页最多 120 条，条目已带直播状态，不需要再批量查一次。 */
export async function douyuFollowPage(page = 1): Promise<DouyuFollowingPage> {
  return invoke<DouyuFollowingPage>("douyu_follow_page", { page });
}

/** 虎牙关注列表；每页最多 120 条，条目已带直播状态。 */
export async function huyaFollowPage(page = 1): Promise<HuyaFollowingPage> {
  return invoke<HuyaFollowingPage>("huya_follow_page", { page });
}

/** 抖音关注列表的一页；cursor 传上一页的 nextCursor。 */
export async function douyinFollowPage(cursor?: string | null): Promise<DouyinFollowingPage> {
  return invoke<DouyinFollowingPage>("douyin_follow_page", { cursor: cursor ?? null });
}

/** 抖音当前正在开播的关注主播；首屏快速返回，随后再由关注列表补齐离线项。 */
export async function douyinLiveFollows(): Promise<DouyinFollow[]> {
  return invoke<DouyinFollow[]>("douyin_live_follows");
}

/** 抖音待首播关注池：只包含尚未转成正式房间的关注项。 */
export async function douyinPoolList(): Promise<DouyinFollow[]> {
  if (!isTauri()) return [];
  return invoke<DouyinFollow[]>("douyin_pool_list");
}

/** 修改待首播关注项的监控/自动录制开关。 */
export async function douyinPoolUpdate(
  uid: string,
  monitor: boolean,
  autoRecord: boolean,
): Promise<boolean> {
  return invoke<boolean>("douyin_pool_update", { uid, monitor, autoRecord });
}

/** 从待首播关注池移除指定项；返回实际删除条数。 */
export async function douyinPoolRemove(uids: string[]): Promise<number> {
  return invoke<number>("douyin_pool_remove", { uids });
}

/** 把暂时没有直播间的抖音关注放进关注池，开播后自动转成房间。 */
export async function douyinPoolAdd(
  items: DouyinFollow[],
  monitor = true,
  autoRecord = false,
): Promise<DouyinPoolAddResult> {
  return invoke<DouyinPoolAddResult>("douyin_pool_add", { items, monitor, autoRecord });
}

/** 导入结果：`pending` 是虎牙已登记但开播状态待确认、未计入本次自动开录的房间号。 */
export type RoomsImportResult = ImportRoomsResult & { pending: string[] };

/** 把关注列表里选中的主播导入监控列表；已存在的房间只刷新展示信息。 */
export async function roomsImport(
  items: ImportRoomInput[],
  monitor = true,
  autoRecord = false,
  soopBatch?: string,
): Promise<RoomsImportResult> {
  return invoke<RoomsImportResult>("rooms_import", { items, monitor, autoRecord, soopBatch });
}

export async function removedRooms(): Promise<RemovedRoom[]> {
  return invoke<RemovedRoom[]>("removed_rooms");
}

/** 从“已移除”里找回直播间：恢复后重新进入监控列表。 */
export async function roomRestore(id: string): Promise<RoomView> {
  return invoke<RoomView>("room_restore", { id });
}

export async function roomRemove(id: string): Promise<void> {
  return invoke("room_remove", { id });
}

export async function roomRefresh(id: string): Promise<RoomView> {
  return invoke<RoomView>("room_refresh", { id });
}

export async function roomSetAutoRecord(id: string, enabled: boolean): Promise<void> {
  return invoke("room_set_auto_record", { id, enabled });
}

export type RoomRulesInput = {
  note: string;
  tags: string;
  titleInclude: string | null;
  titleExclude: string | null;
  splitMaxDurationSec: number | null;
  splitMaxSizeMb: number | null;
  notifyLive: boolean | null;
  notifyError: boolean | null;
};

export async function roomSetRules(id: string, rules: RoomRulesInput): Promise<void> {
  return invoke("room_set_rules", { id, ...rules });
}

/** 暂停/恢复直播状态监控（暂停只停轮询，不影响已有录制）。 */
export async function roomSetMonitor(id: string, paused: boolean): Promise<void> {
  return invoke("room_set_monitor", { id, paused });
}

export type RoomQualityPatch = {
  recordQn?: number;
  viewQn?: number;
};

/**
 * 只提交本次改动的画质字段，避免旧草稿覆盖同时保存的另一个画质设置。
 * 后端两个参数均为可选，未传的字段保持原值。
 */
export async function roomSetQuality(id: string, patch: RoomQualityPatch): Promise<void> {
  const args: { id: string; recordQn?: number; viewQn?: number } = { id };
  if (patch.recordQn !== undefined) args.recordQn = patch.recordQn;
  if (patch.viewQn !== undefined) args.viewQn = patch.viewQn;
  return invoke("room_set_quality", args);
}

/**
 * 当前房间的画质与线路能力：平台真实档位 + 线路，菜单直接渲染。
 * recording=true 时按录制设置解析；录制跟随全局（房间 recordQn=0）应省略 qn，让后端使用当前全局目标。
 */
export async function roomStreamOptions(
  id: string,
  qn?: number,
  recording = false,
): Promise<StreamOptions> {
  return invoke<StreamOptions>("room_stream_options", {
    id,
    qn: qn ?? null,
    ...(recording ? { recording: true } : { support: viewCodecSupport() }),
  });
}

/** 指定录制线路；传 null 回到自动。值是 LineInfo.lineId（缺失时回落到 name）。 */
export async function roomSetLine(id: string, line: string | null): Promise<void> {
  return invoke("room_set_line", { id, line });
}

export async function recordStart(id: string): Promise<void> {
  return invoke("record_start", { id });
}

export async function recordStop(id: string, expectedSessionId?: string): Promise<void> {
  return invoke(
    "record_stop",
    expectedSessionId === undefined ? { id } : { id, expectedSessionId },
  );
}

export async function sessionSummary(roomId: string): Promise<SessionSummary> {
  return invoke<SessionSummary>("session_summary", { roomId });
}

export async function recordingUsage(sessionId: string): Promise<RecordingUsage> {
  return invoke<RecordingUsage>("recording_usage", { sessionId });
}

export async function monitorStatus(roomId: string): Promise<MonitorStatus | null> {
  return invoke<MonitorStatus | null>("monitor_status", { roomId });
}

// ---- M5 本地后处理 ----

export async function sessionRemux(sessionId: string): Promise<PostResult> {
  return invoke<PostResult>("session_remux", { sessionId });
}

/** 烧录前预检：目标文件、磁盘、libass、媒体信息与阻塞原因。 */
export async function sessionBurnPreflight(
  sessionId: string,
  options?: BurnOptions,
): Promise<BurnPreflight> {
  return invoke<BurnPreflight>("session_burn_preflight", { sessionId, options });
}

/** 手动烧录弹幕：生成独立派生版本，用户手动切到「烧录版」才播放。 */
export async function sessionBurnDanmaku(
  sessionId: string,
  options?: BurnOptions,
): Promise<PostResult> {
  return invoke<PostResult>("session_burn_danmaku", { sessionId, options });
}

/** 重试失败/取消的弹幕烧录；沿用上次参数。 */
export async function sessionBurnRetry(sessionId: string): Promise<PostResult> {
  return invoke<PostResult>("session_burn_retry", { sessionId });
}

/** 重试一条失败/已取消的后处理。 */
export async function postRetry(
  sessionId: string,
  expected?: {
    runId: string;
    taskId: string;
    taskKind: string;
    clipIndex: number | null;
    clipCount: number;
  },
): Promise<PostResult> {
  return invoke<PostResult>("post_retry", { sessionId, expected });
}

/** 重试一次失败的录制收尾（仍按场次留下的分割清单恢复）。 */
export async function finalizeRetry(sessionId: string): Promise<void> {
  return invoke<void>("finalize_retry", { sessionId });
}

/** 取消一条排队/执行中的后处理，返回命中的任务数。 */
export async function postCancel(sessionId: string, taskId?: string): Promise<number> {
  return invoke<number>("post_cancel", { sessionId, taskId });
}

export const EVENT_RECORDING_REPORT_CHANGED = "recording://report-changed";

export type RecordingReport = {
  interruptions: number;
  recovered: number;
  possibleGap: boolean;
  confirmedGapMs: number | null;
  pendingDelivery: boolean;
  retainedJoins?: number;
  retainedChat?: number;
  retainedOverlap?: number;
  retainedCut?: number;
  changes: Array<{
    delivery?: "continuing" | "pending" | "joined" | "separate" | null;
    oldId: string;
    newId: string;
    reason: "quality" | "codec" | "format" | "unknown" | "line";
    fromQuality: string | null;
    toQuality: string | null;
    fromFormat: string | null;
    toFormat: string | null;
    fromCodec: string | null;
    toCodec: string | null;
    fromLine: string | null;
    toLine: string | null;
    lineChanged?: boolean;
  }>;
};

export async function recordingReports(sessionIds: string[]): Promise<Record<string, RecordingReport>> {
  const ids = [...new Set(sessionIds.filter(Boolean))];
  const result: Record<string, RecordingReport> = {};
  for (let i = 0; i < ids.length; i += 256) {
    Object.assign(result, await invoke("recording_reports", { sessionIds: ids.slice(i, i + 256) }));
  }
  return result;
}

export async function mediaOverlap(previousId: string, nextId: string, previousVariant: string, nextVariant: string): Promise<number> {
  return invoke<number>("media_overlap", { previousId, nextId, previousVariant, nextVariant });
}

export async function mediaClipSummary(groupId: string) {
  return invoke<{ overlapMs: number; count: number; checked: number; confirmed: number; insufficient: number; noOverlap: number; complete: boolean }>("media_clip_summary", { groupId });
}

export interface MergeSpace {
  minBytes: number;
  maxBytes: number;
  requiredBytes: number;
  availableBytes: number | null;
}

export async function mergePreview(sessionIds: string[]) {
  return invoke<{
    token: string;
    transcode: boolean;
    width: number;
    height: number;
    mixedDimensions: boolean;
    removedMs: number;
    retained: number;
    removedJoins: number;
    retainedOverlap: number;
    retainedChat: number;
    retainedCut: number;
    durationMs: number;
    inputBytes: number;
    space: MergeSpace;
    /** 成片需独立保存的原始弹幕体积估算（字节）。 */
    archiveBytes: number;
    /** 仅有旧版回放弹幕、没有原始记录的输入段数。 */
    legacyClips: number;
  }>("merge_preview", { sessionIds });
}

export async function sessionsMerge(sessionIds: string[], token?: string): Promise<PostResult> {
  return invoke<PostResult>("sessions_merge", { sessionIds, token });
}

/** 298 自动无损合并待办：confirm 需要用户确认转码，failed 保留原片等待忽略。 */
export type AutoMergeItem = {
  roomId: string;
  platform: string | null;
  groupId: string;
  title: string;
  sessionIds: string[];
  state: "confirm" | "failed";
  message: string | null;
  outputWidth: number | null;
  outputHeight: number | null;
  mixedDimensions: boolean | null;
};

export async function autoMergeItems(): Promise<AutoMergeItem[]> {
  return invoke<AutoMergeItem[]>("auto_merge_items");
}

export async function autoMergeDismiss(groupId: string): Promise<void> {
  return invoke<void>("auto_merge_dismiss", { groupId });
}

/** 自动合并待办变化：任务页只在前台合并刷新待办与已有任务快照。 */
export const EVENT_AUTO_MERGE_CHANGED = "auto-merge://changed";

export function onAutoMergeChanged(handler: () => void): Promise<UnlistenFn> {
  return listen(EVENT_AUTO_MERGE_CHANGED, () => handler());
}

// 后端在任何房间状态变化（开播/下播/开录/停录/出错）时广播，前端只刷新列表。
export const EVENT_APP_NOTICE = "app://notice";

// 应用级播报（录制 / 观看失败 / 登录态过期）：前端自己用 i18n 组装文案再弹系统通知。
export function onAppNotice(handler: (notice: AppNotice) => void): Promise<UnlistenFn> {
  return listen<AppNotice>(EVENT_APP_NOTICE, (event) => handler(event.payload));
}

// 后处理进度：task 是任务 id，sessionId 对应媒体库条目，stage/state 见 PostProgress。
export const EVENT_POST_PROGRESS = "post://progress";

export function onPostProgress(handler: (progress: PostProgress) => void): Promise<UnlistenFn> {
  return listen<PostProgress>(EVENT_POST_PROGRESS, (event) => handler(event.payload));
}

export function onRoomsChanged(handler: () => void): Promise<UnlistenFn> {
  return listen(EVENT_ROOMS_CHANGED, () => handler());
}

export function onRoomChanged(handler: (view: RoomView) => void): Promise<UnlistenFn> {
  return listen<RoomView>(EVENT_ROOM_CHANGED, (event) => handler(event.payload));
}

/** 单条在录任务的轻量媒体进度：只含时长组件需要的房间、会话与已写入媒体时长。 */
export const EVENT_RECORDING_PROGRESS = "recording://progress";

export type RecordingDurationUpdate = {
  roomId: string;
  sessionId: string;
  mediaDurationMs: number;
};

export function onRecordingProgress(
  handler: (update: RecordingDurationUpdate) => void,
): Promise<UnlistenFn> {
  return listen<RecordingDurationUpdate>(EVENT_RECORDING_PROGRESS, (event) => handler(event.payload));
}

// ---- M2 观看 ----

export const EVENT_VIEW_CHANGED = "view://changed";

export async function viewSlots(): Promise<ViewSlotInfo[]> {
  return invoke<ViewSlotInfo[]>("view_slots");
}

// 把房间放进空闲槽位；qn 省略时用房间自己的观看画质。
export async function viewOpen(roomId: string, qn?: number): Promise<ViewSlotInfo> {
  return invoke<ViewSlotInfo>("view_open", { roomId, qn, support: viewCodecSupport() });
}

export async function viewClose(slot: number): Promise<void> {
  return invoke("view_close", { slot });
}

// 原子替换：同一槽位停旧起新，不经过「先关后开」的空窗。
export async function viewReplace(slot: number, roomId: string): Promise<ViewSlotInfo> {
  return invoke<ViewSlotInfo>("view_replace", {
    slot,
    roomId,
    support: viewCodecSupport(),
  });
}

// 离开观看页时停掉全部观看管道；房间与布局由前端持久化，回来再恢复。
export async function viewSuspend(): Promise<void> {
  return invoke("view_suspend");
}

// 只影响这一路的租约，录制进程不会被打断。
export async function viewSetQuality(slot: number, qn: number): Promise<ViewSlotInfo> {
  return invoke<ViewSlotInfo>("view_set_quality", {
    slot,
    qn,
    support: viewCodecSupport(),
  });
}

export async function viewSetLine(slot: number, line: string | null): Promise<ViewSlotInfo> {
  return invoke<ViewSlotInfo>("view_set_line", {
    slot,
    line,
    support: viewCodecSupport(),
  });
}

export async function viewRetry(slot: number): Promise<ViewSlotInfo> {
  return invoke<ViewSlotInfo>("view_retry", { slot, support: viewCodecSupport() });
}

export async function viewPlaybackFeedback(
  slot: number,
  roomId: string,
  sourceGeneration: string,
  decoded: boolean,
  reason?: string,
): Promise<boolean> {
  return invoke<boolean>("view_playback_feedback", {
    slot,
    roomId,
    sourceGeneration,
    decoded,
    ...(reason ? { reason } : {}),
  });
}

export function onViewChanged(handler: (slots: ViewSlotInfo[]) => void): Promise<UnlistenFn> {
  return listen<ViewSlotInfo[]>(EVENT_VIEW_CHANGED, (event) => handler(event.payload));
}

// ---- M3 弹幕 ----

// 后端每 200ms 合并一批，画布与列表只接收当前房间、本次打开的消息。
export const EVENT_DANMAKU_BATCH = "danmaku://batch";

export function onDanmakuBatch(handler: (batch: DanmakuBatch) => void): Promise<UnlistenFn> {
  return listen<DanmakuBatch>(EVENT_DANMAKU_BATCH, (event) => handler(event.payload));
}

// ---- M6 设置与媒体库 ----

export async function settingsGet(): Promise<Settings> {
  return invoke<Settings>("settings_get");
}

export function danmakuEmoteFrames(url: string) {
  return invoke<EmoteFrames>("danmaku_emote_frames", { url });
}

/** 全局弹幕外观默认值；None 表示数据库里还没有，前端需要迁移 localStorage。 */
export async function danmakuProfileGet(): Promise<DanmakuProfile | null> {
  return invoke<DanmakuProfile | null>("danmaku_profile_get");
}

/** 保存全局弹幕外观默认值，返回后端夹紧后的结果。 */
export async function danmakuProfileSave(profile: DanmakuProfile): Promise<DanmakuProfile> {
  return invoke<DanmakuProfile>("danmaku_profile_save", { profile });
}

/** 当前实际使用的 ffmpeg 路径、来源与版本。 */
export async function ffmpegStatus(): Promise<FfmpegStatus> {
  return invoke<FfmpegStatus>("ffmpeg_status");
}

/** 即时偏好只写这些键；代理设置（proxyEnabled / proxyUrl / proxyPlatforms）绝不随此通道提交。 */
export type Preferences = Partial<Pick<Settings, "closeAction" | "preventSleep" | "theme" | "language">>;

let settingsWrites: Promise<void> = Promise.resolve();

function enqueueSettings<T>(write: () => Promise<T>): Promise<T> {
  const result = settingsWrites.then(write);
  settingsWrites = result.then(() => undefined, () => undefined);
  return result;
}

export function settingsPreferences(patch: Preferences): Promise<Settings> {
  return enqueueSettings(() => invoke<Settings>("settings_preferences", { patch }));
}

// 规范化比较（平台数组按集合比较）与设置页脏检查共用同一实现。
export { settingsChanges } from "../features/settings/settingsDiff";

/** 自动保存撤销快照类型；具体字段与构建逻辑见 settingsUndo.ts。 */
export type { SettingsUndo } from "../features/settings/settingsUndo.ts";

export type SettingsUpdateOptions = {
  /** 本次实际改动的 Settings 字段名（camelCase）；后端只把这些字段合并进最新持久值。 */
  changedKeys?: string[];
  /** 代理配置基准版本；修改代理字段时用于拒绝基于旧草稿覆盖别处刚保存的新地址。 */
  proxyRevision?: number;
};

/**
 * 写设置。settings_update 的新契约返回 { settings, proxyRevision }（后端在同一写锁内附带提交后的精确版本）；
 * 旧版仅返回 Settings 时 proxyRevision 为 null，调用方不得据此猜测版本撤销代理字段。
 */
export function settingsUpdate(
  patch: Partial<Settings>,
  options?: SettingsUpdateOptions,
): Promise<SettingsUpdateResult> {
  return enqueueSettings(async () => {
    const current = await settingsGet();
    const merged = { ...current, ...patch };
    // 只提交调用方真正改过的字段：未改字段沿用刚读到的最新值，不会被旧草稿覆盖。
    const changedKeys = options?.changedKeys
      ? [...new Set(options.changedKeys)].filter((key) => key in patch)
      : Object.keys(patch);
    const args: Record<string, unknown> = { settings: merged, changedKeys };
    if (options?.proxyRevision !== undefined) args.proxyRevision = options.proxyRevision;
    const raw = await invoke<SettingsUpdateResult>("settings_update", args);
    return { ...normalizeSettingsUpdateResult(raw), previousSettings: current };
  });
}

// ---- 分平台代理 ----

/** 运行快照变化通知：只提示重读，payload 无地址或令牌。 */
export const EVENT_PROXY_CHANGED = "proxy://changed";

/** 用草稿地址与平台做无凭据测试；不写配置、健康或通知。 */
export async function proxyTest(draft: ProxyDraft): Promise<ProxyTestResult[]> {
  return invoke<ProxyTestResult[]>("proxy_test", { draft });
}

/** 读取当前生效的代理运行快照。 */
export async function proxyRuntime(): Promise<ProxyRuntime> {
  return invoke<ProxyRuntime>("proxy_runtime");
}

/** 仅复验已保存配置或后端登记的目标（targetId），不接受任意 URL。 */
export async function proxyRecheck(
  platform?: string | null,
  targetId?: string | null,
): Promise<ProxyRuntime> {
  return invoke<ProxyRuntime>("proxy_recheck", {
    platform: platform ?? null,
    targetId: targetId ?? null,
  });
}

/** 领取一次待发代理汇总通知；没有可领取的摘要时返回 null。 */
export async function proxyClaimNotice(): Promise<AppNotice | null> {
  return invoke<AppNotice | null>("proxy_claim_notice");
}

/** proxy://changed 只表示状态有变，接收方必须先完成订阅再读取完整快照。 */
export function onProxyChanged(handler: () => void): Promise<UnlistenFn> {
  return listen(EVENT_PROXY_CHANGED, () => handler());
}

/** 日志运行状态：实际目录、当前文件、丢弃计数与最近错误。 */
export async function logsStatus(): Promise<LogStatus> {
  return invoke<LogStatus>("logs_status");
}

/** 打开当前实际生效的日志目录（后端不接受路径参数）。 */
export async function logsOpen(): Promise<void> {
  return invoke("logs_open");
}

/** 用示例房间预览文件名模板（与真正落盘同一套逻辑）。 */
export async function filenamePreview(
  template: string,
  stripEmoji: boolean,
  groupDirs: boolean,
  ext: string,
  language: string,
): Promise<FilenamePreview> {
  return invoke<FilenamePreview>("filename_preview", { template, stripEmoji, groupDirs, ext, language });
}

/** 媒体库筛选条件：字段全部可选，未传就走后端的默认值。 */
export type MediaQuery = {
  query?: string | null;
  platform?: string | null;
  /** 只看某个房间（主播页下钻） */
  roomId?: string | null;
  /** 最近 N 天 */
  days?: number | null;
  onlyDanmaku?: boolean;
  sort?: "recent" | "duration" | "size";
  limit?: number;
  offset?: number;
};

export async function mediaList(query: MediaQuery = {}): Promise<MediaPage> {
  return invoke<MediaPage>("media_list", {
    query: query.query ?? null,
    platform: query.platform ?? null,
    roomId: query.roomId ?? null,
    days: query.days ?? null,
    onlyDanmaku: query.onlyDanmaku ?? false,
    sort: query.sort ?? "recent",
    limit: query.limit ?? 60,
    offset: query.offset ?? 0,
  });
}

/** 补齐一整场直播的全部片段（分页只拿到部分时用）。 */
export async function mediaGroupClips(groupId: string): Promise<MediaItem[]> {
  return invoke<MediaItem[]>("media_group_clips", { groupId });
}

export const EVENT_MEDIA_THUMB = "media://thumb";

export const EVENT_MEDIA_CHANGED = "media://changed";

/** 启动后的崩溃恢复合并完成：媒体库需要重新拉一次列表。 */
export function onMediaChanged(handler: () => void): Promise<UnlistenFn> {
  return listen(EVENT_MEDIA_CHANGED, () => handler());
}

export type ThumbReady = { sessionId: string; url: string };

/** 九宫格缩略图生成完成（后台限流，一张一张回推）。 */
export function onMediaThumb(handler: (thumb: ThumbReady) => void): Promise<UnlistenFn> {
  return listen<ThumbReady>(EVENT_MEDIA_THUMB, (event) => handler(event.payload));
}

/** 把录像的弹幕导出成 ASS 字幕。 */
export async function sessionExportDanmaku(sessionId: string): Promise<PostResult> {
  return invoke<PostResult>("session_export_danmaku", { sessionId });
}

/** 读取一段录像的弹幕 JSONL，按 offsetMs 升序，供回放调度。 */
export async function mediaDanmaku(
  sessionId: string,
  fromMs?: number,
  toMs?: number,
  variant?: PlaybackVariant,
): Promise<DanmakuMessage[]> {
  return invoke<DanmakuMessage[]>("media_danmaku", { sessionId, fromMs, toMs, variant });
}

export function mediaBeginDanmakuSearch() {
  return invoke<number>("media_begin_danmaku_search");
}

export function mediaEndDanmakuSearch(request: number) {
  return invoke<void>("media_end_danmaku_search", { request });
}

export function mediaSearchDanmaku(
  request: number,
  groupId: string,
  sessionId: string | null,
  query: string,
  offset: number,
  limit: number,
  variant?: PlaybackVariant,
): Promise<ReplayChatPage> {
  return invoke<ReplayChatPage>("media_search_danmaku", { request, groupId, sessionId, query, offset, limit, variant });
}

/**
 * 弹幕归档统计（只读）。
 * raw 为可导出的原始记录条数，raw=0 不提供原始导出；
 * replay 为可回放总数且已包含 legacy（旧版仅有回放弹幕的有效条数），
 * oldClips 为仅有旧回放的段数；gap / uncertain 是未安排回放的原因计数。
 */
export type ChatSummary = {
  raw: number;
  replay: number;
  gap: number;
  uncertain: number;
  legacy: number;
  oldClips: number;
  invalid: number;
  errors: number;
  interruptedMs: number;
  bytes: number;
  complete: boolean;
  mapped: boolean;
};

/** whole=true 时后端按完整分组统计整场，不接受当前页的分页 ids。 */
export async function mediaChatSummary(sessionId: string, whole: boolean): Promise<ChatSummary> {
  return invoke<ChatSummary>("media_chat_summary", { sessionId, whole });
}

/** 经系统另存对话框导出原始弹幕：用户取消返回 null，成功返回保存路径。 */
export async function mediaExportRawChat(sessionId: string, whole: boolean): Promise<string | null> {
  return invoke<string | null>("media_export_raw_chat", { sessionId, whole });
}

/** 主文件相邻两段未能跳过重合时，询问后端该交界是否因弹幕保护而被保留。 */
export async function mediaChatProtected(oldId: string, newId: string): Promise<boolean> {
  return invoke<boolean>("media_chat_protected", { oldId, newId });
}

export type PlaybackVariant = "main" | "source" | "burn";

export async function mediaPlay(
  sessionId: string,
  positionMs?: number | null,
  variant: PlaybackVariant = "main",
  { resumeVariant = false }: { resumeVariant?: boolean } = {},
): Promise<Playback> {
  return invoke<Playback>("media_play", { sessionId, positionMs: positionMs ?? null, variant, resumeVariant });
}

export async function mediaStop(sessionId: string): Promise<void> {
  return invoke("media_stop", { sessionId });
}

/** 只停一个播放版本，切换版本时保留刚打开的新版本。 */
export async function mediaStopVariant(
  sessionId: string,
  variant: PlaybackVariant,
): Promise<void> {
  return invoke("media_stop_variant", { sessionId, variant });
}

export async function mediaReveal(sessionId: string, allowFolder = false): Promise<void> {
  return invoke("media_reveal", { sessionId, allowFolder });
}

export async function openUrl(url: string): Promise<void> {
  return invoke("open_url", { url });
}

export async function mediaRevealSource(sessionId: string): Promise<void> {
  return invoke("media_reveal_source", { sessionId });
}

/** 定位这条录像登记过的任意文件（派生文件也适用）。 */
export async function mediaRevealFile(sessionId: string, path: string): Promise<void> {
  return invoke("media_reveal_file", { sessionId, path });
}

/** 一条录像登记过的全部文件（主文件 / 源封装 / 派生）。 */
export async function mediaFiles(sessionId: string): Promise<MediaFile[]> {
  return invoke<MediaFile[]>("media_files", { sessionId });
}

/** 只删除源封装母带（后端会先校验主文件）。 */
export async function mediaDeleteSource(sessionId: string): Promise<"moved" | "alreadyMissing"> {
  return invoke("media_delete_source", { sessionId });
}

/** 只处理用户确认过的整组片段。移除失效记录时不删除文件。 */
export async function mediaDeleteGroup(groupId: string, expectedIds: string[], mode: "permanent" | "forget"): Promise<number> {
  return invoke<number>("media_delete_group", { groupId, expectedIds, deleteFile: mode === "permanent" });
}

/** 当前平台的回收站能力与位置。 */
export async function trashInfo(): Promise<TrashInfo> {
  return invoke<TrashInfo>("trash_info");
}

/** 在文件管理器中打开回收站。 */
export async function trashOpen(): Promise<void> {
  return invoke("trash_open");
}

// ---- 观看页布局 ----

/** 读分屏树 JSON；没有存过就返回 null。 */
export async function layoutGet(): Promise<string | null> {
  return invoke<string | null>("layout_get");
}

export async function layoutSet(layout: string): Promise<void> {
  return invoke<void>("layout_set", { layout });
}

// ---- M7.2 账号 ----

export async function credentialsList(): Promise<CredentialInfo[]> {
  return invoke<CredentialInfo[]>("credentials_list");
}

export const soopLogin = (username: string, password: string, remember: boolean) =>
  invoke<CredentialInfo>("soop_login", { username, password, remember });
export const soopVerify = async () => {
  await invoke<void>("soop_verify");
  const account = (await credentialsList()).find((item) => item.platform === "soop");
  if (!account) throw new Error("SOOP");
  return account.refreshStatus;
};
export const soopCancelLogin = () => invoke<void>("soop_cancel_login");
export const soopForget = () => invoke<void>("soop_forget");
export const soopRoomPasswordStatus = (roomId: string) =>
  invoke<"saved" | "temporary" | "locked" | "suspended" | "none">("soop_room_password_status", { roomId });
export const soopRoomPassword = (roomId: string, password: string | null, remember: boolean, manual = false, resume = false, watching = false) =>
  invoke<"ok" | "temporary_only" | "cleanup_pending">("soop_room_password", { roomId, password, remember, resume, action: manual ? "manual" : watching ? "watch" : null });
export const soopCancelFollow = () => invoke<void>("soop_cancel_follow");
export const soopFollowPage = (batch?: string) => invoke<SoopFollowingPage>("soop_follow_page", { batch });

export async function credentialSave(
  platform: string,
  cookie: string,
): Promise<CredentialInfo> {
  return invoke<CredentialInfo>("credential_save", { platform, cookie });
}

export async function credentialDelete(platform: string): Promise<void> {
  return invoke<void>("credential_delete", { platform });
}

export async function bilibiliQrStart(): Promise<QrTicket> {
  return invoke<QrTicket>("bilibili_qr_start");
}

export async function bilibiliQrCancel(qrcodeKey: string): Promise<void> {
  return invoke<void>("bilibili_qr_cancel", { qrcodeKey });
}

export async function bilibiliQrPoll(qrcodeKey: string): Promise<QrPoll> {
  return invoke<QrPoll>("bilibili_qr_poll", { qrcodeKey });
}

/** 立即检查一次 B 站 Cookie 续期；结果同时写入账号的 refreshStatus。 */
export async function bilibiliRefreshNow(): Promise<RefreshStatus> {
  return invoke<RefreshStatus>("bilibili_refresh_now");
}

export async function douyuQrStart(): Promise<QrTicket> {
  return invoke<QrTicket>("douyu_qr_start");
}

export async function douyuQrCancel(qrcodeKey: string): Promise<void> {
  return invoke<void>("douyu_qr_cancel", { qrcodeKey });
}

export async function douyuQrPoll(qrcodeKey: string): Promise<QrPoll> {
  return invoke<QrPoll>("douyu_qr_poll", { qrcodeKey });
}

/** 立即检查一次斗鱼 Cookie 续期；结果同时写入账号的 refreshStatus。 */
export async function douyuRefreshNow(): Promise<RefreshStatus> {
  return invoke<RefreshStatus>("douyu_refresh_now");
}

/** 立即检查一次抖音 Cookie：轮换 ttwid 并复验登录态。 */
export async function douyinRefreshNow(): Promise<RefreshStatus> {
  return invoke<RefreshStatus>("douyin_refresh_now");
}

export async function huyaQrStart(): Promise<QrTicket> {
  return invoke<QrTicket>("huya_qr_start");
}

export async function huyaQrPoll(qrcodeKey: string): Promise<QrPoll> {
  return invoke<QrPoll>("huya_qr_poll", { qrcodeKey });
}

/** 关闭或刷新虎牙扫码面板时释放后端 session，停止后续轮询。 */
export async function huyaQrCancel(qrcodeKey: string): Promise<void> {
  return invoke<void>("huya_qr_cancel", { qrcodeKey });
}

/** 立即检查一次虎牙 Cookie：cookieExchange/credLogin 并复验登录态。 */
export async function huyaRefreshNow(): Promise<RefreshStatus> {
  return invoke<RefreshStatus>("huya_refresh_now");
}

/** 账号凭据或续期状态变化（登录、保存、过期、续期结果写入）。 */
export const EVENT_ACCOUNT_REFRESH = "account://refresh";

export function onAccountRefresh(handler: () => void): Promise<UnlistenFn> {
  return listen(EVENT_ACCOUNT_REFRESH, () => handler());
}

/** 主窗口显示/隐藏（关闭到托盘时隐藏）。界面级轮询应只在前台进行。 */
export const EVENT_WINDOW_VISIBILITY = "app://window-visibility";

export function onWindowVisibility(handler: (visible: boolean) => void): Promise<UnlistenFn> {
  return listen<boolean>(EVENT_WINDOW_VISIBILITY, (event) => handler(event.payload));
}

// ---- 关闭与退出 ----

/** 还没结束的录制与后处理任务。 */
export async function activeTasks(): Promise<ActiveTask[]> {
  return invoke<ActiveTask[]>("active_tasks");
}

/// 任务中心全链路快照：Run、平台态势、异常与最近完成。
export async function taskCenter(limit = 100): Promise<TaskCenter> {
  return invoke<TaskCenter>("task_center", { history: limit });
}

/** 任务中心详情时间线：只取一个 Run 的阶段事件，按 (at, id) 游标向更早翻页。 */
export async function taskRunEvents(
  runId: string,
  before?: { at: number; id: number },
  limit = 200,
  afterId?: number,
): Promise<TaskEventPage> {
  return invoke<TaskEventPage>("task_run_events", {
    runId,
    beforeAt: before?.at ?? null,
    beforeId: before?.id ?? null,
    afterId: afterId ?? null,
    limit,
  });
}

/** 跨 Run 检索阶段事件：不受任务页历史窗口限制。 */
export async function taskEventSearch(
  query: string,
  onlyFailed: boolean,
  platform: string | null,
  limit = 200,
): Promise<TaskEventSearch> {
  return invoke<TaskEventSearch>("task_event_search", {
    query,
    onlyFailed,
    platform,
    limit,
  });
}

/** 把当前检索条件下的阶段事件导出为 CSV，返回实际写入数与匹配总数。 */
export async function taskEventsExport(
  path: string,
  query: string,
  onlyFailed: boolean,
  platform: string | null,
  lang: string,
): Promise<TaskEventExport> {
  return invoke<TaskEventExport>("task_events_export", { path, query, onlyFailed, platform, lang });
}

/** 任务已清空后立即退出（关闭提示里的「立即退出」）。 */
export async function closeQuitNow(): Promise<void> {
  return invoke<void>("close_quit_now");
}

/** 任务完成后自动退出；应用先留在后台。 */
export async function closeArmQuit(): Promise<void> {
  return invoke<void>("close_arm_quit");
}

export async function closeCancelQuit(): Promise<void> {
  return invoke<void>("close_cancel_quit");
}

/** 退出被任务拦下：payload 是任务列表。 */
export function onCloseBlocked(handler: (tasks: ActiveTask[]) => void): Promise<UnlistenFn> {
  return listen<ActiveTask[]>("app://close-blocked", (event) => handler(event.payload));
}
