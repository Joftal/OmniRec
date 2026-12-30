import { pollWhileVisible } from "../../lib/windowPolling";
import { sanitizeDisplayText } from "../../lib/describeError";
import { onWindowVisibility } from "../../lib/ipc";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { AnimatePresence, LayoutGroup, motion, useReducedMotion } from "motion/react";
import { Check, Undo2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import i18n, { detectSystemLanguage, type Language } from "../../i18n";
import {
  appInfo,
  ffmpegStatus,
  filenamePreview,
  isTauri,
  logsOpen,
  logsStatus,
  settingsGet,
  trashInfo,
  trashOpen,
  settingsUpdate,
  type AppInfo,
  type FfmpegStatus,
  type FilenamePreview,
  type LogStatus,
  type Settings,
  type TrashInfo,
} from "../../lib/ipc";
import { checkProxyUrl, proxyRuntime, useProxyRuntime } from "../../lib/proxy";
import { PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE } from "../../lib/appNoticeFormat";
import { Button, Segmented, Switch, cx, fieldClass } from "../../components/ui/Controls";
import CrfInput from "../../components/ui/CrfInput";
import { ButtonGroup, type ButtonGroupItem } from "../../components/arc/button-group/button-group";
import { useNotify } from "../../lib/notify";
import { SearchField } from "../../components/arc/search-field/search-field";
import { SelectMenu } from "../../components/ui/SelectMenu";
import InfoTip from "../../components/ui/InfoTip";
import InlineAlert from "../../components/ui/InlineAlert";
import AccountSection, { type AccountFocusTarget } from "./AccountSection";
import ProxySection from "./ProxySection";
import DanmakuSettingsPanel from "../watch/DanmakuSettingsPanel";
import "../watch/player-controls.css";
import { AboutSection } from "./AboutSection";
import UninstallAssistantDialog from "./UninstallAssistantDialog";
import {
  BURN_AUDIO_OPTIONS,
  BURN_CRF_MAX,
  BURN_CRF_MIN,
  BURN_PRESET_OPTIONS,
  BURN_RESOLUTION_OPTIONS,
} from "../../lib/burnOptions";

import { unsignedSetting, zeroOrBoundedSetting } from "./numberInput";
import {
  countDeferredSettingChanges,
  PROXY_SETTING_KEYS,
  settingValuesEqual,
} from "./settingsDiff";
import { invalidateRequestSeq, isLatestRequestSeq, nextRequestSeq } from "../../lib/requestSequence";
import type { createImmediatePreferenceWriter, ImmediateKey } from "./preferenceSync.ts";
import type { SettingsUndo } from "./settingsUndo.ts";
import type { SettingsLeaveSaveResult } from "../../lib/settingsLeaveGuard.ts";
import {
  followProxyRuntimeSettings,
  parseSettingsBaseline,
  planProxyRuntimeSync,
} from "./settingsDraft.ts";
import {
  createSettingsEditJournal,
  createSettingsSaveFlow,
  type SettingsSyncBridge,
} from "./settingsSaveFlow.ts";
import type { SettingsConfirmationTracker } from "./settingsConfirmation.ts";

export type { SettingsSyncBridge } from "./settingsSaveFlow.ts";

/**
 * 设置保存结果：
 * - ok=false 表示保存被代理冲突/校验/异常拦下，草稿保持不变；
 * - hasPendingDraft 表示保存期间又新增了未保存草稿，离页协调器必须留在设置页保留新增修改，
 *   不得用这次保存结果清脏或继续切页。
 */
export type SettingsSaveResult = SettingsLeaveSaveResult<SettingsUndo>;

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return (unit === 0 ? value.toFixed(0) : value.toFixed(1)) + " " + units[unit];
}

function shortFfmpegVersion(raw?: string | null): string {
  if (!raw) return "";
  const cleaned = raw
    .replace(/^ffmpeg\s+version\s+/i, "")
    .replace(/\s+Copyright\b.*$/i, "")
    .replace(/-(full|essentials)_build-[^\s]+/i, "")
    .trim();
  return cleaned || raw.trim();
}

function fileBasename(path?: string | null): string {
  if (!path) return "";
  const parts = path.split(/[/\\]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

const POST_MODES: Array<{ value: "source" | "convert" | "custom"; labelKey: string; descKey: string }> = [
  { value: "source", labelKey: "settings.postModeSource", descKey: "settings.postModeSourceDesc" },
  { value: "convert", labelKey: "settings.postModeConvert", descKey: "settings.postModeConvertDesc" },
  { value: "custom", labelKey: "settings.postModeCustom", descKey: "settings.postModeCustomDesc" },
];

// 全局只保留「自动」与「最高可用」：B 站专有的 25000/15000/30000
// 不能发给斗鱼/虎牙，具体档位由房间级动态菜单决定。
const QN_OPTIONS = [
  { value: 0, key: "qnAuto" },
  { value: 40000, key: "qnHighest" },
];

const RECORD_QN_OPTIONS = [{ value: 40000, key: "qnHighest" }];

export type PageKey = "account" | "record" | "danmaku" | "storage" | "notify" | "appearance" | "proxy" | "system" | "about";

type NavGroup = "account" | "recording" | "app";

type PageMeta = {
  key: PageKey;
  labelKey: string;
  titleKey: string;
  descKey: string;
  icon: ReactNode;
  group: NavGroup;
};

const ICON = {
  account: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <circle cx="8" cy="5.4" r="2.6" />
      <path d="M3 13.4c.7-2.3 2.7-3.6 5-3.6s4.3 1.3 5 3.6" strokeLinecap="round" />
    </svg>
  ),
  record: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <rect x="1.8" y="3.6" width="8.4" height="8.8" rx="1.6" />
      <path d="M10.2 7.2 14 5.2v5.6l-3.8-2Z" strokeLinejoin="round" />
    </svg>
  ),
  danmaku: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <path d="M2.4 3.4h11.2v7.2H8.1l-3.2 2.3v-2.3H2.4Z" strokeLinejoin="round" />
      <path d="M5.1 6h5.8M5.1 8.2h4.1" strokeLinecap="round" />
    </svg>
  ),
  storage: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <ellipse cx="8" cy="4" rx="5.2" ry="2.2" />
      <path d="M2.8 4v8c0 1.2 2.3 2.2 5.2 2.2s5.2-1 5.2-2.2V4" />
      <path d="M2.8 8c0 1.2 2.3 2.2 5.2 2.2s5.2-1 5.2-2.2" />
    </svg>
  ),
  notify: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <path d="M4 6.8a4 4 0 1 1 8 0c0 2.6.8 3.6 1.2 4.1H2.8c.4-.5 1.2-1.5 1.2-4.1Z" strokeLinejoin="round" />
      <path d="M6.4 12.9a1.7 1.7 0 0 0 3.2 0" strokeLinecap="round" />
    </svg>
  ),
  appearance: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <circle cx="8" cy="8" r="3.1" />
      <path d="M8 1.4v1.4M8 13.2v1.4M1.4 8h1.4M13.2 8h1.4M3.3 3.3l1 1M11.7 11.7l1 1M12.7 3.3l-1 1M4.3 11.7l-1 1" strokeLinecap="round" />
    </svg>
  ),
  proxy: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <circle cx="8" cy="8" r="6.2" />
      <path d="M1.8 8h12.4M8 1.8c2 1.8 2.9 3.9 2.9 6.2S10 12.4 8 14.2M8 1.8C6 3.6 5.1 5.7 5.1 8s.9 4.4 2.9 6.2" />
    </svg>
  ),
  system: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <rect x="1.8" y="2.8" width="12.4" height="8" rx="1.6" />
      <path d="M8 10.8v2.4M5.4 13.4h5.2" strokeLinecap="round" />
    </svg>
  ),
  about: (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <circle cx="8" cy="8" r="6.2" />
      <path d="M8 7.2v4.2M8 4.9v.1" strokeLinecap="round" />
    </svg>
  ),
};

const PAGES: PageMeta[] = [
  { key: "account", labelKey: "settings.navAccount", titleKey: "settings.pageAccount", descKey: "settings.pageAccountDesc", icon: ICON.account, group: "account" },
  { key: "record", labelKey: "settings.navRecord", titleKey: "settings.pageRecord", descKey: "settings.pageRecordDesc", icon: ICON.record, group: "recording" },
  { key: "danmaku", labelKey: "settings.navDanmaku", titleKey: "settings.pageDanmaku", descKey: "settings.pageDanmakuDesc", icon: ICON.danmaku, group: "recording" },
  { key: "storage", labelKey: "settings.navStorage", titleKey: "settings.pageStorage", descKey: "settings.pageStorageDesc", icon: ICON.storage, group: "recording" },
  { key: "notify", labelKey: "settings.navNotify", titleKey: "settings.pageNotify", descKey: "settings.pageNotifyDesc", icon: ICON.notify, group: "app" },
  { key: "appearance", labelKey: "settings.navAppearance", titleKey: "settings.pageAppearance", descKey: "settings.pageAppearanceDesc", icon: ICON.appearance, group: "app" },
  { key: "proxy", labelKey: "proxy.nav", titleKey: "proxy.title", descKey: "proxy.desc", icon: ICON.proxy, group: "app" },
  { key: "system", labelKey: "settings.navSystem", titleKey: "settings.pageSystem", descKey: "settings.pageSystemDesc", icon: ICON.system, group: "app" },
  { key: "about", labelKey: "settings.navAbout", titleKey: "settings.pageAbout", descKey: "settings.pageAboutDesc", icon: ICON.about, group: "app" },
];

const NAV_GROUPS: { key: NavGroup; labelKey: string }[] = [
  { key: "account", labelKey: "settings.groupAccountNav" },
  { key: "recording", labelKey: "settings.groupRecordingNav" },
  { key: "app", labelKey: "settings.groupAppNav" },
];

function PageIcon({ page, size = 15, className }: { page: PageKey; size?: number; className?: string }) {
  return (
    <span
      aria-hidden
      className={cx("flex shrink-0 items-center justify-center text-current", className ?? "h-6 w-6")}
    >
      <span style={{ width: size, height: size }} className="[&_svg]:h-full [&_svg]:w-full">
        {ICON[page]}
      </span>
    </span>
  );
}

type SearchEntry = { page: PageKey; id: string; titleKey: string; descKey?: string; extra: string; macOnly?: boolean };

