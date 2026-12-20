//! 续录交界处的无损逐轨裁剪与拼接（docs/266 §4、§5.3）。
//!
//! 只重封装受裁剪决定影响的物理分片：旧片按音视频各自保留的压缩包数截断尾部，
//! 后续新片保留完整关键帧，并用 `setts` 累加校正音频时间戳。拼接时按各片实际
//! 起始时间与接缝偏移计算 concat 的 `duration`，使新片的视频/音频分别对齐旧
//! 片时间轴。所有产物先写入同卷临时目录并逐包校验，任何异常都返回 `Err`，由
//! 调用方回退到原有合并流程；原分片始终只读。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::ffmpeg;
use crate::recorder::overlap::Cut;

mod internal;

const REMUX_TIMEOUT_SECS: u64 = 300;
const PROBE_TIMEOUT_SECS: u64 = 300;
const MERGE_TIMEOUT_SECS: u64 = 600;
/// ffprobe 以微秒输出文件起始时间，允许 2us 的取整误差。
const TIME_TOLERANCE_US: i64 = 2;
/// 单个 ffprobe 的 stdout/stderr 上限，避免损坏文件或异常工具输出无限占用内存。
const MAX_PROBE_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROBE_STDERR_BYTES: usize = 64 * 1024;
const PROBE_CHUNK_BYTES: usize = 16 * 1024;
/// 每轨最多解析的压缩包行数（300 秒片通常远小于此值）。
const MAX_PACKET_ROWS: usize = 200_000;
/// 视频时间戳必须严格一致；音频经 90kHz 换算与重封装允许最多 1 tick 取整。
const VIDEO_TICK_TOLERANCE: i64 = 0;
const AUDIO_TICK_TOLERANCE: i64 = 1;

/// 经过裁剪决定处理后的分片集合。
///
/// 持有同卷临时目录（内含临时重封装分片）与按编号升序排列的保留分片元信息；
/// 离开作用域时临时文件自动清理。`merge_range` 只读取这里准备的路径。
pub(crate) struct Prepared {
    _scratch: Option<tempfile::TempDir>,
    parts: Vec<PreparedPart>,
    duration_us: i64,
    internal: internal::InternalState,
}

struct PreparedPart {
    index: u32,
    /// 该物理临时片覆盖的原始分片号及各自原始修改时间（联合重封装时为多片）。
    covered: Vec<(u32, i64, u64)>,
    /// 未受影响的原始分片路径，或临时目录里的重封装分片路径。
    path: PathBuf,
    /// 实际保留内容的大小（原始字节或重封装后字节）。
    size: u64,
    /// 原始分片的修改时间（Unix 秒），不使用临时文件的 mtime。
    mtime: i64,
    /// 相对下一个保留分片的显式 concat duration；None 表示沿用自动时长。
    explicit_duration_us: Option<i64>,
    offset_us: i64,
    seam: bool,
    video_packets: u64,
    audio_packets: u64,
}

struct CutSpec {
    old_part: u32,
    keep_video: u64,
    keep_audio: u64,
    new_part: u32,
    audio_shift_us: i64,
    video_offset_us: i64,
}

struct PartPlan {
    index: u32,
    orig_path: PathBuf,
    orig_size: u64,
    mtime: i64,
    omit: bool,
    trim: Option<(u64, u64)>,
    shift_ticks: i64,
    prepared_path: PathBuf,
    prepared_size: u64,
    info: Option<MediaInfo>,
    offset_us: i64,
}

#[derive(Clone, Debug)]
struct MediaInfo {
    start_us: i64,
    duration_us: i64,
    video_packets: u64,
    audio_packets: u64,
}

#[derive(Clone, Debug)]
struct PacketRow {
    dts: Option<i64>,
    pts: Option<i64>,
    key: bool,
    hash: String,
}

impl Prepared {
    /// 按裁剪决定准备保留分片。`cuts` 引用旧/新分片号与每轨保留包数，
    /// `duplicates` 为确认整段纯重复、需要跳过的分片号。
    ///
    /// 只读原分片；受影响的片重封装到源目录下的同卷临时目录并逐包校验。
    /// 任何不一致（缺轨、非关键帧、哈希/时间戳/包数不符等）都返回 `Err`。
    pub(crate) async fn build(
        source: &Path,
        cuts: &[Cut],
        duplicates: &[u32],
    ) -> Result<Self, String> {
        Self::build_internal(source, cuts, duplicates, &[]).await
    }

    /// 在既有裁剪/整片跳过之外，应用 291 的片内无损滤包与局部校时决定。
    /// 没有片内命中时完全保持原 `build` 路径。
    pub(crate) async fn build_internal(
        source: &Path,
        cuts: &[Cut],
        duplicates: &[u32],
        hits: &[crate::recorder::internal_scan::Hit],
    ) -> Result<Self, String> {
        if hits.is_empty() {
            return Self::build_legacy(source, cuts, duplicates).await;
        }
        internal::build(source, cuts, duplicates, hits, &[]).await
    }

    /// 显式传入进程代次分界，禁止把重启前后各自归零的分片当作连续写入。
    pub(crate) async fn build_for_runs(
        source: &Path,
        cuts: &[Cut],
        duplicates: &[u32],
        hits: &[crate::recorder::internal_scan::Hit],
        run_starts: &[u32],
    ) -> Result<Self, String> {
        if hits.is_empty() {
            return Self::build_legacy(source, cuts, duplicates).await;
        }
        internal::build(source, cuts, duplicates, hits, run_starts).await
    }

    async fn build_legacy(source: &Path, cuts: &[Cut], duplicates: &[u32]) -> Result<Self, String> {
        if crate::process::shutting_down() {
            return Err("应用正在退出，已取消分片合并".into());
        }
        let raw_parts = super::collect_parts(source);
        if raw_parts.is_empty() {
            return Err("没有分片".into());
        }
        let mut plans = Vec::with_capacity(raw_parts.len());
        for path in raw_parts {
            let Some(index) = super::part_index(&path) else {
                continue;
            };
            let meta = std::fs::metadata(&path)
                .map_err(|err| format!("读取分片 {index} 信息失败：{err}"))?;
            let mtime = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs() as i64)
                .unwrap_or(0);
            plans.push(PartPlan {
                index,
                orig_path: path,
                orig_size: meta.len(),
                mtime,
                omit: false,
                trim: None,
                shift_ticks: 0,
                prepared_path: PathBuf::new(),
                prepared_size: 0,
                info: None,
                offset_us: 0,
            });
        }
        let mut positions: BTreeMap<u32, usize> = BTreeMap::new();
        for (position, plan) in plans.iter().enumerate() {
            positions.insert(plan.index, position);
        }
        let duplicate_set: BTreeSet<u32> = duplicates.iter().copied().collect();

        let mut specs: Vec<CutSpec> = cuts
            .iter()
            .map(|cut| CutSpec {
                old_part: cut.old_part,
                keep_video: cut.keep_video,
                keep_audio: cut.keep_audio,
                new_part: cut.new_part,
                audio_shift_us: cut.audio_shift_us,
                video_offset_us: cut.video_offset_us,
            })
            .collect();
        specs.sort_by_key(|cut| (cut.new_part, cut.old_part));
        validate_specs(&specs, &positions, &duplicate_set)?;

        for plan in plans.iter_mut() {
            if duplicate_set.contains(&plan.index) {
                plan.omit = true;
            }
            for spec in &specs {
                if plan.index > spec.old_part && plan.index < spec.new_part {
                    plan.omit = true;
                }
                if plan.index == spec.old_part {
                    // 两轨切点都在片首时，整片由新段覆盖。保留虚拟时间锚点。
                    if spec.keep_video == 0 {
                        plan.omit = true;
                    } else {
                        plan.trim = Some((spec.keep_video, spec.keep_audio));
                    }
                }
            }
        }

        // audio_shift_us 是相对新增偏移，按接缝顺序累加并作用于新片及其后续分片。
        let mut running_shift_us: i128 = 0;
        let mut next_spec = 0usize;
        for plan in plans.iter_mut() {
            while next_spec < specs.len() && specs[next_spec].new_part <= plan.index {
                running_shift_us = running_shift_us
                    .checked_add(i128::from(specs[next_spec].audio_shift_us))
                    .ok_or_else(|| "音频校正偏移溢出".to_string())?;
                next_spec += 1;
            }
            let shift_us =
                i64::try_from(running_shift_us).map_err(|_| "音频校正偏移溢出".to_string())?;
            plan.shift_ticks = us_to_ticks(shift_us);
        }

        let probe = ffmpeg::probe_binary()
            .ok_or_else(|| "未找到 ffprobe，无法校验分片，不能安全裁剪".to_string())?;

        // 新片必须从可独立解码的关键帧开始，不能靠裁掉头部来修复。
        for spec in &specs {
            let new_plan = &plans[positions[&spec.new_part]];
            if spec.keep_video == 0 {
                let old = &plans[positions[&spec.old_part]].orig_path;
                for stream in ["v:0", "a:0"] {
                    let before = probe_packets(&probe, old, stream).await?;
                    let after = probe_packets(&probe, &new_plan.orig_path, stream).await?;
                    if before.is_empty()
                        || before.len() > after.len()
                        || !before.iter().zip(&after).all(|(a, b)| a.hash == b.hash)
                    {
                        return Err("旧片未被新片两轨完整覆盖".into());
                    }
                }
            }
            ensure_first_video_keyframe(&probe, &new_plan.orig_path)
                .await
                .map_err(|err| format!("新分片 {} 不能用于拼接：{err}", spec.new_part))?;
        }

        let needs_remux = plans
            .iter()
            .any(|plan| !plan.omit && (plan.trim.is_some() || plan.shift_ticks != 0));
        let scratch = if needs_remux {
            let dir = source
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Some(
                tempfile::Builder::new()
                    .prefix(".omnirec-splice-")
                    .tempdir_in(dir)
                    .map_err(|err| format!("创建裁剪临时目录失败：{err}"))?,
            )
        } else {
            None
        };

        for plan in plans.iter_mut() {
            if plan.omit {
                if specs
                    .iter()
                    .any(|s| s.old_part == plan.index && s.keep_video == 0)
                {
                    plan.info = Some(probe_media_info(&probe, &plan.orig_path).await?);
                }
                continue;
            }
            if plan.trim.is_some() || plan.shift_ticks != 0 {
                let out = scratch
                    .as_ref()
                    .expect("受影响分片必须已创建临时目录")
                    .path()
                    .join(format!("part{:05}.ts", plan.index));
                remux_part(&plan.orig_path, &out, plan.trim, plan.shift_ticks).await?;
                let (kept_video, kept_audio) =
                    verify_remux(&probe, &plan.orig_path, &out, plan.trim, plan.shift_ticks)
                        .await
                        .map_err(|err| format!("重封装分片 {} 校验失败：{err}", plan.index))?;
                let info = probe_media_timing(&probe, &out, (kept_video, kept_audio))
                    .await
                    .map_err(|err| format!("探测重封装分片 {} 失败：{err}", plan.index))?;
                let size = tokio::fs::metadata(&out)
                    .await
                    .map_err(|err| format!("读取重封装分片 {} 失败：{err}", plan.index))?
                    .len();
                if size == 0 {
                    return Err(format!("重封装分片 {} 产物为空", plan.index));
                }
                plan.prepared_path = out;
                plan.prepared_size = size;
                plan.info = Some(info);
            } else {
                let info = probe_media_info(&probe, &plan.orig_path)
                    .await
                    .map_err(|err| format!("探测分片 {} 失败：{err}", plan.index))?;
                plan.prepared_path = plan.orig_path.clone();
                plan.prepared_size = plan.orig_size;
                plan.info = Some(info);
            }
        }

