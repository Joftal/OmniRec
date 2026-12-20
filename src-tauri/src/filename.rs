//! 录制文件名：模板渲染、跨平台清洗、同名去重。
//!
//! 目录结构固定为「媒体根/平台/主播」（可用设置关掉），模板只决定文件名。
//! 弹幕旁挂文件由视频路径换后缀得到（.jsonl / .ass），所以只要模板不改扩展名，
//! 弹幕永远和视频同名——这条契约由 docs/52 与单测一起锁住。

use std::path::{Path, PathBuf};

use jiff::ZonedDateTime;

/// 默认模板：平台-主播-标题-日期_时间。
pub const DEFAULT_TEMPLATE: &str = "{platform}-{host}-{title}-{date}_{time}";
/// 本场没有可信标题时，仅在路径模板的 `{title}` 变量位置使用的占位词。
pub const UNTITLED_TITLE: &str = "未命名直播";
/// 模板长度上限：再长就只是在浪费路径预算。
pub const MAX_TEMPLATE_CHARS: usize = 180;
/// Windows 默认路径上限 260（按 UTF-16 码元计）。
pub const MAX_PATH_UTF16: usize = 260;
/// 给最长边车/分片后缀与同名去重后缀留出的余量：
/// `.clip01.danmaku.profile.json` 28 字符 + ` (999)` 6 字符 = 34；
/// 时间轴旁挂 `.timeline.json`（14）和原件备份 `.timeline-raw.jsonl`（19）、
/// 弹幕原始记录 `.chat.raw.jsonl`（15）与时间依据 `.chat.map.json`（14）
/// 连同去重后缀也不超过这份预算。
pub const RESERVED_SUFFIX_UTF16: usize = 34;
pub const MAX_STEM_CHARS: usize = 120;
/// 超深目录（自身已无法满足 260）下仍保留的保底短预算，避免产出空文件名。
pub const FALLBACK_STEM_UTF16: usize = 8;

/// 模板里允许出现的变量。前端提示文案也用这份清单，避免两处不一致。
pub const VARIABLES: [&str; 16] = [
    "platform",
    "platform_id",
    "host",
    "title",
    "area",
    "room_key",
    "qn",
    "date",
    "time",
    "datetime",
    "year",
    "month",
    "day",
    "hour",
    "min",
    "sec",
];

/// 渲染模板需要的房间信息。
pub struct NameParts<'a> {
    pub platform_id: &'a str,
    pub platform: &'a str,
    pub host: &'a str,
    pub title: &'a str,
    pub area: &'a str,
    pub room_key: &'a str,
    pub qn: u32,
}

/// 渲染模板并清洗；返回不带扩展名的文件名（stem）。
pub fn render(
    template: &str,
    parts: &NameParts,
    started_at: i64,
    strip_emoji: bool,
    max_chars: usize,
) -> Result<String, String> {
    let time = crate::clock::local_at(started_at);
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '{' {
            out.push(ch);
            continue;
        }
        let mut name = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == '}' {
                closed = true;
                break;
            }
            name.push(next);
        }
        if !closed {
            return Err("模板里的 { 没有闭合".into());
        }
        let value = value_of(&name, parts, &time)?;
        out.push_str(&value);
    }

    let stem = sanitize(&out, UNTITLED_TITLE, max_chars, strip_emoji);
    Ok(stem)
}

/// 只做校验，不落盘；设置保存与前端预览共用。
pub fn validate(template: &str) -> Result<(), String> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return Err("模板不能为空".into());
    }
    if trimmed.chars().count() > MAX_TEMPLATE_CHARS {
        return Err(format!("模板最长 {MAX_TEMPLATE_CHARS} 个字符"));
    }
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '{' {
            continue;
        }
        let mut name = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == '}' {
                closed = true;
                break;
            }
            name.push(next);
        }
        if !closed {
            return Err("模板里的 { 没有闭合".into());
        }
        if !VARIABLES.contains(&name.as_str()) {
            return Err(format!("未知变量 {{{name}}}"));
        }
    }
    Ok(())
}