const SEARCH_INDEX: SearchEntry[] = [
  { page: "account", id: "set-account", titleKey: "settings.navAccount", descKey: "settings.pageAccountDesc", extra: "cookie 登录 扫码 qr login account" },
  { page: "record", id: "set-record-quality", titleKey: "settings.recordQuality", descKey: "settings.recordQualityHint", extra: "画质 清晰度 quality qn 最高 4K HDR" },
  { page: "record", id: "set-source-format", titleKey: "settings.sourceFormat", descKey: "settings.sourceFormatHint", extra: "源流 格式 flv hls m3u8 ts stream format" },
  { page: "record", id: "set-record-codec", titleKey: "settings.recordCodec", descKey: "settings.recordCodecHint", extra: "编码 codec h264 h265 hevc" },
  { page: "record", id: "set-split-title", titleKey: "settings.splitOnTitle", descKey: "settings.splitOnTitleHint", extra: "分割 标题 split title" },
  { page: "record", id: "set-split-duration", titleKey: "settings.splitMaxDuration", descKey: "settings.splitMaxDurationHint", extra: "分割 时长 duration split" },
  { page: "record", id: "set-split-size", titleKey: "settings.splitMaxSize", descKey: "settings.splitMaxSizeHint", extra: "分割 大小 体积 size split" },
  { page: "record", id: "set-view-quality", titleKey: "settings.viewQuality", descKey: "settings.viewQualityHint", extra: "观看 画质 quality qn view" },
  { page: "record", id: "set-auto-play-same-group", titleKey: "settings.autoPlaySameGroup", descKey: "settings.autoPlaySameGroupHint", extra: "同场连播 连播 自动播放 下一段 分段 回放 playback autoplay next clip session continuous" },
  { page: "record", id: "set-auto-merge-quality", titleKey: "settings.autoMergeQuality", descKey: "settings.autoMergeQualityHint", extra: "自动合并 无损合并 跨画质 录像合并 转码 merge lossless auto quality transcode" },
  { page: "danmaku", id: "set-danmaku-master", titleKey: "settings.danmakuRecord", descKey: "settings.danmakuRecordHint", extra: "弹幕 录制 danmaku record chat" },
  { page: "danmaku", id: "set-danmaku-auto-ass", titleKey: "settings.danmakuAutoAss", descKey: "settings.danmakuAutoAssHint", extra: "弹幕 ASS 字幕 自动导出 subtitle auto export" },
  { page: "danmaku", id: "set-danmaku-gift", titleKey: "settings.danmakuGift", descKey: "settings.danmakuGiftHint", extra: "礼物 gift 辣条 免费 连击" },
  { page: "danmaku", id: "set-danmaku-super-chat", titleKey: "settings.danmakuSuperChat", descKey: "settings.danmakuSuperChatHint", extra: "醒目留言 sc super chat 付费" },
  { page: "danmaku", id: "set-danmaku-guard", titleKey: "settings.danmakuGuard", descKey: "settings.danmakuGuardHint", extra: "舰长 提督 总督 guard 上舰" },
  { page: "danmaku", id: "set-danmaku-look", titleKey: "settings.sectionDanmakuLook", descKey: "settings.sectionDanmakuLookDesc", extra: "弹幕 外观 字体 透明度 速度 sc 卡片 位置" },
  { page: "record", id: "set-post-mode", titleKey: "settings.postMode", descKey: "settings.postModeHint", extra: "后处理 源封装 转换 自定义 source convert custom" },
    { page: "record", id: "set-post-convert-format", titleKey: "settings.postConvertFormat", descKey: "settings.postConvertFormatHint", extra: "转封装 mp4 mkv ts 容器" },
    { page: "record", id: "set-post-delete-source", titleKey: "settings.postDeleteSource", descKey: "settings.postDeleteSourceHint", extra: "删除源 回收站 source trash" },
    { page: "record", id: "set-post-custom-command", titleKey: "settings.postCustomCommand", descKey: "settings.postCustomCommandHint", extra: "自定义 ffmpeg 命令 custom command" },
    { page: "record", id: "set-post-custom-ext", titleKey: "settings.postCustomOutputExt", descKey: "settings.postCustomOutputExtHint", extra: "自定义 输出 扩展名 extension" },
    { page: "record", id: "set-post-custom-timeout", titleKey: "settings.postCustomTimeout", descKey: "settings.postCustomTimeoutHint", extra: "自定义 超时 timeout" },
    { page: "record", id: "set-burn-resolution", titleKey: "settings.burnResolution", descKey: "settings.burnResolutionHint", extra: "烧录 分辨率 4k 2k 1080 720 480 source" },
    { page: "record", id: "set-burn-crf", titleKey: "settings.burnCrf", descKey: "settings.burnCrfHint", extra: "烧录 画质 crf 质量" },
    { page: "record", id: "set-burn-preset", titleKey: "settings.burnPreset", descKey: "settings.burnPresetHint", extra: "烧录 编码 预设 速度 x264" },
    { page: "record", id: "set-burn-audio", titleKey: "settings.burnAudio", descKey: "settings.burnAudioHint", extra: "烧录 音频 aac 复制 静音" },
    { page: "record", id: "set-burn-confirm", titleKey: "settings.burnConfirm", descKey: "settings.burnConfirmHint", extra: "烧录 确认 弹窗" },
    { page: "storage", id: "set-ffmpeg-path", titleKey: "settings.ffmpegPath", descKey: "settings.ffmpegPathHint", extra: "ffmpeg 工具 路径 tool path" },
    { page: "storage", id: "set-media-root", titleKey: "settings.mediaRoot", descKey: "settings.mediaRootHint", extra: "目录 路径 folder path" },
    { page: "storage", id: "set-log-dir", titleKey: "settings.logDir", descKey: "settings.logDirHint", extra: "日志 log 目录 folder path" },
    { page: "storage", id: "set-log-retention", titleKey: "settings.logRetention", descKey: "settings.logRetentionHint", extra: "日志 log 保留 清理 retention" },
  { page: "record", id: "set-monitor-interval", titleKey: "settings.monitorInterval", descKey: "settings.monitorIntervalHint", extra: "监控 间隔 轮询 monitor interval poll" },
  { page: "record", id: "set-monitor-backoff", titleKey: "settings.monitorBackoff", descKey: "settings.monitorBackoffHint", extra: "退避 限流 失败 backoff throttle" },
  { page: "record", id: "set-monitor-backoff-cap", titleKey: "settings.monitorBackoffCap", descKey: "settings.monitorBackoffCapHint", extra: "退避上限 最大间隔 backoff cap maximum interval" },
  { page: "storage", id: "set-trash", titleKey: "settings.trashTitle", descKey: "settings.trashHint", extra: "回收站 删除文件 recycle bin trash" },
  { page: "storage", id: "set-filename-template", titleKey: "settings.filenameTemplate", descKey: "settings.filenameTemplateHint", extra: "文件名 模板 命名 filename template naming" },
  { page: "storage", id: "set-strip-emoji", titleKey: "settings.stripEmoji", descKey: "settings.stripEmojiHint", extra: "emoji 特殊符号 文件名 symbol" },
  { page: "storage", id: "set-group-dirs", titleKey: "settings.groupDirs", descKey: "settings.groupDirsHint", extra: "目录 分目录 平台 主播 folder group" },
  { page: "storage", id: "set-retention", titleKey: "settings.retention", descKey: "settings.retentionHint", extra: "清理 保留 容量 retention cleanup" },
  { page: "notify", id: "set-notify-record", titleKey: "settings.notifyRecord", descKey: "settings.notifyRecordHint", extra: "通知 录制开始 结束 notify" },
  { page: "notify", id: "set-notify-error", titleKey: "settings.notifyError", descKey: "settings.notifyErrorHint", extra: "通知 异常 失败 error" },
  { page: "notify", id: "set-notify-auth", titleKey: "settings.notifyAuth", descKey: "settings.notifyAuthHint", extra: "通知 登录 失效 cookie expired" },
  { page: "appearance", id: "set-theme", titleKey: "settings.theme", descKey: "settings.themeHint", extra: "主题 深色 浅色 theme dark light" },
  { page: "appearance", id: "set-language", titleKey: "settings.language", descKey: "settings.languageHint", extra: "语言 language english 中文" },
  { page: "proxy", id: "set-proxy-enabled", titleKey: "proxy.enable", descKey: "proxy.enableHint", extra: "代理 proxy 网络 network 开关 enable 关闭 disable 临时直连" },
  { page: "proxy", id: "set-proxy-url", titleKey: "proxy.address.label", descKey: "proxy.address.hint", extra: "代理 proxy 地址 url 主机 host 端口 port http https 7890 127.0.0.1 socks" },
  { page: "proxy", id: "set-proxy-platforms", titleKey: "proxy.platforms.title", descKey: "proxy.platforms.tip", extra: "代理 proxy 平台 platform bilibili 哔哩哔哩 斗鱼 douyu 虎牙 huya 抖音 douyin SOOP" },
  { page: "proxy", id: "set-proxy-runtime", titleKey: "proxy.runtime.title", descKey: "proxy.runtime.tip", extra: "运行状态 runtime 出口 直连 direct 临时直连 重检 recheck 复核 状态" },
  { page: "proxy", id: "set-proxy-test", titleKey: "proxy.test.title", descKey: "proxy.test.hint", extra: "测试 test 连接 草稿 draft 端口 延迟 unsaved" },
  { page: "proxy", id: "set-proxy-risks", titleKey: "proxy.risks.title", descKey: "proxy.risks.tip", extra: "风险 risk 说明 提示 vpn tun 漏录 出口 ip 加密" },
  { page: "system", id: "set-close-action", titleKey: "settings.closeAction", descKey: "settings.closeActionHint", extra: "关闭 托盘 退出 close tray quit" },
  { page: "system", id: "set-prevent-sleep", titleKey: "settings.preventSleep", descKey: "settings.preventSleepHint", extra: "休眠 睡眠 唤醒 sleep power wake" },
  { page: "system", id: "set-uninstall-mac", titleKey: "settings.uninstallRowTitle", descKey: "settings.uninstallRowHint", extra: "卸载 清理 缓存 日志 uninstall cleanup cache macos", macOnly: true },
  { page: "about", id: "set-about", titleKey: "settings.pageAbout", descKey: "settings.pageAboutDesc", extra: "版本 version 关于 about 构建 升级 更新日志 检查更新 update upgrade changelog 环境 environment 复制信息 数据目录 日志目录 常用目录 folders 开源致谢 licenses 源码仓库 source code 反馈与建议 feedback GitHub" },
];

const FIELD = cx(fieldClass("md"), "w-full");
const GROUP = "text-meta font-semibold uppercase tracking-[0.12em] text-faint";

function SelectField({
  value,
  onChange,
  options,
  className,
}: {
  value: number;
  onChange: (next: number) => void;
  options: Array<{ value: number; label: string }>;
  className?: string;
}) {
  return (
    <SelectMenu
      size="md"
      value={String(value)}
      onChange={(next) => onChange(Number(next))}
      options={options.map((option) => ({ value: String(option.value), label: option.label }))}
      className={cx("w-[208px] justify-between", className)}
    />
  );
}

function StringSelectField({
  value,
  onChange,
  options,
  className,
  disabled,
}: {
  value: string;
  onChange: (next: string) => void;
  options: Array<{ value: string; label: string }>;
  className?: string;
  disabled?: boolean;
}) {
  return (
    <SelectMenu
      size="md"
      value={value}
      onChange={onChange}
      options={options}
      disabled={disabled}
      className={cx("w-[208px] justify-between", className)}
    />
  );
}

function Row({
  id,
  title,
  tip,
  children,
  focus,
}: {
  id: string;
  title: string;
  tip?: ReactNode;
  children: ReactNode;
  focus: boolean;
}) {
  return (
    <div
      id={id}
      className={cx(
        "flex min-h-[52px] items-center justify-between gap-6 px-5 py-3 transition-colors",
        focus ? "bg-accent-soft" : "hover:bg-raised/45",
      )}
    >
      <div className="flex min-w-0 items-center gap-1.5">
        <div className="text-body font-medium text-ink">{title}</div>
        {tip ? <InfoTip content={tip} field={title} /> : null}
      </div>
      <div className="flex shrink-0 items-center gap-2">{children}</div>
    </div>
  );
}

function StatusStrip({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <div
      className={cx(
        "space-y-1 bg-canvas/70 px-5 py-2.5 text-caption leading-[17px] text-muted",
        className,
      )}
    >
      {children}
    </div>
  );
}

