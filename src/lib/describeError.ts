export type ErrorTranslator = (key: string, params?: Record<string, string>) => string;

let registeredTranslator: ErrorTranslator | null = null;

/** 由 i18n 模块在初始化时注册，使 describeError 保持无浏览器全局依赖、可在 Node 单测直接导入。 */
export function registerErrorTranslator(translator: ErrorTranslator): void {
  registeredTranslator = translator;
}

const FALLBACK_COPY: Record<"zh-CN" | "en-US", Record<string, string>> = {
  "zh-CN": {
    "error.ffmpegMissing": "未找到 FFmpeg，录制、转封装、烧录及不兼容流的观看回退都会受影响。请先在系统安装 FFmpeg，或在设置 → 存储中指定路径。",
    "error.ffmpegFailed": "FFmpeg 执行失败：{{detail}}",
    "error.ffmpegFailedNoDetail": "FFmpeg 执行失败，未返回具体原因。请查看详情或日志。",
    "error.permissionDenied": "没有访问权限，请检查文件或目录权限后重试。",
    "error.diskFull": "磁盘空间不足，请先清理空间后重试。",
    "error.readOnlyFs": "目标位置为只读，无法写入。请检查磁盘挂载或更换目录。",
    "error.notFound": "找不到指定的文件或目录，请确认路径仍存在。",
    "error.brokenPipe": "连接或数据管道提前断开，请重试。",
    "error.fileBusy": "文件正被其他程序占用，请关闭占用程序后重试。",
    "error.ioDevice": "读写设备或文件时出错，请检查磁盘状态或稍后重试。",
    "error.publishedBurnUnregistered": "烧录成品已保存，但尚未加入媒体库。请重试烧录或重启应用。文件位置：{{path}}",
    "error.publishedPostUnregistered": "后处理成品已保存，但尚未加入媒体库。请重试后处理或重启应用。文件位置：{{path}}",
    "error.publishedMergeUnregistered": "合并成品已保存，但尚未加入媒体库。请重新合并同一组片段再试。文件位置：{{path}}",
    "error.publishedBurnUnregisteredNoPath": "烧录成品已保存，但尚未加入媒体库。请重试烧录或重启应用。",
    "error.publishedPostUnregisteredNoPath": "后处理成品已保存，但尚未加入媒体库。请重试后处理或重启应用。",
    "error.publishedMergeUnregisteredNoPath": "合并成品已保存，但尚未加入媒体库。请重新合并同一组片段再试。",
    "error.publishedUnregistered": "成品已保存，但尚未加入媒体库。请重启应用再试，或检查媒体库。",
    "error.loginExpiredQr": "{{platform}}登录已过期，请前往设置 → 账号重新扫码或更新 Cookie。",
    "error.loginExpiredCookie": "{{platform}}登录已过期，请前往设置 → 账号更新 Cookie。",
    "error.loginExpiredGeneric": "登录已过期，请前往设置 → 账号重新登录或更新凭据。",
    "error.networkRetry": "网络请求失败，请检查网络后重试。",
    "error.networkTimeout": "请求超时，请检查网络后重试。",
    "error.networkHttp": "请求失败（HTTP {{status}}），请稍后重试。",
    "error.parseFailed": "平台返回的数据格式异常，请稍后重试。",
    "error.responseTooLarge": "平台返回的数据过大，请稍后重试。",
    "error.streamNotReady": "平台暂未提供可用直播流，请稍后重试。",
    "error.dbLocked": "数据库暂时被占用，请稍后重试；若持续出现请重启应用。",
    "error.io": "文件读写失败：{{detail}}",
    "error.pathInvalid": "路径不可访问：{{detail}}",
    "error.db": "数据库读写失败：{{detail}}",
    "error.dbWithAction": "数据库读写失败，请稍后重试或重启应用（{{detail}}）。",
    "error.internal": "内部错误：{{detail}}",
    "error.internalWithAction": "应用内部出错，请重试；若持续出现请重启应用或查看日志（{{detail}}）。",
  },
  "en-US": {
    "error.ffmpegMissing": "FFmpeg was not found; recording, remuxing, burn-in, and watch fallback for incompatible streams are affected. Install FFmpeg on your system, or set its path in Settings → Storage.",
    "error.ffmpegFailed": "FFmpeg failed: {{detail}}",
    "error.ffmpegFailedNoDetail": "FFmpeg failed without a specific reason. Check Details or logs.",
    "error.permissionDenied": "Permission denied. Check file or folder permissions and try again.",
    "error.diskFull": "Not enough disk space. Free up space and try again.",
    "error.readOnlyFs": "The target location is read-only. Check the drive mount or choose another folder.",
    "error.notFound": "The specified file or folder was not found. Confirm the path still exists.",
    "error.brokenPipe": "The connection or data pipe closed early. Try again.",
    "error.fileBusy": "The file is in use by another program. Close it and try again.",
    "error.ioDevice": "A device or file I/O error occurred. Check the drive status or try again later.",
    "error.publishedBurnUnregistered": "Burn-in file was saved, but is not in the media library yet. Retry burn or restart the app. File location: {{path}}",
    "error.publishedPostUnregistered": "Post-processed file was saved, but is not in the media library yet. Retry post-processing or restart the app. File location: {{path}}",
    "error.publishedMergeUnregistered": "Merged file was saved, but is not in the media library yet. Merge the same segments again to retry. File location: {{path}}",
    "error.publishedBurnUnregisteredNoPath": "Burn-in file was saved, but is not in the media library yet. Retry burn or restart the app.",
    "error.publishedPostUnregisteredNoPath": "Post-processed file was saved, but is not in the media library yet. Retry post-processing or restart the app.",
    "error.publishedMergeUnregisteredNoPath": "Merged file was saved, but is not in the media library yet. Merge the same segments again to retry.",
    "error.publishedUnregistered": "Output file was saved, but is not in the media library yet. Restart the app to try again, or check the library.",
    "error.loginExpiredQr": "{{platform}} login expired. Open Settings → Account to scan again or update the cookie.",
    "error.loginExpiredCookie": "{{platform}} login expired. Open Settings → Account to update the cookie.",
    "error.loginExpiredGeneric": "Login expired. Open Settings → Account to sign in again or update your credential.",
    "error.networkRetry": "Network request failed. Check your network and try again.",
    "error.networkTimeout": "The request timed out. Check your network and try again.",
    "error.networkHttp": "Request failed (HTTP {{status}}). Try again later.",
    "error.parseFailed": "The platform returned unexpected data. Try again later.",
    "error.responseTooLarge": "The platform response was too large. Try again later.",
    "error.streamNotReady": "No live stream is available from the platform yet. Please try again later.",
    "error.dbLocked": "The database is temporarily busy. Try again shortly, or restart the app if this persists.",
    "error.io": "File I/O error: {{detail}}",
    "error.pathInvalid": "Path is not accessible: {{detail}}",
    "error.db": "Database error: {{detail}}",
    "error.dbWithAction": "Database error. Try again shortly or restart the app ({{detail}}).",
    "error.internal": "Internal error: {{detail}}",
    "error.internalWithAction": "Internal error. Try again, or restart the app and check logs if this persists ({{detail}}).",
  },
};

