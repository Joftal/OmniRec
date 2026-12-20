//! 片内重复的无损滤包、局部音频校时与相邻分片联合重封装（docs/291 §5）。
//!
//! `hits` 以原始分片的 0 基左闭右开包号描述保留的第一份 A 与丢弃的第二份 B。
//! 重封装时视频只做多区间 `noise=drop`（跨片联合时对后续片整体平移以接上
//! 前片）；音频先做多区间 `noise=drop`，再在过滤后的 N 坐标用 `setts`
//! 只修正被挤压的少量后续包，直到重新对上前锚点按采样累计出的可信后锚点。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use crate::ffmpeg;
use crate::recorder::internal_scan::Hit;
use crate::recorder::overlap::Cut;

use super::{
    us_to_ticks, validate_specs, CutSpec, MediaInfo, PacketRow, PartPlan, Prepared, PreparedPart,
};

const MAX_AUDIO_RUNS: usize = 256;
const MAX_AUDIO_RATE: u32 = 1_000_000;
const AUDIO_ANCHOR_MS_TOLERANCE_TICKS: i64 = 90;
/// ffmpeg 表达式用双精度浮点求值，超过 2^53 的整数不再精确。
const EXPRESSION_EXACT_INT_LIMIT: i128 = 9_007_199_254_740_991;

#[derive(Default)]
pub(crate) struct InternalState {
    /// 每个联合输出片对应的内部修复接缝（相对该片媒体起点的微秒偏移）。
    pub(crate) unit_checks: BTreeMap<u32, Vec<i64>>,
    pub(crate) has_internal: bool,
}

struct DisjointSet {
    parent: Vec<usize>,
}

impl DisjointSet {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, value: usize) -> usize {
        let mut root = value;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        let mut cursor = value;
        while self.parent[cursor] != cursor {
            let next = self.parent[cursor];
            self.parent[cursor] = root;
            cursor = next;
        }
        root
    }

    fn union(&mut self, left: usize, right: usize) {
        let a = self.find(left);
        let b = self.find(right);
        if a != b {
            self.parent[b] = a;
        }
    }
}

