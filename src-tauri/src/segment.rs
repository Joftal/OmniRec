//! 录制分片：ffmpeg 的 segment muxer 每 5 分钟切一个 mpegts 文件，
//! 进程被杀最多丢最后一片。收尾时用 concat demuxer 无转码合成单个 mp4。
//!
//! 为什么是 mpegts 而不是 fmp4：见 docs/26 §4.2 —— ffmpeg 9 从网络流转 fmp4
//! 会写出缺 tfhd 的 moof，hls.js 直接报 mediaSourceRequiresReset；mpegts 既能
//! 单独播放，也能按字节拼接，是「崩溃可救」的容器。
//!
//! 分片使用保留扩展名，用户自定义命名的 TS 成品也可安全地与分片放在同一目录。
//! 命名约定：最终文件 [时间][主播][标题].mp4，分片 [时间][主播][标题].part0000.omnirec-ts，
//! 合并在同一目录下完成，不额外建临时目录（用户能在 Finder 里一眼看出残留）。

use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::ffmpeg;

mod splice;
pub(crate) mod ts_clock;
pub(crate) use splice::{whole_part_playable, Prepared};

/// 单片时长：1080p 约 250 MB，崩溃最多丢 5 分钟。
pub const SEGMENT_SECONDS: u32 = 300;

const PART_SUFFIX: &str = ".omnirec-ts";

/// ffmpeg 的 segment 模板：把 %04d 交给 ffmpeg 展开。
pub fn parts_pattern(final_path: &Path) -> String {
    let stem = stem_of(final_path).replace('%', "%%");
    format!("{stem}.part%04d{PART_SUFFIX}")
}

/// 某一片的名字（构造分片、裁剪重封装与测试共用）。
pub fn part_name(final_path: &Path, index: u32) -> String {
    format!("{}.part{index:04}{PART_SUFFIX}", stem_of(final_path))
}

fn stem_of(final_path: &Path) -> String {
    final_path.with_extension("").display().to_string()
}

/// 收集本次录制的全部分片，按编号升序（字典序等于编号序，因为补了零）。
pub fn collect_parts(final_path: &Path) -> Vec<PathBuf> {
    collect_parts_range(final_path, 0, None)
}

/// 只收集编号在 `[start, end)` 里的分片：`end=None` 表示到末尾。
///
/// 分割录制时同一个 ffmpeg 持续写 `partNNNN.omnirec-ts`，收尾按范围把不同的
/// 片段合并成各自的成品，因此不能再无脑合并全部。
pub fn collect_parts_range(final_path: &Path, start: u32, end: Option<u32>) -> Vec<PathBuf> {
    let mut parts = collect_all_parts(final_path);
    parts.retain(|part| {
        let index = part_index(part).unwrap_or(u32::MAX);
        index >= start && end.is_none_or(|end| index < end)
    });
    parts
}

/// 分片文件名的编号；不是本场分片时返回 None。
pub fn part_index(part: &Path) -> Option<u32> {
    let name = part.file_name()?.to_str()?;
    let (_, digits) = name.rsplit_once(".part")?;
    parse_part_digits(digits.strip_suffix(PART_SUFFIX)?)
}

/// ffmpeg 的 `%04d` 只会写出 0000…9999，以及 10000 起的五位数字；
/// `part1.omnirec-ts`、`part00001.omnirec-ts` 都不是本场产物，超过 u32 的编号也不能收。
fn parse_part_digits(digits: &str) -> Option<u32> {
    if digits.len() < 4 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if digits.len() > 4 && digits.starts_with('0') {
        return None;
    }
    digits.parse().ok()
}

/// 本场分片里最大的编号 + 1：续录时从这里接着编号，
/// 即使前面的分片已经被分割流程删掉也不会覆盖旧片。
pub fn next_part_index(final_path: &Path) -> u32 {
    collect_all_parts(final_path)
        .iter()
        .filter_map(|part| part_index(part))
        .max()
        .map_or(0, |index| index.saturating_add(1))
}

fn collect_all_parts(final_path: &Path) -> Vec<PathBuf> {
    let mut parts: Vec<_> = part_entries(final_path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect();
    // 编号补零，字典序在超过 9999 后会错（part10000 < part9999）。
    parts.sort_by_key(|part| part_index(part).unwrap_or(u32::MAX));
    parts
}

/// Only skip an empty recording attempt when its directory was read successfully.
pub(crate) fn confirmed_no_parts(path: &Path) -> bool {
    matches!(has_parts(path), Ok(false))
}

pub(crate) fn has_parts(path: &Path) -> std::io::Result<bool> {
    Ok(part_entries(path)?.next().transpose()?.is_some())
}

fn part_entries(path: &Path) -> std::io::Result<impl Iterator<Item = std::io::Result<PathBuf>>> {
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    let prefix = format!("{stem}.part");
    Ok(std::fs::read_dir(parent)?.filter_map(move |entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return Some(Err(err)),
        };
        let name = entry.file_name();
        let digits = name
            .to_str()?
            .strip_prefix(&prefix)?
            .strip_suffix(PART_SUFFIX)?;
        parse_part_digits(digits)?;
        Some(Ok(entry.path()))
    }))
}

/// 合并分片为 mp4：-c copy 不转码，几分钟的录像一两秒完成。
///
/// 原始分片由调用方在历史登记后清理。
#[cfg(test)]
pub async fn merge(final_path: &Path) -> Result<u64, String> {
    merge_range(final_path, final_path, 0, None).await
}