const HEADER_SECRET_RE =
  /(^|[\s"'(\[,;])((?:proxy-authorization|authorization|set-cookie|cookie)[ \t]*:[ \t]*)([^\r\n]+)/gi;

const URL_RE = /\b(?:https?|rtmps?|wss?):\/\/[^\s"'<>()[\]{}，。；、）]+/gi;

const SENSITIVE_KV_NAMES = [
  "proxy-authorization",
  "authorization",
  "set-cookie",
  "access_token",
  "refresh_token",
  "qrcode_key",
  "session_id",
  "sessionid",
  "signature",
  "sessdata",
  "bili_jct",
  "auth_key",
  "wssecret",
  "password",
  "passwd",
  "secret",
  "ticket",
  "cookie",
  "token",
  "sign",
  "auth",
  "sig",
].join("|");

const SENSITIVE_KV_RE = new RegExp(
  `(^|[^A-Za-z0-9_-])((?:${SENSITIVE_KV_NAMES})[ \\t]*=[ \\t]*)(?:"[^"]*"|'[^']*'|[^\\s&;,)"'<>\\]，。；、）]+)`,
  "gi",
);

const BEARER_SECRET_RE = /(\bbearer[ \t]+)[^\s"',;)\]]+/gi;

const SENSITIVE_QUERY_KEY_SET = new Set([
  "access_token",
  "refresh_token",
  "qrcode_key",
  "session_id",
  "sessionid",
  "signature",
  "sessdata",
  "bili_jct",
  "auth_key",
  "wssecret",
  "ws_secret",
  "wstime",
  "ws_time",
  "password",
  "passwd",
  "secret",
  "ticket",
  "cookie",
  "token",
  "sign",
  "auth",
  "sig",
  "key",
  "expires",
  "expire",
  "x-amz-signature",
  "x-amz-security-token",
  "x-amz-credential",
]);

const STACK_LINE_RE = /^[ \t]*(?:at[ \t]+(?:async[ \t]+)?(?:\S+[ \t]+\(|[^\s(]+:\d+:\d+|native\b)|stack backtrace:|note:[ \t]+run with `RUST_BACKTRACE=)/i;

function redactUrlSecrets(rawUrl: string): string {
  const schemeEnd = rawUrl.indexOf("://");
  if (schemeEnd < 0) return rawUrl;
  const afterScheme = rawUrl.slice(schemeEnd + 3);
  const pathStart = afterScheme.search(/[/?#]/);
  const authority = pathStart >= 0 ? afterScheme.slice(0, pathStart) : afterScheme;
  const rest = pathStart >= 0 ? afterScheme.slice(pathStart) : "";
  const atIndex = authority.lastIndexOf("@");
  const safeAuthority = atIndex >= 0 ? `***@${authority.slice(atIndex + 1)}` : authority;
  const queryIndex = rest.indexOf("?");
  if (queryIndex < 0) return `${rawUrl.slice(0, schemeEnd + 3)}${safeAuthority}${rest}`;
  const pathPart = rest.slice(0, queryIndex);
  const afterQuery = rest.slice(queryIndex + 1);
  const hashIndex = afterQuery.indexOf("#");
  const queryPart = hashIndex >= 0 ? afterQuery.slice(0, hashIndex) : afterQuery;
  const hashPart = hashIndex >= 0 ? afterQuery.slice(hashIndex) : "";
  const safeQuery = queryPart
    .split("&")
    .map((pair) => {
      const eq = pair.indexOf("=");
      if (eq < 0) return pair;
      const key = pair.slice(0, eq);
      const normalized = key.trim().toLowerCase();
      if (
        SENSITIVE_QUERY_KEY_SET.has(normalized) ||
        /(?:token|secret|cookie|passw|signature|auth_key|session_?id)/i.test(normalized)
      ) {
        return `${key}=***`;
      }
      return pair;
    })
    .join("&");
  return `${rawUrl.slice(0, schemeEnd + 3)}${safeAuthority}${pathPart}?${safeQuery}${hashPart}`;
}

/**
 * 面向界面、title 与 aria 的脱敏纯函数：
 * - 去掉 JS/Node/Rust 堆栈行；
 * - 脱敏 Cookie/Authorization 请求头、URL userinfo 与签名参数、常见令牌键值对；
 * - 保留正常文案、错误码、文件路径和搜索关键词。
 */
export function sanitizeDisplayText(text: string): string {
  if (!text) return "";
  const rawLines = text.replace(/\r\n?/g, "\n").split("\n");
  const kept: string[] = [];
  let strippedStack = false;
  for (let index = 0; index < rawLines.length; index += 1) {
    const line = rawLines[index];
    if (index > 0 && STACK_LINE_RE.test(line)) {
      strippedStack = true;
      break;
    }
    kept.push(line);
  }
  const joined = kept.join("\n");
  const withoutStack = strippedStack ? joined.trim() : joined;
  const redactedUrls = withoutStack.replace(URL_RE, redactUrlSecrets);
  const redactedHeaders = redactedUrls.replace(
    HEADER_SECRET_RE,
    (_match, lead: string, header: string) => `${lead}${header}***`,
  );
  const redactedBearer = redactedHeaders.replace(
    BEARER_SECRET_RE,
    (_match, prefix: string) => `${prefix}***`,
  );
  return redactedBearer.replace(
    SENSITIVE_KV_RE,
    (_match, lead: string, pairPrefix: string) => `${lead}${pairPrefix}***`,
  );
}

/** 渲染错误摘要：只返回脱敏后的单行/短文本，绝不向用户展示调用堆栈。 */
export function sanitizeErrorSummary(err: unknown): string {
  if (typeof err === "string") return sanitizeDisplayText(err);
  if (err instanceof Error) {
    const msg = sanitizeDisplayText(err.message || "");
    const name = err.name && err.name !== "Error" ? err.name : "";
    if (name && msg) return `${name}: ${msg}`;
    return msg || name || "Unexpected error";
  }
  return sanitizeDisplayText(describeError(err));
}

function resolveFallbackLang(explicit?: "zh-CN" | "en-US"): "zh-CN" | "en-US" {
  if (explicit) return explicit;
  if (typeof document !== "undefined") {
    const lang = (document.documentElement?.lang ?? "").toLowerCase();
    if (lang.startsWith("en")) return "en-US";
    if (lang.startsWith("zh")) return "zh-CN";
  }
  return "zh-CN";
}

function defaultTranslate(
  key: string,
  params?: Record<string, string>,
  lng?: "zh-CN" | "en-US",
): string {
  const table = FALLBACK_COPY[resolveFallbackLang(lng)];
  let text = table[key] ?? params?.detail ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      text = text.replace(new RegExp(`\\{\\{${k}\\}\\}`, "g"), v);
    }
  }
  return text;
}

function stripPrefix(message: string, prefixes: string[]): { stripped: string; matched: boolean } {
  const trimmed = message.trim();
  const lower = trimmed.toLowerCase();
  for (const prefix of prefixes) {
    if (lower.startsWith(prefix)) {
      return { stripped: trimmed.slice(prefix.length).trim(), matched: true };
    }
  }
  return { stripped: trimmed, matched: false };
}

export type SystemIoErrorKind =
  | "disk_full"
  | "read_only"
  | "write_permission"
  | "read_permission"
  | "permission"
  | "broken_pipe"
  | "file_busy"
  | "io_device"
  | "not_found";

/**
 * 跨平台安全的常见系统/IO 错误识别：
 * - 依据明确的错误文本判断，避免 macOS/Linux 与 Windows 的 os error 编号含义冲突；
 * - 不做子串数字匹配（避免 os error 3 撞 os error 32、os error 2 撞 os error 28）。
 */
export function classifySystemIoError(message: string): SystemIoErrorKind | null {
  const lower = message.toLowerCase();
  if (
    lower.includes("磁盘空间不足") ||
    lower.includes("磁盘剩余空间不足") ||
    lower.includes("no space left") ||
    lower.includes("enospc") ||
    lower.includes("disk full") ||
    lower.includes("insufficient disk space") ||
    lower.includes("not enough disk space") ||
    lower.includes("not enough free disk space")
  ) {
    return "disk_full";
  }
  if (lower.includes("read-only file system") || lower.includes("erofs")) {
    return "read_only";
  }
  if (lower.includes("没有写入权限") || lower.includes("write permission denied")) {
    return "write_permission";
  }
  if (lower.includes("没有读取权限") || lower.includes("read permission denied")) {
    return "read_permission";
  }
  if (
    lower.includes("permission denied") ||
    lower.includes("access is denied") ||
    /(?:^|[：:\s])拒绝访问[。.\s]*(?:\(os error 5\)|$)/u.test(lower) ||
    lower.includes("eacces") ||
    lower.includes("eperm")
  ) {
    return "permission";
  }
  if (lower.includes("broken pipe") || lower.includes("epipe")) {
    return "broken_pipe";
  }
  if (lower.includes("being used by another process") || lower.includes("sharing violation")) {
    return "file_busy";
  }
  if (lower.includes("input/output error")) {
    return "io_device";
  }
  if (
    lower.includes("no such file or directory") ||
    lower.includes("cannot find the path") ||
    lower.includes("cannot find the file") ||
    lower.includes("enoent")
  ) {
    return "not_found";
  }
  return null;
}

const IO_ERROR_KEY_MAP: Record<SystemIoErrorKind, string> = {
  disk_full: "error.diskFull",
  read_only: "error.readOnlyFs",
  write_permission: "error.permissionDenied",
  read_permission: "error.permissionDenied",
  permission: "error.permissionDenied",
  broken_pipe: "error.brokenPipe",
  file_busy: "error.fileBusy",
  io_device: "error.ioDevice",
  not_found: "error.notFound",
};

function looksLikeMissingFfmpeg(message: string): boolean {
  const lower = message.toLowerCase();
  // 只依据可执行程序缺失证据，不因消息含 ffmpeg + 输入输出不存在或 os error 28 误判未安装。
  return (
    lower.includes("program not found") ||
    lower.includes("ffmpeg not found") ||
    lower.includes("ffmpeg was not found") ||
    lower.includes("ffmpeg binary not found") ||
    lower.includes("executable file not found") ||
    lower.includes("未找到 ffmpeg") ||
    lower.includes("找不到 ffmpeg")
  );
}

function matchCommonIoErrorKey(message: string): string | null {
  const kind = classifySystemIoError(message);
  return kind ? IO_ERROR_KEY_MAP[kind] : null;
}

export type PublishedUnregisteredKind = "burn" | "post" | "merge" | "generic";

export interface ParsedPublishedUnregistered {
  kind: PublishedUnregisteredKind;
  path: string | null;
  detail: string | null;
}

const COMMIT_WRAPPER_PREFIXES = [
  "ffmpeg failed:",
  "产物落盘失败：",
  "产物落盘失败:",
  "failed to save the output:",
];

/**
 * 识别“成品已保存到磁盘，但数据库登记失败”的可靠后端文案（兼容中英文及多层 IPC/落盘前缀）。
 * 只在出现明确“已保存 + 登记/补登记”证据时匹配，绝不凭空推断未保存文件已保存。
 */
export function parsePublishedUnregistered(raw: string): ParsedPublishedUnregistered | null {
  let text = raw.trim();
  if (!text) return null;
  let stripped = true;
  while (stripped) {
    stripped = false;
    const lower = text.toLowerCase();
    for (const prefix of COMMIT_WRAPPER_PREFIXES) {
      if (lower.startsWith(prefix.toLowerCase())) {
        text = text.slice(prefix.length).trim();
        stripped = true;
        break;
      }
    }
  }
  const zhBurn = /^烧录成品已保存到[ \t]+(.+?)[，,]重试或重启可补登记[：:][ \t]*([\s\S]*)$/.exec(text);
  if (zhBurn) return { kind: "burn", path: zhBurn[1].trim() || null, detail: zhBurn[2].trim() || null };
  const enBurn = /^(?:The burn-in file|Burned video) was saved to[ \t]+(.+?)\.[ \t]*Retry or restart to register it[：:][ \t]*([\s\S]*)$/i.exec(text);
  if (enBurn) return { kind: "burn", path: enBurn[1].trim() || null, detail: enBurn[2].trim() || null };

  const zhPost = /^后处理成品已保存到[ \t]+(.+?)[，,]可重试登记[：:][ \t]*([\s\S]*)$/.exec(text);
  if (zhPost) return { kind: "post", path: zhPost[1].trim() || null, detail: zhPost[2].trim() || null };
  const enPost = /^The post-processing file was saved to[ \t]+(.+?)\.[ \t]*(?:Retry(?: or restart)? to register it)[：:][ \t]*([\s\S]*)$/i.exec(text);
  if (enPost) return { kind: "post", path: enPost[1].trim() || null, detail: enPost[2].trim() || null };
  const zhPostNoPath = /^成品已保存[，,]后处理登记失败[：:][ \t]*([\s\S]*)$/.exec(text);
  if (zhPostNoPath) return { kind: "post", path: null, detail: zhPostNoPath[1].trim() || null };

  const zhMerge = /^成品已保存在[ \t]+(.+?)[，,]登记失败[：:][ \t]*([\s\S]*?)(?:。重新合并同一组片段可重试登记。)?$/.exec(text);
  if (zhMerge) return { kind: "merge", path: zhMerge[1].trim() || null, detail: zhMerge[2].trim() || null };
  const enMerge = /^The output was saved to[ \t]+(.+?),[ \t]*but registration failed[：:][ \t]*([\s\S]*?)(?:\.[ \t]*Merge the same segments again to retry registration\.?)?$/i.exec(text);
  if (enMerge) return { kind: "merge", path: enMerge[1].trim() || null, detail: enMerge[2].trim() || null };

  if (text === "成品已保存，重启可补登记") {
    return { kind: "generic", path: null, detail: null };
  }
  return null;
}

const PUBLISHED_KEY_MAP: Record<PublishedUnregisteredKind, string> = {
  burn: "error.publishedBurnUnregistered",
  post: "error.publishedPostUnregistered",
  merge: "error.publishedMergeUnregistered",
  generic: "error.publishedUnregistered",
};

const PUBLISHED_NO_PATH_KEY_MAP: Record<PublishedUnregisteredKind, string> = {
  burn: "error.publishedBurnUnregisteredNoPath",
  post: "error.publishedPostUnregisteredNoPath",
  merge: "error.publishedMergeUnregisteredNoPath",
  generic: "error.publishedUnregistered",
};

function formatPublishedError(
  parsed: ParsedPublishedUnregistered,
  tr: ErrorTranslator,
): string {
  if (parsed.path && parsed.kind !== "generic") {
    return sanitizeDisplayText(tr(PUBLISHED_KEY_MAP[parsed.kind], { path: parsed.path }));
  }
  return sanitizeDisplayText(tr(PUBLISHED_NO_PATH_KEY_MAP[parsed.kind]));
}

const PLATFORM_LOGIN_EXPIRED_MAP: ReadonlyArray<{
  pattern: RegExp;
  platformKey: string | null;
  qr: boolean;
}> = [
  { pattern: /^(?:B 站|B站|Bilibili)(?:\s+(?:account\s+)?login(?:\s+has)?\s+expired|(?:账号)?(?:登录态?|登录|长期凭证)已?(?:失效|过期))(?:[，,。！.\s]*(?:请重新扫码登录|请重新登录|Scan the QR code again\.?|Sign in again\.?))*$/i, platformKey: "platformName.bilibili", qr: true },
  { pattern: /^(?:斗鱼|Douyu)(?:\s+(?:account\s+)?login(?:\s+has)?\s+expired|(?:账号)?(?:登录态?|登录|长期凭证)已?(?:失效|过期))(?:[，,。！.\s]*(?:请重新扫码登录|请重新登录|Scan the QR code again\.?|Sign in again\.?))*$/i, platformKey: "platformName.douyu", qr: true },
  { pattern: /^(?:虎牙|Huya)(?:\s+(?:account\s+)?login(?:\s+has)?\s+expired|(?:账号)?(?:登录态?|登录|长期凭证)已?(?:失效|过期))(?:[，,。！.\s]*(?:请重新扫码登录|请重新登录|Scan the QR code again\.?|Sign in again\.?))*$/i, platformKey: "platformName.huya", qr: true },
  { pattern: /^(?:抖音|Douyin)(?:\s+(?:account\s+)?login(?:\s+has)?\s+expired|(?:账号)?(?:登录态?|登录|长期凭证)已?(?:失效|过期))(?:[，,。！.\s]*(?:请重新粘贴 Cookie|请重新登录|Paste the cookie again\.?|Sign in again\.?))*$/i, platformKey: "platformName.douyin", qr: false },
  { pattern: /^(?:Your login(?: has)? expired\.?(?:\s*Sign in again\.?)?|登录(?:态)?已?(?:失效|过期)(?:[，,。！.\s]*请重新登录)?)$/i, platformKey: null, qr: false },
];

const PLATFORM_FALLBACK_NAMES: Record<string, Record<"zh-CN" | "en-US", string>> = {
  "platformName.bilibili": { "zh-CN": "B 站", "en-US": "Bilibili" },
  "platformName.douyu": { "zh-CN": "斗鱼", "en-US": "Douyu" },
  "platformName.huya": { "zh-CN": "虎牙", "en-US": "Huya" },
  "platformName.douyin": { "zh-CN": "抖音", "en-US": "Douyin" },
};

function formatPlatformLoginExpired(
  raw: string,
  tr: ErrorTranslator,
  explicitLng?: "zh-CN" | "en-US",
): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  for (const entry of PLATFORM_LOGIN_EXPIRED_MAP) {
    if (!entry.pattern.test(trimmed)) continue;
    if (!entry.platformKey) return sanitizeDisplayText(tr("error.loginExpiredGeneric"));
    const translatedPlatform = tr(entry.platformKey);
    const platform =
      translatedPlatform && translatedPlatform !== entry.platformKey
        ? translatedPlatform
        : PLATFORM_FALLBACK_NAMES[entry.platformKey][resolveFallbackLang(explicitLng)];
    return sanitizeDisplayText(
      tr(entry.qr ? "error.loginExpiredQr" : "error.loginExpiredCookie", { platform }),
    );
  }
  return null;
}

const NETWORK_ERROR_PREFIXES = ["网络请求失败：", "网络请求失败:", "network request failed:"];
const PARSE_ERROR_PREFIXES = ["响应解析失败：", "响应解析失败:", "failed to parse the response:"];
const URL_ARROW_RE = /^(?:https?|rtmps?|wss?):\/\/\S+[ \t]*→[ \t]*([\s\S]*)$/i;
const INLINE_URL_RE = /\b(?:https?|rtmps?|wss?):\/\/\S+/gi;
const PRESERVED_CONFIG_RE =
  /cookie\s*头无效|代理端点缺失|代理地址无法用于|构建路由\s*http\s*客户端失败|请求地址不能包含凭据/i;
const TECHNICAL_NETWORK_STAGE_RE =
  /^(?:连接失败|读取响应体失败|重定向失败|请求失败|重定向次数超过上限|跳转地址无效|不支持的请求地址|请求重试状态丢失|跳转需要重放请求体|拒绝跳转)/;
const TECHNICAL_NETWORK_DETAIL_RE =
  /error sending request|connection reset|connection refused|dns error|failed to lookup|unexpected eof|broken pipe|channel closed|builder error|error decoding response body|\btls\b|\bssl\b|handshake/i;
const TIMEOUT_DETAIL_RE =
  /^(?:请求超时)|(?:operation timed out|\btimed out\b|\btimeout\b)/i;
const HTTP_STATUS_DETAIL_RE = /^HTTP\s+(\d{3})\b/i;
const SERDE_PARSE_DETAIL_RE =
  /(?:at line \d+ column \d+|eof while parsing|expected (?:value|ident|`,`|`:`|\{|\[|a string)|invalid (?:type|value|number|escape|unicode)|missing field|duplicate field|unknown variant|unknown field|trailing characters|key must be a string|recursion limit exceeded)/i;
const NON_SWALLOW_BUSINESS_RE = /\b(?:cursor|min_time|max_time)\b|游标|限流|秒后重试/i;

function splitPlatformUrlDetail(text: string): { hadUrl: boolean; detail: string } {
  const trimmed = text.trim();
  const arrowMatch = URL_ARROW_RE.exec(trimmed);
  if (arrowMatch) {
    return { hadUrl: true, detail: arrowMatch[1].trim() };
  }
  const withoutUrls = trimmed.replace(INLINE_URL_RE, "").trim();
  if (withoutUrls !== trimmed) {
    return { hadUrl: true, detail: withoutUrls };
  }
  return { hadUrl: false, detail: trimmed };
}

function formatPlatformNetworkError(
  raw: string,
  code: string | null,
  tr: ErrorTranslator,
): string | null {
  const { stripped, matched } = stripPrefix(raw, NETWORK_ERROR_PREFIXES);
  if (code !== "network" && !matched) return null;

  const { hadUrl, detail } = splitPlatformUrlDetail(stripped);
  if (hadUrl) {
    if (!detail) return sanitizeDisplayText(tr("error.networkRetry"));
    // 仅在剥离 URL 后的正文上判断业务/游标/限流关键词，避免 query 里的 min_time/max_time 误伤。
    if (PRESERVED_CONFIG_RE.test(detail) || NON_SWALLOW_BUSINESS_RE.test(detail)) {
      return sanitizeDisplayText(detail);
    }
    if (TIMEOUT_DETAIL_RE.test(detail)) return sanitizeDisplayText(tr("error.networkTimeout"));
    const httpMatch = HTTP_STATUS_DETAIL_RE.exec(detail);
    if (httpMatch) return sanitizeDisplayText(tr("error.networkHttp", { status: httpMatch[1] }));
    if (TECHNICAL_NETWORK_STAGE_RE.test(detail) || TECHNICAL_NETWORK_DETAIL_RE.test(detail)) {
      return sanitizeDisplayText(tr("error.networkRetry"));
    }
    return sanitizeDisplayText(detail);
  }
  if (PRESERVED_CONFIG_RE.test(detail) || NON_SWALLOW_BUSINESS_RE.test(detail)) return null;
  if (!detail) return sanitizeDisplayText(tr("error.networkRetry"));
  if (TIMEOUT_DETAIL_RE.test(detail)) return sanitizeDisplayText(tr("error.networkTimeout"));
  if (
    TECHNICAL_NETWORK_STAGE_RE.test(detail) ||
    TECHNICAL_NETWORK_DETAIL_RE.test(detail) ||
    /^(?:network error|reset|offline|eof)$/i.test(detail)
  ) {
    return sanitizeDisplayText(tr("error.networkRetry"));
  }
  return null;
}

function formatPlatformParseError(
  raw: string,
  code: string | null,
  tr: ErrorTranslator,
): string | null {
  const { stripped, matched } = stripPrefix(raw, PARSE_ERROR_PREFIXES);
  if (code !== "parse" && !matched) return null;

  const { hadUrl, detail } = splitPlatformUrlDetail(stripped);
  if (!hadUrl) return null;
  if (!detail) return sanitizeDisplayText(tr("error.parseFailed"));
  // 剥离 URL 后再判断是否属于游标/限流等业务原因，绝不把 URL 返回给用户。
  if (NON_SWALLOW_BUSINESS_RE.test(detail)) {
    return sanitizeDisplayText(detail);
  }
  if (/^响应体超过上限/.test(detail)) {
    return sanitizeDisplayText(tr("error.responseTooLarge"));
  }
  if (SERDE_PARSE_DETAIL_RE.test(detail)) {
    return sanitizeDisplayText(tr("error.parseFailed"));
  }
  return sanitizeDisplayText(detail);
}

export function describeError(
  err: unknown,
  options?: { t?: ErrorTranslator; lng?: "zh-CN" | "en-US" },
): string {
  if (typeof err === "string") {
    const safe = sanitizeDisplayText(err);
    const tr: ErrorTranslator =
      options?.t ??
      (options?.lng
        ? (key, params) => defaultTranslate(key, params, options.lng)
        : registeredTranslator ?? ((key, params) => defaultTranslate(key, params)));
    const published = parsePublishedUnregistered(safe);
    if (published) return formatPublishedError(published, tr);
    const loginExpired = formatPlatformLoginExpired(safe, tr, options?.lng);
    if (loginExpired) return loginExpired;
    const networkMsg = formatPlatformNetworkError(safe, null, tr);
    if (networkMsg) return networkMsg;
    const parseMsg = formatPlatformParseError(safe, null, tr);
    if (parseMsg) return parseMsg;
    return safe;
  }
  if (err && typeof err === "object") {
    const record = err as { code?: unknown; message?: unknown };
    const code = typeof record.code === "string" ? record.code : null;
    const rawMessage =
      typeof record.message === "string" ? sanitizeDisplayText(record.message.trim()) : "";
    const tr: ErrorTranslator =
      options?.t ??
      (options?.lng
        ? (key, params) => defaultTranslate(key, params, options.lng)
        : registeredTranslator ?? ((key, params) => defaultTranslate(key, params)));

    if (code === "soop_room_password") return tr("soop.roomError");
    if (code === "soop_room_password_invalid") return tr("soop.roomWrongPassword");
    if (code === "soop_record_denied") return tr("soop.recordDenied");
    if (code === "soop_watch_denied") return tr("soop.watchDenied");
    if (code === "soop_remember_failed") return tr("soop.keepBinding");
    if (code === "soop_age") return tr("soop.age");
    if (code === "soop_region") return tr("soop.region");
    if (code === "soop_subscription") return tr("soop.subscription");
    if (code === "soop_restricted") return tr("soop.restricted");
    if (code === "media_network") return tr("error.networkRetry");
    if (code === "media_transfer_timeout") return tr("error.networkTimeout");
    if (code === "soop_service") return tr("soop.service");
    if (code === "account_changed") return tr("error.accountChanged");
    if (code === "account_login_required") return tr("error.accountLoginRequired");
    if (code === "account_cookie_required") return tr("error.accountCookieRequired");
    if (code === "account_check_unavailable") return tr("error.accountCheckUnavailable");
    if (code === "soop_follow_denied") return tr("soop.followFailed");
    if (code === "soop_login") return tr("soop.loginError");
    if (code === "soop_identity_conflict") return tr("soop.identityConflict");
    if (code === "soop_credentials") return tr("soop.invalidCredentials");
    if (code === "soop_unavailable") return tr("soop.unavailable");
    if (code === "soop_challenge") return tr("soop.verificationRequired");
    if (code === "soop_verification") return tr("soop.verifyError");
    if (code === "soop_storage_capacity") return tr("soop.storageCapacity");
    if (code === "soop_storage") return tr("soop.storageError");
    if (code === "capability_unsupported") return tr("soop.unsupported");
    const published = rawMessage ? parsePublishedUnregistered(rawMessage) : null;
    if (published) {
      return formatPublishedError(published, tr);
    }
    const loginExpired = rawMessage && (code === "user" || code === "auth_expired" || !code)
      ? formatPlatformLoginExpired(rawMessage, tr, options?.lng)
      : null;
    if (loginExpired) return loginExpired;
    const networkMsg = rawMessage
      ? formatPlatformNetworkError(rawMessage, code, tr)
      : code === "network"
        ? sanitizeDisplayText(tr("error.networkRetry"))
        : null;
    if (networkMsg) return networkMsg;
    const parseMsg = rawMessage ? formatPlatformParseError(rawMessage, code, tr) : null;
    if (parseMsg) return parseMsg;

    if (code === "stream_not_ready") {
      return sanitizeDisplayText(tr("error.streamNotReady"));
    }
    if (code === "ffmpeg_missing" || (code === "ffmpeg_failed" && looksLikeMissingFfmpeg(rawMessage))) {
      return sanitizeDisplayText(tr("error.ffmpegMissing"));
    }
    if (code === "ffmpeg_failed") {
      const { stripped, matched } = stripPrefix(rawMessage, ["ffmpeg failed:"]);
      if (!stripped) return sanitizeDisplayText(tr("error.ffmpegFailedNoDetail"));
      const ioKey = matchCommonIoErrorKey(stripped);
      if (ioKey) return sanitizeDisplayText(tr(ioKey));
      return sanitizeDisplayText(matched ? tr("error.ffmpegFailed", { detail: stripped }) : stripped);
    }
    if (code === "io") {
      const { stripped, matched } = stripPrefix(rawMessage, ["io error:", "i/o error:"]);
      if (stripped) {
        const ioKey = matchCommonIoErrorKey(stripped);
        if (ioKey) return sanitizeDisplayText(tr(ioKey));
        return sanitizeDisplayText(matched ? tr("error.io", { detail: stripped }) : stripped);
      }
    }
    if (code === "path_invalid") {
      const { stripped, matched } = stripPrefix(rawMessage, ["path is not accessible:"]);
      if (stripped) {
        const ioKey = matchCommonIoErrorKey(stripped);
        if (ioKey) return sanitizeDisplayText(tr(ioKey));
        return sanitizeDisplayText(
          matched ? tr("error.pathInvalid", { detail: stripped }) : stripped,
        );
      }
    }
    if (code === "db") {
      const { stripped, matched } = stripPrefix(rawMessage, ["database error:"]);
      if (stripped) {
        const lower = stripped.toLowerCase();
        if (lower.includes("database is locked") || lower.includes("sqlite_busy") || lower.includes("locked")) {
          return sanitizeDisplayText(tr("error.dbLocked"));
        }
        return sanitizeDisplayText(
          matched ? tr("error.dbWithAction", { detail: stripped }) : stripped,
        );
      }
    }
    if (code === "internal") {
      const { stripped, matched } = stripPrefix(rawMessage, ["internal error:"]);
      if (stripped) {
        return sanitizeDisplayText(
          matched ? tr("error.internalWithAction", { detail: stripped }) : stripped,
        );
      }
    }
    if (rawMessage) return rawMessage;
  }
  return sanitizeDisplayText(String(err));
}