#[derive(Clone, Debug)]
struct PartRows {
    video: Vec<PacketRow>,
    audio: Vec<PacketRow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HitRange {
    part: u32,
    start: u64,
    end: u64,
}

#[derive(Clone, Debug)]
struct HitPlan {
    a_v: Vec<HitRange>,
    b_v: Vec<HitRange>,
    a_a: Vec<HitRange>,
    b_a: Vec<HitRange>,
    parts: Vec<u32>,
    rate: u32,
    samples: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AudioRun {
    start_n: u64,
    end_n: u64,
    base_final: i64,
    c: i64,
    num: i128,
    den: i128,
}

struct MemberPlan {
    pos: usize,
    part: u32,
    has_kept: bool,
    video_shift: i64,
    audio_base_shift: i64,
    cut_shift: i64,
    video_drop_ranges: Vec<(u64, u64)>,
    audio_drop_ranges: Vec<(u64, u64)>,
    audio_runs: Vec<AudioRun>,
    planned_video: Vec<PacketRow>,
    planned_audio: Vec<PacketRow>,
    kept_video_indices: Vec<usize>,
    kept_audio_indices: Vec<usize>,
}

struct UnitPlan {
    members: Vec<MemberPlan>,
    join_abs_us: Vec<i64>,
}

struct PreparedUnit {
    first_index: u32,
    covered: Vec<(u32, i64, u64)>,
    path: PathBuf,
    size: u64,
    info: MediaInfo,
    offset_us: i64,
    join_rels: Vec<i64>,
    video_packets: u64,
    audio_packets: u64,
}

// TS 的封装时长可能含有 B 帧重排的尾部延迟。按容器时长逐片相加会把它
// 反复算进成片。只在同一进程、两轨独立推算的接点一致时使用实际包时间。
#[derive(Clone, Copy, Default)]
struct Edges {
    first: [Option<i64>; 2],
    end: [Option<i64>; 2],
}

async fn packet_edges(probe: &str, unit: &PreparedUnit) -> Result<Edges, String> {
    let mut edges = Edges::default();
    let limit = usize::try_from(unit.video_packets.saturating_add(unit.audio_packets))
        .unwrap_or(usize::MAX)
        .saturating_add(32);
    crate::recorder::internal_scan::run_probe_stream(
        probe,
        &[
            "-f",
            "mpegts",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,dts,duration:packet_side_data=",
            "-of",
            "compact=p=0",
        ],
        &unit.path,
        Duration::from_secs(super::PROBE_TIMEOUT_SECS),
        (limit.saturating_mul(256), limit),
        "检查相邻片时间",
        |line| {
            let Some(track) = super::compact_field(line, "stream_index")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|t| *t < 2)
            else {
                return Err("分片轨道不明确".into());
            };
            let value = |key| super::compact_field(line, key).and_then(|v| v.parse::<i64>().ok());
            let dts = value("dts").ok_or("分片缺少解码时间")?;
            let relative = dts
                .checked_sub(us_to_ticks(unit.info.start_us))
                .ok_or("分片时间溢出")?;
            edges.first[track].get_or_insert(relative);
            edges.end[track] = value("duration")
                .filter(|duration| (1..=90000).contains(duration))
                .and_then(|duration| relative.checked_add(duration));
            Ok(())
        },
    )
    .await?;
    Ok(edges)
}

fn boundary_us(left: Edges, right: Edges, container: i64) -> Option<i64> {
    let step = |track: usize| left.end[track]?.checked_sub(right.first[track]?);
    let video = step(0)?;
    let audio = step(1)?;
    let actual = ticks_to_us_checked(audio).ok()?;
    // 2 ms 是两端节目时间戳的最大合计舍入误差。大差异可能是真正的停顿。
    (video.abs_diff(audio) <= 180 && actual > 0 && actual.abs_diff(container) <= 250_000)
        .then_some(actual)
}

pub(super) async fn build(
    source: &Path,
    cuts: &[Cut],
    duplicates: &[u32],
    hits: &[Hit],
    run_starts: &[u32],
) -> Result<Prepared, String> {
    if crate::process::shutting_down() {
        return Err("应用正在退出，已取消分片合并".into());
    }
    let raw_parts = crate::segment::collect_parts(source);
    if raw_parts.is_empty() {
        return Err("没有分片".into());
    }
    let mut plans = Vec::with_capacity(raw_parts.len());
    for path in raw_parts {
        let Some(index) = crate::segment::part_index(&path) else {
            continue;
        };
        let meta =
            std::fs::metadata(&path).map_err(|err| format!("读取分片 {index} 信息失败：{err}"))?;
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
    if plans.is_empty() {
        return Err("没有分片".into());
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
            if plan.index == spec.old_part && spec.keep_video != 0 {
                plan.trim = Some((spec.keep_video, spec.keep_audio));
            }
            if plan.index == spec.old_part && spec.keep_video == 0 {
                plan.omit = true;
            }
        }
    }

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

    // 保留既有续录裁剪的边界校验：旧片需被新片完整覆盖、新片从关键帧开始。
    for spec in &specs {
        let new_plan = &plans[positions[&spec.new_part]];
        if spec.keep_video == 0 {
            let old = &plans[positions[&spec.old_part]].orig_path;
            for stream in ["v:0", "a:0"] {
                let before = super::probe_packets(&probe, old, stream).await?;
                let after = super::probe_packets(&probe, &new_plan.orig_path, stream).await?;
                if before.is_empty()
                    || before.len() > after.len()
                    || !before.iter().zip(&after).all(|(a, b)| a.hash == b.hash)
                {
                    return Err("旧片未被新片两轨完整覆盖".into());
                }
            }
        }
        super::ensure_first_video_keyframe(&probe, &new_plan.orig_path)
            .await
            .map_err(|err| format!("新分片 {} 不能用于拼接：{err}", spec.new_part))?;
    }

    let mut orig_infos: Vec<Option<MediaInfo>> = vec![None; plans.len()];
    for pos in 0..plans.len() {
        let plan = &mut plans[pos];
        let need_for_omitted_cut = plan.omit
            && specs
                .iter()
                .any(|spec| spec.old_part == plan.index && spec.keep_video == 0);
        if !plan.omit || need_for_omitted_cut {
            let info = super::probe_media_info(&probe, &plan.orig_path)
                .await
                .map_err(|err| format!("探测分片 {} 失败：{err}", plan.index))?;
            plan.info = Some(info.clone());
            if !plan.omit {
                orig_infos[pos] = Some(info);
            }
        }
    }

    let mut active_limits: Vec<Option<(u64, u64)>> = vec![None; plans.len()];
    for pos in 0..plans.len() {
        if plans[pos].omit {
            continue;
        }
        let info = orig_infos[pos]
            .as_ref()
            .ok_or_else(|| format!("分片 {} 未完成探测", plans[pos].index))?;
        let (limit_v, limit_a) = if let Some((keep_v, keep_a)) = plans[pos].trim {
            if keep_v == 0 || keep_a == 0 {
                return Err("裁剪决定不能只省略一条轨道".into());
            }
            if keep_v > info.video_packets || keep_a > info.audio_packets {
                return Err(format!(
                    "裁剪决定保留的压缩包数超出原分片 {} 包数",
                    plans[pos].index
                ));
            }
            (keep_v, keep_a)
        } else {
            (info.video_packets, info.audio_packets)
        };
        active_limits[pos] = Some((limit_v, limit_a));
    }

    // 校验并归一化所有内部重复命中。
    let mut hit_plans: Vec<HitPlan> = Vec::with_capacity(hits.len());
    let mut hit_parts: BTreeSet<u32> = BTreeSet::new();
    for (hit_index, hit) in hits.iter().enumerate() {
        let ordinal = hit_index + 1;
        if hit.start_ms < 0 || hit.end_ms < hit.start_ms {
            return Err(format!("第 {ordinal} 处内部重复的可疑时间范围无效"));
        }
        if hit.audio_rate == 0
            || hit.audio_samples == 0
            || hit.audio_rate > MAX_AUDIO_RATE
            || hit.audio_samples > hit.audio_rate
        {
            return Err(format!("第 {ordinal} 处内部重复的音频采样参数无效"));
        }
        let mut a_v = Vec::new();
        let mut b_v = Vec::new();
        let mut a_a = Vec::new();
        let mut b_a = Vec::new();
        let mut parts: BTreeSet<u32> = BTreeSet::new();
        for span in &hit.spans {
            let pos = *positions.get(&span.part).ok_or_else(|| {
                format!("第 {ordinal} 处内部重复引用了不存在的分片 {}", span.part)
            })?;
            let plan = &plans[pos];
            if plan.omit {
                return Err(format!(
                    "第 {ordinal} 处内部重复引用了已跳过或不活动的分片 {}",
                    span.part
                ));
            }
            let (limit_v, limit_a) = active_limits[pos].ok_or_else(|| {
                format!("第 {ordinal} 处内部重复引用了不活动的分片 {}", span.part)
            })?;
            for (label, range, limit) in
                [("视频", span.video, limit_v), ("音频", span.audio, limit_a)]
            {
                if range[0] > range[1] {
                    return Err(format!("第 {ordinal} 处内部重复的{label}包范围起止颠倒"));
                }
                if range[1] > limit {
                    return Err(format!(
                        "第 {ordinal} 处内部重复的{label}包号 {}..{} 超出分片 {} 活动范围 0..{}",
                        range[0], range[1], span.part, limit
                    ));
                }
            }
            parts.insert(span.part);
            let push = |target: &mut Vec<HitRange>, range: [u64; 2]| {
                if range[1] > range[0] {
                    target.push(HitRange {
                        part: span.part,
                        start: range[0],
                        end: range[1],
                    });
                }
            };
            if span.first {
                push(&mut a_v, span.video);
                push(&mut a_a, span.audio);
            } else {
                push(&mut b_v, span.video);
                push(&mut b_a, span.audio);
            }
        }
        let parts: Vec<u32> = parts.into_iter().collect();
        if parts.is_empty() || parts.len() > 2 {
            return Err(format!(
                "第 {ordinal} 处内部重复跨片数无效（{} 片），首版不自动裁剪",
                parts.len()
            ));
        }
        if parts.len() == 2 {
            if parts[1] != parts[0] + 1 {
                return Err(format!("第 {ordinal} 处内部重复跨越了非相邻分片"));
            }
            let touches_cut = parts.iter().enumerate().any(|(index, part)| {
                specs
                    .iter()
                    .any(|spec| spec.old_part == *part || (spec.new_part == *part && index > 0))
            });
            if touches_cut {
                return Err(format!("第 {ordinal} 处内部重复与续录裁剪边界相交"));
            }
        }
        validate_hit_track(ordinal, "视频", &mut a_v, &mut b_v)?;
        validate_hit_track(ordinal, "音频", &mut a_a, &mut b_a)?;
        for &part in &parts {
            let pos = positions[&part];
            if plans[pos].trim.is_some() {
                if let Some((limit_v, limit_a)) = active_limits[pos] {
                    let touches_boundary = b_v
                        .iter()
                        .any(|range| range.part == part && range.end == limit_v)
                        || b_a
                            .iter()
                            .any(|range| range.part == part && range.end == limit_a);
                    if touches_boundary {
                        return Err(format!(
                            "第 {ordinal} 处内部重复丢弃了旧分片 {part} 的保留尾部，与续录裁剪边界冲突"
                        ));
                    }
                }
            }
        }
        if parts.len() == 1 {
            let part = parts[0];
            let drops_new_head = specs.iter().any(|spec| spec.new_part == part)
                && (b_v.iter().any(|range| range.start == 0)
                    || b_a.iter().any(|range| range.start == 0));
            if drops_new_head {
                return Err(format!(
                    "第 {ordinal} 处内部重复丢弃了新分片 {part} 的片头，与续录裁剪边界冲突"
                ));
            }
        }
        hit_parts.extend(parts.iter().copied());
        hit_plans.push(HitPlan {
            a_v,
            b_v,
            a_a,
            b_a,
            parts,
            rate: hit.audio_rate,
            samples: hit.audio_samples,
        });
    }

    let mut drop_v: HashMap<u32, Vec<(u64, u64)>> = HashMap::new();
    let mut drop_a: HashMap<u32, Vec<(u64, u64)>> = HashMap::new();
    for hit in &hit_plans {
        for range in &hit.b_v {
            drop_v
                .entry(range.part)
                .or_default()
                .push((range.start, range.end));
        }
        for range in &hit.b_a {
            drop_a
                .entry(range.part)
                .or_default()
                .push((range.start, range.end));
        }
    }
    for ranges in drop_v.values_mut() {
        *ranges = merge_ranges(std::mem::take(ranges));
    }
    for ranges in drop_a.values_mut() {
        *ranges = merge_ranges(std::mem::take(ranges));
    }
    for (hit_index, hit) in hit_plans.iter().enumerate() {
        let ordinal = hit_index + 1;
        check_a_ranges(ordinal, "视频", &hit.a_v, &drop_v)?;
        check_a_ranges(ordinal, "音频", &hit.a_a, &drop_a)?;
    }

    // 读取命中涉及分片的完整包信息；后续校验 A/B 摘要、顺序、时间都以此为准。
    let mut part_rows: HashMap<u32, PartRows> = HashMap::new();
    for &part in &hit_parts {
        let pos = positions[&part];
        let plan = &plans[pos];
        let video = super::probe_packets(&probe, &plan.orig_path, "v:0")
            .await
            .map_err(|err| format!("探测分片 {part} 视频包失败：{err}"))?;
        let audio = super::probe_packets(&probe, &plan.orig_path, "a:0")
            .await
            .map_err(|err| format!("探测分片 {part} 音频包失败：{err}"))?;
        let info = orig_infos[pos]
            .as_ref()
            .ok_or_else(|| format!("分片 {part} 未完成探测"))?;
        if video.len() as u64 != info.video_packets || audio.len() as u64 != info.audio_packets {
            return Err(format!("分片 {part} 的轨道包数与探测结果不一致"));
        }
        let (limit_v, limit_a) =
            active_limits[pos].ok_or_else(|| format!("分片 {part} 活动范围缺失"))?;
        if limit_v > video.len() as u64 || limit_a > audio.len() as u64 {
            return Err(format!("分片 {part} 活动轨道包号超出实际包数"));
        }
        part_rows.insert(part, PartRows { video, audio });
    }
    for (hit_index, hit) in hit_plans.iter().enumerate() {
        let ordinal = hit_index + 1;
        let source = &hits[hit_index];
        let copies = source.terminal.map_or(1, |t| t.copies);
        if source.terminal.is_some() {
            if !source.valid_terminal_layout() {
                return Err(format!("第 {ordinal} 处尾部重放范围非法"));
            }
            let tail = &source.spans[1];
            let rows = &part_rows[&tail.part];
            if tail.video[1] != rows.video.len() as u64 || tail.audio[1] != rows.audio.len() as u64
            {
                return Err(format!("第 {ordinal} 处尾部重放未到达双轨末尾"));
            }
        }
        verify_hit_pair(
            ordinal, "视频", &hit.a_v, &hit.b_v, &part_rows, true, copies,
        )?;
        verify_hit_pair(
            ordinal, "音频", &hit.a_a, &hit.b_a, &part_rows, false, copies,
        )?;
    }

    // B 从后一片片头开始丢弃时，只有后一片不能独立开头/校时，或首帧非关键帧时，
    // 才把相邻两片联合重封装；两片都能独立开头时保持可分割。
    let mut dsu = DisjointSet::new(plans.len());
    for hit in &hit_plans {
        if hit.parts.len() == 2 {
            let left = hit.parts[0];
            let right = hit.parts[1];
            let drops_head = hit
                .b_v
                .iter()
                .any(|range| range.part == right && range.start == 0)
                || hit
                    .b_a
                    .iter()
                    .any(|range| range.part == right && range.start == 0);
            let first_video_key =
                first_kept_video_is_key(right, &positions, &active_limits, &drop_v, &part_rows)?;
            let needs_joint = first_video_key != Some(true)
                || (drops_head
                    && !head_drop_can_stand_alone(
                        right,
                        hit,
                        &positions,
                        &active_limits,
                        &drop_v,
                        &drop_a,
                        &part_rows,
                    )?);
            if needs_joint {
                dsu.union(positions[&left], positions[&right]);
            }
        }
    }
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (pos, plan) in plans.iter().enumerate() {
        if plan.omit {
            continue;
        }
        let root = dsu.find(pos);
        grouped.entry(root).or_default().push(pos);
    }
    let mut unit_members: Vec<Vec<usize>> = grouped.into_values().collect();
    for members in &mut unit_members {
        members.sort_by_key(|pos| plans[*pos].index);
    }
    unit_members.sort_by_key(|members| plans[members[0]].index);
    for members in &unit_members {
        for pair in members.windows(2) {
            if plans[pair[1]].index != plans[pair[0]].index + 1 {
                return Err("内部重复关联的分片不是连续相邻分片".into());
            }
        }
    }
    let mut unit_of_pos: HashMap<usize, usize> = HashMap::new();
    for (uid, members) in unit_members.iter().enumerate() {
        for &pos in members {
            unit_of_pos.insert(pos, uid);
        }
    }
    let mut unit_hits: Vec<Vec<usize>> = vec![Vec::new(); unit_members.len()];
    for (hit_index, hit) in hit_plans.iter().enumerate() {
        let mut touched = BTreeSet::new();
        for part in &hit.parts {
            if let Some(uid) = positions.get(part).and_then(|pos| unit_of_pos.get(pos)) {
                touched.insert(*uid);
            }
        }
        for uid in touched {
            unit_hits[uid].push(hit_index);
        }
    }

    // 先完成所有可失败的规划（不创建临时目录）。
    let mut planned_units: HashMap<usize, UnitPlan> = HashMap::new();
    for (uid, members) in unit_members.iter().enumerate() {
        let associated = &unit_hits[uid];
        let needs_plan = members.len() > 1
            || associated.iter().any(|&hit_index| {
                let hit = &hit_plans[hit_index];
                members.iter().any(|&pos| {
                    let part = plans[pos].index;
                    hit.b_v.iter().any(|range| range.part == part)
                        || hit.b_a.iter().any(|range| range.part == part)
                })
            });
        if !needs_plan {
            continue;
        }
        let plan = plan_unit(
            members,
            &plans,
            &part_rows,
            &active_limits,
            &drop_v,
            &drop_a,
            &hit_plans,
            associated,
        )?;
        planned_units.insert(uid, plan);
    }

    let scratch_parent = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let scratch = tempfile::Builder::new()
        .prefix(".omnirec-splice-")
        .tempdir_in(scratch_parent)
        .map_err(|err| format!("创建裁剪临时目录失败：{err}"))?;

    let mut prepared_units: Vec<PreparedUnit> = Vec::new();
    for (uid, members) in unit_members.iter().enumerate() {
        if let Some(mut plan) = planned_units.remove(&uid) {
            let unit = prepare_internal_unit(&mut plan, &mut plans, &probe, scratch.path()).await?;
            prepared_units.push(unit);
            continue;
        }
        if members.len() != 1 {
            return Err("内部重复关联的分片未进入规划".into());
        }
        let pos = members[0];
        let index = plans[pos].index;
        let mtime = plans[pos].mtime;
        if plans[pos].trim.is_some() || plans[pos].shift_ticks != 0 {
            let orig_path = plans[pos].orig_path.clone();
            let trim = plans[pos].trim;
            let shift_ticks = plans[pos].shift_ticks;
            let out = scratch.path().join(format!("part{index:05}.ts"));
            super::remux_part(&orig_path, &out, trim, shift_ticks).await?;
            let (kept_video, kept_audio) =
                super::verify_remux(&probe, &orig_path, &out, trim, shift_ticks)
                    .await
                    .map_err(|err| format!("重封装分片 {index} 校验失败：{err}"))?;
            let info = super::probe_media_timing(&probe, &out, (kept_video, kept_audio))
                .await
                .map_err(|err| format!("探测重封装分片 {index} 失败：{err}"))?;
            let size = tokio::fs::metadata(&out)
                .await
                .map_err(|err| format!("读取重封装分片 {index} 失败：{err}"))?
                .len();
            if size == 0 {
                return Err(format!("重封装分片 {index} 产物为空"));
            }
            plans[pos].prepared_path = out.clone();
            plans[pos].prepared_size = size;
            plans[pos].info = Some(info.clone());
            prepared_units.push(PreparedUnit {
                first_index: index,
                covered: vec![(index, mtime, size)],
                path: out,
                size,
                info,
                offset_us: 0,
                join_rels: Vec::new(),
                video_packets: kept_video,
                audio_packets: kept_audio,
            });
        } else {
            let info = plans[pos]
                .info
                .clone()
                .ok_or_else(|| format!("分片 {index} 未完成探测"))?;
            let path = plans[pos].orig_path.clone();
            let size = plans[pos].orig_size;
            plans[pos].prepared_path = path.clone();
            plans[pos].prepared_size = size;
            prepared_units.push(PreparedUnit {
                first_index: index,
                covered: vec![(index, mtime, size)],
                path,
                size,
                info: info.clone(),
                offset_us: 0,
                join_rels: Vec::new(),
                video_packets: info.video_packets,
                audio_packets: info.audio_packets,
            });
        }
    }
    prepared_units.sort_by_key(|unit| unit.first_index);
    for pair in prepared_units.windows(2) {
        if pair[1].first_index <= pair[0].first_index {
            return Err("内部修复后的保留分片顺序无效".into());
        }
    }

    // 既有续录接缝仍要求旧/新分片保留完整音视频轨。
    for spec in &specs {
        let old = &plans[positions[&spec.old_part]];
        if !old.omit {
            let info = old
                .info
                .as_ref()
                .ok_or_else(|| format!("旧分片 {} 未完成探测", spec.old_part))?;
            if info.video_packets == 0 || info.audio_packets == 0 {
                return Err(format!(
                    "旧分片 {} 缺少音视频轨，不能安全裁剪",
                    spec.old_part
                ));
            }
        }
        let new = &plans[positions[&spec.new_part]];
        let info = new
            .info
            .as_ref()
            .ok_or_else(|| format!("新分片 {} 未完成探测", spec.new_part))?;
        if info.video_packets == 0 || info.audio_packets == 0 {
            return Err(format!(
                "新分片 {} 缺少音视频轨，不能安全拼接",
                spec.new_part
            ));
        }
    }

    let mut gap_by_new: BTreeMap<u32, i64> = BTreeMap::new();
    let mut anchor_old: BTreeMap<u32, u32> = BTreeMap::new();
    for spec in &specs {
        let old_info = plans[positions[&spec.old_part]]
            .info
            .as_ref()
            .ok_or_else(|| format!("旧分片 {} 未完成探测", spec.old_part))?;
        let new_info = plans[positions[&spec.new_part]]
            .info
            .as_ref()
            .ok_or_else(|| format!("新分片 {} 未完成探测", spec.new_part))?;
        let raw_gap = i128::from(spec.video_offset_us) - i128::from(old_info.start_us)
            + i128::from(new_info.start_us);
        let mut gap =
            i64::try_from(raw_gap).map_err(|_| format!("接缝 {} 偏移溢出", spec.new_part))?;
        if gap < -super::TIME_TOLERANCE_US {
            return Err(format!("接缝 {} 对齐偏移为负，不能安全裁剪", spec.new_part));
        }
        if gap < 0 {
            gap = 0;
        }
        gap_by_new.insert(spec.new_part, gap);
        anchor_old.insert(spec.new_part, spec.old_part);
    }

    let mut unit_by_first: HashMap<u32, usize> = HashMap::new();
    for (uid, unit) in prepared_units.iter().enumerate() {
        unit_by_first.insert(unit.first_index, uid);
    }
    let mut measured = HashMap::new();
    if prepared_units.len() > 1 {
        let mut previous = None;
        for (uid, unit) in prepared_units.iter().enumerate() {
            let edges = packet_edges(&probe, unit).await?;
            if let Some(prev) = previous {
                let left = &prepared_units[uid - 1];
                if !run_starts.contains(&unit.first_index)
                    && !anchor_old.contains_key(&unit.first_index)
                    && left.covered.last().and_then(|entry| entry.0.checked_add(1))
                        == Some(unit.first_index)
                {
                    if let Some(us) = boundary_us(prev, edges, left.info.duration_us) {
                        measured.insert(uid - 1, us);
                    }
                }
            }
            previous = Some(edges);
        }
    }
    let mut offsets: Vec<i64> = vec![0; plans.len()];
    let mut natural_next = 0i64;
    for (pos, plan) in plans.iter().enumerate() {
        let offset = if let (Some(old_index), Some(&gap)) =
            (anchor_old.get(&plan.index), gap_by_new.get(&plan.index))
        {
            let base = *offsets
                .get(positions[old_index])
                .ok_or_else(|| "拼接时间轴锚点缺失".to_string())?;
            base.checked_add(gap)
                .ok_or_else(|| "拼接时间轴溢出".to_string())?
        } else {
            natural_next
        };
        offsets[pos] = offset;
        if let Some(&uid) = unit_by_first.get(&plan.index) {
            let unit = &mut prepared_units[uid];
            unit.offset_us = offset;
            if unit.info.duration_us <= 0 {
                return Err(format!("分片 {} 缺少有效时长", unit.first_index));
            }
            natural_next = offset
                .checked_add(measured.get(&uid).copied().unwrap_or(unit.info.duration_us))
                .ok_or_else(|| "拼接时间轴溢出".to_string())?;
        }
    }

    let mut prepared_parts = Vec::with_capacity(prepared_units.len());
    for (uid, unit) in prepared_units.iter().enumerate() {
        let explicit_duration_us = if let Some(next) = prepared_units.get(uid + 1) {
            let duration = next
                .offset_us
                .checked_sub(unit.offset_us)
                .ok_or_else(|| "拼接时长溢出".to_string())?;
            if duration <= 0 {
                return Err(format!(
                    "分片 {} 与 {} 的衔接时长无效：{duration}",
                    unit.first_index, next.first_index
                ));
            }
            (duration != unit.info.duration_us).then_some(duration)
        } else {
            None
        };
        prepared_parts.push(PreparedPart {
            index: unit.first_index,
            covered: unit.covered.clone(),
            path: unit.path.clone(),
            size: unit.size,
            mtime: unit.covered[0].1,
            explicit_duration_us,
            offset_us: unit.offset_us,
            seam: anchor_old.contains_key(&unit.first_index),
            video_packets: unit.video_packets,
            audio_packets: unit.audio_packets,
        });
    }
    let last = prepared_units
        .last()
        .ok_or_else(|| "裁剪后没有可保留的分片".to_string())?;
    let duration_us = last
        .offset_us
        .checked_add(last.info.duration_us)
        .ok_or_else(|| "拼接时长溢出".to_string())?;
    if duration_us <= 0 {
        return Err("拼接后时长无效".into());
    }
    let mut unit_checks: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
    for unit in &prepared_units {
        if !unit.join_rels.is_empty() {
            unit_checks.insert(unit.first_index, unit.join_rels.clone());
        }
    }
    tracing::debug!(
        target: "omnirec_lib::segment",
        path = %source.display(),
        retained = prepared_parts.len(),
        duration_us,
        internal_hits = hit_plans.len(),
        "已准备含片内无损修复的裁剪分片"
    );
    Ok(Prepared {
        _scratch: Some(scratch),
        parts: prepared_parts,
        duration_us,
        internal: InternalState {
            unit_checks,
            has_internal: true,
        },
    })
}

fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|(start, end)| end > start);
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn validate_hit_track(
    ordinal: usize,
    label: &str,
    a: &mut Vec<HitRange>,
    b: &mut Vec<HitRange>,
) -> Result<(), String> {
    if a.is_empty() || b.is_empty() {
        return Err(format!("第 {ordinal} 处内部重复缺少完整的{label}两份范围"));
    }
    for list in [&mut *a, &mut *b] {
        list.sort_by_key(|range| (range.part, range.start, range.end));
        for pair in list.windows(2) {
            if pair[0].part == pair[1].part && pair[1].start < pair[0].end {
                return Err(format!("第 {ordinal} 处内部重复的{label}范围相互重叠"));
            }
        }
    }
    let last_a = a
        .iter()
        .max_by_key(|range| (range.part, range.end))
        .ok_or_else(|| format!("第 {ordinal} 处内部重复缺少{label}第一份范围"))?;
    let first_b = b
        .iter()
        .min_by_key(|range| (range.part, range.start))
        .ok_or_else(|| format!("第 {ordinal} 处内部重复缺少{label}第二份范围"))?;
    if (last_a.part, last_a.end) > (first_b.part, first_b.start) {
        return Err(format!(
            "第 {ordinal} 处内部重复的第二份{label}未位于第一份之后"
        ));
    }
    Ok(())
}

