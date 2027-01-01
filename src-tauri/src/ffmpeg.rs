use std::collections::HashSet;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use omnirec_ipc::FfmpegStatus;

/// 用户在设置里显式指定的 ffmpeg。启动时先于后处理恢复写入，
/// 保存设置时也会立刻更新，所有既有调用点无需感知。
static CONFIGURED: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
/// 烧录 ffmpeg 的 `ass` 探测结果；设置变化时清空。探测会启动子进程，
/// 不能在每次打开烧录弹窗/改参数时都重新扫描。
type ProbeCache<T> = Option<(T, Instant)>;
static ASS_FFMPEG: OnceLock<RwLock<ProbeCache<Option<PathBuf>>>> = OnceLock::new();
/// ffprobe 候选扫描也可能很慢（独立 ffmpeg、PATH 很长）；同样缓存。
static PROBE_BINARY: OnceLock<RwLock<ProbeCache<Option<String>>>> = OnceLock::new();
/// 配置写入序号：用于 `set_configured_path` 并发调用的“最后写入生效”判定。
static CONFIG_SEQ: AtomicU64 = AtomicU64::new(0);
/// 缓存代际：每次失效探测缓存或实际写入 `CONFIGURED` 后递增，
/// 防止 `is_runnable` 阻塞期间的并发 `cached_probe` 把旧路径结果回写进缓存。
static CONFIG_GENERATION: AtomicU64 = AtomicU64::new(0);
/// 负结果只缓存很短时间：用户运行期安装 ffmpeg-full 后，下一次预检应自动发现。
const TOOL_TIMEOUT: Duration = Duration::from_secs(5);
const ASS_SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_CACHE_TTL: Duration = Duration::from_secs(10);
#[cfg(test)]
static ASS_FILTER_CALLS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static RECORDING_PROBES: AtomicUsize = AtomicUsize::new(0);
/// 跨模块测试串行化对全局 CONFIGURED 的读写，避免并发测试互相关掉路径。
#[cfg(test)]
pub(crate) static CONFIG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn configured_slot() -> &'static RwLock<Option<PathBuf>> {
    CONFIGURED.get_or_init(|| RwLock::new(None))
}

fn ass_ffmpeg_slot() -> &'static RwLock<ProbeCache<Option<PathBuf>>> {
    ASS_FFMPEG.get_or_init(|| RwLock::new(None))
}

fn probe_binary_slot() -> &'static RwLock<ProbeCache<Option<String>>> {
    PROBE_BINARY.get_or_init(|| RwLock::new(None))
}

