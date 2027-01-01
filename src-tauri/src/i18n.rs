//! 后端文案本地化：错误信息与原生系统通知跟随界面语言。
//!
//! 前端负责应用内文案，但有两类文字必须由后端生成：
//! 1. IPC 返回的错误 message（会写进行内错误、观看状态、通知详情）；
//! 2. 启动/目录回落等发生在窗口就绪之前的系统通知。
//!
//! 语言来源是设置项 ui.language。这里只保存当前语言，翻译表覆盖
//! AppError::User 与 PlatformError 的固定文案和动态模板；未命中的
//! 文本原样返回，避免因为漏翻而吞掉信息。

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const SYSTEM: u8 = 0;
const ZH_CN: u8 = 1;
const EN_US: u8 = 2;

static PREFERENCE: AtomicU8 = AtomicU8::new(SYSTEM);
static ENGLISH: AtomicBool = AtomicBool::new(false);

/// 按设置值切换语言；system 按环境变量判断。
pub fn set_preference(value: &str) {
    let preference = match value.trim() {
        "zh-CN" => ZH_CN,
        "en-US" => EN_US,
        _ => SYSTEM,
    };
    PREFERENCE.store(preference, Ordering::Relaxed);
    match preference {
        ZH_CN => ENGLISH.store(false, Ordering::Relaxed),
        EN_US => ENGLISH.store(true, Ordering::Relaxed),
        _ => ENGLISH.store(system_is_english(), Ordering::Relaxed),
    }
}

/// 前端已经解析好「跟随系统」时，直接使用解析后的语言。
pub fn set_effective(value: &str) {
    match value.trim() {
        "en-US" => {
            PREFERENCE.store(EN_US, Ordering::Relaxed);
            ENGLISH.store(true, Ordering::Relaxed);
        }
        "zh-CN" => {
            PREFERENCE.store(ZH_CN, Ordering::Relaxed);
            ENGLISH.store(false, Ordering::Relaxed);
        }
        _ => set_preference("system"),
    }
}

pub fn is_english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// 二选一文案，保持调用点的中英顺序一致。
pub fn text(zh: &'static str, en: &'static str) -> &'static str {
    if is_english() {
        en
    } else {
        zh
    }
}

/// 系统语言：优先环境变量（LC_ALL > LC_MESSAGES > LANG），无环境变量时走各平台原生系统语言 API。
fn system_is_english() -> bool {
    if let Some(value) = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.trim().is_empty())
    {
        return !value.trim().to_lowercase().starts_with("zh");
    }
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        // Primary language ID 0x04 = LANG_CHINESE
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        (lang_id & 0x03ff) != 0x04
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(first) = text
                    .lines()
                    .map(|l| {
                        l.trim()
                            .trim_matches(|c| matches!(c, '(' | ')' | '"' | ','))
                    })
                    .find(|l| !l.is_empty())
                {
                    return !first.to_lowercase().starts_with("zh");
                }
            }
        }
        false
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        false
    }
}

/// 翻译一条后端文案。中文环境或未命中时原样返回。
pub fn translate(message: &str) -> String {
    if !is_english() {
        return message.to_string();
    }
    translate_to_english(message)
}

/// 无视全局语言设置，直接把后端中文文案翻成英文；供显式指定导出语言的路径使用。
pub fn translate_to_english(message: &str) -> String {
    let msg = message.trim();
    if let Some(exact) = exact(msg) {
        return exact.to_string();
    }
    if let Some(dynamic) = dynamic(msg) {
        return dynamic;
    }
    if let Some(embedded) = translate_embedded(msg) {
        return embedded;
    }
    message.to_string()
}

/// 清理旧版本写入任务历史的英文技术前缀并按目标语言本地化（F-57）。
///
/// 历史 `AppError::Display` 会留下 `"ffmpeg failed: ..."` / `"io error: ..."`
/// 等前缀；这里先拆掉并递归清理，再按 `english` 翻译，所有任务类型共用。
pub fn localize_task_message_for(message: &str, english: bool) -> String {
    let trimmed = message.trim();
    if trimmed == "ffmpeg not found in PATH" {
        return if english {
            "ffmpeg was not found. Install it or set its path in Settings later.".to_string()
        } else {
            "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。".to_string()
        };
    }
    for (prefix, en_prefix, zh_prefix) in [
        ("ffmpeg failed: ", Some("FFmpeg failed: "), Some("")),
        ("FFmpeg failed: ", Some("FFmpeg failed: "), Some("")),
        (
            "io error: ",
            Some("File I/O error: "),
            Some("文件读写失败："),
        ),
        (
            "path is not accessible: ",
            Some("Path is not accessible: "),
            Some("路径不可访问："),
        ),
        ("internal error: ", Some("Internal error: "), Some("")),
        (
            "database error: ",
            Some("Database error: "),
            Some("数据库读写失败："),
        ),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let inner = localize_task_message_for(rest, english);
            return match if english { en_prefix } else { zh_prefix } {
                Some(prefix) => format!("{prefix}{inner}"),
                None => inner,
            };
        }
    }
    if english {
        translate_to_english(trimmed)
    } else {
        trimmed.to_string()
    }
}

/// 按当前界面语言本地化任务消息；所有任务类型（不只 burn）统一走这里。
pub fn localize_task_message(message: &mut Option<String>) {
    let english = is_english();
    if let Some(value) = message {
        *value = localize_task_message_for(value, english);
    }
}

/// A read-side projection for legacy burn callers. All task types share the
/// same localization rules now; keep the entry point for existing callers.
#[cfg(test)]
pub fn localize_burn_message(_kind: &str, message: &mut Option<String>) {
    localize_task_message(message);
}