fn check_a_ranges(
    ordinal: usize,
    label: &str,
    a_ranges: &[HitRange],
    drops: &HashMap<u32, Vec<(u64, u64)>>,
) -> Result<(), String> {
    for range in a_ranges {
        if let Some(ranges) = drops.get(&range.part) {
            for &(start, end) in ranges {
                if range.start < end && start < range.end {
                    return Err(format!(
                        "第 {ordinal} 处内部重复的第一份{label}内容与被丢弃范围重叠"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn collect_hit_rows<'a>(
    ranges: &[HitRange],
    part_rows: &'a HashMap<u32, PartRows>,
    video: bool,
) -> Result<Vec<&'a PacketRow>, String> {
    let mut rows = Vec::new();
    for range in ranges {
        let part = part_rows
            .get(&range.part)
            .ok_or_else(|| format!("分片 {} 缺少包校验信息", range.part))?;
        let track = if video { &part.video } else { &part.audio };
        let start =
            usize::try_from(range.start).map_err(|_| "命中包号超出可索引范围".to_string())?;
        let end = usize::try_from(range.end).map_err(|_| "命中包号超出可索引范围".to_string())?;
        let slice = track
            .get(start..end)
            .ok_or_else(|| format!("命中包号超出分片 {} 实际包数", range.part))?;
        rows.extend(slice.iter());
    }
    Ok(rows)
}

fn verify_hit_pair(
    ordinal: usize,
    label: &str,
    a: &[HitRange],
    b: &[HitRange],
    part_rows: &HashMap<u32, PartRows>,
    video: bool,
    copies: u8,
) -> Result<(), String> {
    let a_rows = collect_hit_rows(a, part_rows, video)?;
    let b_rows = collect_hit_rows(b, part_rows, video)?;
    if a_rows.is_empty() || a_rows.len().checked_mul(copies.into()) != Some(b_rows.len()) {
        return Err(format!(
            "第 {ordinal} 处内部重复的{label}两份包数不一致：{} / {}",
            a_rows.len(),
            b_rows.len()
        ));
    }
    for (index, (first, second)) in a_rows.iter().cycle().zip(&b_rows).enumerate() {
        if first.hash != second.hash {
            return Err(format!(
                "第 {ordinal} 处内部重复的{label}第 {index} 个包内容摘要不一致"
            ));
        }
        if first.key != second.key {
            return Err(format!(
                "第 {ordinal} 处内部重复的{label}第 {index} 个包关键帧标记不一致"
            ));
        }
    }
    Ok(())
}

fn kept_indices(limit: u64, drops: &[(u64, u64)], total: usize) -> Result<Vec<usize>, String> {
    if limit > total as u64 {
        return Err("保留包数超出原分片包数".into());
    }
    let len = usize::try_from(limit).map_err(|_| "保留包数超出可索引范围".to_string())?;
    let mut dropped = vec![false; len];
    for &(start, end) in drops {
        if start > end || end > limit {
            return Err("丢弃包范围超出活动轨道包数".into());
        }
        if start < end {
            let start = usize::try_from(start).map_err(|_| "丢弃包号超出可索引范围".to_string())?;
            let end = usize::try_from(end).map_err(|_| "丢弃包号超出可索引范围".to_string())?;
            for flag in &mut dropped[start..end] {
                *flag = true;
            }
        }
    }
    let mut kept = Vec::with_capacity(len);
    for (index, flag) in dropped.into_iter().enumerate() {
        if !flag {
            kept.push(index);
        }
    }
    Ok(kept)
}

fn first_kept_video_is_key(
    part: u32,
    positions: &BTreeMap<u32, usize>,
    active_limits: &[Option<(u64, u64)>],
    drop_v: &HashMap<u32, Vec<(u64, u64)>>,
    part_rows: &HashMap<u32, PartRows>,
) -> Result<Option<bool>, String> {
    let Some(&pos) = positions.get(&part) else {
        return Ok(None);
    };
    let Some(rows) = part_rows.get(&part) else {
        return Ok(None);
    };
    let Some((limit_v, _)) = active_limits.get(pos).copied().flatten() else {
        return Ok(None);
    };
    let drops = drop_v.get(&part).map(Vec::as_slice).unwrap_or(&[]);
    let kept = kept_indices(limit_v, drops, rows.video.len())
        .map_err(|err| format!("分片 {part} 视频{err}"))?;
    Ok(kept.first().map(|&index| rows.video[index].key))
}

fn head_drop_can_stand_alone(
    part: u32,
    hit: &HitPlan,
    positions: &BTreeMap<u32, usize>,
    active_limits: &[Option<(u64, u64)>],
    drop_v: &HashMap<u32, Vec<(u64, u64)>>,
    drop_a: &HashMap<u32, Vec<(u64, u64)>>,
    part_rows: &HashMap<u32, PartRows>,
) -> Result<bool, String> {
    let Some(&pos) = positions.get(&part) else {
        return Ok(false);
    };
    let Some(rows) = part_rows.get(&part) else {
        return Ok(false);
    };
    let Some((limit_v, limit_a)) = active_limits.get(pos).copied().flatten() else {
        return Ok(false);
    };
    let drops_v = drop_v.get(&part).map(Vec::as_slice).unwrap_or(&[]);
    let drops_a = drop_a.get(&part).map(Vec::as_slice).unwrap_or(&[]);
    let kept_v = kept_indices(limit_v, drops_v, rows.video.len())
        .map_err(|err| format!("分片 {part} 视频{err}"))?;
    let kept_a = kept_indices(limit_a, drops_a, rows.audio.len())
        .map_err(|err| format!("分片 {part} 音频{err}"))?;
    // 后一片保留的第一帧必须能独立解码，不能用非关键帧当独立文件头。
    if kept_v.is_empty() || !rows.video[kept_v[0]].key {
        return Ok(false);
    }
    // 片头丢弃后至少还要能从相邻两包核对音频仍按真实采样间隔推进；
    // 若有挤压痕迹或无法核对，则保守与前一并联合重封装。
    if kept_a.len() < 2 || (kept_a[1] as u64) != kept_a[0] as u64 + 1 {
        return Ok(false);
    }
    let (Some(first_dts), Some(second_dts)) =
        (rows.audio[kept_a[0]].dts, rows.audio[kept_a[1]].dts)
    else {
        return Ok(false);
    };
    let num = i128::from(hit.samples) * 90_000;
    let den = i128::from(hit.rate);
    let step = round_steps(1, num, den)?;
    let tolerance = AUDIO_ANCHOR_MS_TOLERANCE_TICKS;
    Ok(within_tol(second_dts - first_dts, step, tolerance))
}

fn round_steps(k: i64, num: i128, den: i128) -> Result<i64, String> {
    if k < 0 {
        return Err("音频校时采样计数为负".into());
    }
    let scaled = i128::from(k)
        .checked_mul(num)
        .ok_or_else(|| "音频时间轴溢出".to_string())?;
    let rounded = scaled
        .checked_mul(2)
        .and_then(|value| value.checked_add(den))
        .ok_or_else(|| "音频时间轴溢出".to_string())?
        / (den * 2);
    i64::try_from(rounded).map_err(|_| "音频时间轴溢出".to_string())
}

fn within_tol(actual: i64, expected: i64, tolerance: i64) -> bool {
    (i128::from(actual) - i128::from(expected)).abs() <= i128::from(tolerance)
}

// 由 FLV 封装的毫秒刻度转换到 TS 后，AAC 同一 PES 内按采样推算，
// 下一 PES 再以毫秒时间戳对齐。逐包落在同一毫秒网格并非必要条件。
const MAX_CORRECTION_PACKETS: i64 = 48;

fn shift_opt_ts(value: Option<i64>, shift: i64) -> Result<Option<i64>, String> {
    match value {
        Some(timestamp) => timestamp
            .checked_add(shift)
            .map(Some)
            .ok_or_else(|| "时间戳偏移溢出".to_string()),
        None => Ok(None),
    }
}

fn ticks_to_us_checked(ticks: i64) -> Result<i64, String> {
    let us = super::round_div(i128::from(ticks) * 100, 9);
    i64::try_from(us).map_err(|_| "时间轴换算溢出".to_string())
}

#[allow(clippy::too_many_arguments)]
fn plan_unit(
    members: &[usize],
    plans: &[PartPlan],
    part_rows: &HashMap<u32, PartRows>,
    active_limits: &[Option<(u64, u64)>],
    drop_v: &HashMap<u32, Vec<(u64, u64)>>,
    drop_a: &HashMap<u32, Vec<(u64, u64)>>,
    hit_plans: &[HitPlan],
    unit_hits: &[usize],
) -> Result<UnitPlan, String> {
    let first_index = plans[members[0]].index;
    let mut params: Option<(u32, u32)> = None;
    for &hit_index in unit_hits {
        let hit = &hit_plans[hit_index];
        let current = (hit.rate, hit.samples);
        if let Some(previous) = params {
            if previous != current {
                return Err(format!("分片 {first_index} 的内部修复音频采样参数不一致"));
            }
        } else {
            params = Some(current);
        }
    }
    let (rate, samples) =
        params.ok_or_else(|| format!("分片 {first_index} 缺少内部修复音频采样依据"))?;
    let num = i128::from(samples) * 90_000;
    let den = i128::from(rate);
    let cut_shift = plans[members[0]].shift_ticks;
    for &pos in members {
        if plans[pos].shift_ticks != cut_shift {
            return Err(format!(
                "分片 {} 与相邻分片的音频整体偏移不一致，不能联合修复",
                plans[pos].index
            ));
        }
    }

    let mut deltas: Vec<i64> = Vec::new();
    for &pos in members {
        let plan = &plans[pos];
        let part = plan.index;
        let rows = part_rows
            .get(&part)
            .ok_or_else(|| format!("分片 {part} 缺少包校验信息"))?;
        let (limit_v, _) = active_limits[pos].ok_or_else(|| format!("分片 {part} 活动范围缺失"))?;
        let drops = drop_v.get(&part).map(Vec::as_slice).unwrap_or(&[]);
        let kept = kept_indices(limit_v, drops, rows.video.len())
            .map_err(|err| format!("分片 {part} 视频{err}"))?;
        for pair in kept.windows(2) {
            if let (Some(left), Some(right)) = (rows.video[pair[0]].dts, rows.video[pair[1]].dts) {
                if right > left {
                    deltas.push(right - left);
                }
            }
        }
    }
    let video_step = if deltas.is_empty() {
        None
    } else {
        deltas.sort_unstable();
        Some(deltas[deltas.len() / 2])
    };

    let mut member_plans: Vec<MemberPlan> = Vec::with_capacity(members.len());
    let mut prev_last_video: Option<i64> = None;
    let mut prev_eff_audio: Option<i64> = None;

    for (ordinal, &pos) in members.iter().enumerate() {
        let plan = &plans[pos];
        let part = plan.index;
        let rows = part_rows
            .get(&part)
            .ok_or_else(|| format!("分片 {part} 缺少包校验信息"))?;
        let (limit_v, limit_a) =
            active_limits[pos].ok_or_else(|| format!("分片 {part} 活动范围缺失"))?;
        let drops_v = drop_v.get(&part).map(Vec::as_slice).unwrap_or(&[]);
        let drops_a = drop_a.get(&part).map(Vec::as_slice).unwrap_or(&[]);
        let kept_v = kept_indices(limit_v, drops_v, rows.video.len())
            .map_err(|err| format!("分片 {part} 视频{err}"))?;
        let kept_a = kept_indices(limit_a, drops_a, rows.audio.len())
            .map_err(|err| format!("分片 {part} 音频{err}"))?;

        let mut video_shift = 0i64;
        let mut planned_video: Vec<PacketRow> = Vec::new();
        if !kept_v.is_empty() {
            if let Some(previous) = prev_last_video {
                let step = video_step.ok_or_else(|| {
                    format!("无法确定分片 {part} 的视频帧间隔，不能安全跨片重封装")
                })?;
                let first_dts = rows.video[kept_v[0]]
                    .dts
                    .ok_or_else(|| format!("分片 {part} 视频包缺少解码时间"))?;
                let target = previous
                    .checked_add(step)
                    .ok_or_else(|| "视频时间轴溢出".to_string())?;
                video_shift = target
                    .checked_sub(first_dts)
                    .ok_or_else(|| "视频时间平移溢出".to_string())?;
            } else if !rows.video[kept_v[0]].key {
                return Err(format!(
                    "分片 {part} 保留的首个视频包不是关键帧，不能独立播放"
                ));
            }
            planned_video.reserve(kept_v.len());
            let mut last_dts: Option<i64> = None;
            for &index in &kept_v {
                let row = &rows.video[index];
                let dts = row
                    .dts
                    .ok_or_else(|| format!("分片 {part} 视频包缺少解码时间"))?;
                let final_dts = dts
                    .checked_add(video_shift)
                    .ok_or_else(|| "视频时间平移溢出".to_string())?;
                let final_pts = shift_opt_ts(row.pts, video_shift)?;
                if let Some(previous) = last_dts {
                    if final_dts <= previous {
                        return Err(format!("分片 {part} 保留视频解码时间未严格递增"));
                    }
                }
                last_dts = Some(final_dts);
                planned_video.push(PacketRow {
                    dts: Some(final_dts),
                    pts: final_pts,
                    key: row.key,
                    hash: row.hash.clone(),
                });
            }
            prev_last_video = last_dts;
        }

        let mut audio_base_shift = 0i64;
        let mut audio_runs: Vec<AudioRun> = Vec::new();
        let mut planned_audio: Vec<PacketRow> = Vec::new();
        if !kept_a.is_empty() {
            for &index in &kept_a {
                if rows.audio[index].dts.is_none() || rows.audio[index].pts.is_none() {
                    return Err(format!("分片 {part} 音频包缺少时间戳，无法安全校时"));
                }
            }
            let tolerance = AUDIO_ANCHOR_MS_TOLERANCE_TICKS;
            let mut corrected: Vec<Option<i64>> = vec![None; kept_a.len()];
            let first_index = kept_a[0];
            let first_dts = rows.audio[first_index]
                .dts
                .ok_or_else(|| format!("分片 {part} 音频包缺少时间戳"))?;
            let mut eff_audio;
            let mut active = false;
            let mut base_eff = 0i64;
            let mut k = 0i64;
            if let Some(previous) = prev_eff_audio {
                let step_one = round_steps(1, num, den)?;
                let target_first = previous
                    .checked_add(step_one)
                    .ok_or_else(|| "音频时间轴溢出".to_string())?;
                audio_base_shift = target_first
                    .checked_sub(first_dts)
                    .ok_or_else(|| "音频时间平移溢出".to_string())?;
                eff_audio = target_first;
                if kept_a.len() > 1 {
                    active = true;
                    base_eff = target_first;
                    k = 0;
                }
            } else {
                audio_base_shift = if ordinal > 0 { video_shift } else { 0 };
                eff_audio = first_dts
                    .checked_add(audio_base_shift)
                    .ok_or_else(|| "音频时间轴溢出".to_string())?;
            }
            let mut previous_orig_index = first_index as u64;
            for n in 1..kept_a.len() {
                let index = kept_a[n];
                let orig_dts = rows.audio[index]
                    .dts
                    .ok_or_else(|| format!("分片 {part} 音频包缺少时间戳"))?;
                let actual = orig_dts
                    .checked_add(audio_base_shift)
                    .ok_or_else(|| "音频时间平移溢出".to_string())?;
                let gap = (index as u64) != previous_orig_index + 1;
                if !active && gap {
                    let step_one = round_steps(1, num, den)?;
                    let expected = eff_audio
                        .checked_add(step_one)
                        .ok_or_else(|| "音频时间轴溢出".to_string())?;
                    if !within_tol(actual, expected, tolerance) {
                        active = true;
                        base_eff = eff_audio;
                        k = 0;
                    } else {
                        eff_audio = actual;
                    }
                } else if !active {
                    eff_audio = actual;
                }
                if active {
                    k = k
                        .checked_add(1)
                        .ok_or_else(|| "音频校时计数溢出".to_string())?;
                    if k > MAX_CORRECTION_PACKETS {
                        return Err("音频校时缺少邻近的可靠后锚点".into());
                    }
                    let step_k = round_steps(k, num, den)?;
                    let expected = base_eff
                        .checked_add(step_k)
                        .ok_or_else(|| "音频时间轴溢出".to_string())?;
                    let mut anchor = within_tol(actual, expected, tolerance);
                    if anchor && n + 1 < kept_a.len() {
                        // 防止被挤压序列中偶然落入容差的一包被误当作后锚点：
                        // 真正锚点后的下一包也应落在按采样累计的时间线上。
                        let next_index = kept_a[n + 1];
                        let next_dts = rows.audio[next_index]
                            .dts
                            .ok_or_else(|| format!("分片 {part} 音频包缺少时间戳"))?;
                        let next_actual = next_dts
                            .checked_add(audio_base_shift)
                            .ok_or_else(|| "音频时间平移溢出".to_string())?;
                        let next_expected = base_eff
                            .checked_add(round_steps(k + 1, num, den)?)
                            .ok_or_else(|| "音频时间轴溢出".to_string())?;
                        anchor = within_tol(next_actual, next_expected, tolerance);
                    }
                    if anchor {
                        eff_audio = actual;
                        active = false;
                    } else {
                        corrected[n] = Some(expected);
                        let base_final = base_eff
                            .checked_add(cut_shift)
                            .ok_or_else(|| "音频时间平移溢出".to_string())?;
                        let c = k
                            .checked_sub(n as i64)
                            .ok_or_else(|| "音频校时计数溢出".to_string())?;
                        if let Some(last) = audio_runs.last_mut() {
                            if last.end_n + 1 == n as u64
                                && last.base_final == base_final
                                && last.c == c
                                && last.num == num
                                && last.den == den
                            {
                                last.end_n = n as u64;
                            } else {
                                audio_runs.push(AudioRun {
                                    start_n: n as u64,
                                    end_n: n as u64,
                                    base_final,
                                    c,
                                    num,
                                    den,
                                });
                            }
                        } else {
                            audio_runs.push(AudioRun {
                                start_n: n as u64,
                                end_n: n as u64,
                                base_final,
                                c,
                                num,
                                den,
                            });
                        }
                        eff_audio = expected;
                    }
                }
                previous_orig_index = index as u64;
            }
            if active {
                return Err(format!(
                    "分片 {part} 音频挤压校正未找到可信后锚点，保留该处重复"
                ));
            }
            if audio_runs.len() > MAX_AUDIO_RUNS {
                return Err(format!("分片 {part} 音频局部校时区间过多"));
            }
            let shift_final = audio_base_shift
                .checked_add(cut_shift)
                .ok_or_else(|| "音频时间平移溢出".to_string())?;
            planned_audio.reserve(kept_a.len());
            let mut last_dts: Option<i64> = None;
            for (n, &index) in kept_a.iter().enumerate() {
                let row = &rows.audio[index];
                let (final_dts, final_pts) = if let Some(target_unit) = corrected[n] {
                    let dts = target_unit
                        .checked_add(cut_shift)
                        .ok_or_else(|| "音频时间平移溢出".to_string())?;
                    (dts, dts)
                } else {
                    let dts = row
                        .dts
                        .unwrap_or_default()
                        .checked_add(shift_final)
                        .ok_or_else(|| "音频时间平移溢出".to_string())?;
                    let pts = row
                        .pts
                        .unwrap_or_default()
                        .checked_add(shift_final)
                        .ok_or_else(|| "音频时间平移溢出".to_string())?;
                    (dts, pts)
                };
                if let Some(previous) = last_dts {
                    if final_dts <= previous {
                        return Err(format!("分片 {part} 保留音频解码时间未严格递增"));
                    }
                }
                last_dts = Some(final_dts);
                planned_audio.push(PacketRow {
                    dts: Some(final_dts),
                    pts: Some(final_pts),
                    key: row.key,
                    hash: row.hash.clone(),
                });
            }
            prev_eff_audio = Some(eff_audio);
        }

        let total_v = rows.video.len() as u64;
        let total_a = rows.audio.len() as u64;
        let mut video_ranges = drops_v.to_vec();
        if limit_v < total_v {
            video_ranges.push((limit_v, total_v));
        }
        let video_drop_ranges = merge_ranges(video_ranges);
        let mut audio_ranges = drops_a.to_vec();
        if limit_a < total_a {
            audio_ranges.push((limit_a, total_a));
        }
        let audio_drop_ranges = merge_ranges(audio_ranges);
        let has_kept = !kept_v.is_empty() || !kept_a.is_empty();
        member_plans.push(MemberPlan {
            pos,
            part,
            has_kept,
            video_shift,
            audio_base_shift,
            cut_shift,
            video_drop_ranges,
            audio_drop_ranges,
            audio_runs,
            planned_video,
            planned_audio,
            kept_video_indices: kept_v,
            kept_audio_indices: kept_a,
        });
    }

    let mut join_abs_us = Vec::new();
    for member in member_plans.iter().filter(|member| member.has_kept).skip(1) {
        let first = member
            .planned_video
            .first()
            .or_else(|| member.planned_audio.first())
            .ok_or_else(|| format!("分片 {} 修复后缺少可验证的首包", member.part))?;
        let dts = first
            .dts
            .ok_or_else(|| format!("分片 {} 修复后首包缺少时间戳", member.part))?;
        join_abs_us.push(ticks_to_us_checked(dts)?);
    }
    for &hit_index in unit_hits {
        if let Some(join) = hit_join_time_us(&hit_plans[hit_index], &member_plans)? {
            join_abs_us.push(join);
        }
    }
    join_abs_us.sort_unstable();
    join_abs_us.dedup();
    Ok(UnitPlan {
        members: member_plans,
        join_abs_us,
    })
}

fn hit_join_time_us(hit: &HitPlan, members: &[MemberPlan]) -> Result<Option<i64>, String> {
    for video in [true, false] {
        let b_ranges = if video { &hit.b_v } else { &hit.b_a };
        let Some(last_b) = b_ranges.iter().max_by_key(|range| (range.part, range.end)) else {
            continue;
        };
        for member in members {
            let (kept, planned) = if video {
                (&member.kept_video_indices, &member.planned_video)
            } else {
                (&member.kept_audio_indices, &member.planned_audio)
            };
            for (slot, &index) in kept.iter().enumerate() {
                if (member.part, index as u64) >= (last_b.part, last_b.end) {
                    let dts = planned[slot]
                        .dts
                        .ok_or_else(|| "修复接缝缺少时间戳".to_string())?;
                    return ticks_to_us_checked(dts).map(Some);
                }
            }
        }
    }
    // 尾部没有下一包作为接缝，改为校验最后一帧所在的解码窗口。
    members
        .iter()
        .rev()
        .find_map(|m| m.planned_video.last())
        .and_then(|row| row.dts)
        .map(ticks_to_us_checked)
        .transpose()
}

fn noise_drop_expr(ranges: &[(u64, u64)]) -> Option<String> {
    if ranges.is_empty() {
        return None;
    }
    let conditions: Vec<String> = ranges
        .iter()
        .filter(|(start, end)| end > start)
        .map(|&(start, end)| {
            if start == 0 {
                format!("lt(n,{end})")
            } else {
                format!("between(n,{start},{})", end - 1)
            }
        })
        .collect();
    if conditions.is_empty() {
        None
    } else {
        Some(conditions.join("+"))
    }
}

fn shift_var_expr(var: &str, shift: i64) -> Result<String, String> {
    if shift == 0 {
        Ok(var.to_string())
    } else if shift > 0 {
        Ok(format!("({var}+{shift})"))
    } else {
        let magnitude = shift
            .checked_neg()
            .ok_or_else(|| "时间截断溢出".to_string())?;
        Ok(format!("({var}-{magnitude})"))
    }
}

fn build_audio_expr(var: &str, fallback_shift: i64, runs: &[AudioRun]) -> Result<String, String> {
    let mut expr = shift_var_expr(var, fallback_shift)?;
    for run in runs.iter().rev() {
        let k_end = i128::from(run.end_n)
            .checked_add(i128::from(run.c))
            .ok_or_else(|| "音频校时表达式溢出".to_string())?;
        if k_end < 1 {
            return Err("音频校时表达式采样计数无效".into());
        }
        let max_value = k_end
            .checked_mul(run.num)
            .and_then(|value| value.checked_mul(2))
            .and_then(|value| value.checked_add(run.den))
            .ok_or_else(|| "音频校时表达式溢出".to_string())?;
        if max_value > EXPRESSION_EXACT_INT_LIMIT || run.num <= 0 || run.den <= 0 {
            return Err("音频校时表达式超出精确整数范围".into());
        }
        let index_expr = if run.c >= 0 {
            format!("(N+{})", run.c)
        } else {
            let magnitude = run
                .c
                .checked_neg()
                .ok_or_else(|| "音频校时表达式溢出".to_string())?;
            format!("(N-{magnitude})")
        };
        let target = format!(
            "({}+floor((2*{}*{}+{})/(2*{})))",
            run.base_final, index_expr, run.num, run.den, run.den
        );
        expr = format!(
            "if(between(N,{},{}) , {}, {})",
            run.start_n, run.end_n, target, expr
        );
    }
    Ok(expr)
}

fn audio_setts_expressions(member: &MemberPlan) -> Result<Option<(String, String)>, String> {
    let fallback_shift = member
        .audio_base_shift
        .checked_add(member.cut_shift)
        .ok_or_else(|| "音频时间平移溢出".to_string())?;
    if member.audio_runs.is_empty() && fallback_shift == 0 {
        return Ok(None);
    }
    let pts = build_audio_expr("PTS", fallback_shift, &member.audio_runs)?;
    let dts = build_audio_expr("DTS", fallback_shift, &member.audio_runs)?;
    Ok(Some((pts, dts)))
}

async fn remux_member_piece(
    original: &Path,
    output: &Path,
    member: &MemberPlan,
) -> Result<(), String> {
    let mut video_filters: Vec<String> = Vec::new();
    if let Some(expr) = noise_drop_expr(&member.video_drop_ranges) {
        video_filters.push(format!("noise=drop='{expr}'"));
    }
    if member.video_shift != 0 {
        video_filters.push(format!(
            "setts=pts=PTS{:+}:dts=DTS{:+}",
            member.video_shift, member.video_shift
        ));
    }
    let mut audio_filters: Vec<String> = Vec::new();
    if let Some(expr) = noise_drop_expr(&member.audio_drop_ranges) {
        audio_filters.push(format!("noise=drop='{expr}'"));
    }
    if let Some((pts_expr, dts_expr)) = audio_setts_expressions(member)? {
        audio_filters.push(format!("setts=pts='{pts_expr}':dts='{dts_expr}'"));
    }
    let mut command = super::local_copy_command(original);
    if !video_filters.is_empty() {
        command.arg("-bsf:v").arg(video_filters.join(","));
    }
    if !audio_filters.is_empty() {
        command.arg("-bsf:a").arg(audio_filters.join(","));
    }
    command
        .arg("-mpegts_copyts")
        .arg("1")
        .arg("-muxdelay")
        .arg("0")
        .arg("-muxpreload")
        .arg("0")
        .arg("-f")
        .arg("mpegts")
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    super::run_tool(
        command,
        Duration::from_secs(super::REMUX_TIMEOUT_SECS),
        "ffmpeg",
        "分片重封装",
    )
    .await?;
    Ok(())
}

async fn concat_files(pieces: &[PathBuf], output: &Path) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut target = tokio::fs::File::create(output)
        .await
        .map_err(|err| format!("创建联合重封装临时片失败：{err}"))?;
    let mut buffer = vec![0u8; 256 * 1024];
    for piece in pieces {
        let mut input = tokio::fs::File::open(piece)
            .await
            .map_err(|err| format!("读取联合重封装分片失败：{err}"))?;
        loop {
            let read = input
                .read(&mut buffer)
                .await
                .map_err(|err| format!("读取联合重封装分片失败：{err}"))?;
            if read == 0 {
                break;
            }
            target
                .write_all(&buffer[..read])
                .await
                .map_err(|err| format!("写入联合重封装临时片失败：{err}"))?;
        }
    }
    target
        .flush()
        .await
        .map_err(|err| format!("刷新联合重封装临时片失败：{err}"))?;
    Ok(())
}

fn verify_rows(
    label: &str,
    actual: &[PacketRow],
    expected: &[PacketRow],
    tolerance: i64,
) -> Result<(), String> {
    if actual.len() != expected.len() {
        return Err(format!(
            "{label}压缩包数量不符：期望 {}，实际 {}",
            expected.len(),
            actual.len()
        ));
    }
    for (index, (row, plan)) in actual.iter().zip(expected).enumerate() {
        if row.hash != plan.hash {
            return Err(format!("{label}第 {index} 个包内容摘要不符"));
        }
        if row.key != plan.key {
            return Err(format!("{label}第 {index} 个包关键帧标记不符"));
        }
        if !super::timestamp_matches(row.dts, plan.dts, tolerance)
            || !super::timestamp_matches(row.pts, plan.pts, tolerance)
        {
            return Err(format!(
                "{label}第 {index} 个包时间戳不符（期望 dts={:?} pts={:?}，实际 dts={:?} pts={:?}）",
                plan.dts, plan.pts, row.dts, row.pts
            ));
        }
    }
    Ok(())
}

async fn prepare_internal_unit(
    plan: &mut UnitPlan,
    plans: &mut [PartPlan],
    probe: &str,
    scratch: &Path,
) -> Result<PreparedUnit, String> {
    let contributing: Vec<usize> = plan
        .members
        .iter()
        .enumerate()
        .filter(|(_, member)| member.has_kept)
        .map(|(index, _)| index)
        .collect();
    if contributing.is_empty() {
        return Err("内部重复处理移除了全部分片内容".into());
    }
    let first_index = plan.members[contributing[0]].part;
    let unit_path = scratch.join(format!("part{first_index:05}.ts"));
    let mut expected_video: Vec<PacketRow> = Vec::new();
    let mut expected_audio: Vec<PacketRow> = Vec::new();
    for &member_index in &contributing {
        expected_video.extend(plan.members[member_index].planned_video.iter().cloned());
        expected_audio.extend(plan.members[member_index].planned_audio.iter().cloned());
    }
    if expected_video.is_empty() || expected_audio.is_empty() {
        return Err(format!(
            "分片 {first_index} 内部修复后缺少音视频轨，不能安全生成"
        ));
    }
    if contributing.len() == 1 {
        let member = &plan.members[contributing[0]];
        let original = plans[member.pos].orig_path.clone();
        remux_member_piece(&original, &unit_path, member)
            .await
            .map_err(|err| format!("修复分片 {first_index} 失败：{err}"))?;
    } else {
        let mut pieces = Vec::with_capacity(contributing.len());
        for &member_index in &contributing {
            let member = &plan.members[member_index];
            let original = plans[member.pos].orig_path.clone();
            let piece = scratch.join(format!("unit{first_index:05}-part{:05}.ts", member.part));
            remux_member_piece(&original, &piece, member)
                .await
                .map_err(|err| format!("修复分片 {} 失败：{err}", member.part))?;
            let size = tokio::fs::metadata(&piece)
                .await
                .map_err(|err| format!("读取修复分片 {} 失败：{err}", member.part))?
                .len();
            if size == 0 {
                return Err(format!("修复分片 {} 产物为空", member.part));
            }
            plans[member.pos].prepared_size = size;
            pieces.push(piece);
        }
        concat_files(&pieces, &unit_path).await?;
    }
    let size = tokio::fs::metadata(&unit_path)
        .await
        .map_err(|err| format!("读取修复分片 {first_index} 失败：{err}"))?
        .len();
    if size == 0 {
        return Err(format!("修复分片 {first_index} 产物为空"));
    }
    let actual_video = super::probe_packets(probe, &unit_path, "v:0")
        .await
        .map_err(|err| format!("校验修复分片 {first_index} 视频包失败：{err}"))?;
    let actual_audio = super::probe_packets(probe, &unit_path, "a:0")
        .await
        .map_err(|err| format!("校验修复分片 {first_index} 音频包失败：{err}"))?;
    verify_rows(
        &format!("分片 {first_index} 修复后视频"),
        &actual_video,
        &expected_video,
        super::VIDEO_TICK_TOLERANCE,
    )?;
    verify_rows(
        &format!("分片 {first_index} 修复后音频"),
        &actual_audio,
        &expected_audio,
        super::AUDIO_TICK_TOLERANCE,
    )?;
    let counts = (expected_video.len() as u64, expected_audio.len() as u64);
    let info = super::probe_media_timing(probe, &unit_path, counts)
        .await
        .map_err(|err| format!("探测修复分片 {first_index} 失败：{err}"))?;
    let mut covered = Vec::new();
    for &member_index in &contributing {
        let member = &plan.members[member_index];
        // 拼接输出按组成分片实际保留字节分摊，不能在每一片上重复计算整份文件。
        let bytes = if contributing.len() == 1 {
            size
        } else {
            plans[member.pos].prepared_size
        };
        covered.push((member.part, plans[member.pos].mtime, bytes));
        plans[member.pos].prepared_path = unit_path.clone();
        plans[member.pos].prepared_size = bytes;
        plans[member.pos].info = Some(info.clone());
    }
    covered.sort_by_key(|(index, _, _)| *index);
    let mut join_rels = Vec::new();
    for &absolute_us in &plan.join_abs_us {
        join_rels.push(absolute_us.saturating_sub(info.start_us).max(0));
    }
    join_rels.sort_unstable();
    join_rels.dedup();
    Ok(PreparedUnit {
        first_index,
        covered,
        path: unit_path,
        size,
        info,
        offset_us: 0,
        join_rels,
        video_packets: counts.0,
        audio_packets: counts.1,
    })
}

/// 合并产物发布前的最终校验：包数、两轨 DTS 严格递增和首个视频关键帧。
pub(super) async fn verify_merged_tracks(
    path: &Path,
    expected_video: u64,
    expected_audio: u64,
) -> Result<(), String> {
    let probe = ffmpeg::probe_binary_async()
        .await
        .ok_or("未找到 ffprobe，无法校验合并产物")?;
    // 全片可能有数百万个包。压缩内容已在临时分片核过，这里只流式检查最终的包数与解码时间。
    let mut last = [None, None];
    let mut counts = [0u64; 2];
    let limit = usize::try_from(expected_video.saturating_add(expected_audio))
        .unwrap_or(usize::MAX)
        .saturating_add(32);
    crate::recorder::internal_scan::run_probe_stream(
        &probe,
        &[
            "-show_packets",
            "-show_entries",
            "packet=stream_index,dts,flags:packet_side_data=",
            "-of",
            "compact=p=0",
        ],
        path,
        Duration::from_secs(super::PROBE_TIMEOUT_SECS),
        (limit.saturating_mul(256), limit),
        "核对成片时间",
        |line| {
            let track = match super::compact_field(line, "stream_index") {
                Some("0") => 0,
                Some("1") => 1,
                _ => return Err("成片轨道不明确".into()),
            };
            let dts = super::compact_field(line, "dts")
                .and_then(|n| n.parse::<i64>().ok())
                .ok_or("成片包缺少解码时间")?;
            if last[track].is_some_and(|t| dts <= t) {
                return Err("合并产物解码时间未严格递增".into());
            }
            if track == 0 && counts[0] == 0 && !super::parse_keyframe_flags(line)? {
                return Err("合并产物首个视频包不是关键帧".into());
            }
            last[track] = Some(dts);
            counts[track] += 1;
            Ok(())
        },
    )
    .await?;
    if counts != [expected_video, expected_audio] || counts.contains(&0) {
        return Err("合并产物压缩包数量不一致".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(index: u32) -> PartPlan {
        PartPlan {
            index,
            orig_path: PathBuf::from(format!("part{index:05}.ts")),
            orig_size: 1024,
            mtime: 1_700_000_000 + i64::from(index),
            omit: false,
            trim: None,
            shift_ticks: 0,
            prepared_path: PathBuf::new(),
            prepared_size: 0,
            info: None,
            offset_us: 0,
        }
    }

    fn packet(dts: i64, pts: i64, key: bool, hash: &str) -> PacketRow {
        PacketRow {
            dts: Some(dts),
            pts: Some(pts),
            key,
            hash: hash.to_string(),
        }
    }

    fn synthetic_rows(
        part: u32,
        video_frames: usize,
        audio_frames: usize,
        audio_dts: impl Fn(usize) -> i64,
    ) -> PartRows {
        let video = (0..video_frames)
            .map(|index| {
                packet(
                    1_000 + index as i64 * 9_000,
                    1_000 + index as i64 * 9_000,
                    index % 10 == 0,
                    &format!("v{part}-{index}"),
                )
            })
            .collect();
        let audio = (0..audio_frames)
            .map(|index| {
                let dts = audio_dts(index);
                packet(dts, dts, true, &format!("a{part}-{index}"))
            })
            .collect();
        PartRows { video, audio }
    }

    fn hit_plan(parts: Vec<u32>, b_v: Vec<HitRange>, b_a: Vec<HitRange>) -> HitPlan {
        let a = vec![HitRange {
            part: parts[0],
            start: 0,
            end: 1,
        }];
        HitPlan {
            a_v: a.clone(),
            b_v,
            a_a: a,
            b_a,
            parts,
            rate: 48_000,
            samples: 1024,
        }
    }

    #[test]
    fn ts_container_tail_is_not_added_per_part() {
        let left = Edges {
            end: [Some(900_000), Some(900_060)],
            ..Default::default()
        };
        let mut right = Edges {
            first: [Some(0), Some(60)],
            ..Default::default()
        };
        assert_eq!(boundary_us(left, right, 10_130_000), Some(10_000_000));
        right.first[1] = Some(4_000);
        assert_eq!(boundary_us(left, right, 10_130_000), None);
        assert_eq!(boundary_us(left, Edges::default(), 10_130_000), None);
    }

    #[test]
    fn merged_ranges_union_overlaps_and_noise_expression_is_quoted() {
        assert_eq!(
            merge_ranges(vec![(5, 8), (0, 0), (2, 4), (3, 6), (8, 9)]),
            vec![(2, 9)]
        );
        assert_eq!(noise_drop_expr(&[]), None);
        assert_eq!(
            noise_drop_expr(&merge_ranges(vec![(20, 26), (30, 32)])),
            Some("between(n,20,25)+between(n,30,31)".to_string())
        );
        assert_eq!(noise_drop_expr(&[(0, 5)]), Some("lt(n,5)".to_string()));
    }

    #[test]
    fn audio_expression_uses_filtered_n_and_integer_rounding() {
        let run = AudioRun {
            start_n: 20,
            end_n: 30,
            base_final: 162_480,
            c: -19,
            num: 1024 * 90_000,
            den: 48_000,
        };
        let expr = build_audio_expr("DTS", 7, &[run]).unwrap();
        assert!(expr.contains("if(between(N,20,30)"), "{expr}");
        assert!(expr.contains("(N-19)"), "{expr}");
        assert!(expr.contains("floor((2*"), "{expr}");
        assert!(expr.ends_with("(DTS+7))"), "{expr}");
    }

    #[test]
    fn audio_local_correction_reanchors_after_squeezed_packets() {
        let base = 126_000i64;
        let step = 1920i64;
        let anchor = base + 19 * step;
        let rows = synthetic_rows(0, 40, 45, |index| {
            if index < 20 {
                base + index as i64 * step
            } else if index < 26 {
                anchor + 1 + (index - 20) as i64
            } else if index <= 36 {
                // 11 个被挤压的后续音频包：逐渐落后于按采样累计的可信时间。
                anchor + 10 + (index - 26) as i64
            } else if index == 37 {
                // 后锚点重新与按采样累计的时间吻合。
                anchor + 12 * step
            } else {
                anchor + (index as i64 - 25) * step
            }
        });
        let mut rows = rows;
        for row in &mut rows.audio[20..45] {
            row.pts = row.dts;
        }
        let mut part_rows = HashMap::new();
        part_rows.insert(0u32, rows);
        let mut plans = vec![plan(0)];
        plans[0].info = Some(MediaInfo {
            start_us: 0,
            duration_us: 10,
            video_packets: 40,
            audio_packets: 45,
        });
        let limits = vec![Some((40, 45))];
        let drop_v = HashMap::from([(0u32, vec![(20u64, 26u64)])]);
        let drop_a = HashMap::from([(0u32, vec![(20u64, 26u64)])]);
        let hits = vec![hit_plan(
            vec![0],
            vec![HitRange {
                part: 0,
                start: 20,
                end: 26,
            }],
            vec![HitRange {
                part: 0,
                start: 20,
                end: 26,
            }],
        )];
        let unit = plan_unit(
            &[0],
            &plans,
            &part_rows,
            &limits,
            &drop_v,
            &drop_a,
            &hits,
            &[0],
        )
        .unwrap();
        let member = &unit.members[0];
        assert_eq!(member.video_shift, 0);
        assert_eq!(member.audio_runs.len(), 1);
        let run = &member.audio_runs[0];
        assert_eq!((run.start_n, run.end_n, run.c), (20, 30, -19));
        assert_eq!(run.base_final, anchor);
        assert_eq!(member.planned_audio.len(), 39);
        assert_eq!(member.planned_audio[19].dts, Some(anchor));
        for k in 1..=11i64 {
            assert_eq!(
                member.planned_audio[19 + k as usize].dts,
                Some(anchor + k * step)
            );
        }
        // 后锚点及其后的新内容保持原始时间，不整体平移。
        assert_eq!(member.planned_audio[31].dts, Some(anchor + 12 * step));
        assert_eq!(member.planned_audio[32].dts, Some(anchor + 13 * step));
        assert_eq!(member.planned_video.len(), 34);
        assert_eq!(member.planned_video[0].dts, Some(1_000));
        assert_eq!(member.planned_video[20].dts, Some(1_000 + 26 * 9_000));
        assert!(!unit.join_abs_us.is_empty());
    }

    #[test]
    fn audio_correction_without_rear_anchor_is_rejected() {
        let base = 126_000i64;
        let step = 1920i64;
        let anchor = base + 19 * step;
        let rows = synthetic_rows(0, 40, 45, |index| {
            if index < 20 {
                base + index as i64 * step
            } else if index < 26 {
                anchor + 1 + (index - 20) as i64
            } else {
                anchor + 10 + (index - 26) as i64
            }
        });
        let mut part_rows = HashMap::new();
        part_rows.insert(0u32, rows);
        let plans = vec![plan(0)];
        let limits = vec![Some((40, 45))];
        let drop_v = HashMap::from([(0u32, vec![(20u64, 26u64)])]);
        let drop_a = HashMap::from([(0u32, vec![(20u64, 26u64)])]);
        let hits = vec![hit_plan(
            vec![0],
            vec![HitRange {
                part: 0,
                start: 20,
                end: 26,
            }],
            vec![HitRange {
                part: 0,
                start: 20,
                end: 26,
            }],
        )];
        let err = plan_unit(
            &[0],
            &plans,
            &part_rows,
            &limits,
            &drop_v,
            &drop_a,
            &hits,
            &[0],
        )
        .err()
        .expect("没有可信后锚点必须拒绝");
        assert!(err.contains("后锚点"), "{err}");
    }

    #[test]
    fn adjacent_parts_jointly_align_without_requiring_second_head_keyframe() {
        let mut part_rows = HashMap::new();
        part_rows.insert(
            0,
            synthetic_rows(0, 4, 4, |index| 1_000 + index as i64 * 1920),
        );
        part_rows.insert(
            1,
            synthetic_rows(1, 4, 4, |index| 1_000 + index as i64 * 1920),
        );
        let mut plans = vec![plan(0), plan(1)];
        for (slot, item) in plans.iter_mut().enumerate() {
            item.info = Some(MediaInfo {
                start_us: 0,
                duration_us: 1000,
                video_packets: 4,
                audio_packets: 4,
            });
            let _ = slot;
        }
        let limits = vec![Some((4, 4)), Some((4, 4))];
        let drop_v = HashMap::from([(1u32, vec![(0u64, 1u64)])]);
        let drop_a = HashMap::from([(1u32, vec![(0u64, 1u64)])]);
        let hits = vec![hit_plan(
            vec![0, 1],
            vec![HitRange {
                part: 1,
                start: 0,
                end: 1,
            }],
            vec![HitRange {
                part: 1,
                start: 0,
                end: 1,
            }],
        )];
        let unit = plan_unit(
            &[0, 1],
            &plans,
            &part_rows,
            &limits,
            &drop_v,
            &drop_a,
            &hits,
            &[0],
        )
        .unwrap();
        let first = &unit.members[0];
        let second = &unit.members[1];
        // 第二片首帧原本不是关键帧，但作为同一输出片的后半部分允许连续重封装。
        assert!(!part_rows[&1].video[1].key);
        assert_eq!(first.video_shift, 0);
        assert_eq!(first.audio_base_shift, 0);
        assert_eq!(second.video_shift, 27_000);
        assert_eq!(
            second
                .planned_video
                .iter()
                .map(|row| row.dts.unwrap())
                .collect::<Vec<_>>(),
            vec![37_000, 46_000, 55_000]
        );
        assert_eq!(second.audio_base_shift, 5_760);
        assert!(second.audio_runs.is_empty());
        assert_eq!(
            second
                .planned_audio
                .iter()
                .map(|row| row.dts.unwrap())
                .collect::<Vec<_>>(),
            vec![8_680, 10_600, 12_520]
        );
        assert_eq!(unit.join_abs_us, vec![ticks_to_us_checked(37_000).unwrap()]);
    }

    #[test]
    fn hit_track_validation_rejects_reversed_overlap_and_wrong_order() {
        let mut a = vec![HitRange {
            part: 0,
            start: 5,
            end: 4,
        }];
        let mut b = vec![HitRange {
            part: 0,
            start: 10,
            end: 12,
        }];
        // 零长度在收集阶段已被忽略，这里直接验证非空有序范围。
        a[0].end = 6;
        validate_hit_track(1, "视频", &mut a, &mut b).unwrap();

        let mut overlap_a = vec![
            HitRange {
                part: 0,
                start: 1,
                end: 5,
            },
            HitRange {
                part: 0,
                start: 4,
                end: 8,
            },
        ];
        assert!(validate_hit_track(1, "视频", &mut overlap_a, &mut b).is_err());

        let mut early_b = vec![HitRange {
            part: 0,
            start: 5,
            end: 6,
        }];
        let mut late_a = vec![HitRange {
            part: 0,
            start: 6,
            end: 8,
        }];
        assert!(validate_hit_track(1, "视频", &mut late_a, &mut early_b).is_err());
    }

    #[test]
    fn split_detection_flags_only_indivisible_group_boundaries() {
        let part = |index: u32, size: u64| PreparedPart {
            index,
            covered: vec![(index, 10, size)],
            path: PathBuf::from(format!("p{index}.ts")),
            size,
            mtime: 10,
            explicit_duration_us: None,
            offset_us: 0,
            seam: false,
            video_packets: 1,
            audio_packets: 1,
        };
        let mut grouped = PreparedPart {
            index: 1,
            covered: vec![(1, 100, 7), (2, 101, 13)],
            path: PathBuf::from("p1.ts"),
            size: 20,
            mtime: 100,
            explicit_duration_us: None,
            offset_us: 0,
            seam: false,
            video_packets: 2,
            audio_packets: 2,
        };
        grouped.covered.sort_unstable();
        let prepared = Prepared {
            _scratch: None,
            parts: vec![part(0, 10), grouped, part(3, 30)],
            duration_us: 100,
            internal: InternalState {
                unit_checks: BTreeMap::from([(1u32, vec![500])]),
                has_internal: true,
            },
        };
        assert!(!prepared.conflict_split(0, None));
        assert!(!prepared.conflict_split(0, Some(1)));
        assert!(prepared.conflict_split(0, Some(2)));
        assert!(prepared.conflict_split(2, None));
        assert!(prepared.conflict_split(2, Some(3)));
        assert!(!prepared.conflict_split(0, Some(3)));
        assert_eq!(
            prepared.metas(),
            vec![(0, 10, 10), (1, 7, 100), (2, 13, 101), (3, 30, 10)]
        );
    }
}