/// 合并指定范围的分片到 `output`。
///
/// `final_path` 是分片基名（决定 `partNNNN.omnirec-ts` 的查找位置），`output`
/// 是这一段的成品路径。成功后保留输入分片，等待调用方登记成品。
pub async fn merge_range(
    final_path: &Path,
    output: &Path,
    start: u32,
    end: Option<u32>,
) -> Result<u64, String> {
    merge_range_with_clock(final_path, output, start, end, false).await
}

pub(crate) async fn merge_range_with_clock(
    final_path: &Path,
    output: &Path,
    start: u32,
    end: Option<u32>,
    continuous: bool,
) -> Result<u64, String> {
    merge_parts_with_clock(
        &collect_parts_range(final_path, start, end),
        output,
        continuous,
    )
    .await
}

// FLV 的时钟只有毫秒精度：TS 内相差一两个 tick 的音频包写出时可能变成
// 同一个 DTS。只推迟间隔不足 1ms 的时间戳，同时平移对应 PTS，音频保持流拷贝。
pub(super) fn flv_audio_timestamps() -> String {
    let adjust =
        "if(eq(N,0)+eq(DTS,NOPTS)+eq(PREV_OUTDTS,NOPTS),0,max(0,PREV_OUTDTS+ceil(0.001/TB)-DTS))";
    format!("setts=dts='DTS+{adjust}':pts='if(eq(PTS,NOPTS),PTS,PTS+{adjust})'")
}

pub(crate) async fn merge_parts(parts: &[PathBuf], output: &Path) -> Result<u64, String> {
    merge_parts_with_clock(parts, output, false).await
}

async fn merge_parts_with_clock(
    parts: &[PathBuf],
    output: &Path,
    continuous: bool,
) -> Result<u64, String> {
    if parts.is_empty() {
        return Err("没有分片".into());
    }
    if crate::process::shutting_down() {
        return Err("应用正在退出，已取消分片合并".into());
    }
    // 已经非空的成品说明上一次合并成功但还没来得及删分片/写清单。
    // 直接报错让调用方复用，别把完整文件覆盖成一次新的（可能残缺的）合并。
    if let Ok(meta) = tokio::fs::metadata(output).await {
        if meta.len() > 0 {
            return Err("合并目标已存在且非空".into());
        }
    }
    let started = std::time::Instant::now();
    let total: u64 = parts
        .iter()
        .filter_map(|part| std::fs::metadata(part).ok())
        .map(|meta| meta.len())
        .sum();
    tracing::debug!(
        target: "omnirec_lib::segment",
        path = %output.display(),
        parts = parts.len(),
        bytes = total,
        "开始合并分片"
    );
    let scratch = tempfile::Builder::new()
        .prefix(".omnirec-merge-")
        .tempdir_in(output.parent().unwrap_or(Path::new(".")))
        .map_err(|err| format!("创建合成临时目录失败：{err}"))?;
    let list = scratch.path().join("inputs.txt");
    let mut body = String::new();
    let durations = if continuous && parts.len() > 1 {
        let inputs = parts.to_vec();
        tokio::task::spawn_blocking(move || ts_clock::durations(&inputs))
            .await
            .map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    for (index, part) in parts.iter().enumerate() {
        // concat 清单按清单所在目录解析相对路径；媒体目录若曾是相对路径，
        // 会把目录拼两次。这里统一写绝对路径，再转义单引号。
        let absolute = std::path::absolute(part).unwrap_or_else(|_| part.clone());
        let text = absolute.display().to_string().replace('\u{27}', "'\\''");
        body.push_str(&format!("file '{text}'\n"));
        if let Some(Some(us)) = durations.get(index) {
            body.push_str(&format!(
                "duration {}.{:06}\n",
                us / 1_000_000,
                us % 1_000_000
            ));
        }
    }
    tokio::fs::write(&list, body)
        .await
        .map_err(|err| format!("写合并清单失败：{err}"))?;

    // 先写临时文件，成功后再改名到成品。否则「ffmpeg 已经写完、分片删了
    // 一半」时崩溃，下次恢复会把剩余分片当成完整范围重新合并，覆盖掉本来
    // 完好的成品。临时文件保留原扩展名，让 ffmpeg 选对封装器。
    let staging = scratch
        .path()
        .join("output")
        .with_extension(output.extension().unwrap_or_default());
    let mut command = crate::process::background_async(ffmpeg::binary());
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-f")
        .arg("concat")
        .arg("-safe")
        .arg("0")
        .arg("-i")
        .arg(&list)
        .arg("-c")
        .arg("copy");
    if staging.extension().is_some_and(|ext| ext == "flv") {
        command.arg("-bsf:a").arg(flv_audio_timestamps());
    }
    // faststart 只对 MP4 系容器有意义；给 FLV/TS/MKV 传会被 ffmpeg 拒绝。
    if matches!(
        staging.extension().and_then(|ext| ext.to_str()),
        Some("mp4" | "mov" | "m4v")
    ) {
        command.arg("-movflags").arg("+faststart");
    }
    let run = crate::process::media_probe(
        command
            .arg(&staging)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
        std::time::Duration::from_secs(600),
    )
    .await;
    let run = match run {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
            return Err("应用正在退出，已取消分片合并".into())
        }
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => return Err("合并超时".into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("未找到 ffmpeg，请检查安装或稍后在设置中指定路径。".into())
        }
        Err(err) => return Err(format!("启动 ffmpeg 失败：{err}")),
    };
    if !run.status.success() {
        return Err(format!(
            "合并失败：{}",
            tail(&String::from_utf8_lossy(&run.stderr), 240)
        ));
    }
    let size = tokio::fs::metadata(&staging)
        .await
        .map_err(|e| e.to_string())?
        .len();
    if size == 0 {
        return Err("合并产物为空".into());
    }
    tokio::fs::rename(&staging, output)
        .await
        .map_err(|err| format!("提交合成成品失败：{err}"))?;
    tracing::info!(
        target: "omnirec_lib::segment",
        path = %output.display(),
        parts = parts.len(),
        bytes = size,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "分片合并完成"
    );
    Ok(size)
}