fn value_of(name: &str, parts: &NameParts, time: &ZonedDateTime) -> Result<String, String> {
    let value = match name {
        "platform" => parts.platform.to_string(),
        "platform_id" => parts.platform_id.to_string(),
        "host" => parts.host.to_string(),
        "title" => {
            let title = parts.title.trim();
            if title.is_empty()
                || matches!(
                    title,
                    "-" | "--" | "—" | "null" | "undefined" | "N/A" | "n/a"
                )
            {
                UNTITLED_TITLE.to_string()
            } else {
                parts.title.to_string()
            }
        }
        "area" => parts.area.to_string(),
        "room_key" => parts.room_key.to_string(),
        "qn" => parts.qn.to_string(),
        "date" => time.strftime("%Y-%m-%d").to_string(),
        "time" => time.strftime("%H-%M-%S").to_string(),
        "datetime" => time.strftime("%Y-%m-%d %H-%M-%S").to_string(),
        "year" => time.strftime("%Y").to_string(),
        "month" => time.strftime("%m").to_string(),
        "day" => time.strftime("%d").to_string(),
        "hour" => time.strftime("%H").to_string(),
        "min" => time.strftime("%M").to_string(),
        "sec" => time.strftime("%S").to_string(),
        other => return Err(format!("未知变量 {{{other}}}")),
    };
    Ok(value)
}

/// 跨平台文件名清洗：非法字符、emoji、Windows 保留名、首尾点与空格、长度。
pub fn sanitize(input: &str, fallback: &str, max_chars: usize, strip_emoji: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_was_space = false;
    for ch in input.chars() {
        if strip_emoji && is_emoji(ch) {
            continue;
        }
        let mapped = match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => '_',
            c => c,
        };
        if mapped.is_whitespace() {
            if last_was_space {
                continue;
            }
            last_was_space = true;
            out.push(' ');
        } else {
            last_was_space = false;
            out.push(mapped);
        }
    }
    let trimmed = out.trim_matches(['.', ' ']);
    // Windows 路径预算按 UTF-16 码元计长：中文/ASCII 各占 1，代理对占 2。
    let mut result = truncate_utf16(trimmed, max_chars);
    // 截断后可能又留下尾随点或空格，再清一次。
    result = result.trim_end_matches(['.', ' ']).to_string();
    if result.is_empty() {
        result = truncate_utf16(fallback, max_chars);
    }
    // Windows 保留名：CON、PRN、AUX、NUL、CONIN$、CONOUT$、COM1-9、LPT1-9（不区分大小写，带扩展名也算）。
    let base = result
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (base.len() == 4
        && (base.starts_with("COM") || base.starts_with("LPT"))
        && base.as_bytes()[3].is_ascii_digit()
        && base.as_bytes()[3] != b'0');
    if reserved {
        result.insert(0, '_');
    }
    result
}

/// 图形字符与「会让文件名变脏」的修饰符：ZWJ、变体选择符、肤色、旗帜、keycap、标签。
fn is_emoji(ch: char) -> bool {
    let c = ch as u32;
    matches!(c,
        0x200D | 0x20E3 | 0xFE0E | 0xFE0F
        | 0x1F3FB..=0x1F3FF
        | 0x1F1E6..=0x1F1FF
        | 0xE0020..=0xE007F
        | 0x1F000..=0x1FAFF
        | 0x2600..=0x27BF
        | 0x2B00..=0x2BFF
        | 0x2190..=0x21FF
    )
}

pub(crate) fn path_entry_exists(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

pub(crate) fn recording_stem_in_use(path: &Path) -> std::io::Result<bool> {
    stem_in_use_except(path, None)
}

pub(crate) fn stem_in_use_except(path: &Path, except: Option<&Path>) -> std::io::Result<bool> {
    for ext in [
        "flv",
        "mp4",
        "ts",
        "mkv",
        "mov",
        "webm",
        "m4a",
        "mka",
        "jsonl",
        "ass",
        "danmaku.profile.json",
        "split-src",
        "split.json",
        "ffmpeg.pid",
        // 时间轴旁挂、原始弹幕备份与 279 弹幕归档也是本场保留文件，
        // 崩溃或收尾前残留时不能复用同一基名。
        "timeline.json",
        "timeline-raw.jsonl",
        "chat.input",
        "chat.stage",
        "chat.raw.jsonl",
        "chat.map.json",
    ] {
        let sibling = path.with_extension(ext);
        if Some(sibling.as_path()) != except && path_entry_exists(&sibling)? {
            return Ok(true);
        }
    }
    // Custom postprocessing accepts arbitrary short alphanumeric container extensions.
    // A remaining custom output reserves its stem even if its source has been deleted.
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?.path();
        let Some(ext) = entry.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if Some(entry.as_path()) != except
            && ext.len() <= 8
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && entry
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&stem))
            && path_entry_exists(&path.with_extension(ext))?
        {
            return Ok(true);
        }
    }
    crate::segment::has_parts(path)
}