        for spec in &specs {
            let old = &plans[positions[&spec.old_part]];
            if !old.omit {
                let info = old.info.as_ref().expect("保留分片已探测");
                if info.video_packets == 0 || info.audio_packets == 0 {
                    return Err(format!(
                        "旧分片 {} 缺少音视频轨，不能安全裁剪",
                        spec.old_part
                    ));
                }
            }
            let new = &plans[positions[&spec.new_part]];
            if !new.omit {
                let info = new.info.as_ref().expect("保留分片已探测");
                if info.video_packets == 0 || info.audio_packets == 0 {
                    return Err(format!(
                        "新分片 {} 缺少音视频轨，不能安全拼接",
                        spec.new_part
                    ));
                }
            }
        }

        // 每个接缝的局部时间偏移：对齐后的新片相对旧片起点的偏移。
        let mut gap_by_new: BTreeMap<u32, i64> = BTreeMap::new();
        let mut anchor_old: BTreeMap<u32, u32> = BTreeMap::new();
        for spec in &specs {
            let old = &plans[positions[&spec.old_part]];
            let new = &plans[positions[&spec.new_part]];
            let old_start_us = old
                .info
                .as_ref()
                .ok_or_else(|| format!("旧分片 {} 未完成探测", spec.old_part))?
                .start_us;
            let new_start_us = new
                .info
                .as_ref()
                .ok_or_else(|| format!("新分片 {} 未完成探测", spec.new_part))?
                .start_us;
            let raw_gap = i128::from(spec.video_offset_us) - i128::from(old_start_us)
                + i128::from(new_start_us);
            let mut gap =
                i64::try_from(raw_gap).map_err(|_| format!("接缝 {} 偏移溢出", spec.new_part))?;
            if gap < -TIME_TOLERANCE_US {
                return Err(format!("接缝 {} 对齐偏移为负，不能安全裁剪", spec.new_part));
            }
            if gap < 0 {
                gap = 0;
            }
            gap_by_new.insert(spec.new_part, gap);
            anchor_old.insert(spec.new_part, spec.old_part);
        }

        // 逐片推算输出时间轴偏移。被省略的分片仍占一个虚拟位置，供后续接缝锚定。
        let mut offsets: Vec<i64> = vec![0; plans.len()];
        let mut natural_next = 0i64;
        for (position, plan) in plans.iter_mut().enumerate() {
            let offset = if let (Some(old_index), Some(&gap)) =
                (anchor_old.get(&plan.index), gap_by_new.get(&plan.index))
            {
                let base = offsets[positions[old_index]];
                base.checked_add(gap)
                    .ok_or_else(|| "拼接时间轴溢出".to_string())?
            } else {
                natural_next
            };
            offsets[position] = offset;
            if !plan.omit {
                plan.offset_us = offset;
                let info = plan.info.as_ref().expect("保留分片已探测");
                if info.duration_us <= 0 {
                    return Err(format!("分片 {} 缺少有效时长", plan.index));
                }
                natural_next = offset
                    .checked_add(info.duration_us)
                    .ok_or_else(|| "拼接时间轴溢出".to_string())?;
            }
        }

        let retained_positions: Vec<usize> = plans
            .iter()
            .enumerate()
            .filter(|(_, plan)| !plan.omit)
            .map(|(position, _)| position)
            .collect();
        if retained_positions.is_empty() {
            return Err("裁剪后没有可保留的分片".into());
        }
        let mut prepared_parts = Vec::with_capacity(retained_positions.len());
        for (slot, &position) in retained_positions.iter().enumerate() {
            let plan = &plans[position];
            let info = plan.info.as_ref().expect("保留分片已探测");
            let explicit_duration_us =
                if let Some(&next_position) = retained_positions.get(slot + 1) {
                    let next = &plans[next_position];
                    let duration = next
                        .offset_us
                        .checked_sub(plan.offset_us)
                        .ok_or_else(|| "拼接时长溢出".to_string())?;
                    if duration <= 0 {
                        return Err(format!(
                            "分片 {} 与 {} 的衔接时长无效：{duration}",
                            plan.index, next.index
                        ));
                    }
                    // 自动时长已经等于自然时长时不必写 duration，普通分片保持原 concat 行为。
                    (duration != info.duration_us).then_some(duration)
                } else {
                    None
                };
            prepared_parts.push(PreparedPart {
                index: plan.index,
                covered: vec![(plan.index, plan.mtime, plan.prepared_size)],
                path: plan.prepared_path.clone(),
                size: plan.prepared_size,
                mtime: plan.mtime,
                explicit_duration_us,
                offset_us: plan.offset_us,
                seam: anchor_old.contains_key(&plan.index),
                video_packets: info.video_packets,
                audio_packets: info.audio_packets,
            });
        }

        let last_plan = &plans[*retained_positions.last().expect("保留分片非空")];
        let last_info = last_plan.info.as_ref().expect("保留分片已探测");
        let duration_us = last_plan
            .offset_us
            .checked_add(last_info.duration_us)
            .ok_or_else(|| "拼接时长溢出".to_string())?;
        if duration_us <= 0 {
            return Err("拼接后时长无效".into());
        }
        tracing::debug!(
            target: "omnirec_lib::segment",
            path = %source.display(),
            retained = prepared_parts.len(),
            duration_us,
            "已准备裁剪分片"
        );
        Ok(Self {
            _scratch: scratch,
            parts: prepared_parts,
            duration_us,
            internal: internal::InternalState::default(),
        })
    }

    /// 返回保留分片的（片号，实际大小，原始分片 mtime Unix 秒），按片号升序。
    /// 联合重封装的相邻分片保留各自原片号与修改时间，共享同一物理临时片。
    pub(crate) fn metas(&self) -> Vec<(u32, u64, i64)> {
        let mut metas = Vec::new();
        for part in &self.parts {
            if part.covered.is_empty() {
                metas.push((part.index, part.size, part.mtime));
            } else {
                for &(index, mtime, size) in &part.covered {
                    metas.push((index, size, mtime));
                }
            }
        }
        metas
    }

    /// 该输出片号范围 `[start, end)` 是否从中间切开了联合重封装依赖。
    /// 独立开头即可播放的普通分片始终返回 false。
    pub(crate) fn conflict_split(&self, start: u32, end: Option<u32>) -> bool {
        self.parts.iter().any(|part| {
            if part.covered.is_empty() {
                return false;
            }
            let mut inside = false;
            let mut outside = false;
            for &(index, _, _) in &part.covered {
                let in_range = index >= start && end.is_none_or(|end| index < end);
                if in_range {
                    inside = true;
                } else {
                    outside = true;
                }
            }
            inside && outside
        })
    }

    /// 裁剪拼接后的有效总时长（微秒）。
    #[cfg(test)]
    fn duration_us(&self) -> u64 {
        self.duration_us.max(0) as u64
    }

    /// 合并片号在 `[start, end)` 内的保留分片到 `output`。
    ///
    /// 沿用原合并的容器参数与 FLV 音频时间修正；先写临时文件并校验各轨压缩包
    /// 数量，再原子改名提交。已存在且非空的成品不会被覆盖，任何异常返回 `Err`。
    #[cfg(test)]
    pub(crate) async fn merge_range(
        &self,
        output: &Path,
        start: u32,
        end: Option<u32>,
    ) -> Result<u64, String> {
        self.merge_with_receipt(output, start, end, None).await
    }

    /// 先把校验通过的临时成片摘要交给清单持有者，清单落盘后才允许发布。
    pub(crate) async fn merge_with_receipt(
        &self,
        output: &Path,
        start: u32,
        end: Option<u32>,
        record: Option<&mut (dyn FnMut(String) -> Result<(), String> + Send)>,
    ) -> Result<u64, String> {
        if self.conflict_split(start, end) {
            return Err("合并范围切断了不可拆的内部分片依赖".into());
        }
        let selected: Vec<&PreparedPart> = self
            .parts
            .iter()
            .filter(|part| {
                if part.covered.is_empty() {
                    part.index >= start && end.is_none_or(|end| part.index < end)
                } else {
                    part.covered
                        .iter()
                        .any(|&(index, _, _)| index >= start && end.is_none_or(|end| index < end))
                }
            })
            .collect();
        if selected.is_empty() {
            return Err("没有分片".into());
        }
        if crate::process::shutting_down() {
            return Err("应用正在退出，已取消分片合并".into());
        }
        ensure_output_available(output).await?;
        let started = std::time::Instant::now();
        let total_bytes: u64 = selected.iter().map(|part| part.size).sum();
        tracing::debug!(
            target: "omnirec_lib::segment",
            path = %output.display(),
            parts = selected.len(),
            bytes = total_bytes,
            duration_us = self.duration_us,
            "开始合并裁剪分片"
        );
        let parent = output
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let scratch = tempfile::Builder::new()
            .prefix(".omnirec-merge-")
            .tempdir_in(parent)
            .map_err(|err| format!("创建合成临时目录失败：{err}"))?;
        let list = scratch.path().join("inputs.txt");
        let mut body = String::new();
        for (position, part) in selected.iter().enumerate() {
            let absolute = std::path::absolute(&part.path).unwrap_or_else(|_| part.path.clone());
            if absolute
                .as_os_str()
                .to_string_lossy()
                .contains(['\r', '\n'])
            {
                return Err("分片路径含换行，不能写入合并清单".into());
            }
            let text = absolute.display().to_string().replace('\u{27}', "'\\''");
            body.push_str(&format!("file '{text}'\n"));
            if position + 1 < selected.len() {
                if let Some(duration_us) = part.explicit_duration_us {
                    body.push_str(&format!(
                        "duration {:.6}\n",
                        duration_us as f64 / 1_000_000.0
                    ));
                }
            }
        }
        tokio::fs::write(&list, body)
            .await
            .map_err(|err| format!("写合并清单失败：{err}"))?;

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
            .args(["-protocol_whitelist", "file"])
            .arg("-safe")
            .arg("0")
            .arg("-i")
            .arg(&list)
            .arg("-c")
            .arg("copy");
        if staging.extension().is_some_and(|ext| ext == "flv") {
            command.arg("-bsf:a").arg(super::flv_audio_timestamps());
        }
        if matches!(
            staging.extension().and_then(|ext| ext.to_str()),
            Some("mp4" | "mov" | "m4v")
        ) {
            command.arg("-movflags").arg("+faststart");
        }
        command
            .arg(&staging)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        run_tool(
            command,
            Duration::from_secs(MERGE_TIMEOUT_SECS),
            "ffmpeg",
            "分片合并",
        )
        .await?;
        let size = tokio::fs::metadata(&staging)
            .await
            .map_err(|err| err.to_string())?
            .len();
        if size == 0 {
            return Err("合并产物为空".into());
        }
        let expected_video: u64 = selected.iter().map(|part| part.video_packets).sum();
        let expected_audio: u64 = selected.iter().map(|part| part.audio_packets).sum();
        verify_merged_output(&staging, expected_video, expected_audio).await?;
        if self.internal.has_internal {
            internal::verify_merged_tracks(&staging, expected_video, expected_audio).await?;
        }
        // 每条裁剪接缝前后做短区间解码，不重编码，也不逐帧解码整场直播。
        for part in selected.iter().filter(|part| part.seam) {
            validate_seam_decode(&staging, part.offset_us, selected[0].offset_us).await?;
        }
        // 片内重复滤除与联合重封装的每处接缝同样做局部严格解码复验。
        for part in &selected {
            if let Some(rel_offsets) = self.internal.unit_checks.get(&part.index) {
                for &rel in rel_offsets {
                    let join_offset_us = part
                        .offset_us
                        .checked_add(rel)
                        .ok_or_else(|| "内部修复接缝时间溢出".to_string())?;
                    validate_seam_decode(&staging, join_offset_us, selected[0].offset_us).await?;
                }
            }
        }
        if let Some(record) = record {
            let path = staging.clone();
            let hash = tokio::task::spawn_blocking(move || crate::fsutil::file_sha256(&path))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            record(hash)?;
        }
        let staging_path = staging.clone();
        let output_path = output.to_path_buf();
        tokio::task::spawn_blocking(move || publish_staged_noclobber(&staging_path, &output_path))
            .await
            .map_err(|err| format!("提交合成成品失败：{err}"))??;
        tracing::info!(
            target: "omnirec_lib::segment",
            path = %output.display(),
            parts = selected.len(),
            bytes = size,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "裁剪分片合并完成"
        );
        Ok(size)
    }
}