/// 固定短句。
fn exact(msg: &str) -> Option<&'static str> {
    Some(match msg {
        "媒体传输中断，请检查网络后重试" => "Media transfer interrupted. Check your network and try again.",
        "媒体传输超时，请稍后重试" => "Media transfer timed out. Try again shortly.",
        "B 站登录已失效，请重新扫码登录" => {
            "Bilibili login has expired. Scan the QR code again."
        }
        "Cookie 已失效或未登录" => "The cookie has expired or you are not signed in.",
        "qrcode_key 不合法" => "Invalid qrcode_key.",
        "上一场录制尚未确认退出，请恢复录像目录后重新启动" => {
            "The previous recording has not exited cleanly. Restore the recording folder and restart."
        }
        "开录场次已变更" => "The live session changed before recording could start.",
        "自动检测已关闭" => "Automatic monitoring is disabled.",
        "等待确认本场标题" => "Waiting for the title of the current live session.",
        "等待生成播放地址" => "Waiting for the stream address to become available.",
        "B 站本场暂未生成播放地址" => "Bilibili has not provided a stream address yet.",
        "斗鱼本场暂未生成播放地址" => "Douyu has not provided a stream address yet.",
        "虎牙本场暂未生成播放地址" => "Huya has not provided a stream address yet.",
        "抖音本场暂未生成播放地址" => "Douyin has not provided a stream address yet.",
        "上一场正在收尾" => "The previous session is still being finalized.",
        "这一场正在收尾，请等当前任务结束再重试" => {
            "This session is still being finalized. Wait for the current task to finish before retrying."
        }
        "这场录像还在收尾，请等当前收尾结束再重试" => {
            "This recording is still being finalized. Wait for the current finalization to finish before retrying."
        }
        "应用正在恢复上次录制，请稍候再重试收尾" => {
            "The app is recovering previous recordings. Try finalizing again shortly."
        }
        "待恢复：采集已安全停止，收尾尚未登记，请重试收尾" => {
            "Pending recovery: capture stopped safely, but finalization was not registered. Retry finalization."
        }
        "待恢复：采集已安全停止，收尾尚未登记，请检查收尾清单" => {
            "Pending recovery: capture stopped safely, but finalization was not registered. Check the finalize manifest."
        }
        "不能把日志写进 .app 包内，请选择包外的目录" => {
            "Logs cannot be written inside the .app bundle. Choose a folder outside it."
        }
        "会话已取消" => "The session was cancelled.",
        "停录会话不能为空" => "The recording session to stop cannot be empty.",
        "录制会话已结束" => "The recording session has ended.",
        "录制会话已变更" => "The recording session has changed.",
        "凭据加密失败" => "Failed to encrypt credentials.",
        "凭据密钥初始化失败" => "Failed to initialize the credential key.",
        "只支持 http/https 链接" => "Only http/https links are supported.",
        "只支持有效的 http/https 链接" => "Only valid http/https links are supported.",
        "只有失败或已取消的后处理才能重试" => {
            "Only failed or cancelled post-processing can be retried."
        }
        "合并产物不能再参与合并，请选择原始录像" => {
            "Merged output cannot be merged again. Choose the original recordings."
        }
        "合并任务正忙，请稍后重试" => "A merge job is already running. Try again later.",
        "合并登记单与录像记录不匹配" => {
            "The merge manifest does not match the recording record."
        }
        "同一秒合并次数过多，请稍后重试" => {
            "Too many merges in the same second. Try again later."
        }
        "同名清单属于其他场次" => "A manifest with this name belongs to another session.",
        "媒体目录不能为空" => "The media folder cannot be empty.",
        "导出路径为空" => "The export path is empty.",
        "导出路径必须是绝对路径" => "The export path must be an absolute path.",
        "导出路径是一个目录，请选择 .csv 文件" => {
            "The export path is a folder. Choose a .csv file."
        }
        "导出文件必须使用 .csv 扩展名" => "The export file must have a .csv extension.",
        "导出路径不能是符号链接" => "The export path cannot be a symbolic link.",
        "导出路径缺少父目录" => "The export path has no parent folder.",
        "导出目录不是有效文件夹" => "The export folder is not a valid directory.",
        "尚未登录 B 站" => "Not signed in to Bilibili.",
        "尚未登录斗鱼" => "Not signed in to Douyu.",
        "布局数据过大" => "Layout data is too large.",
        "应用正在退出" => "The app is quitting.",
        "当前直播只提供 AV1 编码，录制链路暂不支持 AV1" => {
            "This stream is AV1-only, which the recording pipeline does not support yet."
        }
        "当前系统没有可打开的回收站目录" => "No trash folder is available on this system.",
        "移入回收站超时，已保留原文件" => "Moving to Trash timed out; the original file was kept.",
        "移入回收站被取消" => "Moving to Trash was cancelled.",
        "源文件与系统回收站不在同一磁盘，为避免占满系统盘已保留原文件，请手动删除" => {
            "The source file is on a different volume from Trash. To avoid filling the system disk, it was kept; delete it manually."
        }
        "录像不存在" => "Recording not found.",
        "源文件不存在" => "Source file not found.",
        "录像正在清理，请稍后重试" => "The recording is being cleaned up. Try again shortly.",
        "这场录像还有媒体任务，先结束任务再操作" => {
            "This recording still has a media task. Finish it before continuing."
        }
        "这场录像还有媒体任务，先结束任务再删除" => {
            "This recording still has a media task. Finish it before deleting."
        }
        "这场录像还有媒体任务，先结束任务再删源" => {
            "This recording still has a media task. Finish it before deleting the source."
        }
        "录像不存在或烧录成品仍待登记" => {
            "The recording does not exist, or a burn-in file is still awaiting registration."
        }
        "合并暂存文件已改变" => "The staged merge file has changed.",
        "已补登记上次生成的烧录版" => "The previously generated burn-in file was registered.",
        "同名 ASS 导出文件过多，请清理后重试" => {
            "Too many same-name ASS exports. Clean them up and try again."
        }
        "录像状态已变化，请刷新媒体库后重试" => {
            "The recording state changed. Refresh the library and try again."
        }
        "烧录登记单损坏，请重新烧录" => {
            "The burn-in receipt is corrupted. Please burn again."
        }
        "无法确定烧录输出尺寸，请检查源视频分辨率" => {
            "Could not determine the burn-in output size. Check the source video resolution."
        }
        "应用正在退出，合并已取消" => "The app is exiting; the merge was cancelled.",
        "烧录版已不存在" => "The burned-in video no longer exists.",
        "这段正在烧录，请等当前任务结束或先取消" => "Burn-in is already in progress. Wait for it to finish or cancel it first.",
        "这段正在烧录，先取消烧录再操作" => "Cancel the current burn-in before continuing.",
        "这段还有后处理任务在运行，先取消再操作" => "Cancel the active post-processing task before continuing.",
        "当前 ffmpeg 缺少 ass/libass 滤镜，无法烧录" => "No FFmpeg with the ass/libass filter is available for burn-in.",
        "当前 ffmpeg 缺少 ass/libass 滤镜，无法烧录；请安装 ffmpeg-full 或在设置→存储里指定带 libass 的 ffmpeg" => "Install an FFmpeg build with libass or select one in Settings → Storage.",
        "磁盘剩余空间不足，无法开始烧录" => "There is not enough free disk space to start burn-in.",
        "这段还在录制，先停下再烧录" => "Stop the recording before starting burn-in.",
        "源文件没有视频流，无法烧录" => "The source has no video stream to burn subtitles into.",
        "源音频不是 AAC，不能直接复制；请改用 AAC 192k/128k 或移除音频" => "Only AAC audio can be copied. Select AAC 192k or 128k, or remove the audio.",
        "这段录像没有可烧录的源文件" => "No source file is available for burn-in.",
        "这段录像没有弹幕文件，无法烧录" => "No danmaku file is available for burn-in.",
        "只有失败或已取消的烧录才能重试" => "Only failed or cancelled burn-in tasks can be retried.",
        "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。" => {
            "ffmpeg was not found. Install it or set its path in Settings later."
        }
        "未找到 ffprobe，无法预检烧录源" => "FFprobe was not found. The source cannot be checked for burn-in.",
        "读取源文件媒体信息超时" => "Reading source media information timed out.",
        "后处理已取消" => "Post-processing was cancelled.",
        "上次烧录被中断" => "The previous burn-in was interrupted.",
        "上次烧录已取消" => "The previous burn-in was cancelled.",
        "应用上次退出时任务未完成" => "The task was unfinished when the app last exited.",
        "待登记烧录文件已缺失或改变" => "The burn-in file awaiting registration is missing or has changed.",
        "烧录任务已结束，无法登记成品" => "The burn-in task has ended and its output cannot be registered.",
        "录像目录尚未定位" => "The recording folder could not be located.",
        "同一后处理任务正在运行" => "This post-processing task is already running.",
        "源文件没有视频流" => "The source has no video stream.",
        "无法读取媒体信息" => "Media information could not be read.",
        "校验超时" => "Validation timed out.",
        "容器无法读取" => "The container could not be read.",
        "没有可用的音视频流" => "No usable audio or video streams were found.",
        "弹幕烧录失败" => "Danmaku burn-in failed.",
        "弹幕烧录意外结束" => "Danmaku burn-in stopped unexpectedly.",
        "磁盘空间不足" => "Insufficient disk space",
        "编码器不可用" => "The encoder is unavailable",
        "输入容器或编码无法识别" => "Unrecognized input container or codec",
        "输入文件无法打开" => "The input file could not be opened",
        "没有写入权限" => "Write permission denied",
        "没有生成输出文件" | "未生成输出文件" => "No output file was generated",
        "没有生成有效的音视频流" => "No valid audio or video stream was generated",
        "ffmpeg 执行失败" => "FFmpeg failed",
        "无法核对临时分段" => "Could not verify the temporary clip.",
        "分段时长与合并计划不符" => "The clip duration does not match the merge plan.",
        "录像文件已不存在" => "The recording file no longer exists.",
        "房间不存在" => "Room not found.",
        "房间已移除或监控已暂停" => "The room was removed or monitoring is paused.",
        "房间未开播" => "The room is not live.",
        "抖音 Cookie 已失效或未登录" => "The Douyin cookie has expired or you are not signed in.",
        "抖音 Cookie 缺少 sessionid，请在抖音网页登录后重新复制完整 Cookie" => {
            "The Douyin cookie is missing sessionid. Sign in on the Douyin website and copy the full cookie again."
        }
        "抖音账号信息缺少 uid" => "Douyin account info is missing uid.",
        "收尾仍未完成，缺失的分片或源文件可能已被清理" => {
            "Finalizing is still incomplete; missing segments or source files may have been cleaned up."
        }
        "收尾清单损坏，无法继续重试" => {
            "The finalize manifest is corrupted and cannot be retried."
        }
        "收尾重试锁被污染" => "The finalize retry lock is poisoned.",
        "房间写入后读取失败" => "Failed to read the room after writing it.",
        "文件已不存在" => "The file no longer exists.",
        "文件未登记在这条录像下" => "The file is not registered under this recording.",
        "斗鱼 Cookie 已失效或未登录" => "The Douyu cookie has expired or you are not signed in.",
        "斗鱼二维码 code 无效" => "Invalid Douyu QR code.",
        "斗鱼二维码内容为空" => "The Douyu QR code is empty.",
        "斗鱼二维码接口缺少 error 字段，可能触发了风控" => {
            "The Douyu QR code API response is missing the error field; risk control may have been triggered."
        }
        "斗鱼二维码接口返回格式异常" => {
            "The Douyu QR code API returned an unexpected format."
        }
        "斗鱼二维码返回缺少 data" => "The Douyu QR code response is missing data.",
        "斗鱼响应过大" => "The Douyu response is too large.",
        "斗鱼已确认登录，但没有返回回调地址" => {
            "Douyu confirmed sign-in but returned no callback URL."
        }
        "斗鱼接口返回的不是 JSON，可能触发了风控" => {
            "The Douyu API did not return JSON; risk control may have been triggered."
        }
        "斗鱼登录回调跳转到了非斗鱼域名" => {
            "The Douyu sign-in callback redirected to a non-Douyu domain."
        }
        "斗鱼登录已失效，请重新扫码登录" => {
            "Douyu login has expired. Scan the QR code again."
        }
        "斗鱼登录跳转到了非斗鱼域名" => {
            "The Douyu sign-in redirect went to a non-Douyu domain."
        }
        "斗鱼登录跳转地址无效" => "Invalid Douyu sign-in redirect URL.",
        "斗鱼登录跳转次数过多" => "Too many Douyu sign-in redirects.",
        "斗鱼登录跳转缺少 Location" => "The Douyu sign-in redirect is missing Location.",
        "日志目录不能是磁盘根目录" => "The log folder cannot be a disk root.",
        "日志目录必须是绝对路径" => "The log folder must be an absolute path.",
        "暂时无法读取收尾清单，请检查存储目录后重试" => {
            "The finalize manifest cannot be read right now. Check the storage folder and try again."
        }
        "有录像还在录制，先停下再合并" => {
            "A recording is still in progress. Stop it before merging."
        }
        "未登录 B 站，请先在设置中登录" => {
            "Not signed in to Bilibili. Sign in from Settings first."
        }
        "本地回放启动超时" => "Local replay took too long to start.",
        "没有可用的线路" => "No line is available.",
        "源封装就是当前主文件，不能只删源" => {
            "The source container is the main file; it cannot be deleted separately."
        }
        "源封装文件已不存在" => "The source container no longer exists.",
        "源封装文件已不存在，无法重试" => {
            "The source container no longer exists and cannot be retried."
        }
        "登录响应缺少 data" => "The login response is missing data.",
        "监控状态锁被污染" => "The monitoring state lock is poisoned.",
        "监控已暂停，恢复监控后才能开启自动录制" => {
            "Monitoring is paused. Resume monitoring before enabling auto-record."
        }
        "缺少 qrcode_key" => "Missing qrcode_key.",
        "自动录制已关闭" => "Auto-record is off.",
        "至少选两段录像才能合并" | "至少需要两段录像才能合并" => {
            "Select at least two recordings to merge."
        }
        "观看槽位已满（最多同时看 4 路）" => {
            "Viewing slots are full (up to 4 at once)."
        }
        "该房间连续录制失败，已暂停自动重试" => {
            "This room failed repeatedly; automatic retry is paused."
        }
        "这一场正在别的窗口重试收尾，请稍候" => {
            "This session is being finalized in another window. Please wait."
        }
        "这一场正在重试收尾，请稍候" => {
            "This session is being finalized. Please wait."
        }
        "这场没有弹幕" => "This session has no danmaku.",
        "这场直播还在录制，先停下再删除" => {
            "This stream is still being recorded. Stop it before deleting."
        }
        "这段录像不存在，可能已被清理" => {
            "This recording no longer exists and may have been cleaned up."
        }
        "这段录像包含多个片段，请删除整场" => {
            "This recording contains multiple segments. Delete the whole session."
        }
        "这段录像没有主文件" => "This recording has no main file.",
        "这段录像没有文件" => "This recording has no file.",
        "这段录像没有可处理的源文件" => "This recording has no processable source file.",
        "这段录像没有可重试的源文件" => "This recording has no source file available to retry.",
        "这段录像没有弹幕文件" => "This recording has no danmaku file.",
        "这段录像没有待恢复的收尾清单，可能已经收尾完成" => {
            "This recording has no pending finalize manifest; it may already be finalized."
        }
        "这段录像没有独立的源封装" => "This recording has no separate source container.",
        "这段还在录制，先停下再删源" => {
            "This session is still recording. Stop it before deleting the source."
        }
        "这段还在录制，先停下再删除" => {
            "This session is still recording. Stop it before deleting."
        }
        "这段还在录制，先停下再回放" => {
            "This session is still recording. Stop it before replaying."
        }
        "这段还在录制，先停下再处理" => {
            "This session is still recording. Stop it before processing."
        }
        "这段还在录制，先停下再重试收尾" => {
            "This session is still recording. Stop it before retrying finalize."
        }
        "连续开录失败，已暂停自动重试 5 分钟" => {
            "Recording failed repeatedly; automatic retry is paused for 5 minutes."
        }
        "链接包含非法控制字符" => "The link contains invalid control characters.",
        "请填写 ffmpeg 的绝对路径" => "Enter the absolute path to ffmpeg.",
        "虎牙登录已失效，请重新扫码登录" => "Huya login has expired. Scan the QR code again.",
        "抖音登录已失效，请重新粘贴 Cookie" => "Douyin login has expired. Paste the cookie again.",
        "登录已失效，请重新登录" => "Your login has expired. Sign in again.",
        "B 站关注列表受隐私或登录态限制，请确认已登录本人账号后重试" => {
            "The Bilibili following list is restricted by privacy or sign-in state. Confirm you are signed in to your own account and try again."
        }
        "没有可用的直播间" => "No rooms are available.",
        "这段录像有待登记的后处理成品，请先重试后处理" => {
            "This recording has pending post-processing output. Retry post-processing first."
        }
        "至少选两段不同的录像才能合并" => "Select at least two different recordings to merge.",
        "无法核对旧登记单的成品时长，请检查 ffprobe 后重试" => {
            "Could not verify the output duration in the old merge manifest. Check ffprobe and try again."
        }
        "成品时长超限" => "The output duration exceeds the limit.",
        "比预期略短" => "Shorter than expected.",
        "成品已登记，清理登记单失败" => {
            "The output was registered, but cleaning up the registration manifest failed."
        }
        "清理过期合并登记单失败" => "Failed to clear expired merge registration manifests.",
        "已清理无法恢复的废弃合并登记单" => {
            "Cleared unrecoverable abandoned merge registration manifests."
        }
        "清理取消的合并暂存失败" => "Failed to clean up the cancelled merge staging files.",
        "合并暂存已失效，清理后重新合并" => {
            "The staged merge has expired. Clean it up and merge again."
        }
        "合并视频已完成，部分弹幕文件处理失败" => {
            "The merged video is ready, but some danmaku files failed to process."
        }
        "合并已取消" => "The merge was cancelled.",
        "后处理重试已将源移入回收站但更新数据库失败" => {
            "Post-processing retry moved the source to Trash, but updating the database failed."
        }
        "后处理重试移入回收站失败，保留源文件" => {
            "Post-processing retry failed to move the source to Trash; the source file was kept."
        }
        "录像列表已变化，请刷新媒体库后重试" => {
            "The recording list changed. Refresh the media library and try again."
        }
        "房间已移除" => "The room has been removed.",
        "本场已手动停止录制" => "Recording was stopped manually for this session.",
        "直播标题不符合自动录制规则" => {
            "The stream title does not match the automatic recording rules."
        }
        "登录状态正在变更，请稍后重试录制" => {
            "The sign-in state is changing. Try recording again shortly."
        }
        "重试录制收尾" => "Retry recording finalization",
        "重新合并分片并执行后处理" => "Merge segments again and run post-processing",
        "收尾完成" => "Finalization complete.",
        "开始弹幕烧录" => "Starting danmaku burn-in",
        "弹幕烧录完成，已生成派生版本" => {
            "Danmaku burn-in is complete; a derived copy was generated."
        }
        "仍有未完成任务，请稍候再试" => "Tasks are still running. Try again shortly.",
        "合并临时目录清理失败" => "Failed to clean up the merge temporary folder.",
        "转封装失败" => "Remux failed.",
        "手动转封装完成并切换主文件" => {
            "Manual remux finished and switched the main file."
        }
        "已转封装为 MP4，源封装已保留" => "Remuxed to MP4; the source container was kept.",
        "转封装意外结束" => "Remux stopped unexpectedly.",
        "自定义后处理意外结束" => "Custom post-processing stopped unexpectedly.",
        "后处理意外结束" => "Post-processing stopped unexpectedly.",
        "后处理未完成" => "Post-processing did not finish.",
        "已把源封装移入回收站" => "Moved the source container to Trash.",
        "连续续录次数已用尽，已保存录到的内容。" => "Recording retry limit reached. The recorded content was saved.",
        "多次复核仍无法确认下播，已保存录到的内容。" => "Repeated checks could not confirm the stream ended. The recorded content was saved.",
        "直播连接频繁中断，已保存录到的内容。" => "The stream disconnected frequently. The recorded content was saved.",
        "直播平台暂时拒绝访问，录制已中断。" => "The streaming platform temporarily denied access. Recording was interrupted.",
        "直播平台暂时拒绝访问，录制已中断。已保存录到的内容。" => "The streaming platform temporarily denied access. Recording was interrupted. The captured footage has been saved.",
        "录制没有产生任何数据" => "The recording did not produce any data.",
        "直播流长时间没有数据" => "The live stream stopped sending data.",
        "录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。" => {
            "Recording saved. Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects."
        }
        "部分录像已保存，剩余片段尚未合并。原始分片已保留。" => {
            "Some clips were saved, but the remaining segments have not been merged. The original segments were kept."
        }
        "部分录像已保存，剩余片段尚未合并。原始分片缺失或不可读。" => {
            "Some clips were saved, but the remaining segments have not been merged. The original segments are missing or unreadable."
        }
        "录像尚未合并，原始分片已保留。" => {
            "The recording has not been merged. The original segments were kept."
        }
        "录像尚未合并，原始分片缺失或不可读。" => {
            "The recording has not been merged. The original segments are missing or unreadable."
        }
        "磁盘空间不足，请清理磁盘后重试。" => {
            "Not enough disk space. Free up space and try again."
        }
        "录制目录不可访问，请恢复存储设备后重试。" => {
            "The recording folder is unavailable. Restore the storage device and try again."
        }
        "收尾清单或时间轴写入失败，请检查磁盘空间和目录权限后重试。" => {
            "Failed to write the finalize manifest or timeline. Check disk space and folder permissions, then try again."
        }
        "分片合并失败，请检查原始分片和磁盘空间后重试。" => {
            "Segment merging failed. Check the original segments and disk space, then try again."
        }
        "原始分片缺失、不可读或已改动，已保留现有文件。" => {
            "The original segments are missing, unreadable, or changed. Existing files were kept."
        }
        "分段弹幕缺少起点" => "The split danmaku is missing a start point.",
        "缺少已完成片段" => "Completed clips are missing.",
        _ => return None,
    })
}