fn clear_probe_caches() {
    CONFIG_GENERATION.fetch_add(1, Ordering::SeqCst);
    *ass_ffmpeg_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    *probe_binary_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// 设置页保存的手动路径；传 None 恢复自动检测。
///
/// 这里不因为配置失效就清空它：设置页仍要显示用户填了什么，
/// 运行时由 `resolve` 回退到 PATH / 常见安装位置。
pub fn set_configured_path(path: Option<PathBuf>) {
    // 先登记本次写入序号并清空探测缓存：并发 cached_probe 只要看到旧代际就不能回写。
    // 同时让慢调用的旧 `is_runnable` 在返回后发现自己已经过期，不能覆盖后一次设置。
    let seq = CONFIG_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    clear_probe_caches();
    let normalized = path.map(|path| selection_candidate(&path));
    if let Some(candidate) = normalized.as_ref() {
        if is_ffmpeg(candidate) {
            tracing::info!(path = %candidate.display(), "使用手动指定的 ffmpeg");
        } else {
            tracing::warn!(
                path = %candidate.display(),
                "手动指定的 ffmpeg 不可用，将回退自动检测"
            );
        }
    }
    let mut slot = configured_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if CONFIG_SEQ.load(Ordering::SeqCst) != seq {
        tracing::debug!("ffmpeg 配置已被更新的设置覆盖，丢弃本次探测结果");
        return;
    }
    *slot = normalized;
    // 写入新路径后必须再次递增代际并清缓存：否则在 is_runnable 阻塞期间启动的
    // cached_probe 可能按旧 CONFIGURED 探出旧结果并写进新代际缓存。
    clear_probe_caches();
}

/// 写入已经过 `validate_selection` 验证的路径（设置保存路径专用，F-59）。
///
/// 不再重复启动 `ffmpeg -version` 子进程，只同步内存配置并清理探测缓存；
/// 空路径同样恢复自动检测。未经校验的启动加载仍必须走 `set_configured_path`。
pub fn set_validated_configured_path(path: Option<PathBuf>) {
    let seq = CONFIG_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    clear_probe_caches();
    let normalized = path.map(|path| selection_candidate(&path));
    if let Some(candidate) = normalized.as_ref() {
        tracing::info!(path = %candidate.display(), "使用已验证的手动 ffmpeg");
    }
    let mut slot = configured_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if CONFIG_SEQ.load(Ordering::SeqCst) != seq {
        tracing::debug!("ffmpeg 配置已被更新的设置覆盖，丢弃本次验证结果");
        return;
    }
    *slot = normalized;
    // 写入新路径后同步递增代际并清缓存，避免并发 cached_probe 回写旧路径结果。
    clear_probe_caches();
}

/// 手动配置的路径（已归一化为可执行文件，不是目录）。
pub fn configured_path() -> Option<PathBuf> {
    configured_slot()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// 在「手动配置 > PATH > 常见安装位置」中寻找可执行的 ffmpeg。
///
/// macOS 上从 Finder 启动的 GUI 进程，PATH 通常只有
/// `/usr/bin:/bin:/usr/sbin:/sbin`，Homebrew 的 `/opt/homebrew/bin`
/// 并不在其中，所以这里显式补几个候选目录，避免打包后「找不到 ffmpeg」。
pub fn resolve() -> Option<PathBuf> {
    resolve_with_source().map(|(path, _)| path)
}

/// 返回实际路径与来源：manual | path | candidate。
pub fn resolve_with_source() -> Option<(PathBuf, &'static str)> {
    // 每个候选最多 5 秒，PATH 很长时不能无限串行等下去。
    let deadline = Instant::now() + Duration::from_secs(8);
    if let Some(path) = configured_path() {
        if is_ffmpeg(&path) {
            return Some((path, "manual"));
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if Instant::now() >= deadline {
                tracing::warn!("扫描 PATH 查找 ffmpeg 超时");
                break;
            }
            let candidate = dir.join(exe_name());
            if is_ffmpeg(&candidate) {
                return Some((candidate, "path"));
            }
        }
    }

    for dir in extra_dirs() {
        if Instant::now() >= deadline {
            tracing::warn!("扫描常见目录查找 ffmpeg 超时");
            break;
        }
        let candidate = dir.join(exe_name());
        if is_ffmpeg(&candidate) {
            return Some((candidate, "candidate"));
        }
    }
    None
}

/// ffprobe 通常与 ffmpeg 同目录；但独立分发的 libass ffmpeg（例如 B 站客户端
/// 自带的单文件 ffmpeg）经常不带 ffprobe。此时必须继续扫描 PATH 与常见目录，
/// 否则用户按文档“指定带 libass 的 ffmpeg”后反而完全无法烧录。
pub fn probe_binary() -> Option<String> {
    // 并行收尾共享同一次检查，不能把一次系统繁忙导致的启动失败扩散到所有房间。
    static SCAN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SCAN.lock().unwrap_or_else(|e| e.into_inner());
    if crate::process::probes_stopped() {
        return None;
    }
    cached_probe_if(probe_binary_slot(), || {
        let ffmpeg = resolve();
        let candidates = probe_candidates(ffmpeg.as_deref());
        let installed = candidates.iter().any(|p| p.is_file());
        let deadline = Instant::now() + Duration::from_secs(8);
        let found = scan_probe(&candidates, deadline, installed, |path, timeout| {
            match crate::process::tool_status(
                crate::process::background(path).arg("-version"),
                timeout,
            ) {
                Ok(status) if status.success() => true,
                Ok(status) => {
                    tracing::warn!(?status, "ffprobe 版本检查退出异常");
                    false
                }
                Err(err) => {
                    tracing::warn!(%err,"ffprobe 版本检查未完成");
                    false
                }
            }
        })
        .map(|path| path.display().to_string());
        // 确实未安装时维持原来的短缓存。有候选但无法启动时下次重新检查。
        let cacheable = found.is_some() || !installed;
        (found, cacheable)
    })
}

pub async fn probe_binary_async() -> Option<String> {
    tokio::task::spawn_blocking(probe_binary)
        .await
        .ok()
        .flatten()
}

fn probe_exe_name() -> &'static str {
    if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    }
}