pub(crate) fn lock_recording_names() -> std::sync::MutexGuard<'static, ()> {
    static NAMES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    NAMES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 原子地占住一个不冲突的文件名（先创建空文件），返回最终路径。
///
/// unique_path 只是「查一下有没有」，两路同时开录会双双查到空、拿到同一个
/// 路径，两个 ffmpeg 写同一个文件（D1，真机复现：两个房间同一秒开录）。
/// create_new 由内核保证只有一个能成功。
pub fn reserve_unique_path(path: &Path) -> std::io::Result<PathBuf> {
    // Multiple rooms on this instance can request the same stem with different containers.
    let _reservation = lock_recording_names();
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .map(|one| one.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|one| one.to_string_lossy().to_string());
    for index in 1..=999 {
        let name = match (index, &ext) {
            (1, Some(ext)) => format!("{stem}.{ext}"),
            (1, None) => stem.clone(),
            (_, Some(ext)) => format!("{stem} ({index}).{ext}"),
            (_, None) => format!("{stem} ({index})"),
        };
        let candidate = parent.join(name);
        // 未登记完成的录像可能只有分片或收尾清单，不能复用其基名。
        if path_entry_exists(&candidate)? || recording_stem_in_use(&candidate)? {
            continue;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "同名文件过多",
    ))
}

/// 字符串在 Windows 路径口径下的长度（UTF-16 码元数）。
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// 按 UTF-16 码元截断，绝不把代理对切成两半。
pub fn truncate_utf16(text: &str, max_units: usize) -> String {
    if utf16_len(text) <= max_units {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len().min(max_units));
    let mut used = 0usize;
    for ch in text.chars() {
        let units = ch.len_utf16();
        if used + units > max_units {
            break;
        }
        out.push(ch);
        used += units;
    }
    out
}

/// 按目录长度算出文件名可用的 UTF-16 码元预算，避免撞上 Windows 260 上限。
///
/// 预算同时为最长的边车/分片/去重后缀预留 [`RESERVED_SUFFIX_UTF16`]，且不会
/// 为了凑一个「好看的最小长度」把深目录抬破 260；剩余预算不足时如实返回。
/// 当目录本身已超过可用长度（常见于 macOS/Linux 或开启长路径的 Windows）
/// 时返回 [`FALLBACK_STEM_UTF16`] 短预算，确保永远不会产出空文件名。
pub fn stem_budget(dir: &Path, ext: &str) -> usize {
    let dir_units = utf16_len(&dir.to_string_lossy());
    let ext_units = utf16_len(ext);
    // +1 是目录与文件名之间的路径分隔符。
    let remaining =
        MAX_PATH_UTF16.saturating_sub(dir_units + 1 + ext_units + RESERVED_SUFFIX_UTF16);
    if remaining == 0 {
        FALLBACK_STEM_UTF16
    } else {
        remaining.min(MAX_STEM_CHARS)
    }
}