/// 接缝校验从接缝前 0.5 秒开始解码 1.5 秒。
const SEAM_PREROLL_US: i64 = 500_000;

pub(crate) async fn whole_part_playable(input: &Path) -> bool {
    if !input
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        return false;
    }
    let cmd = local_decode_command(&ffmpeg::binary(), input, None);
    run_tool(cmd, Duration::from_secs(12), "ffmpeg", "重放分片解码校验")
        .await
        .is_ok_and(|out| out.stderr.is_empty())
}

/// 有接缝时仅检查附近窗口。独立重放片必须从头解码完整音画，不按固定帧率重排。
fn local_decode_command(
    ffmpeg: &str,
    input: &Path,
    seam: Option<(i64, i64)>,
) -> tokio::process::Command {
    let point_us = seam.map_or(0, |(offset, first)| offset.saturating_sub(first).max(0));
    let start_us = point_us.saturating_sub(SEAM_PREROLL_US).max(0);
    let mut command = crate::process::background_async(ffmpeg);
    command.args([
        "-v",
        "error",
        "-nostdin",
        "-xerror",
        "-abort_on",
        "empty_output_stream",
        "-protocol_whitelist",
        "file",
    ]);
    if seam.is_none() {
        command.args(["-err_detect", "explode"]);
    }
    // -ss 0 会跳过首关键帧；近零起点放在输入后顺序解码，远处才输入前快速定位。
    let mut seek =
        (start_us > 0).then(|| format!("{}.{:06}", start_us / 1_000_000, start_us % 1_000_000));
    if start_us > SEAM_PREROLL_US {
        if let Some(seek) = seek.take() {
            command.arg("-ss").arg(seek);
        }
    }
    command.arg("-i").arg(input);
    if let Some(seek) = seek {
        command.arg("-ss").arg(seek);
    }
    if seam.is_some() {
        command.args(["-t", "1.5"]);
    }
    command
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-fps_mode:v",
            "passthrough",
            "-enc_time_base:v",
            "demux",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

async fn validate_seam_decode(
    staging: &Path,
    seam_offset_us: i64,
    first_offset_us: i64,
) -> Result<(), String> {
    let binary = ffmpeg::binary();
    let decode = local_decode_command(&binary, staging, Some((seam_offset_us, first_offset_us)));
    run_tool(decode, Duration::from_secs(20), "ffmpeg", "接缝解码校验")
        .await
        .map(|_| ())
}

fn validate_specs(
    specs: &[CutSpec],
    positions: &BTreeMap<u32, usize>,
    duplicates: &BTreeSet<u32>,
) -> Result<(), String> {
    let mut seen_old = BTreeSet::new();
    let mut seen_new = BTreeSet::new();
    let mut previous_new: Option<u32> = None;
    for spec in specs {
        if spec.old_part >= spec.new_part {
            return Err("裁剪决定的旧分片必须早于新分片".into());
        }
        if (spec.keep_video == 0) != (spec.keep_audio == 0) {
            return Err("裁剪决定不能只省略一条轨道".into());
        }
        if !positions.contains_key(&spec.old_part) || !positions.contains_key(&spec.new_part) {
            return Err("裁剪决定引用了不存在的分片".into());
        }
        if duplicates.contains(&spec.old_part) || duplicates.contains(&spec.new_part) {
            return Err("裁剪决定与纯重复分片冲突".into());
        }
        if !seen_old.insert(spec.old_part) || !seen_new.insert(spec.new_part) {
            return Err("裁剪决定重复引用同一分片".into());
        }
        if let Some(previous) = previous_new {
            if spec.old_part < previous {
                return Err("裁剪决定的分片范围相互重叠".into());
            }
        }
        previous_new = Some(spec.new_part);
    }
    Ok(())
}

/// 微秒换算为 90kHz tick，四舍五入（远离零）。
fn us_to_ticks(us: i64) -> i64 {
    round_div(i128::from(us) * 9, 100) as i64
}

fn round_div(numerator: i128, denominator: i128) -> i128 {
    debug_assert!(denominator > 0);
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;
    if remainder == 0 {
        quotient
    } else if remainder.abs() * 2 >= denominator {
        quotient + numerator.signum()
    } else {
        quotient
    }
}

async fn run_tool(
    mut command: tokio::process::Command,
    timeout: Duration,
    tool: &str,
    action: &str,
) -> Result<std::process::Output, String> {
    let run = crate::process::media_probe(&mut command, timeout).await;
    let output = match run {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
            return Err(format!("应用正在退出，已取消{action}"));
        }
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            return Err(format!("{action}超时"));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("未找到 {tool}，无法完成{action}"));
        }
        Err(err) => return Err(format!("启动 {tool} 失败：{err}")),
    };
    if !output.status.success() {
        return Err(format!(
            "{action}失败：{}",
            super::tail(&String::from_utf8_lossy(&output.stderr), 240)
        ));
    }
    Ok(output)
}

async fn read_pipe_limited<R>(mut pipe: R, limit: usize, action: &str) -> Result<Vec<u8>, String>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; PROBE_CHUNK_BYTES];
    loop {
        let read = pipe
            .read(&mut chunk)
            .await
            .map_err(|err| format!("读取{action}输出失败：{err}"))?;
        if read == 0 {
            break;
        }
        if bytes.len().saturating_add(read) > limit {
            return Err(format!("{action}输出超过上限（{limit} 字节）"));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes)
}

async fn wait_probe_cancelled() {
    let mut shutdown = crate::process::subscribe_shutdown();
    loop {
        if *shutdown.borrow() || crate::process::probes_stopped() {
            return;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

/// 有界运行 ffprobe：stdout/stderr 超限立即终止子进程，超时或应用退出同样收口。
async fn run_ffprobe(
    probe: &str,
    args: &[&str],
    path: &Path,
    timeout: Duration,
    action: &str,
) -> Result<std::process::Output, String> {
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err(format!("应用正在退出，已取消{action}"));
    }
    let mut command = crate::process::background_async(probe);
    command
        .arg("-hide_banner")
        .arg("-v")
        .arg("error")
        .args(["-protocol_whitelist", "file"])
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("未找到 ffprobe，无法完成{action}"));
        }
        Err(err) => return Err(format!("启动 ffprobe 失败：{err}")),
    };
    crate::process::track_child(&child);
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err("启动 ffprobe 失败：缺少标准输出管道".to_owned());
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err("启动 ffprobe 失败：缺少错误输出管道".to_owned());
    };
    let outcome = {
        let work = async {
            let waited = async {
                child
                    .wait()
                    .await
                    .map_err(|err| format!("等待 ffprobe 失败：{err}"))
            };
            let (status, stdout, stderr) = tokio::try_join!(
                waited,
                read_pipe_limited(stdout, MAX_PROBE_STDOUT_BYTES, action),
                read_pipe_limited(stderr, MAX_PROBE_STDERR_BYTES, action),
            )?;
            Ok::<_, String>((status, stdout, stderr))
        };
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = wait_probe_cancelled() => Err(format!("应用正在退出，已取消{action}")),
            _ = tokio::time::sleep(timeout) => Err(format!("{action}超时")),
            result = &mut work => result,
        }
    };
    let (status, stdout, stderr) = match outcome {
        Ok(result) => result,
        Err(err) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(err);
        }
    };
    if !status.success() {
        return Err(format!(
            "{action}失败：{}",
            super::tail(&String::from_utf8_lossy(&stderr), 240)
        ));
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn local_copy_command(original: &Path) -> tokio::process::Command {
    let mut command = crate::process::background_async(ffmpeg::binary());
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-copyts")
        .args(["-protocol_whitelist", "file"])
        .arg("-i")
        .arg(original)
        .arg("-map")
        .arg("0:v")
        .arg("-map")
        .arg("0:a")
        .arg("-c")
        .arg("copy");
    command
}

async fn remux_part(
    original: &Path,
    output: &Path,
    trim: Option<(u64, u64)>,
    shift_ticks: i64,
) -> Result<(), String> {
    let mut command = local_copy_command(original);
    if let Some((keep_video, _)) = trim {
        command
            .arg("-bsf:v")
            .arg(format!("noise=drop='gte(n,{keep_video})'"));
    }
    let mut audio_filters = Vec::new();
    if let Some((_, keep_audio)) = trim {
        audio_filters.push(format!("noise=drop='gte(n,{keep_audio})'"));
    }
    if shift_ticks != 0 {
        audio_filters.push(format!(
            "setts=pts=PTS+({shift_ticks}):dts=DTS+({shift_ticks})"
        ));
    }
    if !audio_filters.is_empty() {
        command.arg("-bsf:a").arg(audio_filters.join(","));
    }
    command
        .arg("-mpegts_copyts")
        .arg("1")
        .arg("-f")
        .arg("mpegts")
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    run_tool(
        command,
        Duration::from_secs(REMUX_TIMEOUT_SECS),
        "ffmpeg",
        "分片重封装",
    )
    .await?;
    Ok(())
}

fn compact_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split('|').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name.trim() == key).then_some(value.trim())
    })
}