/// 按优先级列出 ffprobe 候选：ffmpeg 同目录 → PATH → 常见安装目录。
/// 只负责生成顺序，真正可执行性由 `first_runnable` 判断。
fn probe_candidates(ffmpeg: Option<&Path>) -> Vec<PathBuf> {
    let name = probe_exe_name();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |candidate: PathBuf| {
        if seen.insert(candidate.clone()) {
            out.push(candidate);
        }
    };
    if let Some(ffmpeg) = ffmpeg {
        push(ffmpeg.with_file_name(name));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            push(dir.join(name));
        }
    }
    for dir in extra_dirs() {
        push(dir.join(name));
    }
    out
}

#[cfg(all(test, unix))]
fn first_runnable(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    scan_probe(
        &candidates.into_iter().collect::<Vec<_>>(),
        Instant::now() + Duration::from_secs(30),
        true,
        |path, _| is_runnable(path),
    )
}

fn scan_probe(
    candidates: &[PathBuf],
    deadline: Instant,
    installed: bool,
    mut run: impl FnMut(&Path, Duration) -> bool,
) -> Option<PathBuf> {
    if !installed {
        return None;
    }
    for attempt in 0..2 {
        if attempt > 0
            && !crate::process::probes_stopped()
            && deadline.saturating_duration_since(Instant::now()) > Duration::from_millis(100)
        {
            std::thread::sleep(Duration::from_millis(100));
        }
        for path in candidates {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || crate::process::probes_stopped() {
                return None;
            }
            if path.is_file() && run(path, remaining.min(TOOL_TIMEOUT)) {
                return Some(path.clone());
            }
        }
    }
    None
}

/// 当前环境是否有可用的 libass `ass` 滤镜。
///
/// Homebrew 的普通 `ffmpeg` 不包含 libass；`ffmpeg-full` 才有。烧录前必须
/// 预检，否则会生成一个没有字幕的视频或直接失败。
pub fn supports_ass_filter() -> bool {
    resolve_for_ass().is_some()
}

/// 烧录专用：找一个真正带 `ass` 滤镜的 ffmpeg。
///
/// 优先使用用户明确配置的路径；其次尝试 keg-only 的 ffmpeg-full；最后才
/// 扫描 PATH 和常见安装位置。普通转封装仍然使用 `resolve()`，不会因为
/// 这里多探测一次就改变用户已经验证过的 ffmpeg。
pub fn resolve_for_ass() -> Option<PathBuf> {
    cached_probe(ass_ffmpeg_slot(), resolve_for_ass_uncached)
}

pub async fn resolve_for_ass_async() -> Option<PathBuf> {
    tokio::task::spawn_blocking(resolve_for_ass)
        .await
        .ok()
        .flatten()
}

fn cached_probe<T: Clone>(slot: &RwLock<ProbeCache<T>>, probe: impl Fn() -> T) -> T {
    cached_probe_if(slot, || (probe(), true))
}

fn cached_probe_if<T: Clone>(slot: &RwLock<ProbeCache<T>>, probe: impl Fn() -> (T, bool)) -> T {
    loop {
        let generation = CONFIG_GENERATION.load(Ordering::SeqCst);
        if let Some((cached, at)) = slot.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if at.elapsed() < PROBE_CACHE_TTL {
                return cached.clone();
            }
        }
        let (found, cacheable) = probe();
        let mut cache = slot.write().unwrap_or_else(|e| e.into_inner());
        if CONFIG_GENERATION.load(Ordering::SeqCst) == generation {
            *cache = cacheable.then(|| (found.clone(), Instant::now()));
            return found;
        }
    }
}