function Section({ id, focus, title, tip, children }: {
  id?: string;
  focus?: boolean;
  title: string;
  tip?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section id={id} className={cx("space-y-2.5 rounded-panel", focus && "ring-2 ring-accent")}>
      <div className="flex items-center gap-1.5 px-0.5">
        <h3 className="text-body font-semibold tracking-[-0.005em] text-ink">{title}</h3>
        {tip ? <InfoTip content={tip} field={title} /> : null}
      </div>
      <div className="overflow-hidden rounded-panel border border-line bg-surface shadow-[var(--shadow-panel-soft)]">
        <div className="divide-y divide-line">{children}</div>
      </div>
    </section>
  );
}

type Props = {
  initialPage?: PageKey;
  /** 从任务中心账号入口传入的一次性平台定向；只在账号页消费一次。 */
  accountFocus?: AccountFocusTarget | null;
  onAccountFocusHandled?: () => void;
  /** 后端确认的保存结果与写入顺序；返回当前界面实际语言用于保存提示。 */
  onSaved: (settings: Settings, writeOrder: number) => string | void;
  /** 本次保存已提交落库（等待运行快照之前），用于作废更早的暂存离页撤销。 */
  onSaveCommitted?: () => void;
  onDirtyChange?: (dirty: boolean, changedCount: number) => void;
  /** 把保存动作交给 App：离开设置时先默认保存，并记住保存前的值用于撤销。 */
  onRegisterSave?: (save: ((options?: { quiet?: boolean }) => Promise<SettingsSaveResult>) | null) => void;
  /** 顶栏改了主题/语言后，把乐观值、成功确认与失败权威回填同步进来。 */
  onRegisterSync?: (sync: SettingsSyncBridge | null) => void;
  /** 与 App 共享的已落库确认快照（按字段提交顺序保护）。 */
  settingsConfirmation: SettingsConfirmationTracker;
  writeImmediate: ReturnType<typeof createImmediatePreferenceWriter>;
};