/// 兜底：把分片按字节拼成单个 .ts。
///
/// mpegts 是自同步的流式容器，字节级拼接仍然可播——比「合并失败只剩一堆分片」强。
#[cfg(test)]
pub async fn fallback_concat(final_path: &Path) -> Result<(PathBuf, u64), String> {
    fallback_concat_range(final_path, final_path, 0, None).await
}

/// 把指定范围的分片按字节拼成单个 .ts，目标名由 `output` 决定。
pub async fn fallback_concat_range(
    final_path: &Path,
    output: &Path,
    start: u32,
    end: Option<u32>,
) -> Result<(PathBuf, u64), String> {
    fallback_concat_parts(&collect_parts_range(final_path, start, end), output).await
}

async fn fallback_concat_parts(parts: &[PathBuf], output: &Path) -> Result<(PathBuf, u64), String> {
    if parts.is_empty() {
        return Err("没有分片".into());
    }
    let target = output.with_extension("ts");
    tracing::warn!(
        target: "omnirec_lib::segment",
        path = %output.display(),
        parts = parts.len(),
        "改用字节拼接分片"
    );
    // Only release input parts once the caller has recorded the actual fallback path.
    let staging = tempfile::NamedTempFile::new_in(output.parent().unwrap_or(Path::new(".")))
        .map_err(|e| e.to_string())?;
    let mut out = tokio::fs::File::from_std(staging.reopen().map_err(|e| e.to_string())?);
    let mut size = 0;
    for part in parts {
        if crate::process::shutting_down() {
            return Err("应用正在退出，已取消分片拼接".into());
        }
        let mut src = tokio::fs::File::open(part)
            .await
            .map_err(|e| e.to_string())?;
        size += tokio::io::copy(&mut src, &mut out)
            .await
            .map_err(|e| e.to_string())?;
    }
    out.sync_all().await.map_err(|e| e.to_string())?;
    drop(out);
    if size == 0 {
        return Err("拼接产物为空".into());
    }
    let output = output.to_owned();
    let target = tokio::task::spawn_blocking(move || {
        let alternatives = (2..=1000).map(|index| {
            target.with_file_name(format!(
                "{} ({index}).ts",
                target.file_stem().unwrap_or_default().to_string_lossy()
            ))
        });
        let candidates = std::iter::once(target.clone()).chain(alternatives);
        crate::post::publish_staged_output(&output, staging.into_temp_path(), candidates)
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| err.to_string())?;
    tracing::info!(
        target: "omnirec_lib::segment",
        path = %target.display(),
        bytes = size,
        "字节拼接完成"
    );
    Ok((target, size))
}

/// 崩溃时可能有一个写到一半的尾片。先验证它，必要时用严格验证过的
/// 副本替代合并输入，并保留原始分片供手工恢复。
/// 当存在多个分片且尾片为 0 字节、缺头或有效媒体不足 500ms 无法修复时，
/// 清理空尾片或转存非空损坏尾片后继续合并前面全部健康分片，不阻断整场恢复。
pub(crate) async fn recover_interrupted_range(
    base: &Path,
    output: &Path,
    start: u32,
    end: Option<u32>,
    continuous: bool,
) -> Result<(PathBuf, u64), String> {
    let mut parts = collect_parts_range(base, start, end);
    if parts.is_empty() {
        return Err("没有可恢复的分片".into());
    }
    // 刚切出新分片瞬间断电/强杀常留下 0 字节尾片：有多片时直接删空尾片继续恢复前序健康分片。
    while parts.len() > 1
        && parts
            .last()
            .is_some_and(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() == 0))
    {
        if let Some(empty_tail) = parts.pop() {
            let _ = tokio::fs::remove_file(&empty_tail).await;
            tracing::warn!(
                path = %empty_tail.display(),
                remaining = parts.len(),
                "中断尾片为 0 字节，已清理并继续恢复前序健康分片"
            );
        }
    }
    if parts.len() == 1 && std::fs::metadata(&parts[0]).is_ok_and(|meta| meta.len() == 0) {
        return Err("中断分片为 0 字节，没有可验证的媒体前缀".into());
    }

    let ffmpeg = ffmpeg::binary();
    let mut scratch = None;
    let tail_path = parts.last().expect("分片列表非空").clone();
    if let Some(prefix_us) = damaged_tail_prefix_us(&ffmpeg, &tail_path).await? {
        let folder = tempfile::Builder::new()
            .prefix(".omnirec-recovery-")
            .tempdir_in(output.parent().unwrap_or(Path::new(".")))
            .map_err(|err| format!("无法创建恢复目录：{err}"))?;
        let repaired = folder.path().join("tail.ts");
        let repair_result = repair_damaged_tail(&ffmpeg, &tail_path, &repaired, prefix_us).await;
        match repair_result {
            Ok(()) => {
                let original = tail_path.clone();
                let kept = tokio::task::spawn_blocking(move || preserve_damaged_tail(&original))
                    .await
                    .map_err(|err| err.to_string())?
                    .map_err(|err| format!("无法保留中断原始分片：{err}"))?;
                tracing::warn!(path = %kept.display(), "已恢复可播放尾片，保留了中断原件");
                *parts.last_mut().expect("分片列表非空") = repaired;
                scratch = Some(folder);
            }
            Err(err) if parts.len() > 1 => {
                let original = tail_path.clone();
                let kept = tokio::task::spawn_blocking(move || preserve_damaged_tail(&original))
                    .await
                    .map_err(|join_err| join_err.to_string())?
                    .map_err(|io_err| format!("无法保留中断原始分片：{io_err}"))?;
                parts.pop();
                tracing::warn!(
                    path = %kept.display(),
                    reason = %err,
                    remaining = parts.len(),
                    "中断尾片不可修复，已保留原件并继续恢复前序健康分片"
                );
            }
            Err(err) => return Err(err),
        }
    }

    let result = match merge_parts_with_clock(&parts, output, continuous).await {
        Ok(bytes) => Ok((output.to_path_buf(), bytes)),
        Err(err) if continuous => Err(err),
        Err(err) => {
            tracing::warn!(%err, path = %output.display(), "恢复分片合成失败，改用字节拼接");
            fallback_concat_parts(&parts, output).await
        }
    };
    drop(scratch);
    result
}