fn parse_keyframe_flags(line: &str) -> Result<bool, String> {
    let flags =
        compact_field(line, "flags").ok_or_else(|| "ffprobe 输出缺少视频包标记".to_string())?;
    Ok(flags.contains('K'))
}

async fn ensure_first_video_keyframe(probe: &str, path: &Path) -> Result<(), String> {
    let output = run_ffprobe(
        probe,
        &[
            "-select_streams",
            "v:0",
            "-read_intervals",
            "%+#1",
            "-show_entries",
            "packet=flags",
            "-of",
            "compact=p=0",
        ],
        path,
        Duration::from_secs(60),
        "校验新片关键帧",
    )
    .await?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "缺少视频关键帧".to_string())?;
    if !parse_keyframe_flags(line)? {
        return Err("首个视频包不是关键帧".into());
    }
    Ok(())
}

async fn probe_packets(probe: &str, path: &Path, stream: &str) -> Result<Vec<PacketRow>, String> {
    let output = run_ffprobe(
        probe,
        &[
            "-select_streams",
            stream,
            "-show_entries",
            "packet=pts,dts,flags,data_hash",
            "-show_data_hash",
            "sha256",
            // 明确按键名解析；compact 不输出 JSON 自动附加的 side_data_list。
            "-of",
            "compact=p=0",
        ],
        path,
        Duration::from_secs(PROBE_TIMEOUT_SECS),
        "读取压缩包",
    )
    .await?;
    let text =
        String::from_utf8(output.stdout).map_err(|_| "ffprobe 压缩包输出不是 UTF-8".to_string())?;
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if rows.len() >= MAX_PACKET_ROWS {
            return Err(format!("压缩包数量超过上限 {MAX_PACKET_ROWS}"));
        }
        rows.push(parse_packet_line(line)?);
    }
    Ok(rows)
}

/// 解析 `compact=p=0` 的命名输出：`pts=..|dts=..|flags=..|data_hash=SHA256:..`。
fn parse_packet_line(line: &str) -> Result<PacketRow, String> {
    let mut pts: Option<Option<i64>> = None;
    let mut dts: Option<Option<i64>> = None;
    let mut flags: Option<&str> = None;
    let mut hash: Option<&str> = None;
    for part in line.split('|') {
        let Some((key, value)) = part.split_once('=') else {
            return Err("无法解析压缩包校验行".into());
        };
        match key.trim() {
            "pts" => pts = Some(parse_optional_i64(value)?),
            "dts" => dts = Some(parse_optional_i64(value)?),
            "flags" => flags = Some(value.trim()),
            "data_hash" => hash = Some(value.trim()),
            _ => {}
        }
    }
    let pts = pts.ok_or_else(|| "压缩包校验行缺少 pts".to_string())?;
    let dts = dts.ok_or_else(|| "压缩包校验行缺少 dts".to_string())?;
    let flags = flags.ok_or_else(|| "压缩包校验行缺少 flags".to_string())?;
    let hash = hash.ok_or_else(|| "压缩包校验行缺少摘要".to_string())?;
    if !hash.starts_with("SHA256:") {
        return Err("压缩包缺少 SHA-256 摘要".into());
    }
    Ok(PacketRow {
        dts,
        pts,
        key: flags.contains('K'),
        hash: hash.to_string(),
    })
}

fn parse_optional_i64(text: &str) -> Result<Option<i64>, String> {
    let text = text.trim();
    if text.is_empty() || text == "N/A" {
        return Ok(None);
    }
    text.parse::<i64>()
        .map(Some)
        .map_err(|_| "无法解析压缩包时间戳".to_string())
}

struct RemuxTrackCheck {
    stream: &'static str,
    label: &'static str,
    keep: Option<u64>,
    shift: i64,
    tolerance: i64,
}

fn remux_tracks(trim: Option<(u64, u64)>, shift_ticks: i64) -> [RemuxTrackCheck; 2] {
    [
        RemuxTrackCheck {
            stream: "v:0",
            label: "视频",
            keep: trim.map(|keep| keep.0),
            shift: 0,
            tolerance: VIDEO_TICK_TOLERANCE,
        },
        RemuxTrackCheck {
            stream: "a:0",
            label: "音频",
            keep: trim.map(|keep| keep.1),
            shift: shift_ticks,
            tolerance: AUDIO_TICK_TOLERANCE,
        },
    ]
}

/// 逐包比对重封装分片的保留前缀：压缩包内容与关键帧标记必须一致；
/// 视频时间戳严格平移，音频允许最多 1 tick 的 90kHz 换算取整误差；
/// 包数必须与预期保留数完全一致（丢失或越界都失败）。
async fn verify_remux(
    probe: &str,
    original: &Path,
    remuxed: &Path,
    trim: Option<(u64, u64)>,
    shift_ticks: i64,
) -> Result<(u64, u64), String> {
    let mut kept = (0u64, 0u64);
    for (slot, track) in remux_tracks(trim, shift_ticks).into_iter().enumerate() {
        let before = probe_packets(probe, original, track.stream).await?;
        let after = probe_packets(probe, remuxed, track.stream).await?;
        let count = verify_track_rows(
            &before,
            &after,
            track.label,
            track.keep,
            track.shift,
            track.tolerance,
        )?;
        if slot == 0 {
            kept.0 = count;
        } else {
            kept.1 = count;
        }
    }
    Ok(kept)
}

fn verify_track_rows(
    before: &[PacketRow],
    after: &[PacketRow],
    label: &str,
    keep: Option<u64>,
    shift: i64,
    tolerance: i64,
) -> Result<u64, String> {
    if before.is_empty() {
        return Err(format!("原分片缺少{label}轨，不能安全裁剪"));
    }
    let expected = match keep {
        Some(keep) => {
            if keep == 0 {
                return Err(format!("裁剪决定保留 0 个{label}包，不能用 0 包省略整片"));
            }
            if keep > before.len() as u64 {
                return Err(format!(
                    "裁剪决定保留的{label}包数 {keep} 超出原分片包数 {}",
                    before.len()
                ));
            }
            keep
        }
        None => before.len() as u64,
    };
    if after.len() as u64 != expected {
        return Err(format!(
            "重封装{label}压缩包数不符：期望 {expected}，实际 {}",
            after.len()
        ));
    }
    for (index, (old, new)) in before
        .iter()
        .take(expected as usize)
        .zip(after.iter())
        .enumerate()
    {
        if old.hash != new.hash {
            return Err(format!("重封装{label}第 {index} 个包内容发生变化"));
        }
        if old.key != new.key {
            return Err(format!("重封装{label}第 {index} 个包关键帧标记发生变化"));
        }
        let expected_dts = shift_timestamp(old.dts, shift)?;
        let expected_pts = shift_timestamp(old.pts, shift)?;
        if !timestamp_matches(new.dts, expected_dts, tolerance)
            || !timestamp_matches(new.pts, expected_pts, tolerance)
        {
            return Err(format!(
                "重封装{label}第 {index} 个包时间戳偏移不符（允许 ±{tolerance} tick）"
            ));
        }
    }
    Ok(expected)
}

fn timestamp_matches(actual: Option<i64>, expected: Option<i64>, tolerance: i64) -> bool {
    match (actual, expected) {
        (Some(actual), Some(expected)) => {
            (i128::from(actual) - i128::from(expected)).abs() <= i128::from(tolerance)
        }
        (actual, expected) => actual == expected,
    }
}

fn shift_timestamp(value: Option<i64>, shift: i64) -> Result<Option<i64>, String> {
    match value {
        Some(timestamp) => timestamp
            .checked_add(shift)
            .map(Some)
            .ok_or_else(|| "时间戳偏移溢出".to_string()),
        None => Ok(None),
    }
}

async fn probe_media_info(probe: &str, path: &Path) -> Result<MediaInfo, String> {
    let value = probe_media_json(probe, path, true, "分片探测").await?;
    parse_media_info(&value, None)
}

/// 重封装分片已由 `verify_remux` 逐包核对并统计数量，这里只取起止时间，避免再次全片数包。
async fn probe_media_timing(
    probe: &str,
    path: &Path,
    counts: (u64, u64),
) -> Result<MediaInfo, String> {
    let value = probe_media_json(probe, path, false, "分片时长探测").await?;
    parse_media_info(&value, Some(counts))
}

async fn probe_media_json(
    probe: &str,
    path: &Path,
    count_packets: bool,
    action: &str,
) -> Result<serde_json::Value, String> {
    let entries = if count_packets {
        "format=start_time,duration:stream=codec_type,nb_read_packets,start_time,duration"
    } else {
        "format=start_time,duration:stream=codec_type,start_time,duration"
    };
    let mut args = Vec::with_capacity(5);
    if count_packets {
        args.push("-count_packets");
    }
    args.extend(["-show_entries", entries, "-of", "json"]);
    let output = run_ffprobe(
        probe,
        &args,
        path,
        Duration::from_secs(PROBE_TIMEOUT_SECS),
        action,
    )
    .await?;
    serde_json::from_slice(&output.stdout).map_err(|err| format!("解析{action}结果失败：{err}"))
}

fn parse_media_info(
    value: &serde_json::Value,
    known_counts: Option<(u64, u64)>,
) -> Result<MediaInfo, String> {
    let mut video_packets = 0u64;
    let mut audio_packets = 0u64;
    let mut min_stream_start: Option<i64> = None;
    let mut max_stream_duration: Option<i64> = None;
    if let Some(streams) = value.get("streams").and_then(|item| item.as_array()) {
        for stream in streams {
            let kind = stream
                .get("codec_type")
                .and_then(|item| item.as_str())
                .unwrap_or("");
            if kind != "video" && kind != "audio" {
                continue;
            }
            if known_counts.is_none() {
                let count = parse_json_u64(stream.get("nb_read_packets"))
                    .ok_or_else(|| "分片探测结果缺少压缩包计数".to_string())?;
                if kind == "video" {
                    video_packets = video_packets
                        .checked_add(count)
                        .ok_or_else(|| "压缩包计数溢出".to_string())?;
                } else {
                    audio_packets = audio_packets
                        .checked_add(count)
                        .ok_or_else(|| "压缩包计数溢出".to_string())?;
                }
            }
            if let Some(start) = parse_json_seconds_us(stream.get("start_time")) {
                min_stream_start = Some(min_stream_start.map_or(start, |old| old.min(start)));
            }
            if let Some(duration) = parse_json_seconds_us(stream.get("duration")) {
                max_stream_duration =
                    Some(max_stream_duration.map_or(duration, |old| old.max(duration)));
            }
        }
    }
    let format = value
        .get("format")
        .ok_or_else(|| "分片探测结果缺少封装信息".to_string())?;
    let start_us = parse_json_seconds_us(format.get("start_time"))
        .or(min_stream_start)
        .ok_or_else(|| "无法读取分片起始时间".to_string())?;
    let duration_us = parse_json_seconds_us(format.get("duration"))
        .filter(|duration| *duration > 0)
        .or(max_stream_duration)
        .ok_or_else(|| "无法读取分片时长".to_string())?;
    if duration_us <= 0 {
        return Err("分片时长无效".into());
    }
    let (video_packets, audio_packets) = known_counts.unwrap_or((video_packets, audio_packets));
    Ok(MediaInfo {
        start_us,
        duration_us,
        video_packets,
        audio_packets,
    })
}