fn resolve_for_ass_uncached() -> Option<PathBuf> {
    let deadline = Instant::now() + ASS_SCAN_TIMEOUT;
    let mut seen = Vec::new();
    if let Some(path) = configured_path() {
        seen.push(path.clone());
        if filter_supported(&path, deadline) {
            return Some(path);
        }
    }
    for dir in ass_extra_dirs() {
        let candidate = dir.join(exe_name());
        if seen.contains(&candidate) {
            continue;
        }
        if filter_supported(&candidate, deadline) {
            return Some(candidate);
        }
        seen.push(candidate);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name());
            if seen.contains(&candidate) {
                continue;
            }
            if filter_supported(&candidate, deadline) {
                return Some(candidate);
            }
            seen.push(candidate);
        }
    }
    for dir in extra_dirs() {
        let candidate = dir.join(exe_name());
        if seen.contains(&candidate) {
            continue;
        }
        if filter_supported(&candidate, deadline) {
            return Some(candidate);
        }
        seen.push(candidate);
    }
    None
}

fn filter_supported(path: &Path, deadline: Instant) -> bool {
    #[cfg(test)]
    ASS_FILTER_CALLS.fetch_add(1, Ordering::Relaxed);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() || crate::process::probes_stopped() || !path.is_file() {
        return false;
    }
    let Ok(output) = crate::process::tool_probe(
        crate::process::background(path).args(["-hide_banner", "-filters"]),
        remaining.min(TOOL_TIMEOUT),
    ) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let _flags = parts.next();
        parts.next() == Some("ass")
    })
}

/// 供前端展示的绝对路径。
pub fn path_string() -> Option<String> {
    static DISPLAY: std::sync::Mutex<Option<DisplayProbe>> = std::sync::Mutex::new(None);
    let mut cached = DISPLAY.lock().unwrap_or_else(|e| e.into_inner());
    display_path_for(
        &mut cached,
        CONFIG_GENERATION.load(Ordering::SeqCst),
        Instant::now(),
        || resolve().map(|path| path.display().to_string()),
    )
}

struct DisplayProbe {
    generation: u64,
    at: Instant,
    path: Option<String>,
}

fn display_path_for(
    cached: &mut Option<DisplayProbe>,
    generation: u64,
    now: Instant,
    probe: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if let Some(previous) = cached.as_ref() {
        if previous.generation == generation
            && (previous.path.is_some()
                || now.duration_since(previous.at) < Duration::from_secs(30))
        {
            return previous.path.clone();
        }
    }
    let value = probe();
    *cached = Some(DisplayProbe {
        generation,
        at: now,
        path: value.clone(),
    });
    value
}

/// 设置页的状态行：当前实际路径、来源、版本，以及用户配置的原始路径。
pub fn status() -> FfmpegStatus {
    let configured = configured_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    // 只探测一次；缓存由 resolve_for_ass 负责。
    let ass = supports_ass_filter();
    match resolve_with_source() {
        Some((path, source)) => FfmpegStatus {
            configured,
            version: version_of(&path),
            path: Some(path.display().to_string()),
            source: source.into(),
            ass,
        },
        None => FfmpegStatus {
            configured,
            path: None,
            source: "missing".into(),
            version: None,
            ass,
        },
    }
}

/// 真正启动 ffmpeg 时用这个：解析成功就用绝对路径，否则退回裸名由 PATH 决定。
pub fn binary() -> String {
    match resolve() {
        Some(path) => {
            tracing::debug!(path = %path.display(), "使用 ffmpeg 可执行文件");
            path.display().to_string()
        }
        None => {
            tracing::warn!("未找到 ffmpeg 可执行文件，将直接按 PATH 调用");
            exe_name().to_string()
        }
    }
}

struct RecordingProbe {
    generation: u64,
    at: Instant,
    path: PathBuf,
    modified: std::time::SystemTime,
}