async fn repair_damaged_tail(
    ffmpeg: &str,
    tail: &Path,
    repaired: &Path,
    prefix_us: u64,
) -> Result<(), String> {
    remux_recovery_tail(ffmpeg, tail, repaired, None).await?;
    if let Some(remaining_us) = damaged_tail_prefix_us(ffmpeg, repaired).await? {
        // 解码出错时，音频时钟可能已超过最后可用视频帧，留出回退余量。
        let cutoff_us = prefix_us.min(remaining_us).saturating_sub(500_000);
        if cutoff_us == 0 {
            return Err("中断分片没有可验证的媒体前缀".into());
        }
        remux_recovery_tail(ffmpeg, tail, repaired, Some(cutoff_us)).await?;
        if damaged_tail_prefix_us(ffmpeg, repaired).await?.is_some() {
            return Err("中断分片的可播放前缀未通过解码校验".into());
        }
    }
    Ok(())
}

/// 返回损坏前最后一次报告的媒体时间。进程未完成验证时直接报错。
async fn damaged_tail_prefix_us(ffmpeg: &str, path: &Path) -> Result<Option<u64>, String> {
    let output = crate::process::media_probe(
        crate::process::background_async(ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-err_detect",
                "explode",
                "-i",
            ])
            .arg(path)
            .args([
                "-map",
                "0:V:0?",
                "-map",
                "0:a:0?",
                "-fps_mode:v",
                "passthrough",
                "-enc_time_base:v",
                "demux",
                "-progress",
                "pipe:1",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        std::time::Duration::from_secs(180),
    )
    .await
    .map_err(|err| format!("中断分片校验未完成：{err}"))?;
    let progress = String::from_utf8_lossy(&output.stdout);
    let time_us = progress
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("out_time_us=")?.parse::<u64>().ok())
        .unwrap_or(0);
    if output.status.success() && time_us > 0 {
        Ok(None)
    } else {
        Ok(Some(time_us))
    }
}

async fn remux_recovery_tail(
    ffmpeg: &str,
    original: &Path,
    repaired: &Path,
    cutoff_us: Option<u64>,
) -> Result<(), String> {
    let mut command = crate::process::background_async(ffmpeg);
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-fflags",
            "+discardcorrupt",
            "-i",
        ])
        .arg(original);
    if let Some(cutoff_us) = cutoff_us {
        command
            .arg("-t")
            .arg(format!("{:.6}", cutoff_us as f64 / 1_000_000.0));
    }
    let output = crate::process::media_probe(
        command
            .args([
                "-map", "0:V:0?", "-map", "0:a:0?", "-c", "copy", "-f", "mpegts",
            ])
            .arg(repaired)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
        std::time::Duration::from_secs(60),
    )
    .await
    .map_err(|err| format!("中断尾片转封装未完成：{err}"))?;
    if !output.status.success() {
        return Err(format!(
            "中断尾片转封装失败：{}",
            tail(&String::from_utf8_lossy(&output.stderr), 240)
        ));
    }
    Ok(())
}

fn preserve_damaged_tail(path: &Path) -> std::io::Result<PathBuf> {
    let kept = recovery_copy_path(path);
    let _names = crate::filename::lock_recording_names();
    match std::fs::symlink_metadata(&kept) {
        Ok(meta)
            if meta.is_file()
                && crate::fsutil::file_sha256(path)? == crate::fsutil::file_sha256(&kept)? => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "已有同名文件，无法确认其为中断原件",
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            crate::post::publish_copy(std::fs::File::open(path)?, &kept)?;
        }
        Err(err) => return Err(err),
    }
    Ok(kept)
}

fn recovery_copy_path(part: &Path) -> PathBuf {
    part.with_extension("recovery-source.ts")
}

/// 原分片还在时验证副本归属。重启重走清单时也能在移除原分片前补齐登记。
pub(crate) fn verified_recovery_copies(
    source: &Path,
    start: u32,
    end: Option<u32>,
) -> std::io::Result<Vec<(PathBuf, u64, String)>> {
    let mut verified = Vec::new();
    for part in part_entries(source)? {
        let part = part?;
        let Some(index) = part_index(&part) else {
            continue;
        };
        if index < start || end.is_some_and(|end| index >= end) {
            continue;
        }
        let copy = recovery_copy_path(&part);
        let meta = match std::fs::symlink_metadata(&copy) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let original = std::fs::symlink_metadata(&part)?;
        if meta.is_file() && original.is_file() && original.len() == meta.len() {
            let sha256 = crate::fsutil::file_sha256(&part)?;
            if crate::fsutil::file_sha256(&copy)? == sha256 {
                verified.push((copy, meta.len(), sha256));
            }
        }
    }
    Ok(verified)
}