fn parse_json_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    match value? {
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        serde_json::Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

fn parse_json_seconds_us(value: Option<&serde_json::Value>) -> Option<i64> {
    match value? {
        serde_json::Value::String(text) => {
            let text = text.trim();
            if text.is_empty() || text.eq_ignore_ascii_case("N/A") {
                return None;
            }
            seconds_to_us(text.parse::<f64>().ok()?)
        }
        serde_json::Value::Number(number) => seconds_to_us(number.as_f64()?),
        _ => None,
    }
}

fn seconds_to_us(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() {
        return None;
    }
    let microseconds = (seconds * 1_000_000.0).round();
    if !microseconds.is_finite() || microseconds < i64::MIN as f64 || microseconds > i64::MAX as f64
    {
        return None;
    }
    Some(microseconds as i64)
}

async fn verify_merged_output(
    path: &Path,
    expected_video: u64,
    expected_audio: u64,
) -> Result<(), String> {
    let probe =
        ffmpeg::probe_binary().ok_or_else(|| "未找到 ffprobe，无法校验合并产物".to_string())?;
    let info = probe_media_info(&probe, path)
        .await
        .map_err(|err| format!("合并产物校验失败：{err}"))?;
    if info.video_packets != expected_video || info.audio_packets != expected_audio {
        return Err(format!(
            "合并产物压缩包数量不一致：视频 {}/{}，音频 {}/{}",
            info.video_packets, expected_video, info.audio_packets, expected_audio
        ));
    }
    Ok(())
}

/// 只允许替换录制开始时预留的空文件。检查与提交复用录制命名锁，拒绝符号链接。
fn is_placeholder(meta: std::io::Result<std::fs::Metadata>) -> Result<bool, String> {
    match meta {
        Ok(m) if m.is_file() && m.len() == 0 => Ok(true),
        Ok(_) => Err("合并目标已存在且非空或不是普通文件".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("检查合并目标失败：{e}")),
    }
}

fn publish_staged_noclobber(staged: &Path, output: &Path) -> Result<(), String> {
    let temp = tempfile::TempPath::try_from_path(staged)
        .map_err(|err| format!("准备提交合成成品失败：{err}"))?;
    let _reservation = crate::filename::lock_recording_names();
    if is_placeholder(std::fs::symlink_metadata(output))
        .map_err(|e| format!("提交合成成品失败：{e}"))?
    {
        std::fs::remove_file(output).map_err(|e| format!("移除录制占位文件失败：{e}"))?;
    }
    crate::fsutil::persist_noclobber(temp, output)
        .map_err(|err| format!("提交合成成品失败：{}", err.error))
}

async fn ensure_output_available(output: &Path) -> Result<(), String> {
    is_placeholder(tokio::fs::symlink_metadata(output).await).map(|_| ())
}

#[cfg(test)]
mod tests {
    fn ticks_to_us(ticks: i64) -> i64 {
        round_div(i128::from(ticks) * 100, 9) as i64
    }
    use super::*;
    use crate::segment::part_name;

    fn temp_dir_count(dir: &Path, prefix: &str) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
            .count()
    }

    async fn run_fixture_ffmpeg(args: &[String]) {
        let output = tokio::process::Command::new(ffmpeg::binary())
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .expect("启动夹具 ffmpeg 失败");
        assert!(
            output.status.success(),
            "ffmpeg 夹具失败：{}\nargs={args:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// 生成音视频时长可不同的临时合成片，供接缝解码回归使用。
    async fn make_fixture_clip(path: &Path, video_secs: &str, audio_secs: &str) {
        let args = vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("testsrc2=size=160x120:rate=10:duration={video_secs}"),
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("sine=frequency=440:sample_rate=48000:duration={audio_secs}"),
            "-map".to_string(),
            "0:v".to_string(),
            "-map".to_string(),
            "1:a".to_string(),
            "-c:v".to_string(),
            "libx264".to_string(),
            "-preset".to_string(),
            "ultrafast".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
            "-g".to_string(),
            "10".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "96k".to_string(),
            path.to_string_lossy().into_owned(),
        ];
        run_fixture_ffmpeg(&args).await;
    }

    /// 用变化的画面与扫频音生成连续素材，按 `times` 的关键帧边界切成独立 TS 段。
    async fn make_segments(root: &Path, seconds: u32, times: &[u32], label: &str) -> Vec<PathBuf> {
        let pattern = root.join(format!("{label}%04d.ts"));
        let times_arg = times
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let args = vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            "testsrc2=size=160x120:rate=10".to_string(),
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("aevalsrc=0.25*sin(2*PI*(440+30*t)*t):s=48000:d={seconds}"),
            "-t".to_string(),
            seconds.to_string(),
            "-map".to_string(),
            "0:v".to_string(),
            "-map".to_string(),
            "1:a".to_string(),
            "-c:v".to_string(),
            "libx264".to_string(),
            "-preset".to_string(),
            "ultrafast".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
            "-g".to_string(),
            "10".to_string(),
            "-keyint_min".to_string(),
            "10".to_string(),
            "-sc_threshold".to_string(),
            "0".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "96k".to_string(),
            "-f".to_string(),
            "segment".to_string(),
            "-segment_times".to_string(),
            times_arg,
            "-segment_format".to_string(),
            "mpegts".to_string(),
            "-reset_timestamps".to_string(),
            "1".to_string(),
            pattern.to_string_lossy().into_owned(),
        ];
        run_fixture_ffmpeg(&args).await;
        (0..=times.len())
            .map(|index| root.join(format!("{label}{index:04}.ts")))
            .collect()
    }

    /// 把若干原始 TS 段流复制连续封装成一片；可选给音频整体加上固定时间偏移，
    /// 模拟不同连接之间音画起始偏移不一致。
    async fn concat_fixture_pieces(
        root: &Path,
        segments: &[PathBuf],
        output: &Path,
        label: &str,
        audio_shift_ticks: Option<i64>,
    ) {
        let list = root.join(format!("{label}.txt"));
        let mut body = String::new();
        for segment in segments {
            let absolute = std::path::absolute(segment).unwrap_or_else(|_| segment.clone());
            let text = absolute.display().to_string().replace('\u{27}', "'\\''");
            body.push_str(&format!("file '{text}'\n"));
        }
        std::fs::write(&list, body).unwrap();
        let mut args = vec![
            "-f".to_string(),
            "concat".to_string(),
            "-safe".to_string(),
            "0".to_string(),
            "-i".to_string(),
            list.to_string_lossy().into_owned(),
            "-c".to_string(),
            "copy".to_string(),
        ];
        if let Some(shift) = audio_shift_ticks {
            args.push("-bsf:a".to_string());
            args.push(format!("setts=pts=PTS+({shift}):dts=DTS+({shift})"));
        }
        args.extend([
            "-f".to_string(),
            "mpegts".to_string(),
            output.to_string_lossy().into_owned(),
        ]);
        run_fixture_ffmpeg(&args).await;
    }

    fn set_fixture_mtime(path: &Path, secs: i64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(secs as u64))
            .unwrap();
    }

    async fn test_packets(path: &Path, stream: &str) -> Vec<PacketRow> {
        let probe = ffmpeg::probe_binary().expect("需要 ffprobe");
        probe_packets(&probe, path, stream)
            .await
            .unwrap_or_else(|err| panic!("探测 {} 失败：{err}", path.display()))
    }

    fn hashes(rows: &[PacketRow]) -> Vec<String> {
        rows.iter().map(|row| row.hash.clone()).collect()
    }

    fn first_hash_index(rows: &[PacketRow], hash: &str) -> usize {
        rows.iter()
            .position(|row| row.hash == hash)
            .expect("新片首包内容必须出现在旧片里")
    }

    /// 根据两片原始压缩包计算接缝：旧片保留到新片首个关键帧/音频包之前。
    fn cut_from_rows(
        old_part: u32,
        new_part: u32,
        old_video: &[PacketRow],
        old_audio: &[PacketRow],
        new_video: &[PacketRow],
        new_audio: &[PacketRow],
    ) -> Cut {
        let keep_video = first_hash_index(old_video, &new_video[0].hash);
        let keep_audio = first_hash_index(old_audio, &new_audio[0].hash);
        assert!(keep_video > 0 && keep_video < old_video.len());
        assert!(keep_audio > 0 && keep_audio < old_audio.len());
        let video_ticks = old_video[keep_video].dts.unwrap() - new_video[0].dts.unwrap();
        let audio_ticks =
            old_audio[keep_audio].dts.unwrap() - new_audio[0].dts.unwrap() - video_ticks;
        let audio_shift_us = ticks_to_us(audio_ticks);
        assert_eq!(us_to_ticks(audio_shift_us), audio_ticks);
        Cut {
            old_part,
            keep_video: keep_video as u64,
            keep_audio: keep_audio as u64,
            new_part,
            audio_shift_us,
            overlap_ms: 0,
            video_offset_us: ticks_to_us(video_ticks),
        }
    }

    fn assert_strictly_increasing(rows: &[PacketRow], label: &str) {
        let mut previous: Option<i64> = None;
        for (index, row) in rows.iter().enumerate() {
            let dts = row
                .dts
                .unwrap_or_else(|| panic!("{label} 第 {index} 包缺少 DTS"));
            if let Some(previous) = previous {
                assert!(
                    dts > previous,
                    "{label} DTS 未严格递增：第 {index} 包 {dts} <= {previous}"
                );
            }
            previous = Some(dts);
        }
    }

    fn assert_seam_gap(rows: &[PacketRow], index: usize, expected: i64, label: &str) {
        assert!(index > 0 && index < rows.len());
        let before = rows[index - 1].dts.unwrap();
        let after = rows[index].dts.unwrap();
        let gap = after - before;
        assert!(
            (gap - expected).abs() <= 30,
            "{label} 接缝 {index} 间隔 {gap} tick，期望约 {expected}"
        );
    }

    #[test]
    fn splice_ticks_round_half_away_from_zero() {
        assert_eq!(us_to_ticks(0), 0);
        assert_eq!(us_to_ticks(49_000), 4_410);
        assert_eq!(us_to_ticks(-49_000), -4_410);
        assert_eq!(us_to_ticks(5), 0);
        assert_eq!(us_to_ticks(6), 1);
        assert_eq!(us_to_ticks(-6), -1);
        assert_eq!(us_to_ticks(11_111), 1_000);
        assert_eq!(us_to_ticks(55_556), 5_000);
        assert_eq!(round_div(50, 100), 1);
        assert_eq!(round_div(-50, 100), -1);
        assert_eq!(round_div(-49, 100), 0);
        for ticks in [-541_920i64, -4_800, -1, 0, 1, 1_920, 5_419_920] {
            assert_eq!(us_to_ticks(ticks_to_us(ticks)), ticks);
        }
    }

    #[tokio::test]
    async fn splice_build_rejects_inconsistent_cuts_before_touching_parts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("rec.mp4");
        for index in 0..4 {
            std::fs::write(dir.path().join(part_name(&base, index)), b"dummy").unwrap();
        }
        let cut = |old_part: u32, new_part: u32| Cut {
            old_part,
            keep_video: 5,
            keep_audio: 5,
            new_part,
            audio_shift_us: 0,
            overlap_ms: 0,
            video_offset_us: 0,
        };
        let cases: Vec<(Vec<Cut>, Vec<u32>, &str)> = vec![
            (vec![cut(2, 1)], vec![], "早于"),
            (vec![cut(0, 9)], vec![], "不存在"),
            (vec![cut(0, 2)], vec![2], "冲突"),
            (vec![cut(0, 2), cut(1, 3)], vec![], "重叠"),
            (vec![cut(0, 2), cut(1, 2)], vec![], "重复"),
            (vec![cut(0, 2), cut(0, 3)], vec![], "重复"),
        ];
        for (cuts, duplicates, needle) in cases {
            let err = Prepared::build(&base, &cuts, &duplicates)
                .await
                .err()
                .expect("非法裁剪决定必须被拒绝");
            assert!(err.contains(needle), "错误信息应包含「{needle}」：{err}");
        }
        assert_eq!(temp_dir_count(dir.path(), ".omnirec-splice-"), 0);
        for index in 0..4 {
            assert_eq!(
                std::fs::read(dir.path().join(part_name(&base, index))).unwrap(),
                b"dummy"
            );
        }
    }

    /// 真实 ffmpeg 合成回归：连续两处重叠、音频校正累加并继承到后续分片、
    /// 中间旧片与纯重复片过滤、范围合并、容器参数、原片只读与不覆盖非空成品。
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg 和 ffprobe"]
    async fn splice_cuts_multiple_seams_duplicates_and_ranges_with_real_ffmpeg() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // 切点：4,6,8,9,10,12,14 -> 8 段（最后一段 14-16s 不使用）
        let segs = make_segments(dir, 16, &[4, 6, 8, 9, 10, 12, 14], "src").await;
        assert_eq!(segs.len(), 8);
        let base = dir.join("[t][100%][a'b].mp4");
        let part = |index: u32| PathBuf::from(part_name(&base, index));

        // part1=[0,8) 旧片；part2=[6,10) 第一次续录（音频整体 +4800 tick）；
        // part4=[8,12) 第二次续录（音频整体 -2880 tick）；part6=[12,14) 与 part4 同一进程。
        concat_fixture_pieces(
            dir,
            &[segs[0].clone(), segs[1].clone(), segs[2].clone()],
            &part(1),
            "p1",
            None,
        )
        .await;
        concat_fixture_pieces(
            dir,
            &[segs[2].clone(), segs[3].clone(), segs[4].clone()],
            &part(2),
            "p2",
            Some(4800),
        )
        .await;
        std::fs::copy(&segs[5], part(3)).unwrap(); // 2..4 之间被过滤的旧片
        concat_fixture_pieces(
            dir,
            &[segs[3].clone(), segs[4].clone(), segs[5].clone()],
            &part(4),
            "p4",
            Some(-2880),
        )
        .await;
        std::fs::copy(part(4), part(5)).unwrap(); // 纯重复整片
        concat_fixture_pieces(dir, &[segs[6].clone()], &part(6), "p6", Some(-2880)).await;

        for index in 1..=6 {
            set_fixture_mtime(&part(index), 1_700_000_000 + index as i64);
        }
        let originals: Vec<(u32, Vec<u8>, u64, i64)> = (1..=6)
            .map(|index| {
                let path = part(index);
                let meta = std::fs::metadata(&path).unwrap();
                let mtime = meta
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64;
                (index, std::fs::read(&path).unwrap(), meta.len(), mtime)
            })
            .collect();
        let orig_size = |index: u32| {
            originals
                .iter()
                .find(|(candidate, ..)| *candidate == index)
                .unwrap()
                .2
        };

        let p1_v = test_packets(&part(1), "v:0").await;
        let p1_a = test_packets(&part(1), "a:0").await;
        let p2_v = test_packets(&part(2), "v:0").await;
        let p2_a = test_packets(&part(2), "a:0").await;
        let p4_v = test_packets(&part(4), "v:0").await;
        let p4_a = test_packets(&part(4), "a:0").await;
        let p6_v = test_packets(&part(6), "v:0").await;
        let p6_a = test_packets(&part(6), "a:0").await;
        let cut1 = cut_from_rows(1, 2, &p1_v, &p1_a, &p2_v, &p2_a);
        let cut2 = cut_from_rows(2, 4, &p2_v, &p2_a, &p4_v, &p4_a);
        assert_eq!(us_to_ticks(cut1.audio_shift_us), -4_800);
        assert_eq!(us_to_ticks(cut2.audio_shift_us), 7_680);
        assert_eq!(us_to_ticks(cut1.video_offset_us), 541_920);
        assert_eq!(us_to_ticks(cut2.video_offset_us), 177_120);

        let prepared = Prepared::build(&base, &[cut1.clone(), cut2.clone()], &[5])
            .await
            .expect("裁剪分片准备失败");
        assert_eq!(temp_dir_count(dir, ".omnirec-splice-"), 1);
        let metas = prepared.metas();
        let indices: Vec<u32> = metas.iter().map(|(index, ..)| *index).collect();
        assert_eq!(indices, vec![1, 2, 4, 6]);
        for (index, size, mtime) in &metas {
            assert_eq!(*mtime, 1_700_000_000 + *index as i64, "必须保留原片 mtime");
            if *index == 1 || *index == 2 {
                assert!(
                    *size > 0 && *size < orig_size(*index),
                    "裁剪后片 {index} 应缩小"
                );
            } else {
                assert_eq!(*size, orig_size(*index), "未受影响的片保持原大小");
            }
        }
        let duration = prepared.duration_us();
        assert!(
            (13_500_000..15_000_000).contains(&duration),
            "裁剪后时长应约为 14 秒：{duration}"
        );

        let k1v = cut1.keep_video as usize;
        let k1a = cut1.keep_audio as usize;
        let k2v = cut2.keep_video as usize;
        let k2a = cut2.keep_audio as usize;
        let mut expected_v = p1_v[..k1v].to_vec();
        expected_v.extend(p2_v[..k2v].iter().cloned());
        expected_v.extend(p4_v.iter().cloned());
        expected_v.extend(p6_v.iter().cloned());
        let mut expected_a = p1_a[..k1a].to_vec();
        expected_a.extend(p2_a[..k2a].iter().cloned());
        expected_a.extend(p4_a.iter().cloned());
        expected_a.extend(p6_a.iter().cloned());

        // 1) 完整合并为 TS：逐包摘要、接缝间隔与关键帧。
        let full_ts = dir.join("full.ts");
        let size = prepared.merge_range(&full_ts, 0, None).await.unwrap();
        assert_eq!(size, std::fs::metadata(&full_ts).unwrap().len());
        assert!(size > 0);
        let out_v = test_packets(&full_ts, "v:0").await;
        let out_a = test_packets(&full_ts, "a:0").await;
        assert_eq!(
            hashes(&out_v),
            hashes(&expected_v),
            "视频压缩包序列必须等于保留序列"
        );
        assert_eq!(
            hashes(&out_a),
            hashes(&expected_a),
            "音频压缩包序列必须等于保留序列"
        );
        assert_strictly_increasing(&out_v, "完整 TS 视频");
        assert_strictly_increasing(&out_a, "完整 TS 音频");
        assert!(out_v[k1v].key, "第一处新片首帧必须是关键帧");
        assert!(out_v[k1v + k2v].key, "第二处新片首帧必须是关键帧");
        assert_seam_gap(&out_v, k1v, 9_000, "完整 TS 视频 1");
        assert_seam_gap(&out_v, k1v + k2v, 9_000, "完整 TS 视频 2");
        assert_seam_gap(&out_a, k1a, 1_920, "完整 TS 音频 1");
        assert_seam_gap(&out_a, k1a + k2a, 1_920, "完整 TS 音频 2");
        let after_new = k1a + k2a + p4_a.len();
        assert!(out_a[after_new].dts.unwrap() > out_a[after_new - 1].dts.unwrap());
        assert_eq!(
            temp_dir_count(dir, ".omnirec-merge-"),
            0,
            "合并临时目录应清理"
        );

        // 2) 范围合并 [2,5) = 保留片 2 与 4：接缝仍需按全局偏移对齐。
        let range_ts = dir.join("range.ts");
        prepared.merge_range(&range_ts, 2, Some(5)).await.unwrap();
        let range_v = test_packets(&range_ts, "v:0").await;
        let range_a = test_packets(&range_ts, "a:0").await;
        let mut range_expected_v = p2_v[..k2v].to_vec();
        range_expected_v.extend(p4_v.iter().cloned());
        let mut range_expected_a = p2_a[..k2a].to_vec();
        range_expected_a.extend(p4_a.iter().cloned());
        assert_eq!(hashes(&range_v), hashes(&range_expected_v));
        assert_eq!(hashes(&range_a), hashes(&range_expected_a));
        assert_strictly_increasing(&range_v, "范围 TS 视频");
        assert_strictly_increasing(&range_a, "范围 TS 音频");
        assert!(range_v[k2v].key);
        assert_seam_gap(&range_v, k2v, 9_000, "范围 TS 视频接缝");
        assert_seam_gap(&range_a, k2a, 1_920, "范围 TS 音频接缝");

        // 3) 范围 [4, None) = 保留片 4 与 6；[1,2) = 只保留被裁剪的旧片。
        let tail_ts = dir.join("tail.ts");
        prepared.merge_range(&tail_ts, 4, None).await.unwrap();
        let tail_v = test_packets(&tail_ts, "v:0").await;
        let tail_a = test_packets(&tail_ts, "a:0").await;
        let mut tail_expected_v = p4_v.clone();
        tail_expected_v.extend(p6_v.iter().cloned());
        let mut tail_expected_a = p4_a.clone();
        tail_expected_a.extend(p6_a.iter().cloned());
        assert_eq!(hashes(&tail_v), hashes(&tail_expected_v));
        assert_eq!(hashes(&tail_a), hashes(&tail_expected_a));
        assert_strictly_increasing(&tail_v, "尾段 TS 视频");
        assert_strictly_increasing(&tail_a, "尾段 TS 音频");

        let single_ts = dir.join("single.ts");
        prepared.merge_range(&single_ts, 1, Some(2)).await.unwrap();
        assert_eq!(
            hashes(&test_packets(&single_ts, "v:0").await),
            hashes(&p1_v[..k1v])
        );
        assert_eq!(
            hashes(&test_packets(&single_ts, "a:0").await),
            hashes(&p1_a[..k1a])
        );

        // 4) FLV 与 MP4：保留容器参数与 FLV 音频时间修正，包数仍与保留序列一致。
        let full_flv = dir.join("full.flv");
        prepared.merge_range(&full_flv, 0, None).await.unwrap();
        let flv_v = test_packets(&full_flv, "v:0").await;
        let flv_a = test_packets(&full_flv, "a:0").await;
        assert_eq!(flv_v.len(), expected_v.len());
        assert_eq!(flv_a.len(), expected_a.len());
        assert_strictly_increasing(&flv_v, "FLV 视频");
        assert_strictly_increasing(&flv_a, "FLV 音频");

        let full_mp4 = dir.join("full.mp4");
        prepared.merge_range(&full_mp4, 0, None).await.unwrap();
        assert!(std::fs::metadata(&full_mp4).unwrap().len() > 0);
        assert_eq!(test_packets(&full_mp4, "v:0").await.len(), expected_v.len());
        assert_eq!(test_packets(&full_mp4, "a:0").await.len(), expected_a.len());

        // 5) 空范围报错；非空成品不覆盖；空成品可原子替换。
        assert!(prepared
            .merge_range(&dir.join("none.ts"), 7, None)
            .await
            .is_err());
        assert!(prepared
            .merge_range(&dir.join("none.ts"), 0, Some(0))
            .await
            .is_err());
        let existing = dir.join("existing.ts");
        std::fs::write(&existing, b"COMPLETE").unwrap();
        let err = prepared.merge_range(&existing, 0, None).await.unwrap_err();
        assert!(err.contains("已存在"), "{err}");
        assert_eq!(std::fs::read(&existing).unwrap(), b"COMPLETE");
        let empty_target = dir.join("empty-output.ts");
        std::fs::write(&empty_target, b"").unwrap();
        assert!(prepared.merge_range(&empty_target, 4, None).await.unwrap() > 0);
        assert!(!std::fs::read(&empty_target).unwrap().is_empty());
        assert_eq!(temp_dir_count(dir, ".omnirec-merge-"), 0);

        // 原分片始终只读；释放 Prepared 后临时目录清理。
        for (index, bytes, _, _) in &originals {
            assert_eq!(
                &std::fs::read(part(*index)).unwrap(),
                bytes,
                "原片 {index} 被改动"
            );
        }
        drop(prepared);
        assert_eq!(
            temp_dir_count(dir, ".omnirec-splice-"),
            0,
            "裁剪临时目录应清理"
        );
    }

    /// 真实 ffmpeg 合成回归：纯重复整片跳过、keep=0 的旧片整片省略、
    /// 非关键帧新片拒绝，以及裁剪后无剩余分片报错。
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg 和 ffprobe"]
    async fn splice_keep_zero_duplicates_and_keyframe_rejection_with_real_ffmpeg() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let segs = make_segments(dir, 8, &[4, 6], "k0").await;
        assert_eq!(segs.len(), 3);
        let base = dir.join("keep0.mp4");
        let part = |index: u32| PathBuf::from(part_name(&base, index));
        std::fs::copy(&segs[0], part(0)).unwrap(); // [0,4)
        std::fs::copy(&segs[1], part(1)).unwrap(); // [4,6) 将被整片省略
        concat_fixture_pieces(
            dir,
            &[segs[1].clone(), segs[2].clone()],
            &part(2),
            "k0p2",
            None,
        )
        .await; // [4,8) 重放覆盖 part1 后接新内容
        std::fs::copy(part(2), part(3)).unwrap(); // 纯重复整片
        for index in 0..=3 {
            set_fixture_mtime(&part(index), 1_700_100_000 + index as i64);
        }
        let originals: Vec<(u32, Vec<u8>)> = (0..=3)
            .map(|index| (index, std::fs::read(part(index)).unwrap()))
            .collect();
        let p0_v = test_packets(&part(0), "v:0").await;
        let p0_a = test_packets(&part(0), "a:0").await;
        let p1_v = test_packets(&part(1), "v:0").await;
        let p1_a = test_packets(&part(1), "a:0").await;
        let p2_v = test_packets(&part(2), "v:0").await;
        let p2_a = test_packets(&part(2), "a:0").await;
        let video_ticks = p1_v[0].dts.unwrap() - p2_v[0].dts.unwrap();
        let audio_ticks = (p1_a[0].dts.unwrap() - p2_a[0].dts.unwrap()) - video_ticks;
        assert!(video_ticks.abs() <= 2 && audio_ticks.abs() <= 2);
        let cut = Cut {
            old_part: 1,
            keep_video: 0,
            keep_audio: 0,
            new_part: 2,
            audio_shift_us: ticks_to_us(audio_ticks),
            overlap_ms: 0,
            video_offset_us: ticks_to_us(video_ticks),
        };
        let prepared = Prepared::build(&base, &[cut], &[3])
            .await
            .expect("keep=0 与纯重复过滤失败");
        let metas = prepared.metas();
        assert_eq!(
            metas.iter().map(|(index, ..)| *index).collect::<Vec<_>>(),
            vec![0, 2]
        );
        for (index, size, mtime) in &metas {
            assert_eq!(*mtime, 1_700_100_000 + *index as i64);
            assert_eq!(*size, std::fs::metadata(part(*index)).unwrap().len());
        }
        let out = dir.join("keep0.ts");
        prepared.merge_range(&out, 0, None).await.unwrap();
        let out_v = test_packets(&out, "v:0").await;
        let out_a = test_packets(&out, "a:0").await;
        let mut expected_v = p0_v.clone();
        expected_v.extend(p2_v.iter().cloned());
        let mut expected_a = p0_a.clone();
        expected_a.extend(p2_a.iter().cloned());
        assert_eq!(
            hashes(&out_v),
            hashes(&expected_v),
            "旧片 1 与重复片 3 都应省略"
        );
        assert_eq!(hashes(&out_a), hashes(&expected_a));
        assert_strictly_increasing(&out_v, "keep=0 视频");
        assert_strictly_increasing(&out_a, "keep=0 音频");
        drop(prepared);
        for (index, bytes) in &originals {
            assert_eq!(
                &std::fs::read(part(*index)).unwrap(),
                bytes,
                "原片 {index} 被改动"
            );
        }
        assert_eq!(temp_dir_count(dir, ".omnirec-splice-"), 0);

        // 首帧不是关键帧的新片必须拒绝。
        let bad_base = dir.join("bad.mp4");
        let bad_new = PathBuf::from(part_name(&bad_base, 2));
        std::fs::copy(part(0), part_name(&bad_base, 0)).unwrap();
        run_fixture_ffmpeg(&[
            "-copyts".to_string(),
            "-i".to_string(),
            part(2).to_string_lossy().into_owned(),
            "-map".to_string(),
            "0:v".to_string(),
            "-map".to_string(),
            "0:a".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-bsf:v".to_string(),
            "noise=drop='eq(n,0)'".to_string(),
            "-mpegts_copyts".to_string(),
            "1".to_string(),
            "-f".to_string(),
            "mpegts".to_string(),
            bad_new.to_string_lossy().into_owned(),
        ])
        .await;
        let bad_cut = Cut {
            old_part: 0,
            keep_video: 1,
            keep_audio: 1,
            new_part: 2,
            audio_shift_us: 0,
            overlap_ms: 0,
            video_offset_us: 0,
        };
        let err = Prepared::build(&bad_base, &[bad_cut], &[])
            .await
            .err()
            .expect("非关键帧新片必须被拒绝");
        assert!(err.contains("关键帧"), "{err}");
        assert_eq!(temp_dir_count(dir, ".omnirec-splice-"), 0);

        // 所有分片都被判为纯重复时不能生成空成品。
        let empty_base = dir.join("all-dup.mp4");
        std::fs::copy(&segs[0], part_name(&empty_base, 0)).unwrap();
        let err = Prepared::build(&empty_base, &[], &[0])
            .await
            .err()
            .expect("全部省略必须报错");
        assert!(err.contains("没有可保留"), "{err}");
    }

    fn row(dts: Option<i64>, pts: Option<i64>, key: bool, hash: &str) -> PacketRow {
        PacketRow {
            dts,
            pts,
            key,
            hash: hash.to_string(),
        }
    }

    fn spec(keep_video: u64, keep_audio: u64) -> CutSpec {
        CutSpec {
            old_part: 0,
            keep_video,
            keep_audio,
            new_part: 1,
            audio_shift_us: 0,
            video_offset_us: 0,
        }
    }

    #[test]
    fn parse_packet_line_uses_named_fields_instead_of_csv_positions() {
        let parsed =
            parse_packet_line("pts=132300|dts=131000|flags=K__|data_hash=SHA256:abcd").unwrap();
        assert_eq!(parsed.pts, Some(132300));
        assert_eq!(parsed.dts, Some(131000));
        assert!(parsed.key);
        assert_eq!(parsed.hash, "SHA256:abcd");

        let reordered =
            parse_packet_line("data_hash=SHA256:beef|flags=__K|dts=N/A|pts=N/A").unwrap();
        assert_eq!(reordered.pts, None);
        assert_eq!(reordered.dts, None);
        assert!(reordered.key);
        assert_eq!(reordered.hash, "SHA256:beef");

        // 旧 csv 的 4 列值顺序（默认 pts 在前）不能再被误当作按名解析。
        assert!(parse_packet_line("132300,131000,K__,SHA256:abcd").is_err());
        assert!(parse_packet_line("pts=1|dts=2|flags=K__|data_hash=md5:abcd").is_err());
    }

    #[test]
    fn first_packet_keyframe_uses_named_flags() {
        assert!(parse_keyframe_flags("flags=K__").unwrap());
        assert!(parse_keyframe_flags("pts=1|flags=K_").unwrap());
        assert!(!parse_keyframe_flags("flags=___").unwrap());
        assert!(parse_keyframe_flags("pts=1").is_err());
    }

    #[test]
    fn remux_track_tolerances_are_strict_for_video_and_one_tick_for_audio() {
        let tracks = remux_tracks(Some((120, 90)), 441);
        assert_eq!(tracks[0].stream, "v:0");
        assert_eq!(tracks[0].keep, Some(120));
        assert_eq!(tracks[0].shift, 0);
        assert_eq!(tracks[0].tolerance, 0);

        assert_eq!(tracks[1].stream, "a:0");
        assert_eq!(tracks[1].keep, Some(90));
        assert_eq!(tracks[1].shift, 441);
        assert_eq!(tracks[1].tolerance, 1);
    }

    #[test]
    fn audio_timestamps_allow_one_tick_rounding_while_video_stays_strict() {
        let before = vec![
            row(Some(1000), Some(1000), false, "SHA256:a"),
            row(Some(1990), Some(2000), false, "SHA256:b"),
        ];
        let audio_after = vec![
            row(Some(1442), Some(1440), false, "SHA256:a"),
            row(Some(2430), Some(2442), false, "SHA256:b"),
        ];
        assert_eq!(
            verify_track_rows(
                &before,
                &audio_after,
                "音频",
                Some(2),
                441,
                AUDIO_TICK_TOLERANCE
            )
            .unwrap(),
            2
        );

        let audio_two_ticks = vec![
            row(Some(1443), Some(1440), false, "SHA256:a"),
            row(Some(2430), Some(2442), false, "SHA256:b"),
        ];
        assert!(verify_track_rows(
            &before,
            &audio_two_ticks,
            "音频",
            Some(2),
            441,
            AUDIO_TICK_TOLERANCE
        )
        .is_err());

        let video_one_tick = vec![
            row(Some(1001), Some(1000), false, "SHA256:a"),
            row(Some(1990), Some(2000), false, "SHA256:b"),
        ];
        assert!(verify_track_rows(
            &before,
            &video_one_tick,
            "视频",
            Some(2),
            0,
            VIDEO_TICK_TOLERANCE
        )
        .is_err());
    }

    #[test]
    fn remux_verification_keeps_missing_packet_hash_key_and_none_checks() {
        let before = vec![
            row(Some(1000), Some(1000), true, "SHA256:a"),
            row(Some(1990), Some(2000), false, "SHA256:b"),
        ];
        let after = before.clone();
        // 丢失、额外包、摘要或关键帧标记变化都必须失败。
        assert!(verify_track_rows(&before, &after[..1], "音频", None, 0, 1).is_err());
        let mut extra = after.clone();
        extra.push(row(Some(2990), Some(3000), false, "SHA256:c"));
        assert!(verify_track_rows(&before, &extra, "音频", None, 0, 1).is_err());
        let mut bad_hash = after.clone();
        bad_hash[1].hash = "SHA256:other".into();
        assert!(verify_track_rows(&before, &bad_hash, "音频", None, 0, 1).is_err());
        let mut bad_key = after.clone();
        bad_key[1].key = true;
        assert!(verify_track_rows(&before, &bad_key, "音频", None, 0, 1).is_err());

        let missing_before = vec![row(None, Some(10), true, "SHA256:x")];
        let filled_after = vec![row(Some(0), Some(10), true, "SHA256:x")];
        assert!(verify_track_rows(&missing_before, &filled_after, "视频", None, 0, 0).is_err());
        let same_none = vec![row(None, Some(10), true, "SHA256:x")];
        assert_eq!(
            verify_track_rows(&missing_before, &same_none, "视频", None, 0, 0).unwrap(),
            1
        );
    }

    #[test]
    fn zero_or_out_of_range_keep_is_rejected_not_clamped_or_omitted() {
        let positions = BTreeMap::from([(0u32, 0usize), (1u32, 1usize)]);
        let duplicates = BTreeSet::new();
        assert!(validate_specs(&[spec(0, 10)], &positions, &duplicates).is_err());
        assert!(validate_specs(&[spec(10, 0)], &positions, &duplicates).is_err());
        assert!(validate_specs(&[spec(10, 10)], &positions, &duplicates).is_ok());

        let before = vec![
            row(Some(1), Some(1), true, "SHA256:a"),
            row(Some(2), Some(2), false, "SHA256:b"),
        ];
        let after = before.clone();
        assert!(verify_track_rows(&before, &after, "视频", Some(0), 0, 0).is_err());
        assert!(verify_track_rows(&before, &after, "视频", Some(3), 0, 0).is_err());
        assert_eq!(
            verify_track_rows(&before, &after, "视频", Some(2), 0, 0).unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn bounded_probe_reader_rejects_output_over_limit() {
        let data = vec![b'x'; 64];
        let ok = read_pipe_limited(&data[..], 64, "测试探测").await.unwrap();
        assert_eq!(ok, data);
        let err = read_pipe_limited(&data[..], 63, "测试探测")
            .await
            .unwrap_err();
        assert!(err.contains("上限"), "{err}");
    }

    #[test]
    fn publish_noclobber_preserves_existing_output_and_commits_fresh_one() {
        let dir = tempfile::Builder::new()
            .prefix(".omnirec-splice-test-")
            .tempdir_in(".")
            .unwrap();
        let staged = dir.path().join("staged.ts");
        let output = dir.path().join("out.ts");
        std::fs::write(&staged, b"new").unwrap();
        std::fs::write(&output, b"other process").unwrap();
        let err = publish_staged_noclobber(&staged, &output).unwrap_err();
        assert!(err.contains("提交合成成品失败"), "{err}");
        assert_eq!(std::fs::read(&output).unwrap(), b"other process");

        let staged_ok = dir.path().join("staged-ok.ts");
        let output_ok = dir.path().join("out-ok.ts");
        std::fs::write(&staged_ok, b"fresh").unwrap();
        publish_staged_noclobber(&staged_ok, &output_ok).unwrap();
        assert_eq!(std::fs::read(&output_ok).unwrap(), b"fresh");
        assert!(!staged_ok.exists());
        let reserved =
            crate::filename::reserve_unique_path(&dir.path().join("reserved.flv")).unwrap();
        std::fs::write(&staged_ok, b"movie").unwrap();
        publish_staged_noclobber(&staged_ok, &reserved).unwrap();
        assert_eq!(std::fs::read(&reserved).unwrap(), b"movie");
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            let victim = dir.path().join("empty");
            std::fs::write(&victim, b"").unwrap();
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            std::fs::write(&staged_ok, b"other").unwrap();
            assert!(publish_staged_noclobber(&staged_ok, &link).is_err());
            assert!(link.is_symlink());
            assert_eq!(std::fs::read(victim).unwrap(), b"");
        }
    }

    #[test]
    fn remux_timing_can_reuse_verified_packet_counts() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"streams":[{"codec_type":"video","start_time":"1.000000","duration":"2.000000"},{"codec_type":"audio","start_time":"0.900000","duration":"2.100000"}],"format":{"start_time":"0.900000","duration":"2.100000"}}"#,
        )
        .unwrap();
        let info = parse_media_info(&value, Some((12, 34))).unwrap();
        assert_eq!(info.video_packets, 12);
        assert_eq!(info.audio_packets, 34);
        assert_eq!(info.start_us, 900_000);
        assert_eq!(info.duration_us, 2_100_000);
        assert!(parse_media_info(&value, None).is_err());
    }

    fn decode_args(seam_offset_us: i64, first_offset_us: i64) -> Vec<String> {
        let command = local_decode_command(
            "ffmpeg",
            Path::new("staging.flv"),
            Some((seam_offset_us, first_offset_us)),
        );
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn assert_pair(args: &[String], flag: &str, value: &str) {
        assert!(
            args.windows(2)
                .any(|pair| pair[0].as_str() == flag && pair[1].as_str() == value),
            "缺少 {flag} {value}：{args:?}"
        );
    }

    fn assert_seam_decode_args(args: &[String]) {
        assert!(args.iter().any(|arg| arg == "-xerror"), "{args:?}");
        assert_pair(args, "-abort_on", "empty_output_stream");
        assert_pair(args, "-protocol_whitelist", "file");
        assert_pair(args, "-t", "1.5");
        assert_pair(args, "-map", "0:v:0");
        assert_pair(args, "-map", "0:a:0");
        assert_pair(args, "-fps_mode:v", "passthrough");
        assert_pair(args, "-enc_time_base:v", "demux");
        assert_pair(args, "-f", "null");
        let input = args.iter().position(|arg| arg == "-i").expect("缺少 -i");
        assert_eq!(args.get(input + 1).map(String::as_str), Some("staging.flv"));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn seam_decode_command_places_seek_by_window_start() {
        // start = 0：省略 -ss（首个分片即接缝，或接缝距片首不超过 0.5s）。
        for (seam, first) in [(1_000_000, 1_000_000), (1_500_000, 1_000_000)] {
            let args = decode_args(seam, first);
            assert_seam_decode_args(&args);
            assert!(!args.iter().any(|arg| arg == "-ss"), "{args:?}");
        }

        let ss_index = |args: &[String]| -> usize {
            let mut found = args
                .iter()
                .enumerate()
                .filter(|(_, arg)| arg.as_str() == "-ss");
            let (index, _) = found.next().expect("缺少 -ss");
            assert!(found.next().is_none(), "-ss 不应重复：{args:?}");
            index
        };
        let input = |args: &[String]| args.iter().position(|arg| arg == "-i").expect("缺少 -i");

        // 近零起点（0 < start <= 0.5s）：-ss 位于输入之后（输出定位），微秒精度不变。
        for (seam, first, seek) in [
            (1_500_001, 1_000_000, "0.000001"),
            (2_000_000, 1_000_000, "0.500000"),
        ] {
            let args = decode_args(seam, first);
            assert_seam_decode_args(&args);
            let ss = ss_index(&args);
            assert_eq!(args[ss + 1].as_str(), seek);
            assert!(ss > input(&args), "-ss 应位于输入之后：{args:?}");
        }

        // 远处起点（> 0.5s）：-ss 位于输入之前，保留快速定位与微秒精度。
        for (seam, first, seek) in [
            (2_000_001, 1_000_000, "0.500001"),
            (3_000_001, 1_000_000, "1.500001"),
            (12_345_678, 10_000_000, "1.845678"),
        ] {
            let args = decode_args(seam, first);
            assert_seam_decode_args(&args);
            let ss = ss_index(&args);
            assert_eq!(args[ss + 1].as_str(), seek);
            assert!(ss < input(&args), "-ss 应位于输入之前：{args:?}");
        }
    }

    #[tokio::test]
    #[ignore = "需要本机 ffmpeg 和 ffprobe"]
    async fn seam_decode_near_zero_and_empty_track_with_real_ffmpeg() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();

        // 正例：FLV 零起点、近零输出定位、0.5s 边界与远处输入定位均应通过。
        let valid = dir.join("valid.flv");
        make_fixture_clip(&valid, "4", "4").await;
        for start_us in [0, 1, 20_000, 100_000, 500_000, 500_001] {
            validate_seam_decode(&valid, 1_500_000 + start_us, 1_000_000)
                .await
                .unwrap_or_else(|err| panic!("FLV 起点 {start_us}us 应通过：{err}"));
        }
        validate_seam_decode(&valid, 3_000_001, 1_000_000)
            .await
            .expect("远处起点应通过");

        // 反例：两轨全片均有数据，但校验窗口 [1.0s, 2.5s) 内只剩一轨有输出。
        for (name, video_secs, audio_secs, missing) in [
            ("short-audio.mp4", "4", "0.6", "音频"),
            ("short-video.mp4", "0.6", "4", "视频"),
        ] {
            let clip = dir.join(name);
            make_fixture_clip(&clip, video_secs, audio_secs).await;
            for stream in ["v:0", "a:0"] {
                assert!(
                    !test_packets(&clip, stream).await.is_empty(),
                    "{name} 全片 {stream} 必须有数据"
                );
            }
            validate_seam_decode(&clip, 1_000_000, 1_000_000)
                .await
                .unwrap_or_else(|err| panic!("{name} 前段双轨窗口应通过：{err}"));
            let err = validate_seam_decode(&clip, 2_500_000, 1_000_000)
                .await
                .expect_err("窗口内任一轨无输出必须失败");
            assert!(
                err.contains("接缝解码校验失败"),
                "{name} 应因{missing}轨空输出失败：{err}"
            );
        }
    }
}