/// 同时开录或续录只做一次版本探测。仅录制路径使用这个缓存，设置页仍能主动复验。
/// 调用方应在进入启动提交区之前等待，避免文件系统和 -version 阻塞其他账号操作。
pub(crate) async fn recording_binary() -> PathBuf {
    static CACHE: tokio::sync::Mutex<Option<RecordingProbe>> = tokio::sync::Mutex::const_new(None);
    let mut cache = CACHE.lock().await;
    loop {
        let generation = CONFIG_GENERATION.load(Ordering::SeqCst);
        if let Some(hit) = cache.as_ref() {
            if hit.generation == generation
                && hit.at.elapsed() < PROBE_CACHE_TTL
                && recording_modified(&hit.path).await == Some(hit.modified)
                && CONFIG_GENERATION.load(Ordering::SeqCst) == generation
            {
                return hit.path.clone();
            }
        }
        #[cfg(test)]
        RECORDING_PROBES.fetch_add(1, Ordering::Relaxed);
        let found = tokio::task::spawn_blocking(resolve).await.ok().flatten();
        let modified = match &found {
            Some(path) => recording_modified(path).await,
            None => None,
        };
        // 探测期间可能已在设置中选择了其他程序。旧结果既不返回也不写入新代际。
        if CONFIG_GENERATION.load(Ordering::SeqCst) != generation {
            continue;
        }
        let path = found.unwrap_or_else(|| PathBuf::from(exe_name()));
        *cache = modified.map(|modified| RecordingProbe {
            generation,
            at: Instant::now(),
            path: path.clone(),
            modified,
        });
        return path;
    }
}

async fn recording_modified(path: &Path) -> Option<std::time::SystemTime> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    meta.modified().ok()
}

/// 校验用户在设置里填的路径：允许选目录（自动补 ffmpeg 文件名），
/// 但必须是绝对路径、真实存在的文件，而且真的能跑 `-version`。
pub fn validate_selection(raw: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() {
        return Err("请填写 ffmpeg 的绝对路径".into());
    }
    let candidate = selection_candidate(&path);
    if !candidate.exists() {
        return Err(format!("{} 不存在", candidate.display()));
    }
    if !candidate.is_file() {
        return Err(format!("{} 不是文件", candidate.display()));
    }
    let output = crate::process::tool_probe(
        crate::process::background(&candidate).arg("-version"),
        TOOL_TIMEOUT,
    )
    .map_err(|err| format!("无法启动 {}：{err}", candidate.display()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.lines().next().unwrap_or("").trim();
        return Err(if detail.is_empty() {
            format!("{} 无法运行 -version", candidate.display())
        } else {
            format!("{} 不是可用的 ffmpeg：{detail}", candidate.display())
        });
    }
    if !has_ffmpeg_banner(&output.stdout) {
        return Err(format!("{} 不是 FFmpeg 可执行文件", candidate.display()));
    }
    // 不 canonicalize：Homebrew 的 /opt/homebrew/bin/ffmpeg 是符号链接，
    // 解析到 Cellar/版本号后，brew upgrade 会让配置直接失效。保留用户选的稳定入口。
    Ok(candidate)
}

/// 用户可能选到目录，也可能直接选可执行文件；统一归一化成文件路径。
fn selection_candidate(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join(exe_name())
    } else {
        path.to_path_buf()
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

fn extra_dirs() -> Vec<PathBuf> {
    let mut dirs = if cfg!(target_os = "macos") {
        vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
        ]
    } else if cfg!(windows) {
        vec![
            PathBuf::from(r"C:\ffmpeg\bin"),
            PathBuf::from(r"C:\Program Files\ffmpeg\bin"),
        ]
    } else {
        vec![PathBuf::from("/usr/bin"), PathBuf::from("/usr/local/bin")]
    };
    // 普通 ffmpeg 的安装位置找不到时，ffmpeg-full 也能支撑录制的全部 ffmpeg 调用。
    dirs.extend(ass_extra_dirs());
    dirs
}

/// ffmpeg-full 的 keg-only 路径。普通 `ffmpeg` 不含 libass，烧录需要这一份。
fn ass_extra_dirs() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        vec![
            PathBuf::from("/opt/homebrew/opt/ffmpeg-full/bin"),
            PathBuf::from("/usr/local/opt/ffmpeg-full/bin"),
        ]
    } else if cfg!(windows) {
        vec![
            PathBuf::from(r"C:\ffmpeg-full\bin"),
            PathBuf::from(r"C:\Program Files\ffmpeg-full\bin"),
        ]
    } else {
        Vec::new()
    }
}

