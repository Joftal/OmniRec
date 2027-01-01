import { describeError, sanitizeDisplayText, type ErrorTranslator } from "../../lib/describeError.ts";

export type PlaybackMode = "live" | "replay";

export interface PlaybackErrorDisplay {
  summary: string;
  hint: string;
  fullText: string;
  diagnostic: string | null;
}

type PlaybackErrorKind =
  | "stalled"
  | "timeout"
  | "manifest"
  | "segment"
  | "decode"
  | "unsupported"
  | "network"
  | "buffer"
  | "aborted"
  | "generic";

function classifyPlaybackError(raw: string): PlaybackErrorKind {
  const lower = raw.trim().toLowerCase();
  if (!lower) return "generic";
  if (lower === "stalled" || lower === "bufferstallederror" || lower === "buffernudgeonstall") {
    return "stalled";
  }
  if (lower.includes("timeout") || lower.includes("timed out")) {
    return "timeout";
  }
  if (lower.includes("manifestload") || lower.includes("manifestparsing") || lower.includes("levelload")) {
    return "manifest";
  }
  if (lower.includes("fragload") || lower.includes("fragparsing")) {
    return "segment";
  }
  if (lower === "mediaerror:3" || lower === "videodecodeerror") {
    return "decode";
  }
  if (lower === "mediaerror:4" || lower === "bufferaddcodecerror") {
    return "unsupported";
  }
  if (lower === "mediaerror:2") {
    return "network";
  }
  if (lower === "mediaerror:1") {
    return "aborted";
  }
  if (lower.includes("bufferappend") || lower.includes("bufferfull")) {
    return "buffer";
  }
  return "generic";
}

const SUMMARY_KEYS: Record<PlaybackErrorKind, { live: string; replay: string }> = {
  stalled: { live: "watch.playbackError.liveStalled", replay: "watch.playbackError.replayStalled" },
  timeout: { live: "watch.playbackError.liveTimeout", replay: "watch.playbackError.replayTimeout" },
  manifest: { live: "watch.playbackError.liveManifest", replay: "watch.playbackError.replayManifest" },
  segment: { live: "watch.playbackError.liveSegment", replay: "watch.playbackError.replaySegment" },
  decode: { live: "watch.playbackError.decode", replay: "watch.playbackError.decode" },
  unsupported: { live: "watch.playbackError.unsupported", replay: "watch.playbackError.unsupported" },
  network: { live: "watch.playbackError.liveNetwork", replay: "watch.playbackError.replayNetwork" },
  buffer: { live: "watch.playbackError.buffer", replay: "watch.playbackError.buffer" },
  aborted: { live: "watch.playbackError.aborted", replay: "watch.playbackError.aborted" },
  generic: { live: "watch.playbackError.liveGeneric", replay: "watch.playbackError.replayGeneric" },
};

const HINT_KEYS: Record<PlaybackErrorKind, { live: string; replay: string }> = {
  stalled: { live: "watch.playbackError.liveHintReconnect", replay: "watch.playbackError.replayHintReopen" },
  timeout: { live: "watch.playbackError.liveHintNetwork", replay: "watch.playbackError.replayHintFile" },
  manifest: { live: "watch.playbackError.liveHintNetwork", replay: "watch.playbackError.replayHintFile" },
  segment: { live: "watch.playbackError.liveHintNetwork", replay: "watch.playbackError.replayHintFile" },
  decode: { live: "watch.playbackError.liveHintQuality", replay: "watch.playbackError.replayHintVariant" },
  unsupported: { live: "watch.playbackError.liveHintQuality", replay: "watch.playbackError.replayHintVariant" },
  network: { live: "watch.playbackError.liveHintNetwork", replay: "watch.playbackError.replayHintFile" },
  buffer: { live: "watch.playbackError.liveHintReconnect", replay: "watch.playbackError.replayHintReopen" },
  aborted: { live: "watch.playbackError.liveHintReconnect", replay: "watch.playbackError.replayHintReopen" },
  generic: { live: "watch.playbackError.liveHintReconnect", replay: "watch.playbackError.replayHintReopen" },
};

/** 观看槽位与通知共用后台错误。解码终态没有自动重连，平台错误通常已包含处理建议。 */
export function formatViewFailure(
  code: string | null | undefined,
  detail: string | null | undefined,
  t: ErrorTranslator,
) {
  const message = detail?.trim() ?? "";
  const playback = (kind: PlaybackErrorKind) => ({
    summary: t(SUMMARY_KEYS[kind].live),
    hint: t(HINT_KEYS[kind].live),
  });
  switch (code) {
    case "unsupported_codec": return playback("unsupported");
    case "decode_failed": return playback("decode");
    case "media_network":
    case "stream_interrupted": return playback("network");
    case "media_transfer_timeout":
    case "media_timeout": return playback("timeout");
    case "media_start_failed":
    case "ffmpeg_failed": {
      // 取流进程等待首片超时与平台请求超时、进程提前退出是不同的失败。
      const reason = message.replace(/^FFmpeg failed:\s*/, "");
      if (reason.startsWith("起播超时")) return playback("timeout");
      // view.rs 的 early_exit_message 在进程日志中保留退出码。界面按当前语言解释。
      if (/^拉流进程异常退出（(?:退出码 -?\d+|被信号终止)）$/.test(reason)) {
        return { summary: t("watch.playbackError.liveEarlyExit"), hint: t("watch.playbackError.liveHintReconnect") };
      }
      if (reason === "直播流在开始播放前已结束" || reason === "The live stream ended before playback started.") {
        return { summary: t("watch.playbackError.liveEndedBeforeStart"), hint: t("watch.playbackError.liveHintReconnect") };
      }
      break;
    }
  }
  if (!message && !code?.startsWith("soop_") && code !== "network" && code !== "ffmpeg_missing") return null;
  const summary = describeError({ code, message }, { t });
  return { summary, hint: null };
}

/**
 * 将 Player.onFatal 发出的底层错误码（stalled / mediaError:3 / manifestLoadTimeOut 等）
 * 转成普通用户可读的双语原因与真实下一步；直播与本地回放严格区分建议。
 */
export function formatPlaybackError(
  rawDetail: string | null | undefined,
  mode: PlaybackMode,
  translate: (key: string) => string,
  lang?: string | null,
): PlaybackErrorDisplay {
  const safe = typeof rawDetail === "string" ? sanitizeDisplayText(rawDetail).trim() : "";
  const kind = classifyPlaybackError(safe);
  const summary = translate(SUMMARY_KEYS[kind][mode]);
  const hint = translate(HINT_KEYS[kind][mode]);
  const english = (lang ?? "").trim().toLowerCase().startsWith("en");
  const sep = /[。！？.!?]$/.test(summary) ? (english ? " " : "") : english ? ". " : "。";
  return {
    summary,
    hint,
    fullText: `${summary}${sep}${hint}`,
    diagnostic: safe || null,
  };
}