/// 一条会话最后一次「有数据」的时间（I1）。
///
/// 崩溃恢复不能把结束时间记成重启时刻——那会让 32 KB 的残留分片显示成
/// 录了五个小时。取成品、弹幕、分片里最新的 mtime，都找不到时返回 None。
pub fn last_data_at(final_path: &str) -> Option<i64> {
    use std::time::UNIX_EPOCH;
    let path = Path::new(final_path);
    let mut newest: Option<i64> = None;
    let mut consider = |candidate: &Path| {
        let Ok(meta) = std::fs::metadata(candidate) else {
            return;
        };
        let Ok(modified) = meta.modified() else {
            return;
        };
        let Ok(age) = modified.duration_since(UNIX_EPOCH) else {
            return;
        };
        let secs = age.as_secs() as i64;
        newest = Some(newest.map_or(secs, |old: i64| old.max(secs)));
    };
    consider(path);
    consider(&path.with_extension("jsonl"));
    for part in collect_parts(path) {
        consider(&part);
    }
    newest
}

/// 严格收集分片：目录读取或条目失败直接返回错误，供增长判定区分「未知」。
pub(crate) fn try_collect_parts(final_path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut parts = part_entries(final_path)?.collect::<std::io::Result<Vec<_>>>()?;
    parts.sort_by_key(|part| part_index(part).unwrap_or(u32::MAX));
    Ok(parts)
}

/// 严格统计分片总字节数：读目录或元数据失败返回 Err，不能当作 0 字节（停止增长）。
pub fn try_parts_total(final_path: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for part in try_collect_parts(final_path)? {
        total = total.saturating_add(std::fs::metadata(part)?.len());
    }
    Ok(total)
}

/// 分片总大小（合并彻底失败时用来填历史记录）。
pub fn parts_total(final_path: &Path) -> u64 {
    collect_parts(final_path)
        .iter()
        .filter_map(|part| std::fs::metadata(part).ok())
        .map(|meta| meta.len())
        .sum()
}

