/** 当前 WebView 原生 HLS 能否播放 HEVC（无 MSE 的 WKWebView 环境）。 */
function nativeHlsHevcSupported(): boolean {
  if (typeof document === "undefined" || typeof document.createElement !== "function") {
    return false;
  }
  try {
    const video = document.createElement("video");
    if (!video || typeof video.canPlayType !== "function") return false;
    const hls = video.canPlayType("application/vnd.apple.mpegurl");
    if (!hls) return false;
    const hevc = video.canPlayType('video/mp4; codecs="hvc1.1.6.L123.B0"') ||
      video.canPlayType('video/mp4; codecs="hev1.1.6.L123.B0"');
    return Boolean(hevc);
  } catch {
    return false;
  }
}

/** 当前 WebView 是否能通过 MSE 播放该视频编码；未知编码按兼容处理。 */
export function videoCodecSupported(codec: string | null | undefined): boolean {
  if (!codec || codec === "h264" || codec === "unknown") return true;
  const types =
    codec === "h265"
      ? ['video/mp4; codecs="hvc1.1.6.L123.B0"', 'video/mp4; codecs="hev1.1.6.L123.B0"']
      : codec === "av1"
        ? ['video/mp4; codecs="av01.0.05M.08"']
        : null;
  if (types === null) return true;
  const mse = typeof MediaSource !== "undefined" ? MediaSource : null;
  if (!mse || typeof mse.isTypeSupported !== "function") {
    // 部分仅支持原生 HLS 的 WKWebView 没有 MSE：HEVC 仍可能由原生 HLS 播放。
    return codec === "h265" ? nativeHlsHevcSupported() : false;
  }
  try {
    const isSupported = mse.isTypeSupported.bind(mse);
    return types.some((type) => isSupported(type));
  } catch {
    return codec === "h265" ? nativeHlsHevcSupported() : false;
  }
}

/** 录制链路（ffmpeg 分片 + 后处理）目前只支持 H.264/H.265；AV1 取流会生成空文件。 */
export function recordingCodecSupported(codec: string | null | undefined): boolean {
  return codec !== "av1";
}

export function codecLabel(codec: string | null | undefined): string {
  if (codec === "h265") return "HEVC";
  if (codec === "av1") return "AV1";
  if (codec === "h264") return "H.264";
  return codec ? codec.toUpperCase() : "";
}

/** 录制菜单与实际编码展示使用 H.264 / H.265 的直白写法。 */
export function recordingCodecLabel(codec: string | null | undefined): string {
  if (codec === "h264") return "H.264";
  if (codec === "h265") return "H.265";
  if (codec === "av1") return "AV1";
  return codec ? codec.toUpperCase() : "";
}

/** 源流格式短码（与成片扩展名无关）。 */
export function sourceFormatLabel(format: string | null | undefined): string {
  if (format === "flv") return "FLV";
  if (format === "hls") return "HLS";
  if (format === "ts") return "TS";
  if (format === "dash") return "DASH";
  if (format === "audio") return "AUDIO";
  return format ? format.toUpperCase() : "";
}