/// 动态模板：值已经格式化进字符串，只能按前后缀拆回来。
fn dynamic(msg: &str) -> Option<String> {
    if let Some(status) = msg.strip_prefix("ffmpeg 异常退出：") {
        return Some(format!("FFmpeg exited unexpectedly: {status}"));
    }
    if let Some(translated) = translate_repair_message(msg) {
        return Some(translated);
    }
    if let Some(minutes) = between(
        msg,
        "直播连接频繁中断，已保存录到的内容。约 ",
        " 分钟后可再次尝试自动录制。",
    ) {
        let unit = if minutes == "1" { "minute" } else { "minutes" };
        return Some(format!("The stream disconnected frequently. The recorded content was saved. Automatic recording can retry in about {minutes} {unit}."));
    }
    for (zh_prefix, en_prefix) in [
        (
            "录像尚未合并，原始分片已保留。",
            "The recording has not been merged. The original segments were kept.",
        ),
        (
            "录像尚未合并，原始分片缺失或不可读。",
            "The recording has not been merged. The original segments are missing or unreadable.",
        ),
    ] {
        if let Some(rest) = msg.strip_prefix(zh_prefix) {
            let rest = rest.trim();
            if rest.is_empty() {
                return Some(en_prefix.to_string());
            }
            return Some(format!("{en_prefix} {}", translate_to_english(rest)));
        }
    }
    if let Some((required, available)) = msg
        .strip_prefix("磁盘剩余空间不足：烧录约需 ")
        .and_then(|s| s.split_once("，当前可用 "))
    {
        return Some(format!(
            "Not enough disk space for burn-in: about {required} required, {available} available."
        ));
    }
    if let Some(registered) = burn_registration_error(msg) {
        return Some(registered);
    }
    if let Some(seconds) = between(msg, "弹幕烧录超时（", " 秒）") {
        return Some(format!(
            "Danmaku burn-in timed out after {seconds} seconds."
        ));
    }
    for (zh_label, en_label) in [
        ("转封装", "Remux"),
        ("自定义后处理", "Custom post-processing"),
        ("后处理", "Post-processing"),
        ("合并", "Merge"),
    ] {
        if let Some(seconds) = msg
            .strip_prefix(zh_label)
            .and_then(|s| between(s, "超时（", " 秒）"))
        {
            return Some(format!("{en_label} timed out after {seconds} seconds."));
        }
        if let Some(rest) = msg
            .strip_prefix(zh_label)
            .and_then(|s| s.strip_prefix("失败："))
        {
            let (reason, detail) = rest.split_once('；').unwrap_or((rest, ""));
            let (reason, code) = reason.split_once("（退出码 ").unwrap_or((reason, ""));
            let mut message = format!("{en_label} failed: {}", exact(reason).unwrap_or(reason));
            if let Some(code) = code.strip_suffix('）') {
                message.push_str(&format!(" (exit code {code})"));
            }
            if !detail.is_empty() {
                message.push_str(&format!(": {detail}"));
            }
            return Some(message);
        }
    }
    if let Some(detail) = msg.strip_prefix("源封装校验失败：") {
        return Some(format!(
            "Source container validation failed: {}",
            exact(detail).unwrap_or(detail)
        ));
    }
    if let Some(rest) = msg.strip_prefix("弹幕烧录失败：") {
        let (reason, detail) = rest.split_once('；').unwrap_or((rest, ""));
        let (reason, code) = reason.split_once("（退出码 ").unwrap_or((reason, ""));
        let mut message = format!(
            "Danmaku burn-in failed: {}",
            exact(reason).unwrap_or(reason)
        );
        if let Some(code) = code.strip_suffix('）') {
            message.push_str(&format!(" (exit code {code})"));
        }
        if !detail.is_empty() {
            message.push_str(&format!(": {detail}"));
        }
        return Some(message);
    }
    for (prefix, english) in [
        (
            "读取源文件媒体信息失败：",
            "Failed to read source media information",
        ),
        ("启动 ffprobe 失败：", "Failed to start FFprobe"),
        ("解析 ffprobe 输出失败：", "Failed to parse FFprobe output"),
        ("生成烧录字幕失败：", "Failed to generate burn-in subtitles"),
        ("生成烧录字幕任务失败：", "The burn-in subtitle task failed"),
        ("读取源文件大小失败：", "Failed to read source file size"),
        ("读取磁盘剩余空间失败：", "Failed to check free disk space"),
        (
            "烧录输出目录不可用：",
            "The burn-in output folder is unavailable",
        ),
        ("启动 ffmpeg 失败：", "Failed to start FFmpeg"),
        ("等待 ffmpeg 退出失败：", "Failed while waiting for FFmpeg"),
        ("产物校验失败：", "Output validation failed"),
        ("产物落盘失败：", "Failed to save the output"),
        (
            "读取烧录登记单失败：",
            "Failed to read the burn-in registration record",
        ),
        (
            "internal error: 读取烧录登记单失败：",
            "Failed to read the burn-in registration record",
        ),
    ] {
        if let Some(detail) = msg.strip_prefix(prefix) {
            if let Some(registered) = burn_registration_error(detail) {
                return Some(format!("{english}: {registered}"));
            }
            if prefix == "读取源文件媒体信息失败："
                && (detail.starts_with("启动 ffprobe 失败：")
                    || detail.starts_with("解析 ffprobe 输出失败："))
            {
                return Some(format!("{english}: {}", dynamic(detail)?));
            }
            return Some(format!("{english}: {}", exact(detail).unwrap_or(detail)));
        }
    }
    if let Some(value) = between(msg, "槽位 ", " 没有在观看") {
        return Some(format!("Slot {value} is not being watched."));
    }
    if let Some(value) = after(msg, "无效的设置值：") {
        return Some(format!("Invalid setting value: {value}"));
    }
    if let Some(value) = after(msg, "自定义后处理命令不可用：") {
        return Some(format!(
            "Custom post-processing command unavailable: {value}"
        ));
    }
    if let Some(value) = after(msg, "文件名模板不可用：") {
        return Some(format!("Filename template unavailable: {value}"));
    }
    if let Some(value) = after(msg, "ffmpeg 路径不可用：") {
        return Some(format!(
            "ffmpeg path unavailable: {}",
            translate_to_english(value)
        ));
    }
    if let Some(value) = after(msg, "弹幕外观序列化失败：") {
        return Some(format!(
            "Failed to serialize the danmaku appearance: {value}"
        ));
    }
    if let Some(value) = after(msg, "媒体目录必须是绝对路径，请填写完整路径：")
    {
        return Some(format!(
            "The media folder must be an absolute path. Enter the full path: {value}"
        ));
    }
    if let Some(value) = after(msg, "媒体目录不可写，请检查目录权限：") {
        return Some(format!(
            "The media folder is not writable. Check its permissions: {value}"
        ));
    }
    if let Some(value) = after(msg, "无法访问数据目录：") {
        return Some(format!("Failed to access the data folder: {value}"));
    }
    if let Some(value) = after(msg, "导出 ASS 任务失败：") {
        return Some(format!("Failed to export ASS: {value}"));
    }
    if let Some(value) = after(msg, "录像路径尚未定位：") {
        return Some(format!("Recording path has not been located yet: {value}"));
    }
    if let Some(value) = after(msg, "打开回收站失败：") {
        return Some(format!("Failed to open the Trash: {value}"));
    }
    if let Some(value) = after(msg, "读取合并登记单失败：") {
        return Some(format!("Failed to read the merge manifest: {value}"));
    }
    if let Some(value) = after(
        msg,
        "旧合并登记单缺少内容校验值，请保留文件备份并移走后重试：",
    ) {
        return Some(format!(
            "The old merge manifest is missing a content checksum. Keep a file backup, move it away, and try again: {value}"
        ));
    }
    if let Some(value) = after(msg, "待登记的合并文件内容已改变，请核对文件：")
    {
        return Some(format!(
            "The pending merge file's content has changed. Check the file: {value}"
        ));
    }
    if let Some(value) = between(msg, "已按 ", " 生成烧录版，主文件保持不变") {
        return Some(format!(
            "Generated a burned-in copy at {value}. The main file is unchanged."
        ));
    }
    for (label_zh, label_en) in [
        ("单房切分时长", "Room split duration"),
        ("单房切分体积", "Room split size"),
    ] {
        if let Some(rest) = msg.strip_prefix(label_zh) {
            if let Some(rest) = rest.strip_prefix("需在 ") {
                if let Some((range, value)) = rest.split_once(" 之间（0 表示单房关闭切分）：")
                {
                    if let Some((min, max)) = range.split_once(" 到 ") {
                        return Some(format!(
                            "{label_en} must be between {min} and {max} (0 disables splitting for this room): {value}"
                        ));
                    }
                }
            }
        }
    }
    if let Some(value) = msg.strip_suffix(" 不存在") {
        return Some(format!("{value} does not exist."));
    }
    if let Some(value) = msg.strip_suffix(" 不是文件") {
        return Some(format!("{value} is not a file."));
    }
    if let Some(value) = msg.strip_suffix(" 无法运行 -version") {
        return Some(format!("{value} could not run -version."));
    }
    if let Some(value) = msg.strip_suffix(" 不是 FFmpeg 可执行文件") {
        return Some(format!("{value} is not an FFmpeg executable."));
    }
    if let Some(rest) = msg.strip_prefix("无法启动 ") {
        if let Some((path, detail)) = rest.split_once("：") {
            return Some(format!("Failed to start {path}: {detail}"));
        }
    }
    if let Some((path, detail)) = msg.split_once(" 不是可用的 ffmpeg：") {
        return Some(format!("{path} is not a usable ffmpeg: {detail}"));
    }
    if let Some(value) = msg.strip_suffix("（无文件路径）") {
        return Some(format!("{value} (no file path)"));
    }
    if let Some(value) = msg.strip_suffix(" 不是目录") {
        return Some(format!("{value} is not a folder."));
    }
    if let Some(value) = between(
        msg,
        "媒体目录与程序运行目录 ",
        " 重叠，请选择独立的录像目录",
    ) {
        return Some(format!(
            "The media folder overlaps the app folder {value}. Choose a separate recording folder."
        ));
    }
    if let Some(value) = after(msg, "不支持的平台：") {
        return Some(format!("Unsupported platform: {value}"));
    }
    if let Some(value) = after(msg, "斗鱼请求失败：") {
        return Some(format!("Douyu request failed: {value}"));
    }
    if let Some(value) = after(msg, "读取斗鱼响应失败：") {
        return Some(format!("Failed to read the Douyu response: {value}"));
    }
    if let Some(value) = after(msg, "读取斗鱼二维码失败：") {
        return Some(format!("Failed to read the Douyu QR code: {value}"));
    }
    if let Some(value) = after(msg, "斗鱼二维码生成失败：") {
        return Some(format!("Failed to generate the Douyu QR code: {value}"));
    }
    if let Some(value) = after(msg, "斗鱼登录回调地址无效：") {
        return Some(format!("Invalid Douyu sign-in callback URL: {value}"));
    }
    if let Some(rest) = msg.strip_prefix("生成二维码失败（code ") {
        if let Some((code, detail)) = rest.split_once("）") {
            return Some(format!(
                "Failed to generate the QR code (code {code}): {detail}"
            ));
        }
    }
    if let Some(value) = between(msg, "斗鱼二维码接口异常（HTTP ", "）") {
        return Some(format!("Douyu QR code API error (HTTP {value})"));
    }
    if let Some(value) = between(msg, "最多同时回放 ", " 条，先停掉一条再开") {
        return Some(format!(
            "At most {value} recordings can be replayed at once. Stop one first."
        ));
    }
    if let Some(value) = after(msg, "主文件校验未通过，不能删除源封装：") {
        return Some(format!(
            "Main file verification failed; the source container cannot be deleted: {value}"
        ));
    }
    if let Some(value) = after(msg, "录像仍待恢复，请先完成收尾再合并：") {
        return Some(format!(
            "The recording is still pending recovery. Finish finalizing before merging: {value}"
        ));
    }
    if let Some(value) = after(msg, "待登记成品已改变，请核对文件：") {
        return Some(format!(
            "The pending output has changed. Check the file: {value}"
        ));
    }
    if let Some(rest) = msg.strip_prefix("成品已保存在 ") {
        if let Some((path, detail)) = rest.split_once("，登记失败：") {
            let detail = detail
                .strip_suffix("。重新合并同一组片段可重试登记。")
                .unwrap_or(detail);
            return Some(format!(
                "The output was saved to {path}, but registration failed: {detail}. Merge the same segments again to retry registration."
            ));
        }
        if let Some((path, detail)) = rest.split_once("，保存登记单失败：") {
            return Some(format!(
                "The output was saved to {path}, but saving the registration manifest failed: {detail}"
            ));
        }
    }
    if let Some(value) = after(msg, "导出目录不存在：") {
        return Some(format!("Export folder not found: {value}"));
    }
    if let Some(value) = after(msg, "无法创建导出文件：") {
        return Some(format!("Failed to create the export file: {value}"));
    }
    if let Some(value) = after(msg, "写入导出文件失败：") {
        return Some(format!("Failed to write the export file: {value}"));
    }
    if let Some(rest) = msg.strip_prefix("有 ") {
        if let Some((count, paths)) =
            rest.split_once(" 段录像文件不存在、为空或无法读取，已停止合并：")
        {
            let (paths, extra) = match paths.rsplit_once(" 等 ") {
                Some((head, tail)) if tail.ends_with(" 段") => {
                    let total = tail.strip_suffix(" 段").unwrap_or(tail);
                    (
                        head.trim_end_matches(['。', '、']),
                        format!(" (total {total} segments)"),
                    )
                }
                _ => (paths.trim_end_matches(['。', '、']), String::new()),
            };
            return Some(format!(
                "{count} recording files are missing, empty, or unreadable; merge stopped: {paths}{extra}"
            ));
        }
    }
    if let Some(rest) = msg.strip_prefix("录像无法读取，已停止合并：") {
        if let Some((path, detail)) = rest.rsplit_once("（") {
            if let Some(detail) = detail.strip_suffix("）") {
                return Some(format!(
                    "The recording cannot be read; merge stopped: {path} ({detail})"
                ));
            }
        }
    }
    if let Some(rest) = msg.strip_prefix("片段 ") {
        if let Some(clip_id) = rest.strip_suffix(" 还有烧录或后处理在运行，先取消再删除")
        {
            return Some(format!(
                "Clip {clip_id} still has a burn-in or post-processing task running. Cancel it before deleting."
            ));
        }
    }
    // 平台层错误。
    if let Some(value) = after(msg, "不支持的平台或输入：") {
        let value = translate_embedded(value).unwrap_or_else(|| value.to_string());
        return Some(format!("Unsupported platform or input: {value}"));
    }
    if let Some(value) = after(msg, "房间不存在：") {
        return Some(format!("Room not found: {value}"));
    }
    if let Some(rest) = msg.strip_prefix("平台返回错误 ") {
        if let Some((code, detail)) = rest.split_once("：") {
            return Some(format!("Platform returned error {code}: {detail}"));
        }
    }
    if let Some(value) = after(msg, "网络请求失败：") {
        return Some(format!("Network request failed: {value}"));
    }
    if let Some(value) = after(msg, "响应解析失败：") {
        return Some(format!("Failed to parse the response: {value}"));
    }
    if let Some(rest) = msg.strip_prefix("平台请求过快，请 ") {
        if let Some(seconds) = rest.strip_suffix(" 秒后重试") {
            return Some(format!(
                "Too many platform requests. Try again in {seconds} seconds."
            ));
        }
    }
    None
}