fn version_of(path: &Path) -> Option<String> {
    let output = crate::process::tool_probe(
        crate::process::background(path).arg("-version"),
        TOOL_TIMEOUT,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if line.is_empty() {
        None
    } else {
        Some(line.chars().take(160).collect())
    }
}

fn has_ffmpeg_banner(stdout: &[u8]) -> bool {
    String::from_utf8_lossy(stdout)
        .lines()
        .any(|line| line.starts_with("ffmpeg version "))
}

fn is_ffmpeg(path: &Path) -> bool {
    if crate::process::probes_stopped() || !path.is_file() {
        return false;
    }
    crate::process::tool_probe(
        crate::process::background(path).arg("-version"),
        TOOL_TIMEOUT,
    )
    .is_ok_and(|output| output.status.success() && has_ffmpeg_banner(&output.stdout))
}

#[cfg(all(test, unix))]
fn is_runnable(path: &Path) -> bool {
    if crate::process::probes_stopped() || !path.is_file() {
        return false;
    }
    crate::process::tool_status(
        crate::process::background(path).arg("-version"),
        TOOL_TIMEOUT,
    )
    .map(|status| status.success())
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn transient_tool_failure_is_retried_once_and_never_cached_as_missing() {
        use super::*;
        let cache = RwLock::new(None);
        assert_eq!(cached_probe_if(&cache, || (None::<u8>, false)), None);
        assert!(cache.read().unwrap().is_none());
        assert_eq!(cached_probe_if(&cache, || (Some(1), true)), Some(1));
        assert_eq!(
            cached_probe_if(&cache, || panic!("successful scan should be shared")),
            Some(1)
        );
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        let mut calls = 0;
        let result = scan_probe(
            std::slice::from_ref(&path),
            Instant::now() + Duration::from_secs(4),
            true,
            |_, timeout| {
                assert!(timeout <= Duration::from_secs(4));
                calls += 1;
                calls == 2
            },
        );
        assert_eq!(result.as_ref(), Some(&path));
        assert_eq!(calls, 2);
        assert!(scan_probe(&[path], Instant::now(), true, |_, _| panic!(
            "deadline exceeded"
        ))
        .is_none());
    }

    #[test]
    fn display_polling_probes_once_per_configuration() {
        let mut cache = None;
        let now = Instant::now();
        assert_eq!(super::display_path_for(&mut cache, 0, now, || None), None);
        for _ in 0..6 {
            assert_eq!(
                super::display_path_for(&mut cache, 0, now + Duration::from_secs(12), || panic!(
                    "repeated probe"
                )),
                None
            );
        }
        assert_eq!(
            super::display_path_for(&mut cache, 0, now + Duration::from_secs(31), || Some(
                "installed".into()
            ))
            .as_deref(),
            Some("installed")
        );
        assert_eq!(
            super::display_path_for(&mut cache, 1, now, || Some("new".into())).as_deref(),
            Some("new")
        );
    }

    use super::*;

    #[test]
    fn selection_keeps_executable_and_expands_directory() {
        let dir = std::env::temp_dir();
        assert_eq!(selection_candidate(&dir), dir.join(exe_name()));
        let file = dir.join(exe_name());
        assert_eq!(selection_candidate(&file), file);
    }

    #[test]
    fn relative_paths_are_rejected() {
        assert!(validate_selection("ffmpeg").is_err());
        assert!(validate_selection("").is_err());
    }

    #[test]
    fn ffmpeg_banner_distinguishes_ffprobe_and_other_tools() {
        assert!(has_ffmpeg_banner(
            b"ffmpeg version 8.0\r\nconfiguration: ..."
        ));
        assert!(!has_ffmpeg_banner(b"ffprobe version 8.0\r\n"));
        assert!(!has_ffmpeg_banner(b"wrapper version 1.0\n"));
    }

    #[test]
    fn ass_filter_resolution_is_cached() {
        let _guard = CONFIG_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set_configured_path(None);
        ASS_FILTER_CALLS.store(0, Ordering::Relaxed);
        let first = resolve_for_ass();
        let first_calls = ASS_FILTER_CALLS.load(Ordering::Relaxed);
        let second = resolve_for_ass();
        let second_calls = ASS_FILTER_CALLS.load(Ordering::Relaxed);
        assert_eq!(first, second);
        assert_eq!(
            first_calls, second_calls,
            "第二次 resolve_for_ass 必须命中缓存，不能重新探测"
        );
    }

    #[test]
    fn validated_configured_path_syncs_empty_and_valid_state() {
        let _guard = CONFIG_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        });
        std::fs::write(&exe, b"placeholder").unwrap();
        set_validated_configured_path(Some(exe.clone()));
        assert_eq!(configured_path(), Some(exe));
        set_validated_configured_path(None);
        assert_eq!(configured_path(), None);
    }

    #[cfg(unix)]
    #[test]
    fn validate_then_validated_configured_path_does_not_probe_again() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = CONFIG_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("probe.log");
        let script = dir.path().join("ffmpeg");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"-version\" ]; then echo 'ffmpeg version 9.9'; fi\n",
                log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let probes = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let validated = validate_selection(&script.to_string_lossy()).expect("校验假 ffmpeg");
        assert_eq!(probes(), 1);
        set_validated_configured_path(Some(validated.clone()));
        assert_eq!(configured_path(), Some(validated));
        assert_eq!(probes(), 1, "预校验路径应用后不得再起一次 -version");
        set_validated_configured_path(None);
        assert_eq!(configured_path(), None);
        assert_eq!(probes(), 1);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recording_probe_coalesces_and_rechecks_changes_during_a_scan() {
        use std::os::unix::fs::PermissionsExt;
        // 配置和探测计数是进程级的，不能影响其他测试中正在启动的 FFmpeg。
        const CHILD: &str = "OMNIREC_TEST_RECORDING_PROBE";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .args([
                    "--exact",
                    "ffmpeg::tests::recording_probe_coalesces_and_rechecks_changes_during_a_scan",
                ])
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let write_tool = |name: &str, wait: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!(
                "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit 1\necho \"$1\" >> calls\n{wait}\necho 'ffmpeg version 9.9'\n"
            )).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let first = write_tool("first", "while [ ! -f resume ]; do sleep 0.02; done");
        let second = write_tool("second", "");
        set_validated_configured_path(Some(first));
        let launches = (0..100)
            .map(|_| tokio::spawn(recording_binary()))
            .collect::<Vec<_>>();
        let log = dir.path().join("calls");
        tokio::time::timeout(Duration::from_secs(3), async {
            while !log.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // 慢探测不能持有账号写锁。恢复前切换路径，排队房间必须拿到最新配置。
        {
            let _guard = crate::account::credential_write_guard();
            set_validated_configured_path(Some(second.clone()));
            std::fs::write(dir.path().join("resume"), b"").unwrap();
        }
        for task in launches {
            assert_eq!(task.await.unwrap(), second);
        }
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "-version\n-version\n"
        );
        std::fs::remove_file(&second).unwrap();
        assert_ne!(recording_binary().await, second);
        let third = write_tool("third", "");
        set_validated_configured_path(Some(third.clone()));
        assert_eq!(recording_binary().await, third);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 3);
    }

    #[test]
    fn probe_candidates_put_ffmpeg_sibling_first() {
        let candidates = probe_candidates(Some(Path::new("/opt/ffmpeg/bin/ffmpeg")));
        let expected = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        assert_eq!(
            candidates.first().and_then(|path| path.file_name()),
            Some(std::ffi::OsStr::new(expected))
        );
        // PATH/常见目录至少会补一些候选；不能只剩同目录一个。
        assert!(!candidates.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn probe_falls_back_to_a_later_candidate() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("omnirec-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join("ffprobe");
        std::fs::write(&probe, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&probe).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&probe, perms).unwrap();
        let candidates = vec![dir.join("missing").join("ffprobe"), probe.clone()];
        assert_eq!(first_runnable(candidates), Some(probe));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