/// 通过已打开的句柄核对卷和文件编号，避免用长度或时间猜测同名文件的归属。
#[cfg(windows)]
pub(crate) fn windows_file_identity(path: &std::path::Path) -> std::io::Result<(u64, u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use std::{fs::File, io};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Ok((info.dwVolumeSerialNumber as u64, index, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts<'a>() -> NameParts<'a> {
        NameParts {
            platform_id: "bilibili",
            platform: "哔哩哔哩",
            host: "示例主播",
            title: "示例直播标题 🎮",
            area: "示例分区",
            room_key: "123456",
            qn: 10000,
        }
    }

    #[test]
    fn renders_default_template() {
        let ts = 1_791_366_450;
        let stem = render(DEFAULT_TEMPLATE, &parts(), ts, false, 120).expect("render");
        // 日期时间按本地时区渲染，测试里用同一套换算，避免 CI 换时区就挂。
        let local = crate::clock::local_at(ts);
        let date = local.strftime("%Y-%m-%d").to_string();
        let time = local.strftime("%H-%M-%S").to_string();
        assert_eq!(
            stem,
            format!("哔哩哔哩-示例主播-示例直播标题 🎮-{date}_{time}")
        );
    }

    #[test]
    fn missing_title_only_falls_back_at_title_variable() {
        let mut missing = parts();
        missing.title = "";
        let ts = 1_791_366_450;
        assert_eq!(
            render("{host}-{title}-{time}", &missing, ts, false, 120).expect("render"),
            format!(
                "示例主播-{}-{}",
                UNTITLED_TITLE,
                crate::clock::local_at(ts).strftime("%H-%M-%S")
            )
        );
        assert_eq!(
            render("{title}", &missing, ts, false, 120).expect("render"),
            UNTITLED_TITLE
        );
        // 没有 {title} 变量的模板保持原样，不因缺标题额外拼入占位词。
        assert_eq!(
            render("{host}-{time}", &missing, ts, false, 120).expect("render"),
            format!(
                "示例主播-{}",
                crate::clock::local_at(ts).strftime("%H-%M-%S")
            )
        );
        // 纯空白与占位词都按缺标题处理；仅替换变量值。
        missing.title = "   ";
        assert_eq!(
            render("{host}-{title}", &missing, ts, false, 120).expect("render"),
            format!("示例主播-{UNTITLED_TITLE}")
        );
        for placeholder in ["-", "--", "—", "null", "undefined", "N/A", "n/a"] {
            missing.title = placeholder;
            assert_eq!(
                render("{title}", &missing, ts, false, 120).expect("render"),
                UNTITLED_TITLE,
                "占位词 {placeholder} 不进入路径"
            );
        }
        let titled = parts();
        assert_eq!(
            render("{host}-{title}", &titled, ts, false, 120).expect("render"),
            "示例主播-示例直播标题 🎮"
        );
        // 占位词只在路径中使用，长度预算和清洗仍由同一渲染器约束。
        let fallback = render("{host}-{title}", &missing, ts, true, 4).expect("render");
        assert_eq!(utf16_len(&fallback), 4);
        assert!(!fallback.is_empty());
    }

    #[test]
    fn renders_english_names_verbatim() {
        let mut parts = parts();
        parts.host = "Example Streamer";
        parts.title = "Live Q&A 2026";
        let stem = render("{host}-{title}", &parts, 1_791_366_450, false, 120).expect("render");
        assert_eq!(stem, "Example Streamer-Live Q&A 2026");
        let stripped = render("{host}-{title}", &parts, 1_791_366_450, true, 120).expect("render");
        assert_eq!(stripped, "Example Streamer-Live Q&A 2026");
    }

    #[test]
    fn strips_emoji_and_variation_selectors() {
        let stem = sanitize("标题🎮❤️👨‍👩‍👧", "兜底", 80, true);
        assert!(!stem.contains('🎮'));
        assert!(!stem.contains('❤'));
        assert!(!stem.contains('\u{200d}'));
    }

    #[test]
    fn rejects_unknown_variables() {
        assert!(validate("{host}-{nope}").is_err());
        assert!(validate("{host").is_err());
        assert!(validate("   ").is_err());
        assert!(validate(DEFAULT_TEMPLATE).is_ok());
    }

    #[test]
    fn escapes_windows_reserved_names() {
        assert_eq!(sanitize("CON", "x", 40, false), "_CON");
        assert_eq!(sanitize("com1.txt", "x", 40, false), "_com1.txt");
        assert_eq!(sanitize("console", "x", 40, false), "console");
        assert_eq!(sanitize("CONIN$", "x", 40, false), "_CONIN$");
        assert_eq!(sanitize("conout$.txt", "x", 40, false), "_conout$.txt");
        assert_eq!(sanitize("CONIN$.mp4", "x", 40, false), "_CONIN$.mp4");
        assert_eq!(sanitize("conin$-room", "x", 40, false), "conin$-room");
    }

    #[test]
    fn reserve_unique_path_is_atomic() {
        let dir = std::env::temp_dir().join(format!("omnirec-reserve-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let base = dir.join("a.mp4");
        let first = reserve_unique_path(&base).expect("第一个");
        let second = reserve_unique_path(&base).expect("第二个");
        assert_eq!(first, base);
        assert_eq!(second, dir.join("a (2).mp4"));
        assert!(first.exists() && second.exists());
        // 旁挂文件存在时也要让开。
        std::fs::write(dir.join("a (3).jsonl"), "x").expect("write");
        std::fs::write(dir.join("a (4).split.json"), "pending").unwrap();
        std::fs::write(dir.join("a (5).part0003.omnirec-ts"), b"pending").unwrap();
        let third = reserve_unique_path(&base).expect("第三个");
        assert_eq!(third, dir.join("a (6).mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeline_sidecars_reserve_recording_stem() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-timeline-name-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let base = dir.join("room.mp4");
        // 只剩时间轴旁挂（崩溃恢复前的半成品）也占用基名，不能分给新录像。
        std::fs::write(dir.join("room.timeline.json"), "{\"version\":1}").unwrap();
        assert!(recording_stem_in_use(&base).unwrap());
        assert_eq!(
            reserve_unique_path(&base).expect("第二个基名"),
            dir.join("room (2).mp4")
        );
        // 原始弹幕备份同样占位，即使占位文件已是空壳。
        let backup = dir.join("room (2).timeline-raw.jsonl");
        std::fs::write(&backup, "raw").unwrap();
        let second = dir.join("room (2).mp4");
        assert!(recording_stem_in_use(&second).unwrap());
        assert_eq!(
            reserve_unique_path(&base).expect("第三个基名"),
            dir.join("room (3).mp4")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chat_archive_sidecars_reserve_recording_stem() {
        let dir = std::env::temp_dir().join(format!("omnirec-chat-name-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let base = dir.join("room.mp4");
        // 原始弹幕归档残留占住基名。
        std::fs::write(dir.join("room.chat.raw.jsonl"), b"raw").unwrap();
        assert!(recording_stem_in_use(&base).unwrap());
        assert!(!path_entry_exists(&base).unwrap());
        assert_eq!(
            reserve_unique_path(&base).expect("第二个基名"),
            dir.join("room (2).mp4")
        );
        // 只有时间依据残留时同样不能让新录像复用基名。
        std::fs::write(dir.join("room (2).chat.map.json"), b"{}").unwrap();
        let second = dir.join("room (2).mp4");
        assert!(recording_stem_in_use(&second).unwrap());
        assert_eq!(
            reserve_unique_path(&base).expect("第三个基名"),
            dir.join("room (3).mp4")
        );
        // 用户自取的导出副本不按同名规则占基名，也不会被当成受管归档。
        std::fs::write(dir.join("room.export-1.chat.raw.jsonl"), b"export").unwrap();
        assert!(!recording_stem_in_use(&dir.join("room (4).mp4")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "P2-12 性能模拟，按需运行"]
    fn p2_12_stem_scan_with_ten_thousand_files() {
        let dir = std::env::temp_dir().join(format!("omnirec-stem-bench-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..10_000 {
            std::fs::write(dir.join(format!("other-{index}.mp4")), b"x").unwrap();
        }
        let probe = dir.join("new-recording.mp4");
        let started = std::time::Instant::now();
        for _ in 0..20 {
            assert!(!recording_stem_in_use(&probe).unwrap());
        }
        eprintln!(
            "10k files: recording_stem_in_use avg {:?}",
            started.elapsed() / 20
        );
        let started = std::time::Instant::now();
        let reserved = reserve_unique_path(&probe).unwrap();
        eprintln!("10k files: reserve_unique_path {:?}", started.elapsed());
        assert!(reserved.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn budget_shrinks_with_long_dirs() {
        assert_eq!(stem_budget(Path::new("/tmp"), "mp4"), MAX_STEM_CHARS);
        let deep = format!("/tmp/{}", "a".repeat(210));
        let expected =
            MAX_PATH_UTF16 - utf16_len(&deep) - 1 - utf16_len("mp4") - RESERVED_SUFFIX_UTF16;
        assert_eq!(stem_budget(Path::new(&deep), "mp4"), expected);
        assert!(
            expected < 24,
            "深目录预算应低于旧的 24 抬底值，不能突破 260"
        );
    }

    #[test]
    fn budget_counts_utf16_units_for_chinese_and_surrogate_pairs() {
        let base = format!("/{}", "a".repeat(150));
        let chinese = PathBuf::from(format!("{base}/中"));
        let emoji = PathBuf::from(format!("{base}/😀"));
        // 中文占 1 个 UTF-16 码元；代理对 emoji 占 2 个，整体预算少 1。
        assert!(stem_budget(&chinese, "mp4") < MAX_STEM_CHARS);
        assert_eq!(stem_budget(&emoji, "mp4") + 1, stem_budget(&chinese, "mp4"));
        let clipped = truncate_utf16("a😀b", 2);
        assert_eq!(clipped, "a");
        assert_eq!(truncate_utf16("a😀b", 3), "a😀");
    }

    #[test]
    fn deep_directories_keep_sidecars_within_windows_max_path() {
        let title = "标".repeat(60);
        let parts = NameParts {
            platform_id: "bilibili",
            platform: "哔哩哔哩",
            host: "主播",
            title: &title,
            area: "",
            room_key: "1",
            qn: 10_000,
        };
        for depth in [190usize, 210usize] {
            // 模拟 Windows 深目录：总长度精确 depth（分隔符无论 / 或 \ 都占 1 码元）。
            let dir = format!("/{}", "a".repeat(depth - 1));
            let budget = stem_budget(Path::new(&dir), "mp4");
            let stem =
                render(DEFAULT_TEMPLATE, &parts, 1_791_366_450, false, budget).expect("render");
            assert!(!stem.is_empty());
            let main = format!("{dir}/{stem}.mp4");
            assert!(
                main.encode_utf16().count() + utf16_len(".clip01.danmaku.profile.json") <= 260,
                "depth={depth} main+profile={} main={main}",
                main.encode_utf16().count() + utf16_len(".clip01.danmaku.profile.json")
            );
            assert!(
                main.encode_utf16().count() + utf16_len(".part0000.omnirec-ts") <= 260,
                "depth={depth} main+part={} main={main}",
                main.encode_utf16().count() + utf16_len(".part0000.omnirec-ts")
            );

            let main_path = Path::new(&main);
            let profile_clip = main_path.with_extension("clip01.danmaku.profile.json");
            let part = PathBuf::from(crate::segment::part_name(main_path, 0));
            let recovery = part.with_extension("recovery-source.ts");
            for path in [&profile_clip, &part, &recovery] {
                let len = utf16_len(&path.to_string_lossy());
                assert!(
                    len <= 260,
                    "depth={depth} path len={len} > 260: {}",
                    path.display()
                );
            }
        }
    }
    #[test]
    fn timeline_sidecars_fit_windows_path_budget() {
        let title = "标".repeat(60);
        let parts = NameParts {
            platform_id: "bilibili",
            platform: "哔哩哔哩",
            host: "主播",
            title: &title,
            area: "",
            room_key: "1",
            qn: 10_000,
        };
        for depth in [190usize, 210usize] {
            let dir = format!("/{}", "a".repeat(depth - 1));
            let budget = stem_budget(Path::new(&dir), "mp4");
            let stem =
                render(DEFAULT_TEMPLATE, &parts, 1_791_366_450, false, budget).expect("render");
            let main = format!("{dir}/{stem}.mp4");
            let dedup_main = format!("{dir}/{stem} (999).mp4");
            let main_path = Path::new(&main);
            let dedup_path = Path::new(&dedup_main);
            for path in [
                main_path.with_extension("timeline.json"),
                main_path.with_extension("timeline-raw.jsonl"),
                main_path.with_extension("chat.raw.jsonl"),
                main_path.with_extension("chat.map.json"),
                dedup_path.with_extension("timeline.json"),
                dedup_path.with_extension("timeline-raw.jsonl"),
                dedup_path.with_extension("chat.raw.jsonl"),
                dedup_path.with_extension("chat.map.json"),
            ] {
                let len = utf16_len(&path.to_string_lossy());
                assert!(
                    len <= MAX_PATH_UTF16,
                    "depth={depth} path len={len} > {MAX_PATH_UTF16}: {}",
                    path.display()
                );
            }
            // 新增后缀连同去重后缀必须落在预留预算内，否则深目录会超 260。
            for suffix in [
                ".timeline.json",
                ".timeline-raw.jsonl",
                ".chat.raw.jsonl",
                ".chat.map.json",
                " (999).timeline-raw.jsonl",
                " (999).chat.raw.jsonl",
                " (999).chat.map.json",
            ] {
                assert!(
                    utf16_len(suffix) <= RESERVED_SUFFIX_UTF16,
                    "后缀 {suffix} 超预算"
                );
            }
        }
    }

    #[test]
    fn ultra_deep_directories_keep_non_empty_fallback_stem() {
        let title = "标".repeat(60);
        let parts = NameParts {
            platform_id: "bilibili",
            platform: "哔哩哔哩",
            host: "主播",
            title: &title,
            area: "",
            room_key: "1",
            qn: 10_000,
        };
        for depth in [222usize, 240usize, 300usize] {
            let dir = format!("/{}", "a".repeat(depth - 1));
            let budget = stem_budget(Path::new(&dir), "mp4");
            assert_eq!(budget, FALLBACK_STEM_UTF16, "超深目录应返回保底预算");
            assert!(budget > 0);
            let stem = render(DEFAULT_TEMPLATE, &parts, 1_791_366_450, false, budget)
                .expect("超深目录也应能渲染");
            assert!(!stem.is_empty(), "depth={depth} 不能产出空文件名");
            assert!(utf16_len(&stem) <= budget);
            assert!(
                !stem.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']),
                "stem 必须合法：{stem}"
            );
        }
    }
}