/// 嵌在平台错误 detail 里的短句。
fn translate_embedded(value: &str) -> Option<String> {
    if value == "输入为空" {
        return Some("the input is empty".to_string());
    }
    if value == "房间未开播" {
        return Some("the room is not live".to_string());
    }
    if let Some(rest) = value.strip_prefix("暂不支持的直播地址：") {
        return Some(format!("unsupported live URL: {rest}"));
    }
    if let Some(rest) = value.strip_prefix("无法识别的输入：") {
        return Some(format!("unrecognized input: {rest}"));
    }
    None
}

fn after<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.strip_prefix(prefix)
}

fn burn_registration_error(text: &str) -> Option<String> {
    let (path, reason) = text
        .strip_prefix("烧录成品已保存到 ")?
        .rsplit_once("，重试或重启可补登记：")?;
    Some(format!(
        "The burn-in file was saved to {path}. Retry or restart to register it: {reason}"
    ))
}

fn between<'a>(text: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    text.strip_prefix(prefix)?.strip_suffix(suffix)
}

fn strip_leading_digits(text: &str) -> Option<(&str, &str)> {
    let digits = text.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    Some(text.split_at(digits))
}

fn parse_repair_count_clause<'a>(
    text: &'a str,
    prefix: &str,
    suffix: &str,
) -> Option<(&'a str, &'a str)> {
    let rest = text.strip_prefix(prefix)?;
    let (count, after_count) = strip_leading_digits(rest)?;
    let tail = after_count.strip_prefix(suffix)?;
    Some((count, tail))
}