export default function SettingsView({
  initialPage,
  accountFocus,
  onAccountFocusHandled,
  onSaved,
  onSaveCommitted,
  onDirtyChange,
  onRegisterSave,
  onRegisterSync,
  writeImmediate,
  settingsConfirmation,
}: Props) {
  const { t, i18n: i18nInstance } = useTranslation();
  const previewLanguage = i18nInstance.resolvedLanguage ?? i18nInstance.language;
  const [page, setPage] = useState<PageKey>(initialPage ?? "account");
  const [settings, setSettingsValue] = useState<Settings | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [initial, setInitialValue] = useState("");
  // 同步维护最新表单与基线引用，异步保存/等待期间也能准确判断实际草稿差异。
  const settingsRef = useRef<Settings | null>(null);
  const initialRef = useRef("");
  const setSettings = useCallback(
    (next: Settings | null | ((current: Settings | null) => Settings | null)) => {
      const value = typeof next === "function" ? next(settingsRef.current) : next;
      settingsRef.current = value;
      setSettingsValue(value);
    },
    [],
  );
  const setInitial = useCallback((next: string | ((current: string) => string)) => {
    const value = typeof next === "function" ? next(initialRef.current) : next;
    initialRef.current = value;
    setInitialValue(value);
  }, []);
  // 保存/重新加载的单调递增序号：只有重新加载或卸载会让在途保存回包失效；顶栏外部同步不作废保存结果。
  const saveSeq = useRef(0);
  const mountedRef = useRef(true);
  const savingRef = useRef<Promise<SettingsSaveResult> | null>(null);
  // 记录一次保存发起后的表单写入与顶栏外部同步，用于合并回包、保留二次草稿与剔除不该撤销的字段。
  const journal = useMemo(() => createSettingsEditJournal(), []);
  const loadFailedRef = useRef(loadFailed);
  loadFailedRef.current = loadFailed;
  const [saving, setSaving] = useState(false);
  const [pickerBusy, setPickerBusy] = useState(false);
  const pickerBusyRef = useRef(false);
  const [info, setInfo] = useState<AppInfo | null>(null);
  const notify = useNotify();
  const [query, setQuery] = useState("");
  const [focusId, setFocusId] = useState<string | null>(null);
  const [preview, setPreview] = useState<FilenamePreview | null>(null);
  const [logStatus, setLogStatus] = useState<LogStatus | null>(null);
  const [ffmpeg, setFfmpeg] = useState<FfmpegStatus | null>(null);
  const [trash, setTrash] = useState<TrashInfo | null>(null);
  const [uninstallOpen, setUninstallOpen] = useState(false);
  // 分割体积在 UI 上允许 MB/GB 切换，落库统一存 MB；草稿态保留用户正在输入的小数（如 1.05）。
  const [sizeUnit, setSizeUnit] = useState<"MB" | "GB">("MB");
  const [sizeDraft, setSizeDraft] = useState<string | null>(null);
  // 代理运行快照独立于设置草稿：刷新与倒计时不参与脏检查；configRevision 作为保存代理字段的基准版本。
  const runtime = useProxyRuntime();
  const [proxyRevision, setProxyRevision] = useState<number | null>(null);
  const proxyRevisionRef = useRef<number | null>(null);
  const [proxyConflict, setProxyConflict] = useState(false);
  const proxyConflictRef = useRef(proxyConflict);
  proxyConflictRef.current = proxyConflict;

  const rememberProxyRevision = useCallback((revision: number | null) => {
    proxyRevisionRef.current = revision;
    setProxyRevision(revision);
  }, []);

  // 卸载时作废在途保存，避免迟到回包提示或改写已卸载组件；StrictMode 重新挂载时恢复。
  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      invalidateRequestSeq(saveSeq);
    };
  }, []);

  const changedCount = useMemo(() => {
    if (!settings || !initial) return 0;
    try {
      const base = JSON.parse(initial) as Record<string, unknown>;
      const current = settings as unknown as Record<string, unknown>;
      return countDeferredSettingChanges(base, current);
    } catch {
      return 0;
    }
  }, [settings, initial]);
  const dirty = changedCount > 0;
  const proxyDirty = useMemo(() => {
    if (!settings || !initial) return false;
    try {
      const base = JSON.parse(initial) as Record<string, unknown>;
      const current = settings as unknown as Record<string, unknown>;
      return PROXY_SETTING_KEYS.some((key) => !settingValuesEqual(key, base[key], current[key]));
    } catch {
      return false;
    }
  }, [settings, initial]);
  // 异步回包落地时读取最新 refs，判断代理表单是否仍相对基线有草稿。
  const hasProxyDraftFromRefs = useCallback(() => {
    const currentForm = settingsRef.current;
    const currentBaseline = parseSettingsBaseline(initialRef.current);
    if (!currentForm || !currentBaseline) return false;
    return PROXY_SETTING_KEYS.some(
      (key) =>
        !settingValuesEqual(
          key,
          currentBaseline[key as keyof Settings],
          currentForm[key as keyof Settings],
        ),
    );
  }, []);
  const reduceMotion = useReducedMotion();
  const isWindows = /Win/.test(navigator.platform || navigator.userAgent);
  const isMac = info?.platform
    ? /mac|darwin/i.test(info.platform)
    : /Mac/i.test(navigator.platform || navigator.userAgent);

  // 初始加载失败且没有任何表单/草稿时允许直接离页；save 仍会拒绝写入未加载表单。
  useEffect(() => {
    onDirtyChange?.(dirty, changedCount);
  }, [changedCount, dirty, onDirtyChange]);

  useEffect(() => {
    if (!isTauri()) return;
    void appInfo()
      .then((loadedInfo) => setInfo(loadedInfo))
      .catch(() => setInfo(null));
  }, []);

  const ffmpegSourceLabel = useMemo(() => {
    if (!ffmpeg) return "";
    if (ffmpeg.source === "manual") return t("settings.ffmpegSourceManual");
    if (ffmpeg.source === "path") return t("settings.ffmpegSourcePath");
    if (ffmpeg.source === "candidate") return t("settings.ffmpegSourceCandidate");
    return t("settings.ffmpegSourceMissing");
  }, [ffmpeg, t]);

  const readSettingsConfirmed = useCallback(
    (current: () => boolean) => settingsConfirmation.readIfCurrent(settingsGet, current),
    [settingsConfirmation],
  );

  const load = useCallback(async () => {
    if (!isTauri()) return;
    // 重新加载会替换表单与基线：作废此前在途保存的回包，防止旧结果覆盖新读到的设置。
    const seq = invalidateRequestSeq(saveSeq);
    const current = () => mountedRef.current && isLatestRequestSeq(saveSeq, seq);
    journal.clear();
    setLoadFailed(false);
    try {
      // 先取运行快照里的配置版本再读设置：基准版本宁可比设置旧（保存时由后端拒绝并要求核对），
      // 也不能比设置新，否则基于旧地址的草稿会被误放行。
      const snapshot = await proxyRuntime().catch(() => null);
      const loaded = await readSettingsConfirmed(current);
      if (!loaded || !current()) return;
      // 加载期间到达的外部预览/确认写入已记入 journal（开始时已 clear）：
      // 叠加到刚读到的旧基线上，避免挂载瞬间覆盖更晚的外部预览。
      const pendingExternal = journal.snapshot().externalWrites;
      const merged =
        Object.keys(pendingExternal).length > 0
          ? ({ ...loaded, ...pendingExternal } as Settings)
          : loaded;
      rememberProxyRevision(snapshot?.configRevision ?? null);
      setSettings(merged);
      setInitial(JSON.stringify(merged));
      setSizeDraft(null);
      setProxyConflict(false);
    } catch (err) {
      if (!current()) return;
      setLoadFailed(true);
      notify.error(err);
    }
  }, [journal, notify, readSettingsConfirmed, rememberProxyRevision, setInitial, setSettings]);

  const loadFfmpeg = useCallback(async () => {
    if (!isTauri()) return;
    try {
      setFfmpeg(await ffmpegStatus());
    } catch {
      setFfmpeg(null);
    }
  }, []);

  const loadLogs = useCallback(async () => {
    if (!isTauri()) return;
    try {
      setLogStatus(await logsStatus());
    } catch {
      setLogStatus(null);
    }
  }, []);

  const onSavedRef = useRef(onSaved);
  onSavedRef.current = onSaved;
  const onSaveCommittedRef = useRef(onSaveCommitted);
  onSaveCommittedRef.current = onSaveCommitted;
  const translate = useCallback(
    (key: string, params?: Record<string, unknown>) => i18n.t(key, params as never) as unknown as string,
    [],
  );
  const openProxyPage = useCallback(() => {
    setPage("proxy");
    setQuery("");
  }, []);
  const resolveSavedLanguage = useCallback((confirmed: Settings) => {
    const preference =
      confirmed.language === "system" ? "system" : (confirmed.language as Language);
    return preference === "system" ? detectSystemLanguage() : preference;
  }, []);
  const refreshAfterSave = useCallback(() => {
    void loadLogs();
    void loadFfmpeg();
  }, [loadLogs, loadFfmpeg]);
  const saveFlow = useMemo(
    () =>
      createSettingsSaveFlow({
        nextSaveSeq: () => nextRequestSeq(saveSeq),
        isLatestSave: (seq) => isLatestRequestSeq(saveSeq, seq),
        isMounted: () => mountedRef.current,
        getLoadFailed: () => loadFailedRef.current,
        getProxyConflict: () => proxyConflictRef.current,
        getForm: () => settingsRef.current,
        getBaselineJson: () => initialRef.current,
        getProxyRevision: () => proxyRevisionRef.current,
        applyForm: setSettings,
        applyBaseline: setInitial,
        setSaving,
        rememberProxyRevision,
        setProxyConflict,
        openProxyPage,
        notifyError: notify.error,
        notifySuccess: notify.success,
        translate,
        settingsUpdate,
        proxyRuntime,
        checkProxyUrl,
        onSaved: (next, order) => onSavedRef.current(next, order),
        onSaveCommitted: () => onSaveCommittedRef.current?.(),
        onAfterSavedRefresh: refreshAfterSave,
        resolveSavedLanguage,
        confirmation: settingsConfirmation,
        journal,
        savingRef,
      }),
    [
      journal,
      notify,
      openProxyPage,
      refreshAfterSave,
      rememberProxyRevision,
      resolveSavedLanguage,
      setInitial,
      setSettings,
      settingsConfirmation,
      translate,
    ],
  );

  // 从「找不到 ffmpeg」横幅进入时直接落到存储页，省掉一次导航。
  useEffect(() => {
    if (initialPage) setPage(initialPage);
  }, [initialPage]);

  // 账号入口带平台时切到账号页并清空搜索，避免搜索面板/其他子页遮住目标卡片。
  useEffect(() => {
    if (!accountFocus) return;
    setPage("account");
    setQuery("");
    setFocusId(null);
  }, [accountFocus?.nonce, accountFocus?.platform]);

  // 从账号页切换到其他设置页时丢弃尚未消费的定向，避免之后回到账号页残留上次高亮。
  const previousSettingsPageRef = useRef(page);
  useEffect(() => {
    const previous = previousSettingsPageRef.current;
    previousSettingsPageRef.current = page;
    if (previous === "account" && page !== "account") onAccountFocusHandled?.();
  }, [page, onAccountFocusHandled]);

  // 应用内通知「设置 → 代理」：P2N 在 App 侧派发 CustomEvent 并写入 sessionStorage 一次性标记；
  // 首次进入设置页补查并消费，兼容 'omnirec:open-proxy'='1' 与共享入口 openPage='proxy' 两种写法。
  useEffect(() => {
    const openProxy = () => {
      setPage("proxy");
      setQuery("");
      setFocusId(null);
    };
    window.addEventListener("omnirec:open-proxy", openProxy);
    try {
      let pending = false;
      if (sessionStorage.getItem("omnirec:open-proxy") === "1") {
        sessionStorage.removeItem("omnirec:open-proxy");
        pending = true;
      }
      if (sessionStorage.getItem(PROXY_SETTINGS_ENTRY_KEY) === PROXY_SETTINGS_PAGE) {
        sessionStorage.removeItem(PROXY_SETTINGS_ENTRY_KEY);
        pending = true;
      }
      if (pending) {
        setPage("proxy");
        setQuery("");
      }
    } catch {
      // 存储不可用（隐私模式等）时仅依赖事件与 App 传入的 initialPage。
    }
    return () => window.removeEventListener("omnirec:open-proxy", openProxy);
  }, []);

  useEffect(() => {
    setQuery("");
    if (isTauri()) {
      void trashInfo()
        .then(setTrash)
        .catch(() => setTrash(null));
    }
    setFocusId(null);
    void load();
    void loadLogs();
    void loadFfmpeg();
    // 运行中日志目录可能失效并回落到默认目录；设置页开着时也要让状态行跟上。
    const stopPolling = pollWhileVisible(loadLogs, 5000, onWindowVisibility);
    return () => stopPolling();
  }, [load, loadLogs, loadFfmpeg]);

  // 同值 patch 或编辑后复原都由相邻基线实际差异判定，不再用编辑次数推断草稿。
  const patch = (next: Partial<Settings>) => {
    saveFlow.patchForm(next);
  };

  const saveImmediate = useCallback(
    <K extends ImmediateKey,>(key: K, value: Settings[K]) => {
      const current = settingsRef.current;
      if (!current || !isTauri()) return;
      const before = parseSettingsBaseline(initialRef.current)?.[key] ?? current[key];
      saveFlow.patchForm({ [key]: value });
      return writeImmediate(key, value, before);
    },
    [saveFlow, writeImmediate],
  );

  // 顶栏是设置页之外的另一个写入口：把新值同步到本地 settings 与持久基线，并记录为外部覆盖；
  // 不再作废正在进行的保存结果（写库顺序由 IPC 串行队列保证）。
  const syncExternal = useCallback(
    (next: Partial<Settings>) => {
      saveFlow.syncExternal(next);
    },
    [saveFlow],
  );
  const syncBridge = useMemo<SettingsSyncBridge>(
    () => ({
      syncExternal,
      confirmExternal: saveFlow.confirmExternal,
      reconcileExternal: saveFlow.reconcileExternal,
    }),
    [saveFlow, syncExternal],
  );

  // 运行快照的配置版本变了，但不是我方保存：草稿没碰代理字段就跟随最新已保存配置；
  // 草稿已改代理字段则只标记并发冲突并保留草稿，避免旧地址覆盖别处刚保存的新地址。
  useEffect(() => {
    if (!runtime) return;
    // 版本一致或运行快照落后于本地已绑定版本时不自动清除/标记冲突：
    // 只有「重新核对」、重新载入或干净草稿自动跟随成功才解除，避免旧快照误报冲突；
    // 快照确实更新且有代理草稿时才提示冲突，避免外部新配置覆盖草稿。
    const decision = planProxyRuntimeSync({
      runtimeRevision: runtime.configRevision,
      localRevision: proxyRevision,
      saving: savingRef.current !== null || saving,
      proxyDirty,
    });
    if (decision === "ignore") return;
    if (decision === "conflict") {
      setProxyConflict(true);
      return;
    }
    let cancelled = false;
    const seq = saveSeq.current;
    const current = () =>
      !cancelled && mountedRef.current && isLatestRequestSeq(saveSeq, seq) &&
      proxyRevisionRef.current === proxyRevision && !savingRef.current;
    void followProxyRuntimeSettings({
      targetRevision: runtime.configRevision,
      getLocalRevision: () => proxyRevisionRef.current,
      hasProxyDraft: hasProxyDraftFromRefs,
      isCancelled: () => !current(),
      isSaving: () => savingRef.current !== null,
      load: () => readSettingsConfirmed(current),
      apply: (fresh, revision) => {
        rememberProxyRevision(revision);
        setProxyConflict(false);
        const freshProxy = {
          proxyEnabled: fresh.proxyEnabled,
          proxyUrl: fresh.proxyUrl,
          proxyPlatforms: fresh.proxyPlatforms,
        };
        journal.recordForm(freshProxy);
        journal.recordBaseline(freshProxy);
        setSettings((current) => (current ? { ...current, ...freshProxy } : current));
        setInitial((current) => {
          if (!current) return current;
          try {
            return JSON.stringify({
              ...(JSON.parse(current) as Settings),
              ...freshProxy,
            });
          } catch {
            return current;
          }
        });
      },
      onError: () => setProxyConflict(true),
    });
    return () => {
      cancelled = true;
    };
  }, [
    runtime,
    proxyRevision,
    proxyDirty,
    saving,
    rememberProxyRevision,
    hasProxyDraftFromRefs,
    setInitial,
    setSettings,
    journal,
    readSettingsConfirmed,
  ]);

  // 并发冲突后的「重新核对」：先读版本再读设置，只刷新基线里的代理字段，保留用户草稿与其他字段基线。
  const recheckSeq = useRef(0);
  const reloadSavedBaseline = useCallback(async () => {
    const seq = saveSeq.current;
    const request = nextRequestSeq(recheckSeq);
    const revision = proxyRevisionRef.current;
    const current = () =>
      mountedRef.current && isLatestRequestSeq(saveSeq, seq) &&
      isLatestRequestSeq(recheckSeq, request) && proxyRevisionRef.current === revision;
    const snapshot = await proxyRuntime().catch((error) => {
      if (current()) throw error;
      return null;
    });
    if (!snapshot || !current() || (revision !== null && snapshot.configRevision < revision)) return;
    const fresh = await readSettingsConfirmed(current);
    if (!fresh || !current()) return;
    rememberProxyRevision(snapshot.configRevision);
    const freshProxy = {
      proxyEnabled: fresh.proxyEnabled,
      proxyUrl: fresh.proxyUrl,
      proxyPlatforms: fresh.proxyPlatforms,
    };
    // 读取按发起前的确认水位合并；表单/基线只刷新代理三键，保留其他字段的用户草稿。
    journal.recordBaseline(freshProxy);
    setInitial((current) => {
      if (!current) return JSON.stringify(fresh);
      try {
        return JSON.stringify({
          ...(JSON.parse(current) as Settings),
          ...freshProxy,
        });
      } catch {
        return JSON.stringify(fresh);
      }
    });
    setProxyConflict(false);
  }, [journal, readSettingsConfirmed, rememberProxyRevision, setInitial]);

  // 返回本次保存结果与撤销快照：按实际未保存差异判断草稿，不把版本号变化等同于新草稿；
  // 保存期间出现真实新修改时标记 hasPendingDraft，让离页协调器留在设置页保留修改。
  const save = useCallback(
    (options?: { quiet?: boolean }): Promise<SettingsSaveResult> => saveFlow.save(options),
    [saveFlow],
  );

  // 浮层里的「撤销」只回滚本地草稿，不写库；保留未确认外部偏好来源，避免失败回填被误判为草稿。
  const undoChanges = useCallback(() => {
    if (!parseSettingsBaseline(initialRef.current)) return;
    saveFlow.discardFormDrafts();
    setSizeDraft(null);
  }, [saveFlow]);

  const saveItems = useMemo<ButtonGroupItem[]>(
    () => [
      {
        id: "undo",
        label: t("settings.undo"),
        icon: <Undo2 size={14} strokeWidth={1.9} aria-hidden="true" />,
        disabled: saving,
        onSelect: undoChanges,
      },
      {
        id: "save",
        label: saving ? t("settings.saving") : t("settings.saveChanges"),
        reserve: [t("settings.saveChanges"), t("settings.saving")],
        icon: <Check size={14} strokeWidth={1.9} aria-hidden="true" />,
        disabled: saving,
        onSelect: () => void save(),
      },
    ],
    [t, undoChanges, save, saving],
  );

  useEffect(() => {
    onRegisterSave?.(save);
    return () => onRegisterSave?.(null);
  }, [onRegisterSave, save]);

  useEffect(() => {
    onRegisterSync?.(syncBridge);
    return () => onRegisterSync?.(null);
  }, [onRegisterSync, syncBridge]);

  useEffect(() => {
    if (!focusId) return;
    const node = document.getElementById(focusId);
    node?.scrollIntoView({ block: "center", behavior: "smooth" });
    const timer = window.setTimeout(() => setFocusId(null), 1600);
    return () => window.clearTimeout(timer);
  }, [focusId, page]);

  // 记录上一次预览用的模板：只有连续改模板才防抖；开关这类离散操作立即刷新。
  const previewTemplateRef = useRef<string | null>(null);

  // 文件名预览跟着输入实时算；敲字防抖 200ms，避免每敲一个字都过一次 IPC。
  // 刷新期间保留上一条预览，避免整行先消失再出现，导致下面的开关跟着上下跳。
  useLayoutEffect(() => {
    if (!settings || !isTauri()) return;
    let current = true;
    // 预览扩展名跟着后处理模式走，避免「保留源封装」时仍显示 .mp4。
    const ext =
      settings.postMode === "convert"
        ? settings.postConvertFormat
        : settings.postMode === "custom"
          ? settings.postCustomOutputExt
          : "flv";
    const template = settings.mediaFilenameTemplate;
    const typing = previewTemplateRef.current !== null && previewTemplateRef.current !== template;
    previewTemplateRef.current = template;
    const timer = window.setTimeout(() => {
      void filenamePreview(template, settings.mediaStripEmoji, settings.mediaGroupDirs, ext, previewLanguage)
        .then((next) => {
          if (current) setPreview(next);
        })
        .catch(() => {
          if (current) setPreview(null);
        });
    }, typing ? 200 : 0);
    return () => {
      current = false;
      window.clearTimeout(timer);
    };
  }, [
    settings?.mediaFilenameTemplate,
    settings?.mediaStripEmoji,
    settings?.mediaGroupDirs,
    settings?.postMode,
    settings?.postConvertFormat,
    settings?.postCustomOutputExt,
    previewLanguage,
  ]);

  const chooseFolder = async (target: "mediaRoot" | "logDir" = "mediaRoot") => {
    if (!settings || pickerBusyRef.current) return;
    pickerBusyRef.current = true;
    setPickerBusy(true);
    try {
      const { open: openDialog } = await import("@tauri-apps/plugin-dialog");
      const dir = await openDialog({
        directory: true,
        multiple: false,
        defaultPath:
          target === "mediaRoot"
            ? settings.mediaRoot
            : settings.logDir || logStatus?.defaultDir || settings.mediaRoot,
      });
      if (typeof dir === "string" && dir.length > 0) patch({ [target]: dir });
    } catch (err) {
      notify.error(err);
    } finally {
      pickerBusyRef.current = false;
      setPickerBusy(false);
    }
  };

  // ffmpeg 是可执行文件，不是目录：Windows 只显示 .exe，macOS/Linux 不设过滤。
  const chooseFfmpeg = async () => {
    if (!settings || pickerBusyRef.current) return;
    pickerBusyRef.current = true;
    setPickerBusy(true);
    try {
      const { open: openDialog } = await import("@tauri-apps/plugin-dialog");
      const file = await openDialog({
        directory: false,
        multiple: false,
        title: t("settings.ffmpegChooseTitle"),
        defaultPath: settings.ffmpegPath || undefined,
        filters: isWindows ? [{ name: "ffmpeg", extensions: ["exe"] }] : undefined,
      });
      if (typeof file === "string" && file.length > 0) patch({ ffmpegPath: file });
    } catch (err) {
      notify.error(err);
    } finally {
      pickerBusyRef.current = false;
      setPickerBusy(false);
    }
  };

  const openLogs = async () => {
    try {
      await logsOpen();
    } catch (err) {
      notify.error(err);
    }
  };

  const results = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return [];
    return SEARCH_INDEX.filter((entry) => {
      if (entry.macOnly && !isMac) return false;
      const hay = [t(entry.titleKey), entry.descKey ? t(entry.descKey) : "", entry.extra]
        .join(" ")
        .toLowerCase();
      return hay.includes(needle);
    });
  }, [isMac, query, t]);

  const renderBody = () => {
    if (!settings) {
      if (loadFailed) {
        return (
          <div className="flex flex-col items-center gap-3 rounded-panel border border-line bg-surface px-6 py-12 text-center">
            <p className="text-strong font-medium text-ink">{t("settings.loadFailedTitle")}</p>
            <p className="text-caption text-faint">{t("settings.loadFailedBody")}</p>
            <Button size="sm" variant="secondary" onClick={() => void load()}>
              {t("common.retry")}
            </Button>
          </div>
        );
      }
      return (
        <div className="space-y-5" role="status" aria-live="polite">
          <span className="sr-only">{t("common.loading")}</span>
          {[0, 1, 2].map((section) => (
            <div key={section} className="rounded-panel border border-line bg-surface px-5 py-4">
              <div className="h-3.5 w-28 animate-pulse rounded bg-raised motion-reduce:animate-none" />
              <div className="mt-4 space-y-3">
                <div className="h-9 animate-pulse rounded-ctl bg-raised/80 motion-reduce:animate-none" />
                <div className="h-9 animate-pulse rounded-ctl bg-raised/60 motion-reduce:animate-none" />
              </div>
            </div>
          ))}
        </div>
      );
    }

    if (query.trim()) {
      if (results.length === 0) {
        return (
          <div className="flex flex-col items-center gap-2 py-16 text-center">
            <span className="flex h-10 w-10 items-center justify-center rounded-full bg-raised text-faint">
              <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
                <circle cx="7" cy="7" r="4.2" />
                <path d="M10.2 10.2 13.6 13.6" strokeLinecap="round" />
              </svg>
            </span>
            <p className="text-body font-medium text-ink">{t("settings.searchEmpty")}</p>
            <p className="text-caption text-faint">{t("settings.searchEmptyHint")}</p>
          </div>
        );
      }
      return (
        <div className="space-y-7">
          {PAGES.map((one) => {
            const hits = results.filter((entry) => entry.page === one.key);
            if (hits.length === 0) return null;
            return (
              <section key={one.key} className="space-y-2.5">
                <div className="flex items-center gap-2 px-0.5">
                  <PageIcon page={one.key} size={11} className="h-5 w-5 rounded-badge" />
                  <h2 className="text-body font-semibold text-ink">{t(one.titleKey)}</h2>
                  <span className="font-mono text-meta tabular-nums text-muted">
                    {hits.length}
                  </span>
                </div>
                <div className="divide-y divide-line overflow-hidden rounded-panel border border-line bg-surface shadow-[var(--shadow-panel-soft)]">
                  {hits.map((entry) => (
                    <button
                      key={entry.id}
                      type="button"
                      onClick={() => {
                        setPage(entry.page);
                        setQuery("");
                        setFocusId(entry.id);
                      }}
                      className="focus-ring group flex w-full items-center gap-3 px-5 py-3.5 text-left transition-colors hover:bg-raised/45"
                    >
                      <span className="min-w-0 flex-1">
                        <span className="block text-body font-medium text-ink">{t(entry.titleKey)}</span>
                        {entry.descKey ? (
                          <span className="mt-0.5 block truncate text-caption text-faint">{t(entry.descKey)}</span>
                        ) : null}
                      </span>
                      <span className="shrink-0 text-meta text-muted">
                        {t(one.labelKey)}
                      </span>
                      <svg width="10" height="10" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden className="shrink-0 text-faint transition-transform group-hover:translate-x-0.5">
                        <path d="M4 2.5 7.5 6 4 9.5" strokeLinecap="round" strokeLinejoin="round" />
                      </svg>
                    </button>
                  ))}
                </div>
              </section>
            );
          })}
        </div>
      );
    }

    if (page === "account") {
      return (
        <AccountSection
          accountFocus={accountFocus}
          onAccountFocusHandled={onAccountFocusHandled}
        />
      );
    }

    if (page === "danmaku") {
      const eventsDisabled = !settings.recordDanmaku;
      return (
        <div className="space-y-6">
          <Section title={t("settings.sectionDanmaku")} tip={t("settings.sectionDanmakuDesc")}>
            <Row
              id="set-danmaku-master"
              focus={focusId === "set-danmaku-master"}
              title={t("settings.danmakuRecord")}
              tip={t("settings.danmakuRecordHint")}
            >
              <Switch
                checked={settings.recordDanmaku}
                onChange={(next) => patch({ recordDanmaku: next })}
                label={t("settings.danmakuRecord")}
              />
            </Row>
            <Row
              id="set-danmaku-auto-ass"
              focus={focusId === "set-danmaku-auto-ass"}
              title={t("settings.danmakuAutoAss")}
              tip={t("settings.danmakuAutoAssHint")}
            >
              <Switch
                checked={settings.recordDanmakuAutoAss}
                onChange={(next) => patch({ recordDanmakuAutoAss: next })}
                disabled={eventsDisabled}
                label={t("settings.danmakuAutoAss")}
              />
            </Row>
          </Section>

          <Section
            title={t("settings.sectionDanmakuEvents")}
            tip={
              <div className="space-y-1">
                <p>{t("settings.sectionDanmakuEventsDesc")}</p>
                <p className="opacity-80">{t("settings.danmakuChatAlways")}</p>
              </div>
            }
          >
            <Row
              id="set-danmaku-gift"
              focus={focusId === "set-danmaku-gift"}
              title={t("settings.danmakuGift")}
              tip={t("settings.danmakuGiftHint")}
            >
              <Switch
                checked={settings.recordDanmakuGift}
                onChange={(next) => patch({ recordDanmakuGift: next })}
                disabled={eventsDisabled}
                label={t("settings.danmakuGift")}
              />
            </Row>
            <Row
              id="set-danmaku-super-chat"
              focus={focusId === "set-danmaku-super-chat"}
              title={t("settings.danmakuSuperChat")}
              tip={t("settings.danmakuSuperChatHint")}
            >
              <Switch
                checked={settings.recordDanmakuSuperChat}
                onChange={(next) => patch({ recordDanmakuSuperChat: next })}
                disabled={eventsDisabled}
                label={t("settings.danmakuSuperChat")}
              />
            </Row>
            <Row
              id="set-danmaku-guard"
              focus={focusId === "set-danmaku-guard"}
              title={t("settings.danmakuGuard")}
              tip={t("settings.danmakuGuardHint")}
            >
              <Switch
                checked={settings.recordDanmakuGuard}
                onChange={(next) => patch({ recordDanmakuGuard: next })}
                disabled={eventsDisabled}
                label={t("settings.danmakuGuard")}
              />
            </Row>
          </Section>

          <Section
            id="set-danmaku-look"
            focus={focusId === "set-danmaku-look"}
            title={t("settings.sectionDanmakuLook")}
            tip={t("settings.sectionDanmakuLookDesc")}
          >
            <div className="p-4">
              <div className="w-full">
                <DanmakuSettingsPanel scope="global" embedded />
              </div>
              <p className="mt-3 text-center text-caption leading-5 text-faint">
                {t("settings.danmakuLookHint")} · {t("settings.danmakuImmediateSave")}
              </p>
            </div>
          </Section>
        </div>
      );
    }

    if (page === "record") {
      return (
        <div className="space-y-6">
          <Section title={t("settings.sectionStream")} tip={t("settings.sectionStreamDesc")}>
            <Row
              id="set-record-quality"
              focus={focusId === "set-record-quality"}
              title={t("settings.recordQuality")}
              tip={t("settings.recordQualityHint")}
            >
              <SelectField
                value={settings.defaultRecordQn}
                onChange={(next) => patch({ defaultRecordQn: next })}
                options={RECORD_QN_OPTIONS.map((option) => ({ value: option.value, label: t("settings." + option.key) }))}
              />
            </Row>
            <Row
              id="set-source-format"
              focus={focusId === "set-source-format"}
              title={t("settings.sourceFormat")}
              tip={t("settings.sourceFormatHint")}
            >
              <StringSelectField
                value={settings.recordSourceFormat}
                onChange={(next) => patch({ recordSourceFormat: next })}
                options={[
                  { value: "auto", label: t("settings.formatAuto") },
                  { value: "flv", label: t("settings.formatFlv") },
                  { value: "hls", label: t("settings.formatHls") },
                  { value: "ts", label: t("settings.formatTs") },
                ]}
              />
            </Row>
            <Row
              id="set-record-codec"
              focus={focusId === "set-record-codec"}
              title={t("settings.recordCodec")}
              tip={t("settings.recordCodecHint")}
            >
              <StringSelectField
                value={settings.recordCodec}
                onChange={(next) => patch({ recordCodec: next })}
                options={[
                  { value: "auto", label: t("settings.codecAuto") },
                  { value: "h264", label: t("settings.codecH264") },
                  { value: "h265", label: t("settings.codecH265") },
                ]}
              />
            </Row>
            <StatusStrip>
              <p>{t("settings.recordQualityPolicy")}</p>
            </StatusStrip>
          </Section>

          <Section title={t("settings.sectionViewQuality")}>
            <Row
              id="set-view-quality"
              focus={focusId === "set-view-quality"}
              title={t("settings.viewQuality")}
              tip={t("settings.viewQualityHint")}
            >
              <SelectField
                value={settings.defaultViewQn}
                onChange={(next) => patch({ defaultViewQn: next })}
                options={QN_OPTIONS.map((option) => ({ value: option.value, label: t("settings." + option.key) }))}
              />
            </Row>
          </Section>

          <Section title={t("settings.sectionPlayback")}>
            <Row
              id="set-auto-play-same-group"
              focus={focusId === "set-auto-play-same-group"}
              title={t("settings.autoPlaySameGroup")}
              tip={t("settings.autoPlaySameGroupHint")}
            >
              <Switch
                checked={settings.autoPlaySameGroup}
                onChange={(next) => patch({ autoPlaySameGroup: next })}
                label={t("settings.autoPlaySameGroup")}
              />
            </Row>
            <StatusStrip>
              <p>{t("settings.autoPlaySameGroupHint")}</p>
            </StatusStrip>
          </Section>

          <Section title={t("settings.sectionSplit")} tip={t("settings.sectionSplitDesc")}>
            <Row
              id="set-split-title"
              focus={focusId === "set-split-title"}
              title={t("settings.splitOnTitle")}
              tip={t("settings.splitOnTitleHint")}
            >
              <Switch
                checked={settings.splitOnTitle}
                onChange={(next) => patch({ splitOnTitle: next })}
                label={t("settings.splitOnTitle")}
              />
            </Row>
            <Row
              id="set-split-duration"
              focus={focusId === "set-split-duration"}
              title={t("settings.splitMaxDuration")}
              tip={t("settings.splitMaxDurationHint")}
            >
              <div className="flex items-center gap-1.5">
                <div className="w-[100px]">
                  <input
                    type="number"
                    min={0}
                    max={86400}
                    value={settings.splitMaxDurationSec}
                    onBlur={({ currentTarget }) =>
                      patch({ splitMaxDurationSec: zeroOrBoundedSetting(currentTarget.value, 60, Number(currentTarget.max)) })
                    }
                    onChange={(event) =>
                      patch({ splitMaxDurationSec: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })
                    }
                    className={FIELD + " font-mono tabular-nums"}
                  />
                </div>
                <span className="whitespace-nowrap text-caption text-muted">
                  {t("settings.unitSeconds")}
                </span>
              </div>
            </Row>
            <Row
              id="set-split-size"
              focus={focusId === "set-split-size"}
              title={t("settings.splitMaxSize")}
              tip={t("settings.splitMaxSizeHint")}
            >
              <div className="flex items-center gap-1.5">
                <div className="w-[100px]">
                  <input
                    type="number"
                    min={0}
                    max={sizeUnit === "GB" ? 1024 : 1048576}
                    step={sizeUnit === "GB" ? "any" : "1"}
                    value={
                      sizeDraft !== null
                        ? sizeDraft
                        : String(
                            sizeUnit === "GB"
                              ? Math.round((settings.splitMaxSizeMb / 1024) * 100) / 100
                              : settings.splitMaxSizeMb,
                          )
                    }
                    onChange={(event) => {
                      const raw = event.target.value;
                      setSizeDraft(raw);
                      if (raw.trim() === "") {
                        patch({ splitMaxSizeMb: 0 });
                        return;
                      }
                      const value = Number(raw);
                      if (!Number.isFinite(value) || value < 0) return;
                      patch({
                        splitMaxSizeMb: Math.max(
                          0,
                          Math.min(1048576, Math.round(value * (sizeUnit === "GB" ? 1024 : 1))),
                        ),
                      });
                    }}
                    onBlur={() => {
                      setSizeDraft(null);
                      const rawMb = String(settingsRef.current?.splitMaxSizeMb ?? settings.splitMaxSizeMb);
                      patch({ splitMaxSizeMb: zeroOrBoundedSetting(rawMb, 64, 1048576) });
                    }}
                    className={FIELD + " font-mono tabular-nums"}
                  />
                </div>
                <div className="w-[92px]">
                  <SelectMenu
                    size="md"
                    value={sizeUnit}
                    onChange={(next) => {
                      setSizeUnit(next as "MB" | "GB");
                      setSizeDraft(null);
                    }}
                    options={[
                      { value: "MB", label: t("settings.unitMB") },
                      { value: "GB", label: t("settings.unitGB") },
                    ]}
                    className="w-full justify-between"
                  />
                </div>
              </div>
            </Row>
          </Section>

          <Section title={t("settings.sectionMonitor")}>
            <Row
              id="set-monitor-interval"
              focus={focusId === "set-monitor-interval"}
              title={t("settings.monitorInterval")}
              tip={t("settings.monitorIntervalHint")}
            >
              <div className="flex items-center gap-1.5">
                <div className="w-[88px]">
                  <input
                    type="number"
                    min={0}
                    max={86400}
                    value={settings.monitorIntervalSec}
                    onBlur={({ currentTarget }) =>
                      patch({ monitorIntervalSec: zeroOrBoundedSetting(currentTarget.value, 5, Number(currentTarget.max)) })
                    }
                    onChange={(event) => patch({ monitorIntervalSec: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })}
                    className={FIELD + " font-mono tabular-nums"}
                  />
                </div>
                <span className="whitespace-nowrap text-caption text-muted">
                  {t("settings.unitSeconds")}
                </span>
              </div>
            </Row>
            <Row
              id="set-monitor-backoff"
              focus={focusId === "set-monitor-backoff"}
              title={t("settings.monitorBackoff")}
              tip={t("settings.monitorBackoffHint")}
            >
              <Switch
                checked={settings.monitorBackoffEnabled}
                onChange={(next) => patch({ monitorBackoffEnabled: next })}
                label={t("settings.monitorBackoff")}
              />
            </Row>
            <Row
              id="set-monitor-backoff-cap"
              focus={focusId === "set-monitor-backoff-cap"}
              title={t("settings.monitorBackoffCap")}
              tip={t("settings.monitorBackoffCapHint")}
            >
              <div className="flex items-center gap-1.5">
                <div className="w-[88px]">
                  <input
                    type="number"
                    min={60}
                    max={3600}
                    disabled={!settings.monitorBackoffEnabled}
                    value={settings.monitorBackoffCapSec}
                    onBlur={({ currentTarget }) => patch({ monitorBackoffCapSec: unsignedSetting(currentTarget.value, Number(currentTarget.max), Number(currentTarget.min)) })}
                    onChange={(event) => patch({ monitorBackoffCapSec: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })}
                    className={FIELD + " font-mono tabular-nums disabled:cursor-not-allowed disabled:opacity-50"}
                  />
                </div>
                <span className="whitespace-nowrap text-caption text-muted">
                  {t("settings.unitSeconds")}
                </span>
              </div>
            </Row>
          </Section>

          <Section title={t("settings.sectionPost")}>
            <div
              id="set-post-mode"
              className={cx(
                "px-5 py-4 transition-colors",
                focusId === "set-post-mode" ? "bg-accent-soft" : "",
              )}
            >
              <div className="flex items-center gap-1.5">
                <div className="text-body font-medium text-ink">{t("settings.postMode")}</div>
                <InfoTip content={t("settings.postModeHint")} field={t("settings.postMode")} />
              </div>
              <div role="radiogroup" aria-label={t("settings.postMode")} className="mt-3 grid gap-2 sm:grid-cols-3">
                {POST_MODES.map((mode) => {
                  const active = settings.postMode === mode.value;
                  return (
                    <button
                      key={mode.value}
                      type="button"
                      role="radio"
                      aria-checked={active}
                      onClick={() =>
                        patch({
                          postMode: mode.value,
                          ...(mode.value === "convert" ? {} : { postDeleteSource: false }),
                        })
                      }
                      className={cx(
                        "focus-ring rounded-card border px-3 py-2.5 text-left transition-colors",
                        active
                          ? "border-accent bg-accent-soft text-ink ring-1 ring-accent"
                          : "border-line bg-surface text-ink-soft hover:border-line-strong hover:bg-raised/50",
                      )}
                    >
                      <span className="flex items-center gap-2 text-body font-medium">
                        <span
                          aria-hidden
                          className={cx(
                            "flex h-[14px] w-[14px] shrink-0 items-center justify-center rounded-badge border",
                            active ? "border-accent bg-accent text-accent-ink" : "border-line-strong bg-surface",
                          )}
                        >
                          {active ? (
                            <svg width="9" height="9" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.6" aria-hidden>
                              <path d="m2 5.2 1.9 1.9L8 3" strokeLinecap="round" strokeLinejoin="round" />
                            </svg>
                          ) : null}
                        </span>
                        {t(mode.labelKey)}
                      </span>
                      <span className="mt-1.5 block pl-[21px] text-meta leading-[15px] text-faint">
                        {t(mode.descKey)}
                      </span>
                    </button>
                  );
                })}
              </div>
            </div>
            <Row
              id="set-post-convert-format"
              focus={focusId === "set-post-convert-format"}
              title={t("settings.postConvertFormat")}
              tip={t("settings.postConvertFormatHint")}
            >
              <StringSelectField
                value={settings.postConvertFormat}
                onChange={(next) => patch({ postConvertFormat: next })}
                disabled={settings.postMode !== "convert"}
                options={[
                  { value: "mp4", label: "MP4" },
                  { value: "mkv", label: "MKV" },
                  { value: "ts", label: "TS" },
                ]}
              />
            </Row>
            <Row
              id="set-post-delete-source"
              focus={focusId === "set-post-delete-source"}
              title={t("settings.postDeleteSource")}
              tip={t("settings.postDeleteSourceHint")}
            >
              <Switch
                checked={settings.postDeleteSource}
                onChange={(next) => patch({ postDeleteSource: next })}
                disabled={settings.postMode !== "convert"}
                label={t("settings.postDeleteSource")}
              />
            </Row>
            <Row
              id="set-post-custom-command"
              focus={focusId === "set-post-custom-command"}
              title={t("settings.postCustomCommand")}
              tip={t("settings.postCustomCommandHint")}
            >
              <input
                value={settings.postCustomCommand}
                onChange={(event) => patch({ postCustomCommand: event.target.value })}
                disabled={settings.postMode !== "custom"}
                placeholder="-i {input} -c copy {output}"
                spellCheck={false}
                className={FIELD + " w-[420px] font-mono disabled:cursor-not-allowed disabled:opacity-50"}
              />
            </Row>
            <Row
              id="set-post-custom-ext"
              focus={focusId === "set-post-custom-ext"}
              title={t("settings.postCustomOutputExt")}
              tip={t("settings.postCustomOutputExtHint")}
            >
              <input
                value={settings.postCustomOutputExt}
                onChange={(event) => patch({ postCustomOutputExt: event.target.value })}
                disabled={settings.postMode !== "custom"}
                placeholder="mp4"
                spellCheck={false}
                className={FIELD + " w-[88px] font-mono disabled:cursor-not-allowed disabled:opacity-50"}
              />
            </Row>
            <Row
              id="set-post-custom-timeout"
              focus={focusId === "set-post-custom-timeout"}
              title={t("settings.postCustomTimeout")}
              tip={t("settings.postCustomTimeoutHint")}
            >
              <div className="flex items-center gap-1.5">
                <div className="w-[88px]">
                  <input
                    type="number"
                    min={10}
                    max={86400}
                    disabled={settings.postMode !== "custom"}
                    value={settings.postCustomTimeoutSec}
                    onBlur={({ currentTarget }) => patch({ postCustomTimeoutSec: unsignedSetting(currentTarget.value, Number(currentTarget.max), Number(currentTarget.min)) })}
                    onChange={(event) =>
                      patch({ postCustomTimeoutSec: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })
                    }
                    className={FIELD + " font-mono tabular-nums disabled:cursor-not-allowed disabled:opacity-50"}
                  />
                </div>
                <span className="whitespace-nowrap text-caption text-muted">
                  {t("settings.unitSeconds")}
                </span>
              </div>
            </Row>
            <Row
              id="set-auto-merge-quality"
              focus={focusId === "set-auto-merge-quality"}
              title={t("settings.autoMergeQuality")}
              tip={t("settings.autoMergeQualityHint")}
            >
              <Switch
                checked={settings.autoMergeQuality}
                onChange={(next) => patch({ autoMergeQuality: next })}
                label={t("settings.autoMergeQuality")}
              />
            </Row>
            <StatusStrip>
              <p>{t("settings.autoMergeQualityHint")}</p>
            </StatusStrip>
          </Section>

          <Section title={t("settings.sectionBurn")} tip={t("settings.sectionBurnDesc")}>
            <Row
              id="set-burn-resolution"
              focus={focusId === "set-burn-resolution"}
              title={t("settings.burnResolution")}
              tip={t("settings.burnResolutionHint")}
            >
              <StringSelectField
                value={settings.burnResolution}
                onChange={(next) => patch({ burnResolution: next })}
                options={BURN_RESOLUTION_OPTIONS.map((option) => ({
                  value: option.value,
                  label: t(option.labelKey),
                }))}
              />
            </Row>
            <Row
              id="set-burn-crf"
              focus={focusId === "set-burn-crf"}
              title={t("settings.burnCrf")}
              tip={t("settings.burnCrfHint")}
            >
              <div className="flex items-center gap-2">
                <div className="w-[88px]">
                  <CrfInput
                    value={settings.burnCrf}
                    min={BURN_CRF_MIN}
                    max={BURN_CRF_MAX}
                    onChange={(burnCrf) => patch({ burnCrf })}
                    className={FIELD + " font-mono tabular-nums"}
                  />
                </div>
                <span className="whitespace-nowrap text-caption text-muted">
                  {BURN_CRF_MIN}–{BURN_CRF_MAX}
                </span>
              </div>
            </Row>
            <Row
              id="set-burn-preset"
              focus={focusId === "set-burn-preset"}
              title={t("settings.burnPreset")}
              tip={t("settings.burnPresetHint")}
            >
              <StringSelectField
                value={settings.burnPreset}
                onChange={(next) => patch({ burnPreset: next })}
                options={BURN_PRESET_OPTIONS.map((option) => ({
                  value: option.value,
                  label: t(option.labelKey),
                }))}
              />
            </Row>
            <Row
              id="set-burn-audio"
              focus={focusId === "set-burn-audio"}
              title={t("settings.burnAudio")}
              tip={t("settings.burnAudioHint")}
            >
              <StringSelectField
                value={settings.burnAudio}
                onChange={(next) => patch({ burnAudio: next })}
                options={BURN_AUDIO_OPTIONS.map((option) => ({
                  value: option.value,
                  label: t(option.labelKey),
                }))}
              />
            </Row>
            <Row
              id="set-burn-confirm"
              focus={focusId === "set-burn-confirm"}
              title={t("settings.burnConfirm")}
              tip={t("settings.burnConfirmHint")}
            >
              <Switch
                checked={settings.burnConfirm}
                onChange={(next) => patch({ burnConfirm: next })}
                label={t("settings.burnConfirm")}
              />
            </Row>
            <StatusStrip>
              <p>{t("settings.burnFixedHint")}</p>
              {ffmpeg?.ass ? <p className="text-muted">{t("settings.ffmpegAssReady")}</p> : null}
            </StatusStrip>
            {ffmpeg && !ffmpeg.path ? (
              <InlineAlert tone="error" className="mx-5 my-2.5">
                {t("settings.ffmpegMissing")}
              </InlineAlert>
            ) : ffmpeg && !ffmpeg.ass ? (
              <InlineAlert tone="warning" className="mx-5 my-2.5">
                {t("settings.ffmpegAssMissing")}
              </InlineAlert>
            ) : null}
          </Section>
        </div>
      );
    }

    if (page === "storage") {
      const ffmpegShortVer = shortFfmpegVersion(ffmpeg?.version);
      const logCurrentName = fileBasename(logStatus?.currentFile);
      const trashTip = (
        <div className="space-y-1">
          <p>{t("settings.trashHint")}</p>
          <p className="opacity-80">{t("settings.trashNote")}</p>
        </div>
      );
      const filenameTip = (
        <div className="space-y-1.5">
          <p>{t("settings.filenameTemplateHint")}</p>
          <p className="font-mono text-meta leading-4 opacity-85">{t("settings.filenameVars")}</p>
        </div>
      );

      return (
        <div className="space-y-6">
          <Section title={t("settings.sectionMediaAndCleanup")}>
            <Row
              id="set-media-root"
              focus={focusId === "set-media-root"}
              title={t("settings.mediaRoot")}
              tip={t("settings.mediaRootHint")}
            >
              <div className="flex w-[480px] items-center gap-1.5">
                <input
                  value={settings.mediaRoot}
                  onChange={(event) => patch({ mediaRoot: event.target.value })}
                  className={FIELD + " font-mono"}
                  spellCheck={false}
                />
                <Button size="sm" variant="secondary" disabled={pickerBusy} onClick={() => void chooseFolder("mediaRoot")}>
                  {t("settings.choose")}
                </Button>
              </div>
            </Row>

            <Row
              id="set-retention"
              focus={focusId === "set-retention"}
              title={t("settings.retention")}
              tip={t("settings.retentionHint")}
            >
              <div className="flex items-center gap-3">
                <label className="flex items-center gap-2 whitespace-nowrap text-caption text-muted">
                  {t("settings.retentionDays")}
                  <div className="w-[72px]">
                    <input
                      type="number"
                      min={0}
                      max={3650}
                      value={settings.retentionDays}
                      onChange={(event) => patch({ retentionDays: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })}
                      className={FIELD + " font-mono tabular-nums"}
                    />
                  </div>
                  <span>{t("settings.unitDays")}</span>
                </label>
                <label className="flex items-center gap-2 whitespace-nowrap text-caption text-muted">
                  {t("settings.retentionGb")}
                  <div className="w-[72px]">
                    <input
                      type="number"
                      min={0}
                      max={100000}
                      value={settings.maxTotalGb}
                      onChange={(event) => patch({ maxTotalGb: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })}
                      className={FIELD + " font-mono tabular-nums"}
                    />
                  </div>
                  <span>{t("settings.unitGb")}</span>
                </label>
              </div>
            </Row>

            <Row
              id="set-trash"
              focus={focusId === "set-trash"}
              title={t("settings.trashTitle")}
              tip={trashTip}
            >
              <Button
                size="sm"
                variant="secondary"
                onClick={() => {
                  void trashOpen().catch((err) => notify.error(err));
                }}
              >
                {t("settings.trashOpen")}
              </Button>
            </Row>
            {trash && !trash.canRestore ? (
              <InlineAlert tone="warning" className="mx-5 my-2.5">
                {t("settings.trashRestoreNo")}
              </InlineAlert>
            ) : null}
          </Section>

          <Section title={t("settings.sectionNaming")}>
            <Row
              id="set-filename-template"
              focus={focusId === "set-filename-template"}
              title={t("settings.filenameTemplate")}
              tip={filenameTip}
            >
              <div className="w-[480px]">
                <input
                  value={settings.mediaFilenameTemplate}
                  onChange={(event) => patch({ mediaFilenameTemplate: event.target.value })}
                  className={FIELD + " font-mono"}
                  spellCheck={false}
                />
              </div>
            </Row>
            {preview && settings.mediaFilenameTemplate.trim() ? (
              preview.valid ? (
                <StatusStrip>
                  <p className="flex items-baseline gap-2 break-all">
                    <span className="shrink-0 text-meta text-faint">{t("settings.filenamePreviewLabel")}</span>
                    <span className="font-mono text-meta text-muted">{preview.path}</span>
                  </p>
                </StatusStrip>
              ) : (
                <InlineAlert tone="error" className="mx-5 my-2.5">
                  {sanitizeDisplayText(preview.error ?? "")}
                </InlineAlert>
              )
            ) : null}
            <Row
              id="set-strip-emoji"
              focus={focusId === "set-strip-emoji"}
              title={t("settings.stripEmoji")}
              tip={t("settings.stripEmojiHint")}
            >
              <Switch
                checked={settings.mediaStripEmoji}
                onChange={(next) => patch({ mediaStripEmoji: next })}
                label={t("settings.stripEmoji")}
              />
            </Row>
            <Row
              id="set-group-dirs"
              focus={focusId === "set-group-dirs"}
              title={t("settings.groupDirs")}
              tip={t("settings.groupDirsHint")}
            >
              <Switch
                checked={settings.mediaGroupDirs}
                onChange={(next) => patch({ mediaGroupDirs: next })}
                label={t("settings.groupDirs")}
              />
            </Row>
          </Section>

          <Section title={t("settings.sectionLogs")}>
            <Row
              id="set-log-dir"
              focus={focusId === "set-log-dir"}
              title={t("settings.logDir")}
              tip={t("settings.logDirHint")}
            >
              <div className="flex w-[540px] min-w-0 items-center gap-1.5">
                <input
                  value={settings.logDir}
                  onChange={(event) => patch({ logDir: event.target.value })}
                  placeholder={logStatus?.defaultDir ?? ""}
                  className={FIELD + " min-w-0 font-mono"}
                  spellCheck={false}
                />
                <Button size="sm" variant="secondary" disabled={pickerBusy} onClick={() => void chooseFolder("logDir")}>
                  {t("settings.choose")}
                </Button>
                <Button size="sm" variant="ghost" onClick={() => void openLogs()} title={t("settings.logOpen")}>
                  {t("settings.logOpenShort")}
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => patch({ logDir: "" })}
                  disabled={!settings.logDir}
                  title={t("settings.logReset")}
                >
                  {t("settings.resetShort")}
                </Button>
              </div>
            </Row>
            {logStatus ? (
              <>
                <StatusStrip>
                  <p className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-meta text-faint">
                    <span>
                      {t("settings.logFiles", {
                        n: logStatus.fileCount,
                        size: formatBytes(logStatus.totalBytes),
                      })}
                    </span>
                    {logCurrentName ? <span className="font-mono text-muted">{logCurrentName}</span> : null}
                  </p>
                </StatusStrip>
                {logStatus.dropped > 0 || logStatus.fallback || logStatus.lastError ? (
                  <InlineAlert tone="error" className="mx-5 my-2.5">
                    {logStatus.dropped > 0 ? <p>{t("settings.logDropped", { n: logStatus.dropped })}</p> : null}
                    {logStatus.fallback ? (
                      <p className="break-words wrap-anywhere">{t("settings.logFallback", { detail: sanitizeDisplayText(logStatus.fallback) })}</p>
                    ) : null}
                    {logStatus.lastError ? (
                      <p className="break-words wrap-anywhere">{t("settings.logError", { detail: sanitizeDisplayText(logStatus.lastError) })}</p>
                    ) : null}
                  </InlineAlert>
                ) : null}
              </>
            ) : (
              <StatusStrip>
                <p className="text-meta text-faint">{t("settings.logUnavailable")}</p>
              </StatusStrip>
            )}
            <Row
              id="set-log-retention"
              focus={focusId === "set-log-retention"}
              title={t("settings.logRetention")}
              tip={t("settings.logRetentionHint")}
            >
              <label className="flex items-center gap-2 whitespace-nowrap text-caption text-muted">
                {t("settings.retentionDays")}
                <div className="w-[72px]">
                  <input
                    type="number"
                    min={0}
                    max={3650}
                    value={settings.logRetentionDays}
                    onChange={(event) => patch({ logRetentionDays: unsignedSetting(event.currentTarget.value, Number(event.currentTarget.max)) })}
                    className={FIELD + " font-mono tabular-nums"}
                  />
                </div>
                <span>{t("settings.unitDays")}</span>
              </label>
            </Row>
          </Section>

          <Section title={t("settings.sectionTools")}>
            <Row
              id="set-ffmpeg-path"
              focus={focusId === "set-ffmpeg-path"}
              title={t("settings.ffmpegPath")}
              tip={t("settings.ffmpegPathHint")}
            >
              <div className="flex w-[480px] items-center gap-1.5">
                <input
                  value={settings.ffmpegPath}
                  onChange={(event) => patch({ ffmpegPath: event.target.value })}
                  placeholder={t("settings.ffmpegAuto")}
                  className={FIELD + " font-mono"}
                  spellCheck={false}
                />
                <Button size="sm" variant="secondary" disabled={pickerBusy} onClick={() => void chooseFfmpeg()}>
                  {t("settings.ffmpegChoose")}
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => patch({ ffmpegPath: "" })}
                  disabled={!settings.ffmpegPath}
                  title={t("settings.ffmpegReset")}
                >
                  {t("settings.resetShort")}
                </Button>
              </div>
            </Row>
            {ffmpeg ? (
              <>
                <StatusStrip>
                  {ffmpeg.path ? (
                    <p className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-meta">
                      <span className="break-all font-mono text-muted">{ffmpeg.path}</span>
                      {ffmpegShortVer ? <span className="font-mono text-faint">{ffmpegShortVer}</span> : null}
                      {ffmpegSourceLabel ? <span className="text-faint">{ffmpegSourceLabel}</span> : null}
                    </p>
                  ) : null}
                  {ffmpeg.ass ? <p className="text-muted">{t("settings.ffmpegAssReady")}</p> : null}
                </StatusStrip>
                {!ffmpeg.path || (ffmpeg.configured && ffmpeg.source !== "manual") || !ffmpeg.ass ? (
                  <InlineAlert
                    tone={!ffmpeg.path ? "error" : "warning"}
                    className="mx-5 my-2.5"
                  >
                    {!ffmpeg.path ? <p>{t("settings.ffmpegMissing")}</p> : null}
                    {ffmpeg.configured && ffmpeg.source !== "manual" ? (
                      <p className="break-all">{t("settings.ffmpegFallback", { path: ffmpeg.configured })}</p>
                    ) : null}
                    {ffmpeg.path && !ffmpeg.ass ? <p>{t("settings.ffmpegAssMissing")}</p> : null}
                  </InlineAlert>
                ) : null}
              </>
            ) : (
              <StatusStrip>
                <p className="text-meta text-faint">{t("settings.ffmpegUnavailable")}</p>
              </StatusStrip>
            )}
          </Section>
        </div>
      );
    }

    if (page === "notify") {
      return (
        <Section title={t("settings.sectionEvents")}>
          <Row
            id="set-notify-record"
            focus={focusId === "set-notify-record"}
            title={t("settings.notifyRecord")}
            tip={t("settings.notifyRecordHint")}
          >
            <Switch
              checked={settings.notifyEnabled}
              onChange={(next) => patch({ notifyEnabled: next })}
              label={t("settings.notifyRecord")}
            />
          </Row>
          <Row
            id="set-notify-error"
            focus={focusId === "set-notify-error"}
            title={t("settings.notifyError")}
            tip={t("settings.notifyErrorHint")}
          >
            <Switch
              checked={settings.notifyError}
              onChange={(next) => patch({ notifyError: next })}
              label={t("settings.notifyError")}
            />
          </Row>
          <Row
            id="set-notify-auth"
            focus={focusId === "set-notify-auth"}
            title={t("settings.notifyAuth")}
            tip={t("settings.notifyAuthHint")}
          >
            <Switch
              checked={settings.notifyAuth}
              onChange={(next) => patch({ notifyAuth: next })}
              label={t("settings.notifyAuth")}
            />
          </Row>
        </Section>
      );
    }

    if (page === "proxy") {
      return (
        <ProxySection
          draft={{
            enabled: settings.proxyEnabled ?? false,
            url: settings.proxyUrl ?? "",
            platforms: settings.proxyPlatforms ?? [],
          }}
          dirty={proxyDirty}
          runtime={runtime}
          conflict={proxyConflict}
          focusId={focusId}
          onReloadSaved={reloadSavedBaseline}
          onChange={patch}
        />
      );
    }

    if (page === "appearance") {
      return (
        <Section title={t("settings.sectionInterface")}>
          <Row
            id="set-theme"
            focus={focusId === "set-theme"}
            title={t("settings.theme")}
            tip={t("settings.themeHint")}
          >
            <Segmented
              items={[
                { key: "light", label: t("settings.themeLight") },
                { key: "dark", label: t("settings.themeDark") },
                { key: "system", label: t("settings.themeSystem") },
              ]}
              value={(settings.theme as "light" | "dark" | "system") ?? "light"}
              onChange={(next) => patch({ theme: next })}
            />
          </Row>
          <Row
            id="set-language"
            focus={focusId === "set-language"}
            title={t("settings.language")}
            tip={t("settings.languageHint")}
          >
            <Segmented
              items={[
                { key: "system", label: t("settings.languageSystem") },
                { key: "zh-CN", label: "中文" },
                { key: "en-US", label: "English" },
              ]}
              value={settings.language}
              onChange={(next) => patch({ language: next })}
            />
          </Row>
        </Section>
      );
    }

    if (page === "system") {
      const closeIsQuit = settings.closeAction === "quit";
      const closeTip = t(
        closeIsQuit
          ? isMac
            ? "settings.closeQuitHintMac"
            : "settings.closeQuitHintWin"
          : isMac
            ? "settings.trayHintMac"
            : "settings.trayHint",
      );
      return (
        <div className="space-y-6">
          <Section title={t("settings.sectionClose")}>
            <Row
              id="set-close-action"
              focus={focusId === "set-close-action"}
              title={t("settings.closeAction")}
              tip={closeTip}
            >
              <Segmented
                items={[
                  {
                    key: "tray",
                    label: t(isMac ? "settings.closeBackgroundMac" : "settings.closeTray"),
                  },
                  { key: "quit", label: t("settings.closeQuit") },
                ]}
                value={closeIsQuit ? "quit" : "tray"}
                onChange={(next) => saveImmediate("closeAction", next)}
              />
            </Row>
          </Section>

          <Section title={t("settings.sectionPower")}>
            <Row
              id="set-prevent-sleep"
              focus={focusId === "set-prevent-sleep"}
              title={t("settings.preventSleep")}
              tip={t("settings.preventSleepHint")}
            >
              <Switch
                checked={settings.preventSleep}
                onChange={(next) => saveImmediate("preventSleep", next)}
                label={t("settings.preventSleep")}
              />
            </Row>
          </Section>

          {isMac ? (
            <Section title={t("settings.sectionMaintenance")}>
              <Row
                id="set-uninstall-mac"
                focus={focusId === "set-uninstall-mac"}
                title={t("settings.uninstallRowTitle")}
                tip={t("settings.uninstallRowHint")}
              >
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => setUninstallOpen(true)}
                >
                  {t("settings.uninstallEntryButton")}
                </Button>
              </Row>
            </Section>
          ) : null}
        </div>
      );
    }

    return (
      <AboutSection
        info={info}
        ffmpeg={ffmpeg}
        highlighted={focusId === "set-about"}
      />
    );
  };

  return (
    <div className="relative flex min-h-0 flex-1 bg-canvas text-ink">
      <aside className="flex w-[220px] shrink-0 flex-col border-r border-line/80 bg-canvas">
        <div className="shrink-0 px-3 pb-2 pt-4">
          <SearchField
            label={t("settings.searchSettings")}
            hideLabel
            value={query}
            onValueChange={setQuery}
            onKeyDown={(event) => {
              if (event.key === "Escape" && query) {
                event.stopPropagation();
                setQuery("");
              }
            }}
            placeholder={t("settings.searchSettings")}
            spellCheck={false}
            clearLabel={t("settings.searchClear")}
          />
        </div>

        <LayoutGroup id="settings-nav">
          <nav aria-label={t("settings.title")} className="min-h-0 flex-1 overflow-auto px-3 pb-4">
            {NAV_GROUPS.map((group) => {
              const pages = PAGES.filter((one) => one.group === group.key);
              if (pages.length === 0) return null;
              return (
                <div key={group.key} className="pt-4 first:pt-2.5">
                  <p className={GROUP + " px-2.5 pb-1.5"}>{t(group.labelKey)}</p>
                  <div className="space-y-0.5">
                    {pages.map((one) => {
                      const active = one.key === page && !query.trim();
                      return (
                        <button
                          key={one.key}
                          type="button"
                          onClick={() => {
                            setPage(one.key);
                            setQuery("");
                          }}
                          aria-current={active ? "page" : undefined}
                          className={cx(
                            "focus-ring relative flex h-8 w-full items-center gap-2.5 rounded-ctl px-2.5 text-left text-body transition-colors",
                            active ? "font-medium text-ink" : "text-muted hover:text-ink",
                          )}
                        >
                          {active ? (
                            <motion.span
                              layoutId="settings-nav-active"
                              className="absolute inset-0 rounded-card border border-line bg-surface shadow-[var(--shadow-panel-soft)]"
                              transition={
                                reduceMotion
                                  ? { duration: 0 }
                                  : { type: "spring", stiffness: 520, damping: 42 }
                              }
                            />
                          ) : null}
                          <PageIcon page={one.key} size={14} className="relative z-10 h-4 w-4" />
                          <span className="relative z-10 truncate">{t(one.labelKey)}</span>
                        </button>
                      );
                    })}
                  </div>
                </div>
              );
            })}
          </nav>
        </LayoutGroup>

      </aside>

      <section className="flex min-w-0 flex-1 flex-col bg-surface">
        <div className="min-h-0 flex-1 overflow-auto px-8 py-6">
          <div className={cx("mx-auto w-full max-w-[780px]", dirty ? "pb-24" : "pb-6")}>
            <div className="space-y-7">{renderBody()}</div>
          </div>
        </div>
      </section>

      {/* 有未保存修改时，保存/撤销浮在内容之上，不占布局；离开设置时同一套保存函数由 App 调用。 */}
      <AnimatePresence>
        {dirty ? (
          <motion.div
            key="settings-save-dock"
            initial={reduceMotion ? false : { opacity: 0, y: 8 }}
            animate={{ opacity: 1, y: 0 }}
            exit={reduceMotion ? { opacity: 0 } : { opacity: 0, y: 8 }}
            transition={reduceMotion ? { duration: 0 } : { type: "spring", stiffness: 480, damping: 38 }}
            className="pointer-events-none absolute inset-x-0 bottom-5 z-40 flex justify-center px-5"
          >
            <div className="pointer-events-auto max-w-[calc(100vw-40px)]">
              <ButtonGroup
                items={saveItems}
                label={t("settings.pendingChanges")}
                size="sm"
                disabled={saving}
                className="shadow-[var(--shadow-floating)]"
              />
            </div>
          </motion.div>
        ) : null}
      </AnimatePresence>

      {isMac ? (
        <UninstallAssistantDialog
          open={uninstallOpen}
          onOpenChange={setUninstallOpen}
        />
      ) : null}
    </div>
  );
}