pub(super) fn tail(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max {
        return trimmed.to_string();
    }
    chars[chars.len() - max..].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_and_names_line_up() {
        let path = Path::new("/tmp/lib/哔哩哔哩/主播/[2026-11-05 10-00-00][主播][标题].mp4");
        assert_eq!(
            parts_pattern(path),
            "/tmp/lib/哔哩哔哩/主播/[2026-11-05 10-00-00][主播][标题].part%04d.omnirec-ts"
        );
        assert_eq!(
            part_name(path, 3),
            "/tmp/lib/哔哩哔哩/主播/[2026-11-05 10-00-00][主播][标题].part0003.omnirec-ts"
        );
    }

    #[test]
    fn pattern_escapes_percent_in_the_recording_name() {
        // 目录和文件名都可能有百分号：模板是完整路径，两处都要转义。
        let path = Path::new("/tmp/100%媒体/[100%][a][b].mp4");
        assert_eq!(
            parts_pattern(path),
            "/tmp/100%%媒体/[100%%][a][b].part%04d.omnirec-ts",
            "百分号必须转义，否则 ffmpeg 会把它当模板"
        );
    }

    #[test]
    fn collect_parts_rejects_nested_partial_names_and_sorts_by_number() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        std::fs::write(part_name(&final_path, 9999), b"a").unwrap();
        std::fs::write(part_name(&final_path, 10_000), b"b").unwrap();
        // 前缀相同但编号不是纯数字：上一场的分片，不能并进这一场。
        std::fs::write(dir.join("[t][a][b].part2.part0001.omnirec-ts"), b"x").unwrap();
        std::fs::write(dir.join("[t][a][b].partial.ts"), b"y").unwrap();
        // 非 %04d 产物、前导零多于四位、u32 溢出：都不能当成本场分片。
        std::fs::write(dir.join("[t][a][b].part1.omnirec-ts"), b"p").unwrap();
        std::fs::write(dir.join("[t][a][b].part00001.omnirec-ts"), b"q").unwrap();
        std::fs::write(dir.join("[t][a][b].part99999999999.omnirec-ts"), b"r").unwrap();

        let parts = collect_parts(&final_path);
        let names: Vec<String> = parts
            .iter()
            .map(|part| part.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "[t][a][b].part9999.omnirec-ts",
                "[t][a][b].part10000.omnirec-ts"
            ],
            "必须按数字排序，且只收本场分片"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn collect_parts_sorts_and_ignores_other_files() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        std::fs::write(part_name(&final_path, 10), b"c").unwrap();
        std::fs::write(part_name(&final_path, 2), b"b").unwrap();
        std::fs::write(part_name(&final_path, 0), b"a").unwrap();
        std::fs::write(dir.join("[t][a][b].jsonl"), b"{}").unwrap();

        let parts = collect_parts(&final_path);
        let names: Vec<String> = parts
            .iter()
            .map(|part| part.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "[t][a][b].part0000.omnirec-ts",
                "[t][a][b].part0002.omnirec-ts",
                "[t][a][b].part0010.omnirec-ts"
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parts_total_sums_every_remaining_part() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        std::fs::write(part_name(&final_path, 0), vec![0u8; 128]).unwrap();
        std::fs::write(part_name(&final_path, 1), vec![0u8; 256]).unwrap();
        assert_eq!(parts_total(&final_path), 384);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn next_part_index_continues_after_the_highest_remaining_part() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        assert_eq!(next_part_index(&final_path), 0, "没有分片时从 0 开始");
        std::fs::write(part_name(&final_path, 0), b"a").unwrap();
        std::fs::write(part_name(&final_path, 3), b"b").unwrap();
        std::fs::write(part_name(&final_path, 1), b"c").unwrap();
        assert_eq!(next_part_index(&final_path), 4, "不能覆盖已有最大编号");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn merge_refuses_to_overwrite_a_complete_output() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        let output = dir.join("clip.mp4");
        std::fs::write(part_name(&final_path, 0), b"AAA").unwrap();
        std::fs::write(part_name(&final_path, 1), b"BBB").unwrap();
        std::fs::write(&output, b"COMPLETE").unwrap();

        let err = merge_range(&final_path, &output, 0, None)
            .await
            .expect_err("不能覆盖完整成品");
        assert!(err.contains("已存在"));
        assert_eq!(std::fs::read(&output).unwrap(), b"COMPLETE");
        assert_eq!(collect_parts_range(&final_path, 0, None).len(), 2);
        assert!(!dir.join(".clip.merging.mp4").exists(), "临时文件应清理");
        assert!(!output.with_extension("concat.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn fallback_concat_joins_bytes_in_order() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        std::fs::write(part_name(&final_path, 0), b"AAA").unwrap();
        std::fs::write(part_name(&final_path, 1), b"BBB").unwrap();

        let (target, size) = fallback_concat(&final_path).await.expect("拼接");
        assert_eq!(target.extension().unwrap(), "ts");
        assert_eq!(size, 6);
        assert_eq!(std::fs::read(&target).unwrap(), b"AAABBB");
        assert_eq!(
            collect_parts(&final_path).len(),
            2,
            "登记兜底路径之前保留分片"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn fallback_concat_keeps_an_existing_target() {
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        // 上一场兜底留下的同名 .ts：不能被这一场截断覆盖（H5）。
        let existing = final_path.with_extension("ts");
        std::fs::write(&existing, b"OLD").unwrap();
        std::fs::write(part_name(&final_path, 0), b"AAA").unwrap();

        let (target, size) = fallback_concat(&final_path).await.expect("拼接");
        assert_ne!(target, existing);
        assert_eq!(size, 3);
        assert_eq!(std::fs::read(&target).unwrap(), b"AAA");
        assert_eq!(std::fs::read(&existing).unwrap(), b"OLD");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn last_data_at_uses_the_newest_artifact() {
        use std::time::{Duration, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!("omnirec-seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][a][b].mp4");
        let old = part_name(&final_path, 0);
        std::fs::write(&old, b"a").unwrap();
        std::fs::write(&final_path, b"old-mp4").unwrap();
        std::fs::write(final_path.with_extension("jsonl"), b"{}").unwrap();

        // 把三份产物设成不同时间：取最新的那片。
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let jsonl = final_path.with_extension("jsonl");
        let artifacts = vec![
            (std::path::PathBuf::from(old), 10u64),
            (final_path.clone(), 30),
            (jsonl, 20),
        ];
        for (path, offset) in artifacts {
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(base + Duration::from_secs(offset))
                .unwrap();
        }
        assert_eq!(
            last_data_at(&final_path.display().to_string()),
            Some(1_700_000_030)
        );

        // 全都不存在时返回 None，让调用方退回 now。
        assert_eq!(last_data_at("/tmp/definitely-missing-omnirec.mp4"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    // 使用真实 segment、concat 解复用器和复用器，检查每个包而非只比较总时长。
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg、ffprobe 和 libx264"]
    async fn soop_continuous_ts_keeps_every_video_and_audio_step() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("test.ts");
        let status = tokio::process::Command::new(ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=sample_rate=48000",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-t",
                "10",
                "-c:v",
                "libx264",
                "-g",
                "60",
                "-bf",
                "0",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
                "-f",
                "segment",
                "-segment_time",
                "4",
                "-segment_format",
                "mpegts",
                "-segment_format_options",
                "flush_packets=1:pes_payload_size=0",
                "-reset_timestamps",
                "0",
            ])
            .arg(parts_pattern(&target))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert_eq!(collect_parts(&target).len(), 3);
        assert!(ts_clock::review(&target).unwrap().is_empty());
        merge_range_with_clock(&target, &target, 0, None, true)
            .await
            .unwrap();
        let packets = tokio::process::Command::new(ffmpeg::probe_binary().unwrap())
            .args([
                "-v",
                "error",
                "-show_packets",
                "-show_entries",
                "packet=codec_type,pts",
                "-of",
                "json",
            ])
            .arg(&target)
            .output()
            .await
            .unwrap();
        assert!(packets.status.success());
        let body: serde_json::Value = serde_json::from_slice(&packets.stdout).unwrap();
        for (kind, step) in [("video", 3000), ("audio", 1920)] {
            let times: Vec<_> = body["packets"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["codec_type"] == kind)
                .map(|p| p["pts"].as_i64().unwrap())
                .collect();
            if kind == "video" {
                assert_eq!(times.len(), 300);
            } else {
                assert!(times.len() >= 468);
            }
            for pair in times.windows(2) {
                assert_eq!(pair[1] - pair[0], step, "{kind} {pair:?}");
            }
        }
        // Simulate a hard stop in the last segment. Keep the damaged input
        // byte-for-byte, and require the earlier healthy tracks to decode.
        let damaged = collect_parts(&target).pop().unwrap();
        std::fs::write(&damaged, [0xde, 0xad, 0xbe, 0xef]).unwrap();
        assert!(ts_clock::review(&target)
            .unwrap()
            .iter()
            .any(|s| s.contains("part0002")));
        let output = dir.path().join("recovered.ts");
        let (file, bytes) = recover_interrupted_range(&target, &output, 0, None, true)
            .await
            .unwrap();
        assert!(bytes > 0 && file == output);
        assert_eq!(
            std::fs::read(recovery_copy_path(&damaged)).unwrap(),
            [0xde, 0xad, 0xbe, 0xef]
        );
        assert!(tokio::process::Command::new(ffmpeg::binary())
            .args(["-nostdin", "-v", "error", "-xerror", "-i"])
            .arg(&file)
            .args(["-map", "0:v", "-map", "0:a", "-f", "null", "-"])
            .status()
            .await
            .unwrap()
            .success());
    }

    /// 真跑 ffmpeg：两片 ts 合成 mp4 且能被再次探测。
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg"]
    async fn merge_makes_playable_mp4() {
        // 目录与文件名都带 %：验证 ffmpeg 模板转义在完整路径上生效。
        let dir = std::env::temp_dir().join(format!("omnirec-100%seg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("[t][100%][b].mp4");
        let status = tokio::process::Command::new(ffmpeg::binary())
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                // segment 只在关键帧处切分：GOP 不压到 2 秒，4 秒素材切不出两片
                "-g",
                "20",
                "-c:a",
                "aac",
                "-f",
                "segment",
                "-segment_time",
                "2",
                "-reset_timestamps",
                "1",
                "-segment_format",
                "mpegts",
                &parts_pattern(&final_path),
            ])
            .status()
            .await
            .expect("生成分片");
        assert!(status.success());
        assert!(collect_parts(&final_path).len() >= 2, "至少要切出两片");

        let list = final_path.with_extension("concat.txt");
        let staging = dir.join(".[t][100%][b].merging.mp4");
        std::fs::write(&list, b"existing list").unwrap();
        std::fs::write(&staging, b"existing staging").unwrap();
        let size = merge(&final_path).await.expect("合并");
        assert!(size > 1000, "mp4 太小：{size}");
        assert!(collect_parts(&final_path).len() >= 2);
        assert_eq!(std::fs::read(&list).unwrap(), b"existing list");
        assert_eq!(std::fs::read(&staging).unwrap(), b"existing staging");
        let invalid = dir.join("invalid.mp4");
        let bad_list = invalid.with_extension("concat.txt");
        let bad_stage = dir.join(".invalid.merging.mp4");
        std::fs::write(&bad_list, b"existing list").unwrap();
        std::fs::write(&bad_stage, b"existing staging").unwrap();
        std::fs::write(part_name(&invalid, 0), b"invalid media").unwrap();
        assert!(merge(&invalid).await.is_err());
        assert_eq!(std::fs::read(&bad_list).unwrap(), b"existing list");
        assert_eq!(std::fs::read(&bad_stage).unwrap(), b"existing staging");
        assert_eq!(
            std::fs::read(part_name(&invalid, 0)).unwrap(),
            b"invalid media"
        );
        assert!(final_path.is_file());
        std::fs::remove_dir_all(&dir).ok();
    }
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg"]
    async fn interrupted_range_preserves_raw_tail_and_publishes_decodable_media() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("rec.mp4");
        let tail = PathBuf::from(part_name(&target, 0));
        let ffmpeg = ffmpeg::binary();
        let generated = tokio::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=800:sample_rate=48000",
                "-t",
                "12",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "50",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(&tail)
            .status()
            .await
            .unwrap();
        assert!(generated.success());
        let complete = std::fs::read(&tail).unwrap();
        assert_eq!(damaged_tail_prefix_us(&ffmpeg, &tail).await.unwrap(), None);
        let mut truncated = None;
        for cut in [173, 517, 1543, 5500, 11131] {
            let payload = &complete[..complete.len() - cut];
            std::fs::write(&tail, payload).unwrap();
            if damaged_tail_prefix_us(&ffmpeg, &tail)
                .await
                .unwrap()
                .is_some()
            {
                truncated = Some(payload);
                break;
            }
        }
        let truncated = truncated.expect("fixture must end in a damaged packet");
        let (recovered, bytes) = recover_interrupted_range(&target, &target, 0, None, false)
            .await
            .unwrap();
        assert_eq!(recovered, target);
        assert!(bytes > 0);
        assert_eq!(
            damaged_tail_prefix_us(&ffmpeg, &recovered).await.unwrap(),
            None
        );
        assert_eq!(std::fs::read(&tail).unwrap(), truncated);
        assert_eq!(
            std::fs::read(tail.with_extension("recovery-source.ts")).unwrap(),
            truncated
        );

        // Also damage a video payload without truncating its TS packet. Dropping
        // packets flagged by the demuxer alone must not publish this tail.
        let target = root.path().join("damaged-video.mp4");
        let tail = PathBuf::from(part_name(&target, 0));
        let mut damaged = complete.clone();
        let (packets, _) = damaged.as_chunks_mut::<188>();
        for packet in packets
            .iter_mut()
            .rev()
            .filter(|packet| packet[0] == 0x47 && packet[1] & 0x5f == 1 && packet[2] == 0)
            .take(20)
        {
            packet[90..].fill(0xff);
        }
        std::fs::write(&tail, &damaged).unwrap();
        let filtered = root.path().join("discard-corrupt.ts");
        remux_recovery_tail(&ffmpeg, &tail, &filtered, None)
            .await
            .unwrap();
        assert!(damaged_tail_prefix_us(&ffmpeg, &filtered)
            .await
            .unwrap()
            .is_some());
        let (recovered, _) = recover_interrupted_range(&target, &target, 0, None, false)
            .await
            .unwrap();
        assert_eq!(
            damaged_tail_prefix_us(&ffmpeg, &recovered).await.unwrap(),
            None
        );
        assert_eq!(
            std::fs::read(tail.with_extension("recovery-source.ts")).unwrap(),
            damaged
        );

        let missing = root.path().join("broken.mp4");
        let raw = part_name(&missing, 0);
        std::fs::write(&raw, b"not media").unwrap();
        assert!(
            recover_interrupted_range(&missing, &missing, 0, None, false)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(raw).unwrap(), b"not media");
        assert!(!missing.exists());
    }

    #[tokio::test]
    #[ignore = "需要本机 ffmpeg 和 ffprobe"]
    async fn flv_merge_repairs_repeated_audio_dts_without_reencoding() {
        use tokio::process::Command;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("rec.flv");
        let part = part_name(&target, 0);
        let ffmpeg = ffmpeg::binary();
        let probe = ffmpeg::probe_binary().expect("需要 ffprobe");
        let status = Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=700:sample_rate=48000",
                "-t",
                "3",
                "-c:a",
                "aac",
                "-bsf:a",
                "setts=ts='if(eq(mod(N,9),5),PREV_OUTDTS,DTS)'",
                "-f",
                "flv",
            ])
            .arg(&part)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let packets = |path: &Path| {
            let output = std::process::Command::new(&probe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "a:0",
                    "-show_entries",
                    "packet=dts,data_hash",
                    "-show_data_hash",
                    "sha256",
                    "-of",
                    "csv=p=0",
                ])
                .arg(path)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| {
                    let (dts, hash) = line.split_once(',').unwrap();
                    (dts.parse::<i64>().unwrap(), hash.to_string())
                })
                .collect::<Vec<_>>()
        };
        let original = packets(Path::new(&part));
        assert!(!original.is_empty());
        assert!(original.windows(2).any(|pair| pair[0].0 == pair[1].0));
        merge(&target).await.unwrap();
        let repaired = packets(&target);
        assert!(repaired.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(
            original.iter().map(|(_, hash)| hash).collect::<Vec<_>>(),
            repaired.iter().map(|(_, hash)| hash).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    #[ignore = "需要本机已安装 ffmpeg"]
    async fn recover_interrupted_range_recovers_healthy_prefix_past_empty_or_corrupt_tail() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = crate::ffmpeg::binary();

        // 1) 健康 part0000 + 0 字节 part0001：删除空尾片并合并 part0000 产出成品。
        let base_empty = dir.path().join("empty_tail.flv");
        let p0 = base_empty.with_extension("part0000.omnirec-ts");
        let p1 = base_empty.with_extension("part0001.omnirec-ts");
        let status = tokio::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=25:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(&p0)
            .status()
            .await
            .unwrap();
        assert!(status.success(), "生成健康 part0000 失败");
        std::fs::write(&p1, b"").unwrap();

        let (out1, bytes1) = recover_interrupted_range(&base_empty, &base_empty, 0, None, false)
            .await
            .expect("0 字节尾片不应阻断健康前序分片恢复");
        assert!(out1.is_file() && bytes1 > 0);
        assert!(!p1.exists(), "0 字节空尾片应被清理");
        assert!(!recovery_copy_path(&p1).exists());

        // 2) 健康 part0000 + 非空缺头损坏 part0001：保留 .recovery-source.ts 并合并 part0000。
        let base_bad = dir.path().join("corrupt_tail.flv");
        let b0 = base_bad.with_extension("part0000.omnirec-ts");
        let b1 = base_bad.with_extension("part0001.omnirec-ts");
        std::fs::copy(&p0, &b0).unwrap();
        std::fs::write(&b1, vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x11, 0x22, 0x33]).unwrap();

        let (out2, bytes2) = recover_interrupted_range(&base_bad, &base_bad, 0, None, false)
            .await
            .expect("缺头损坏尾片不应阻断健康前序分片恢复");
        assert!(out2.is_file() && bytes2 > 0);
        assert!(
            recovery_copy_path(&b1).is_file(),
            "非空损坏尾片应转存为 .recovery-source.ts 供手工恢复"
        );
    }
    #[test]
    fn generated_part_and_recovery_suffixes_fit_recording_name_budget() {
        let final_path = Path::new("media").join("录播.mp4");
        let part = PathBuf::from(part_name(&final_path, 0));
        let recovery = recovery_copy_path(&part);
        let suffixes = [
            ".clip01.danmaku.profile.json".to_string(),
            part.file_name()
                .unwrap()
                .to_string_lossy()
                .strip_prefix("录播")
                .unwrap()
                .to_string(),
            recovery
                .file_name()
                .unwrap()
                .to_string_lossy()
                .strip_prefix("录播")
                .unwrap()
                .to_string(),
        ];
        for suffix in suffixes {
            let units = crate::filename::utf16_len(&suffix);
            assert!(
                units <= crate::filename::RESERVED_SUFFIX_UTF16,
                "后缀 {suffix} 长度 {units} 超过预留预算"
            );
        }
    }
}