fn is_one_count(count: &str) -> bool {
    !count.is_empty()
        && count.bytes().all(|b| b == b'0' || b == b'1')
        && count.ends_with('1')
        && count.trim_start_matches('0') == "1"
}

fn translate_repair_message(msg: &str) -> Option<String> {
    const PREFIX: &str = "录像已保存。";
    const LOCATION_PREFIX: &str = "位置：";
    let mut rest = msg.strip_prefix(PREFIX)?;
    let mut parts: Vec<String> = vec!["Recording saved.".to_string()];
    let mut seen: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    while !rest.is_empty() && !rest.starts_with(LOCATION_PREFIX) {
        if let Some((count, tail)) =
            parse_repair_count_clause(rest, "已修复 ", " 处重复画面和声音，保留原画质。")
        {
            if !seen.insert("fixed") {
                return None;
            }
            let unit = if is_one_count(count) {
                "section"
            } else {
                "sections"
            };
            parts.push(format!(
                "Repaired {count} duplicated video and audio {unit}, keeping the original quality."
            ));
            rest = tail;
            continue;
        }
        if let Some((count, tail)) =
            parse_repair_count_clause(rest, "有 ", " 处因弹幕时间无法确认，保留了重复内容。")
        {
            if !seen.insert("danmaku") {
                return None;
            }
            let verb = if is_one_count(count) {
                "section was"
            } else {
                "sections were"
            };
            parts.push(format!(
                "{count} {verb} kept duplicated because the danmaku timing could not be confirmed."
            ));
            rest = tail;
            continue;
        }
        if let Some((count, tail)) =
            parse_repair_count_clause(rest, "有 ", " 处未能核对弹幕归档，保留了重复内容。")
        {
            if !seen.insert("danmaku_unverified") {
                return None;
            }
            let unit = if is_one_count(count) {
                "section"
            } else {
                "sections"
            };
            parts.push(format!("{count} {unit} could not verify the danmaku archive, so the duplicated content was kept."));
            rest = tail;
            continue;
        }
        if let Some((count, tail)) =
            parse_repair_count_clause(rest, "有 ", " 处无法安全修复，保留了重复内容。")
        {
            if !seen.insert("unsafe") {
                return None;
            }
            let unit = if is_one_count(count) {
                "section"
            } else {
                "sections"
            };
            parts.push(format!(
                "{count} {unit} could not be safely repaired, so the duplicated content was kept."
            ));
            rest = tail;
            continue;
        }
        if let Some(tail) = rest.strip_prefix("部分分片未能完成检查，已保留原内容。")
        {
            if !seen.insert("partial_check") {
                return None;
            }
            parts.push(
                "Some segments could not be fully checked; the original content was kept."
                    .to_string(),
            );
            rest = tail;
            continue;
        }
        if let Some(tail) = rest.strip_prefix("自动修复未完成，部分画面和声音可能重复。")
        {
            if !seen.insert("auto_incomplete") {
                return None;
            }
            parts.push(
                "Automatic repair did not complete; some video and audio may be duplicated."
                    .to_string(),
            );
            rest = tail;
            continue;
        }
        if let Some((count, tail)) = parse_repair_count_clause(
            rest,
            "因保留独有弹幕，",
            " 处重复内容未裁剪，回放时可能重复。",
        ) {
            if !seen.insert("retained_chat") {
                return None;
            }
            let unit = if is_one_count(count) {
                "section"
            } else {
                "sections"
            };
            parts.push(format!(
                "Kept {count} duplicate {unit} to preserve unique danmaku; playback may repeat."
            ));
            rest = tail;
            continue;
        }
        if let Some((count, tail)) =
            parse_repair_count_clause(rest, "", " 处交界无法确认是否重复，已保留全部内容。")
        {
            if !seen.insert("retained_overlap") {
                return None;
            }
            let unit = if is_one_count(count) {
                "transition"
            } else {
                "transitions"
            };
            parts.push(format!(
                "{count} {unit} could not be confirmed as duplicate; all content was kept."
            ));
            rest = tail;
            continue;
        }
        if let Some((count, tail)) =
            parse_repair_count_clause(rest, "", " 处无法确认安全切点，已保留全部内容。")
        {
            if !seen.insert("retained_cut") {
                return None;
            }
            let unit = if is_one_count(count) {
                "transition"
            } else {
                "transitions"
            };
            parts.push(format!(
                "{count} {unit} had no confirmed safe cut point; all content was kept."
            ));
            rest = tail;
            continue;
        }
        if let Some((count, tail)) = parse_repair_count_clause(
            rest,
            "有 ",
            " 处交界无法安全去重，已保留全部内容，回放时可能重复。",
        ) {
            if !seen.insert("retained_unclassified") {
                return None;
            }
            let unit = if is_one_count(count) {
                "transition"
            } else {
                "transitions"
            };
            parts.push(format!("Kept {count} {unit} in full because trimming was unsafe. Some content may repeat during playback."));
            rest = tail;
            continue;
        }
        if let Some(tail) = rest.strip_prefix("续录去重未完成，断流附近可能出现重复画面和声音。")
        {
            if !seen.insert("resume_incomplete") {
                return None;
            }
            parts.push("Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects.".to_string());
            rest = tail;
            continue;
        }
        return None;
    }
    if let Some(raw_locations) = rest.strip_prefix(LOCATION_PREFIX) {
        let items: Vec<&str> = raw_locations
            .trim()
            .split('、')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .collect();
        if items.is_empty() {
            return None;
        }
        parts.push(format!("Location: {}", items.join(", ")));
    }
    if parts.len() == 1 {
        return None;
    }
    Some(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_interruptions_keep_status_in_english_diagnostics() {
        for status in [
            "exit status: 183",
            "exit code: -1094995529",
            "signal: 9 (SIGKILL)",
        ] {
            let source = format!("ffmpeg 异常退出：{status}");
            assert_eq!(localize_task_message_for(&source, false), source);
            assert_eq!(
                translate_to_english(&source),
                format!("FFmpeg exited unexpectedly: {status}")
            );
        }
        assert_eq!(
            translate_to_english("直播流长时间没有数据"),
            "The live stream stopped sending data."
        );
    }

    #[test]
    fn translates_static_and_dynamic_messages() {
        let previous = is_english();
        set_effective("en-US");
        assert_eq!(crate::tray::labels(), ("Show OmniRec", "Quit OmniRec"));
        assert!(
            translate("直播连接频繁中断，已保存录到的内容。约 1 分钟后可再次尝试自动录制。")
                .ends_with("1 minute.")
        );
        assert!(
            translate("直播连接频繁中断，已保存录到的内容。约 3 分钟后可再次尝试自动录制。")
                .ends_with("3 minutes.")
        );
        assert_eq!(translate("房间未开播"), "The room is not live.");
        assert_eq!(
            translate("这段正在烧录，请等当前任务结束或先取消"),
            "Burn-in is already in progress. Wait for it to finish or cancel it first."
        );
        assert!(translate("当前 ffmpeg 缺少 ass/libass 滤镜，无法烧录").contains("FFmpeg"));
        assert!(translate("磁盘剩余空间不足，无法开始烧录").contains("free disk space"));
        assert_eq!(translate("源文件不存在"), "Source file not found.");
        assert_eq!(
            translate("这场录像还有媒体任务，先结束任务再删除"),
            "This recording still has a media task. Finish it before deleting."
        );
        assert!(translate("录像正在清理，请稍后重试").contains("cleaned up"));
        assert!(translate("合并暂存文件已改变").contains("staged merge"));
        assert!(translate("烧录登记单损坏，请重新烧录").contains("corrupted"));
        assert!(translate("无法确定烧录输出尺寸，请检查源视频分辨率").contains("output size"));
        assert!(translate("应用正在退出，合并已取消").contains("merge was cancelled"));
        assert!(translate("烧录版已不存在").contains("no longer exists"));
        assert_eq!(
            translate("片段 clip-1 还有烧录或后处理在运行，先取消再删除"),
            "Clip clip-1 still has a burn-in or post-processing task running. Cancel it before deleting."
        );
        for (source, expected) in [
            ("上次烧录被中断", "The previous burn-in was interrupted."),
            ("上次烧录已取消", "The previous burn-in was cancelled."),
            ("待登记烧录文件已缺失或改变", "The burn-in file awaiting registration is missing or has changed."),
            ("产物落盘失败：烧录成品已保存到 D:/我的直播.danmaku.mp4，重试或重启可补登记：database error: busy",
             "Failed to save the output: The burn-in file was saved to D:/我的直播.danmaku.mp4. Retry or restart to register it: database error: busy"),
            ("弹幕烧录失败：输入文件无法打开（退出码 1）；[ffmpeg] D:/直播源.mkv：找不到文件",
             "Danmaku burn-in failed: The input file could not be opened (exit code 1): [ffmpeg] D:/直播源.mkv：找不到文件"),
        ] {
            let stored = Some(source.to_owned());
            let mut displayed = stored.clone();
            localize_burn_message("burn", &mut displayed);
            assert_eq!(displayed.as_deref(), Some(expected));
            assert_eq!(stored.as_deref(), Some(source));
        }
        assert_eq!(
            translate("弹幕烧录失败：磁盘空间不足（退出码 1）；ENOSPC"),
            "Danmaku burn-in failed: Insufficient disk space (exit code 1): ENOSPC"
        );
        assert_eq!(
            translate("槽位 2 没有在观看"),
            "Slot 2 is not being watched."
        );
        assert_eq!(
            translate("平台返回错误 -1：请求错误"),
            "Platform returned error -1: 请求错误"
        );
        assert_eq!(
            translate("不支持的平台或输入：暂不支持的直播地址：https://example.com"),
            "Unsupported platform or input: unsupported live URL: https://example.com"
        );
        assert_eq!(
            translate("有 2 段录像文件不存在、为空或无法读取，已停止合并：a、b。"),
            "2 recording files are missing, empty, or unreadable; merge stopped: a、b"
        );
        assert_eq!(
            translate("成品已保存在 /tmp/a，登记失败：db。重新合并同一组片段可重试登记。"),
            "The output was saved to /tmp/a, but registration failed: db. Merge the same segments again to retry registration."
        );
        let post_retry_error = crate::error::AppError::User("这段录像没有可重试的源文件".into());
        assert_eq!(
            post_retry_error.localized_message(),
            "This recording has no source file available to retry."
        );
        let serialized = serde_json::to_value(&post_retry_error).expect("序列化 AppError 失败");
        assert_eq!(serialized["code"], "user");
        assert_eq!(
            serialized["message"],
            "This recording has no source file available to retry."
        );
        set_effective("zh-CN");
        let mut chinese = Some("上次烧录已取消".to_owned());
        localize_burn_message("burn", &mut chinese);
        assert_eq!(chinese.as_deref(), Some("上次烧录已取消"));
        set_effective(if previous { "en-US" } else { "zh-CN" });
    }

    #[test]
    fn localizes_post_retry_missing_source_error_through_app_error() {
        let error = crate::error::AppError::User("这段录像没有可重试的源文件".into());
        assert_eq!(
            error.localized_message_for(true),
            "This recording has no source file available to retry."
        );
        assert_eq!(
            error.localized_message_for(false),
            "这段录像没有可重试的源文件"
        );
    }

    #[test]
    fn localize_task_message_cleans_legacy_prefixes_and_translates_all_kinds() {
        assert_eq!(
            localize_task_message_for("ffmpeg failed: 启动 ffmpeg 失败：权限不足", false),
            "启动 ffmpeg 失败：权限不足"
        );
        assert_eq!(
            localize_task_message_for("io error: No such file", false),
            "文件读写失败：No such file"
        );
        let english = localize_task_message_for("ffmpeg failed: 启动 ffmpeg 失败：权限不足", true);
        assert!(english.starts_with("FFmpeg failed: "));
        assert!(english.contains("Failed to start FFmpeg"));
        assert!(!english.contains("ffmpeg failed:"));
        assert_eq!(
            localize_task_message_for("io error: denied", true),
            "File I/O error: denied"
        );
        assert_eq!(
            localize_task_message_for("path is not accessible: /tmp/x", true),
            "Path is not accessible: /tmp/x"
        );
        assert_eq!(
            localize_task_message_for("ffmpeg not found in PATH", true),
            "ffmpeg was not found. Install it or set its path in Settings later."
        );
        assert_eq!(
            localize_task_message_for("房间已移除", true),
            "The room has been removed."
        );
        // 不再限定 burn：收尾/合并/弹幕导出等任意任务消息都按同一规则翻译。
        assert_eq!(
            localize_task_message_for("收尾完成", true),
            "Finalization complete."
        );
        assert_eq!(
            localize_task_message_for("合并已取消", true),
            "The merge was cancelled."
        );
    }

    #[test]
    fn translates_settings_command_merge_recorder_and_ffmpeg_messages() {
        let saved = "FFmpeg failed: 分段时长与合并计划不符";
        assert_eq!(
            localize_task_message_for(saved, false),
            "分段时长与合并计划不符"
        );
        assert_eq!(
            localize_task_message_for(saved, true),
            "FFmpeg failed: The clip duration does not match the merge plan."
        );
        for (source, expected) in [
            ("分段时长与合并计划不符", "The clip duration does not match the merge plan."),
            (
                "媒体目录必须是绝对路径，请填写完整路径：/tmp/media",
                "The media folder must be an absolute path. Enter the full path: /tmp/media",
            ),
            (
                "媒体目录不可写，请检查目录权限：/tmp/media",
                "The media folder is not writable. Check its permissions: /tmp/media",
            ),
            (
                "ffmpeg 路径不可用：/opt/ffmpeg 不存在",
                "ffmpeg path unavailable: /opt/ffmpeg does not exist.",
            ),
            (
                "ffmpeg 路径不可用：/opt/ffmpeg 不是文件",
                "ffmpeg path unavailable: /opt/ffmpeg is not a file.",
            ),
            (
                "ffmpeg 路径不可用：/opt/ffmpeg 无法运行 -version",
                "ffmpeg path unavailable: /opt/ffmpeg could not run -version.",
            ),
            (
                "ffmpeg 路径不可用：/opt/ffmpeg 不是 FFmpeg 可执行文件",
                "ffmpeg path unavailable: /opt/ffmpeg is not an FFmpeg executable.",
            ),
            (
                "ffmpeg 路径不可用：无法启动 /opt/ffmpeg：权限不足",
                "ffmpeg path unavailable: Failed to start /opt/ffmpeg: 权限不足",
            ),
            (
                "虎牙登录已失效，请重新扫码登录",
                "Huya login has expired. Scan the QR code again.",
            ),
            (
                "抖音登录已失效，请重新粘贴 Cookie",
                "Douyin login has expired. Paste the cookie again.",
            ),
            (
                "房间已移除",
                "The room has been removed.",
            ),
            (
                "本场已手动停止录制",
                "Recording was stopped manually for this session.",
            ),
            (
                "停录会话不能为空",
                "The recording session to stop cannot be empty.",
            ),
            (
                "录制会话已结束",
                "The recording session has ended.",
            ),
            (
                "录制会话已变更",
                "The recording session has changed.",
            ),
            (
                "登录状态正在变更，请稍后重试录制",
                "The sign-in state is changing. Try recording again shortly.",
            ),
            (
                "读取合并登记单失败：bad json",
                "Failed to read the merge manifest: bad json",
            ),
            (
                "旧合并登记单缺少内容校验值，请保留文件备份并移走后重试：/tmp/a.json",
                "The old merge manifest is missing a content checksum. Keep a file backup, move it away, and try again: /tmp/a.json",
            ),
            (
                "待登记的合并文件内容已改变，请核对文件：/tmp/out.mp4",
                "The pending merge file's content has changed. Check the file: /tmp/out.mp4",
            ),
            (
                "已按 1080p 生成烧录版，主文件保持不变",
                "Generated a burned-in copy at 1080p. The main file is unchanged.",
            ),
            (
                "单房切分时长需在 60 到 86400 之间（0 表示单房关闭切分）：1",
                "Room split duration must be between 60 and 86400 (0 disables splitting for this room): 1",
            ),
            (
                "有 3 段录像文件不存在、为空或无法读取，已停止合并：a、b 等 3 段",
                "3 recording files are missing, empty, or unreadable; merge stopped: a、b (total 3 segments)",
            ),
            (
                "session-1（无文件路径）",
                "session-1 (no file path)",
            ),
        ] {
            assert_eq!(translate_to_english(source), expected, "source={source}");
        }
    }

    #[test]
    fn translates_classified_retained_and_repair_task_messages() {
        let chat_one = "录像已保存。因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。";
        assert_eq!(localize_task_message_for(chat_one, false), chat_one);
        assert_eq!(
            localize_task_message_for(chat_one, true),
            "Recording saved. Kept 1 duplicate section to preserve unique danmaku; playback may repeat."
        );
        let mixed = "录像已保存。已修复 1 处重复画面和声音，保留原画质。有 2 处未能核对弹幕归档，保留了重复内容。因保留独有弹幕，3 处重复内容未裁剪，回放时可能重复。2 处交界无法确认是否重复，已保留全部内容。1 处无法确认安全切点，已保留全部内容。有 4 处交界无法安全去重，已保留全部内容，回放时可能重复。位置：录像 00:30、录像 04:31";
        assert_eq!(
            localize_task_message_for(mixed, true),
            "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality. 2 sections could not verify the danmaku archive, so the duplicated content was kept. Kept 3 duplicate sections to preserve unique danmaku; playback may repeat. 2 transitions could not be confirmed as duplicate; all content was kept. 1 transition had no confirmed safe cut point; all content was kept. Kept 4 transitions in full because trimming was unsafe. Some content may repeat during playback. Location: 录像 00:30, 录像 04:31"
        );
        // 未识别子句不半翻译。
        let unknown = "录像已保存。因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。未知新句。";
        assert_eq!(localize_task_message_for(unknown, true), unknown);
    }
}
