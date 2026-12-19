//! 虎牙同场进程重建的边界判定、有效新增与脱敏进程诊断（266 §5.1–§5.3）。
//!
//! 本模块只做三件事：
//! 1. 在后台有界地调用 `overlap::inspect`，不阻塞录制状态锁、停止或轮询；
//! 2. 只有确认出现真实新增（Fresh / Partial / 工具不可用时退回旧判定）才允许
//!    时间轴、等待窗口与离线证据前进，纯重复只登记待跳过的分片号；
//! 3. 保存首次新增的墙钟/单调采样，供 5 分钟截止做延迟判断，并记录脱敏进程诊断。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use super::overlap::{self, Cut, Decision};
pub(crate) use super::timeline::ProgressSample;
use super::timeline::{Progress, ProgressSnapshot};

/// 单次边界比对的时间上限；超时按「未能校验」退回旧判定。
const INSPECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 任务槽兜底：即使子任务异常取消，超过这个时间也释放 in-flight 状态。
const INSPECT_HARD_LIMIT: Duration = Duration::from_secs(10);
/// 同一进程重复比对的节流间隔（有新字节时）。
const INSPECT_RETRY: Duration = Duration::from_millis(1200);
/// 同时运行的边界比对任务上限。
const INSPECT_CONCURRENCY: usize = 2;
/// 等待过期后允许后台边界比对收束的总宽限（覆盖一次节流与硬超时，不允许无限拖延）。
pub(crate) const MAX_DEADLINE_DEFER: Duration = Duration::from_secs(12);
/// 纯重复最多一次跳过的分片跨度，防止异常分片号触发无界收集分配。
const MAX_SKIPPED_PARTS: u64 = 64;

static INSPECT_SLOTS: Semaphore = Semaphore::const_new(INSPECT_CONCURRENCY);
static NEXT_TRACKER_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_TRACKER_ID.fetch_add(1, Ordering::Relaxed)
}

/// 首个真实新增写入时刻是否早于等待截止：与 WaitWindow 共用双时钟口径。
pub(crate) fn sample_before_deadline(
    sample: ProgressSample,
    anchor_mono: Instant,
    anchor_wall_ms: i64,
    deadline_ms: i64,
) -> bool {
    sample.wall_ms > 0
        && super::effective_now_ms(anchor_mono, anchor_wall_ms, sample.mono, sample.wall_ms)
            < deadline_ms
}

/// 由事件采样找首次新增：
/// - Fresh：进程首次有效进度即新增起点；
/// - Partial：跳过 `overlap_ms` 内的重放前缀，取第一个真正越过重叠区的采样；
/// - 退回旧判定（fallback）：沿用现有 `Progress` 的首次进度双时钟。
#[cfg(test)]
pub(crate) fn first_new_sample(
    cut: Option<&Cut>,
    samples: &[ProgressSample],
    first_progress: Option<ProgressSample>,
    fallback: bool,
) -> Option<ProgressSample> {
    if fallback || cut.is_none() {
        return first_progress.or_else(|| samples.first().copied());
    }
    let overlap = cut.map_or(0, |cut| cut.overlap_ms.max(0));
    samples
        .iter()
        .find(|sample| sample.elapsed_ms > overlap)
        .copied()
}

/// Partial 只把重叠前缀之后的进度算作有效新增。
pub(crate) fn effective_new_ms(cut: Option<&Cut>, elapsed_ms: i64) -> i64 {
    let elapsed = elapsed_ms.max(0);
    match cut {
        Some(cut) => elapsed.saturating_sub(cut.overlap_ms.max(0)).max(0),
        None => elapsed,
    }
}

/// 旧分片号（升序、去重，排除已跳过/纯重复分片）。
pub(crate) fn retained_old_parts(
    path: &std::path::Path,
    retained_from: u32,
    before_part: u32,
    duplicate_parts: &[u32],
) -> Vec<u32> {
    let Ok(parts) = crate::segment::try_collect_parts(path) else {
        return Vec::new();
    };
    let mut retained: Vec<u32> = parts
        .iter()
        .filter_map(|part| crate::segment::part_index(part))
        // 上一次部分重叠会在收尾时裁旧尾，磁盘上仍是未裁原片。只取其
        // 新起点后的完整分片，防止重复命中已裁内容或生成交叉裁剪计划。
        .filter(|index| {
            (retained_from..before_part).contains(index) && !duplicate_parts.contains(index)
        })
        .collect();
    retained.sort_unstable();
    retained.dedup();
    retained
}

fn part_span_within_limit(start_part: u32, end_part: u32) -> bool {
    if end_part < start_part {
        return true;
    }
    u64::from(end_part) - u64::from(start_part) < MAX_SKIPPED_PARTS
}

#[derive(Clone, Debug)]
enum Phase {
    /// 尚无结论，或仍在等待更多数据/退出后的整段确认。
    Checking,
    /// 活跃写入中曾判为重复，继续等新字节或退出复核，暂不跳过任何分片。
    DuplicateSeen,
    /// 已确认有真实新增（或工具不可用退回旧判定）。
    Valid { cut: Option<Cut>, fallback: bool },
    /// 进程已退出且唯一分片整段确认是旧内容，可跳过该分片。
    Skipped { bytes: u64, last_part: u32 },
}

#[derive(Clone, Copy, Debug)]
struct InFlight {
    started_at: Instant,
    bytes: u64,
    last_part: u32,
}

struct InspectOutcome {
    id: u64,
    closed: bool,
    decision: Decision,
    /// 等待并发槽的累计耗时（毫秒，含探测槽排队）。
    queue_ms: i64,
    /// 本次比对总耗时（毫秒，含等待并发槽的时间）。
    elapsed_ms: i64,
    /// 实际 Unknown 的脱敏原因短码；非 Unknown 为 None。
    unknown_reason: Option<&'static str>,
}

type ResultSlot = Arc<Mutex<Option<InspectOutcome>>>;

/// 一次进程重建的边界判定器。每个续录进程独立持有，旧任务结果不会落到新进程。
pub(crate) struct Tracker {
    id: u64,
    path: PathBuf,
    start_part: u32,
    old_parts: Vec<u32>,
    phase: Phase,
    result: ResultSlot,
    in_flight: Option<InFlight>,
    last_launch_at: Option<Instant>,
    last_launch_bytes: u64,
    last_seen_bytes: u64,
    saw_data: bool,
    observed_last_part: u32,
    exited: bool,
    /// 只读取该进度句柄在 stdout 推进当刻保存的采样，不再在轮询时推算单调时刻。
    progress: Option<Progress>,
    #[cfg(test)]
    test_snapshot: Option<(ProgressSnapshot, Instant)>,
    #[cfg(test)]
    fallback_samples: Vec<ProgressSample>,
    cut_recorded: bool,
    skipped_recorded: bool,
    /// 退回旧判定时记录脱敏短码原因；不包含路径、命令或上游文本。
    degrade_reason: Option<&'static str>,
    /// 最近一次边界比对排队耗时（毫秒）；旧进程迟到结果不会覆盖。
    last_queue_ms: Option<i64>,
    /// 最近一次边界比对总耗时（毫秒）；旧进程迟到结果不会覆盖。
    last_inspect_ms: Option<i64>,
}

/// 允许写入时给出的有效新增信息。
#[derive(Clone, Debug)]
pub(crate) struct Acceptance {
    pub cut: Option<Cut>,
    pub effective_local_ms: i64,
    pub sample: ProgressSample,
}

impl Tracker {
    pub(crate) fn new(path: PathBuf, old_parts: Vec<u32>, start_part: u32) -> Self {
        let mut old_parts = old_parts;
        old_parts.sort_unstable();
        old_parts.dedup();
        Self {
            id: next_id(),
            path,
            start_part,
            old_parts,
            phase: Phase::Checking,
            result: Arc::new(Mutex::new(None)),
            in_flight: None,
            last_launch_at: None,
            last_launch_bytes: 0,
            last_seen_bytes: 0,
            saw_data: false,
            observed_last_part: start_part,
            exited: false,
            progress: None,
            #[cfg(test)]
            test_snapshot: None,
            #[cfg(test)]
            fallback_samples: Vec::new(),
            cut_recorded: false,
            skipped_recorded: false,
            degrade_reason: None,
            last_queue_ms: None,
            last_inspect_ms: None,
        }
    }

    /// 绑定该重建进程的 Progress 句柄，之后只查事件推进时保存的双时钟采样。
    pub(crate) fn attach_progress(&mut self, progress: Progress) {
        self.progress = Some(progress);
    }

    pub(crate) fn is_resolved(&self) -> bool {
        matches!(self.phase, Phase::Valid { .. } | Phase::Skipped { .. })
    }

    pub(crate) fn is_duplicate_only(&self) -> bool {
        matches!(self.phase, Phase::Skipped { .. })
    }

    pub(crate) fn phase_code(&self) -> &'static str {
        match &self.phase {
            Phase::Checking => "pending",
            Phase::DuplicateSeen => "duplicate_seen",
            Phase::Valid { cut: Some(_), .. } => "partial",
            Phase::Valid {
                cut: None,
                fallback: true,
            } => "unverified",
            Phase::Valid {
                cut: None,
                fallback: false,
            } => "fresh",
            Phase::Skipped { .. } => "duplicate_only",
        }
    }

    /// 边界降级为 `unverified` 时的脱敏原因短码；未降级返回 None。
    pub(crate) fn degrade_reason(&self) -> Option<&'static str> {
        self.degrade_reason
    }

    /// 最近一次边界比对排队耗时（毫秒）；尚未发起或完成为 None。
    pub(crate) fn last_inspect_queue_ms(&self) -> Option<i64> {
        self.last_queue_ms
    }

    /// 最近一次边界比对总耗时（毫秒，含并发排队）；尚未发起或完成为 None。
    pub(crate) fn last_inspect_ms(&self) -> Option<i64> {
        self.last_inspect_ms
    }

    /// 试录交接已经对同一批分片完成双轨比对，沿用该切点，避免在增长的新文件上重复判定。
    pub(super) fn accept_handoff(&mut self, cut: Cut) {
        if self.old_parts.contains(&cut.old_part)
            && cut.new_part == self.start_part
            && cut.overlap_ms > 0
        {
            self.phase = Phase::Valid {
                cut: Some(cut),
                fallback: false,
            };
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_for_test(&mut self, decision: Decision, closed: bool) {
        *self.result.lock().expect("测试结果槽被污染") = Some(InspectOutcome {
            id: self.id,
            closed,
            decision,
            queue_ms: 0,
            elapsed_ms: 0,
            unknown_reason: None,
        });
    }

    /// 等待到期时是否可以再等后台比对一拍：有在途任务，或有尚未发起比对的新字节。
    /// 是否已超出总宽限由调用方结合真实截止判定，这里不再自行无限续期。
    pub(crate) fn can_defer_deadline(&self) -> bool {
        if self.is_resolved() {
            return false;
        }
        let in_flight_live = self
            .in_flight
            .is_some_and(|flight| flight.started_at.elapsed() < INSPECT_HARD_LIMIT);
        let pending = self.saw_data
            && (self.last_launch_at.is_none() || self.last_seen_bytes > self.last_launch_bytes);
        in_flight_live || pending
    }

    fn expire_in_flight(&mut self) {
        let expired = self
            .in_flight
            .is_some_and(|flight| flight.started_at.elapsed() >= INSPECT_HARD_LIMIT);
        if expired {
            self.in_flight = None;
            if !self.is_resolved() {
                self.apply_fallback("inspect_expired");
            }
        }
    }

    fn apply_fallback(&mut self, reason: &'static str) {
        self.phase = Phase::Valid {
            cut: None,
            fallback: true,
        };
        if self.degrade_reason.is_none() {
            self.degrade_reason = Some(reason);
        }
    }

    fn first_progress_sample(&self) -> Option<ProgressSample> {
        if let Some(progress) = &self.progress {
            if let Some(sample) = progress.first_progress() {
                return Some(sample);
            }
        }
        #[cfg(test)]
        if let Some((snapshot, _)) = self.test_snapshot {
            if snapshot.first_ms > 0 {
                return snapshot.first_mono.map(|mono| ProgressSample {
                    elapsed_ms: snapshot.elapsed_ms.max(0),
                    wall_ms: snapshot.first_ms,
                    mono,
                });
            }
        }
        None
    }

    fn crossing_sample(&self, overlap_ms: i64) -> Option<ProgressSample> {
        if let Some(progress) = &self.progress {
            return progress.first_sample_past(overlap_ms);
        }
        #[cfg(test)]
        {
            self.fallback_samples
                .iter()
                .find(|sample| sample.elapsed_ms > overlap_ms)
                .copied()
        }
        #[cfg(not(test))]
        {
            let _ = overlap_ms;
            None
        }
    }

    #[cfg(test)]
    fn record_test_sample(&mut self, snapshot: ProgressSnapshot, now_mono: Instant) {
        if self.progress.is_some() || snapshot.elapsed_ms <= 0 || snapshot.last_ms <= 0 {
            return;
        }
        if self
            .fallback_samples
            .last()
            .is_none_or(|last| snapshot.elapsed_ms > last.elapsed_ms)
        {
            self.fallback_samples.push(ProgressSample {
                elapsed_ms: snapshot.elapsed_ms,
                wall_ms: snapshot.last_ms,
                mono: now_mono,
            });
            if self.fallback_samples.len() > 64 {
                self.fallback_samples.remove(0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_impl(
        &mut self,
        snapshot: ProgressSnapshot,
        bytes: u64,
        baseline_bytes: u64,
        last_part: u32,
        closed: bool,
        now_mono: Instant,
        allow_launch: bool,
    ) {
        self.expire_in_flight();
        #[cfg(test)]
        {
            self.test_snapshot = Some((snapshot, now_mono));
            self.record_test_sample(snapshot, now_mono);
        }
        #[cfg(not(test))]
        let _ = snapshot;
        if closed {
            self.exited = true;
        }
        let grew = bytes > baseline_bytes;
        self.last_seen_bytes = bytes;
        if grew {
            self.saw_data = true;
            self.observed_last_part = self.observed_last_part.max(last_part.max(self.start_part));
        }
        // 已确认纯重复后又出现新字节/后续分片：旧结论不再覆盖整段，重新判定。
        if let Phase::Skipped {
            bytes: skipped_bytes,
            last_part: skipped_last,
        } = self.phase
        {
            if bytes > skipped_bytes || self.observed_last_part > skipped_last {
                self.phase = Phase::Checking;
                self.skipped_recorded = false;
            }
        }
        self.drain_result();

        // 退出且一个字节都没写出：没有可保留的新内容，按无新增处理。
        if closed && !self.saw_data && matches!(self.phase, Phase::Checking | Phase::DuplicateSeen)
        {
            self.phase = Phase::Skipped {
                bytes,
                last_part: self.start_part,
            };
        }
        if allow_launch {
            self.maybe_launch(bytes, baseline_bytes, now_mono);
        }
    }

    /// 记录当前进程的一次观测：接收比对结果、必要时发起有界后台比对。
    ///
    /// `closed` 只由退出结算传入；活跃写入期间必须为 false（整段是否旧内容未知）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe(
        &mut self,
        snapshot: ProgressSnapshot,
        bytes: u64,
        baseline_bytes: u64,
        last_part: u32,
        closed: bool,
        now_mono: Instant,
        _now_wall_ms: i64,
    ) {
        self.observe_impl(
            snapshot,
            bytes,
            baseline_bytes,
            last_part,
            closed,
            now_mono,
            true,
        );
    }

    /// 停止/退出收束：只吸收已完成结果，不等待、不拉起新后台任务；仍不确定则保全退回旧判定。
    pub(crate) fn settle_stop(
        &mut self,
        snapshot: ProgressSnapshot,
        bytes: u64,
        baseline_bytes: u64,
        last_part: u32,
        now_mono: Instant,
        _now_wall_ms: i64,
    ) {
        self.observe_impl(
            snapshot,
            bytes,
            baseline_bytes,
            last_part,
            true,
            now_mono,
            false,
        );
        if !self.is_resolved() {
            self.in_flight = None;
            self.apply_fallback("stop_unresolved");
        }
    }

    /// 扫描/统计失败时保全退回旧判定，不把不确定当成重复。
    pub(crate) fn force_fallback(&mut self) {
        self.expire_in_flight();
        self.in_flight = None;
        if !self.is_resolved() {
            self.apply_fallback("scan_failed");
        }
    }

    fn drain_result(&mut self) {
        let outcome = self.result.lock().ok().and_then(|mut slot| slot.take());
        let Some(outcome) = outcome else {
            return;
        };
        if outcome.id != self.id || self.is_resolved() {
            return;
        }
        self.last_queue_ms = Some(outcome.queue_ms.max(0));
        self.last_inspect_ms = Some(outcome.elapsed_ms.max(0));
        let flight = self.in_flight.take();
        match outcome.decision {
            Decision::Partial(cut) => {
                if cut.new_part == self.start_part
                    && self.old_parts.contains(&cut.old_part)
                    && cut.overlap_ms >= 0
                {
                    self.phase = Phase::Valid {
                        cut: Some(cut),
                        fallback: false,
                    };
                } else {
                    // 边界与本次重建不符：不裁剪，退回旧判定。
                    self.apply_fallback("cut_mismatch");
                }
            }
            Decision::Fresh => {
                self.phase = Phase::Valid {
                    cut: None,
                    fallback: false,
                };
            }
            Decision::Unknown => {
                // 工具失败/缺轨/范围不足/编码冲突/超时等：保全退回现有判定并保留具体原因。
                self.apply_fallback(outcome.unknown_reason.unwrap_or("unknown"));
            }
            Decision::Duplicate => {
                if !outcome.closed {
                    if self.exited {
                        // 活跃期间算出的「重复」没有覆盖退出前全部数据，等闭合复核。
                        self.phase = Phase::Checking;
                    } else {
                        self.phase = Phase::DuplicateSeen;
                    }
                    return;
                }
                // 纯重复只在唯一新分片、且比对覆盖当前全部字节时成立；存在同进程后续
                // 分片或新写入时，首片匹配不能代表整段，绝不据此丢掉后续内容。
                let single_part = self.observed_last_part <= self.start_part
                    && flight.is_none_or(|f| f.last_part <= self.start_part)
                    && part_span_within_limit(self.start_part, self.observed_last_part);
                let bytes_covered = flight.is_none_or(|f| f.bytes == self.last_seen_bytes);
                if !single_part {
                    self.apply_fallback("duplicate_later_part");
                } else if !bytes_covered {
                    // 闭合比对期间又发现新字节：需要重新覆盖整段；退出后再查一轮。
                    self.phase = Phase::Checking;
                    self.in_flight = None;
                } else {
                    self.phase = Phase::Skipped {
                        bytes: self.last_seen_bytes,
                        last_part: self.observed_last_part,
                    };
                }
            }
            Decision::Pending => {
                if outcome.closed {
                    // 闭合后仍无法确认：不裁剪，退回旧判定保全媒体。
                    self.apply_fallback("pending_closed");
                } else {
                    self.phase = Phase::Checking;
                    if self.exited {
                        self.in_flight = None;
                    }
                }
            }
        }
    }

    fn maybe_launch(&mut self, bytes: u64, baseline_bytes: u64, now_mono: Instant) {
        if self.is_resolved() || self.in_flight.is_some() {
            return;
        }
        let grew = bytes > baseline_bytes;
        let closed = self.exited;
        if closed {
            if !self.saw_data && !grew {
                return;
            }
            // 闭合复核不节流：秒退也必须在退出后立刻检查一次。
        } else {
            if !grew {
                return;
            }
            let has_new = self.last_launch_at.is_none() || bytes > self.last_launch_bytes;
            if !has_new {
                return;
            }
            if let Some(last) = self.last_launch_at {
                if now_mono.saturating_duration_since(last) < INSPECT_RETRY {
                    return;
                }
            }
        }
        self.launch(bytes, closed, now_mono);
    }

    fn launch(&mut self, bytes: u64, closed: bool, now_mono: Instant) {
        let id = self.id;
        let path = self.path.clone();
        let old_parts = self.old_parts.clone();
        let new_part = self.start_part;
        let slot = Arc::clone(&self.result);
        self.in_flight = Some(InFlight {
            started_at: now_mono,
            bytes,
            last_part: self.observed_last_part,
        });
        self.last_launch_at = Some(now_mono);
        self.last_launch_bytes = bytes;
        // 有界后台任务：不持有录制状态锁，超时/异常一律按 Unknown 回传。
        tokio::spawn(async move {
            let started = Instant::now();
            let mut boundary_queue_ms = 0i64;
            let mut acquired = false;
            let result = tokio::time::timeout(INSPECT_TIMEOUT, async {
                let queue_started = Instant::now();
                let Ok(_permit) = INSPECT_SLOTS.acquire().await else {
                    boundary_queue_ms =
                        queue_started.elapsed().as_millis().min(i64::MAX as u128) as i64;
                    return None;
                };
                acquired = true;
                boundary_queue_ms =
                    queue_started.elapsed().as_millis().min(i64::MAX as u128) as i64;
                Some(overlap::inspect_detailed(&path, &old_parts, new_part, closed).await)
            })
            .await;
            let task_elapsed_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
            let timed_out = result.is_err();
            let (decision, unknown_reason, probe_queue_ms, report_elapsed_ms) = match result {
                Ok(Some(report)) => (
                    report.decision,
                    report.unknown_reason,
                    report.queue_ms,
                    Some(report.total_ms),
                ),
                Ok(None) => (Decision::Unknown, Some("cancelled"), 0, None),
                Err(_) => (
                    Decision::Unknown,
                    Some(overlap::reasons::TOTAL_TIMEOUT),
                    0,
                    None,
                ),
            };
            if timed_out && !acquired {
                boundary_queue_ms = task_elapsed_ms;
            }
            let queue_ms = boundary_queue_ms.saturating_add(probe_queue_ms.max(0));
            let elapsed_ms = match report_elapsed_ms {
                Some(report_ms) => task_elapsed_ms.max(report_ms),
                None => task_elapsed_ms,
            };
            let outcome = InspectOutcome {
                id,
                closed,
                decision,
                queue_ms,
                elapsed_ms,
                unknown_reason,
            };
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(outcome);
            }
        });
    }

    /// 当前有效新增结论；Partial 在尚未采到越过重叠区的进度前返回 None。
    pub(crate) fn acceptance(&self, elapsed_ms: i64) -> Option<Acceptance> {
        let Phase::Valid { cut, fallback } = &self.phase else {
            return None;
        };
        let sample = if *fallback || cut.is_none() {
            self.first_progress_sample()?
        } else {
            let overlap = cut.as_ref().map_or(0, |cut| cut.overlap_ms.max(0));
            self.crossing_sample(overlap)?
        };
        let local = effective_new_ms(cut.as_ref(), elapsed_ms);
        if cut.is_some() && local <= 0 {
            return None;
        }
        Some(Acceptance {
            cut: cut.clone(),
            effective_local_ms: local,
            sample,
        })
    }

    /// 供诊断统计本进程已确认的有效新增时长。
    pub(crate) fn effective_new_ms(&self, elapsed_ms: i64) -> i64 {
        let Some(acceptance) = self.acceptance(elapsed_ms) else {
            return 0;
        };
        acceptance.effective_local_ms
    }

    /// 首次有效接受后取走 Cut，只登记一次。
    pub(crate) fn take_cut(&mut self) -> Option<Cut> {
        let Phase::Valid { cut: Some(cut), .. } = &self.phase else {
            return None;
        };
        if self.cut_recorded {
            return None;
        }
        self.cut_recorded = true;
        Some(cut.clone())
    }

    /// 退出且整段纯重复时取走应跳过的分片号，只登记一次。
    pub(crate) fn take_skipped_parts(&mut self, last_part: u32) -> Vec<u32> {
        let Phase::Skipped {
            bytes,
            last_part: confirmed_last,
        } = self.phase
        else {
            return Vec::new();
        };
        if self.skipped_recorded || !self.saw_data || bytes == 0 {
            return Vec::new();
        }
        self.skipped_recorded = true;
        if confirmed_last != self.start_part
            || last_part > self.start_part
            || !part_span_within_limit(self.start_part, confirmed_last)
        {
            // 后续分片未被本次纯重复结论覆盖，宁可保留也不丢内容。
            return Vec::new();
        }
        vec![self.start_part]
    }
}

/// 脱敏 CDN 代号：虎牙常见中文线路名映射为短代号，未知值只保留哈希，绝不落入原始 URL。
pub(crate) fn cdn_code(label: &str) -> String {
    let label = label.trim();
    if label.is_empty() {
        return "cdn-unknown".into();
    }
    let mapped = if let Some(rest) = label.strip_prefix("华为云") {
        Some(("HS", rest))
    } else if let Some(rest) = label.strip_prefix("腾讯云") {
        Some(("TX", rest))
    } else if let Some(rest) = label.strip_prefix("阿里云") {
        Some(("AL", rest))
    } else {
        label.strip_prefix("网宿").map(|rest| ("WS", rest))
    };
    if let Some((prefix, rest)) = mapped {
        let digits: String = rest
            .trim()
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        return format!("{prefix}{digits}");
    }
    let upper = label.to_ascii_uppercase();
    let prefix = upper.get(0..2).unwrap_or("");
    if matches!(prefix, "HS" | "TX" | "AL" | "WS")
        && upper[2..]
            .chars()
            .all(|ch| ch.is_ascii_digit() || ch == '-')
    {
        let mut code = prefix.to_string();
        for ch in upper[2..].chars() {
            if ch.is_ascii_digit() {
                code.push(ch);
            } else {
                break;
            }
        }
        return code;
    }
    let mut hash: u32 = 0x811c_9dc5;
    for byte in label.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("cdn-{hash:08x}")
}

/// 仅保留安全短字符，避免把任意文本/URL 写入诊断。
pub(crate) fn sanitize_code(raw: &str, max: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        .take(max)
        .collect();
    if cleaned.is_empty() {
        "unknown".into()
    } else {
        cleaned
    }
}

/// 脱敏的进程诊断记录；不包含房号、签名 URL、Cookie、请求头或代理地址。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ProcessDiagnostic {
    /// 平台短码（bilibili / douyu / huya / douyin 等白名单结果，已过滤）。
    pub platform: String,
    /// 会话内进程尝试序号（从 1 开始）。
    pub seq: u32,
    /// 目标进程的重建类别：initial / restart / resume / upgrade / unknown。
    pub rebuild: String,
    /// 出口类别：direct / proxy / none（受控入口的临时直连同样记为 direct）。
    pub egress: String,
    /// 媒体层脱敏序号（受控下载才有，普通直连为 None）。
    pub media_seq: Option<u64>,
    /// CDN 代号（短码/哈希，不含原始地址）。
    pub cdn: String,
    pub codec: String,
    pub format: String,
    pub start_part: u32,
    pub exit_code: Option<i32>,
    pub exit_ok: bool,
    pub runtime_ms: i64,
    pub effective_new_ms: i64,
    /// none / pending / duplicate_seen / partial / fresh / unverified / duplicate_only
    pub boundary: String,
    /// 最近一次边界比对总耗时（毫秒，含并发排队与全部探测）；未发起或未完成为 None。
    pub boundary_ms: Option<i64>,
    /// 最近一次边界比对排队耗时（毫秒，含检查槽与探测槽等待）；未发起或未完成为 None。
    pub boundary_queue_ms: Option<i64>,
    /// 边界降级为 unverified 时的脱敏原因短码（如 tool_failed / missing_track / total_timeout / cut_mismatch）。
    pub degrade_reason: Option<String>,
    /// clean_eof / early_exit / nonzero_exit / stopped / stalled / wait_timeout / disk_lost / unknown 等内部短码
    pub outcome: String,
    pub terminal_reason: Option<String>,
    pub restarts: u32,
    pub eof_retries: u32,
    /// 受控下载最近一次结构化阻断短码（无则 None）。
    pub block_code: Option<String>,
}

/// 进程诊断构造入参；由 recorder.rs 从 Active 采集可观测字段。
pub(crate) struct DiagnosticFields<'a> {
    pub seq: u32,
    pub media_seq: Option<u64>,
    pub platform: &'a str,
    pub rebuild: &'a str,
    pub egress: &'a str,
    pub cdn_label: &'a str,
    pub codec: &'a str,
    pub format: &'a str,
    pub start_part: u32,
    pub exit_code: Option<i32>,
    pub exit_ok: bool,
    pub runtime_ms: i64,
    pub effective_new_ms: i64,
    pub boundary: &'a str,
    pub boundary_ms: Option<i64>,
    pub boundary_queue_ms: Option<i64>,
    pub degrade_reason: Option<&'a str>,
    pub outcome: &'a str,
    pub terminal_reason: Option<&'a str>,
    pub restarts: u32,
    pub eof_retries: u32,
    pub block_code: Option<&'a str>,
}

impl ProcessDiagnostic {
    pub(crate) fn from_fields(fields: DiagnosticFields<'_>) -> Self {
        let terminal_reason = fields
            .terminal_reason
            .map(|reason| sanitize_code(reason, 32));
        let outcome = sanitize_code(fields.outcome, 32);
        Self {
            platform: sanitize_code(fields.platform, 16),
            seq: fields.seq,
            rebuild: sanitize_code(fields.rebuild, 24),
            egress: sanitize_code(fields.egress, 24),
            media_seq: fields.media_seq,
            cdn: cdn_code(fields.cdn_label),
            codec: sanitize_code(fields.codec, 16),
            format: sanitize_code(fields.format, 16),
            start_part: fields.start_part,
            exit_code: fields.exit_code,
            exit_ok: fields.exit_ok,
            runtime_ms: fields.runtime_ms.max(0),
            effective_new_ms: fields.effective_new_ms.max(0),
            boundary: sanitize_code(fields.boundary, 24),
            boundary_ms: fields.boundary_ms.map(|ms| ms.max(0)),
            boundary_queue_ms: fields.boundary_queue_ms.map(|ms| ms.max(0)),
            degrade_reason: fields
                .degrade_reason
                .map(|reason| sanitize_code(reason, 32)),
            outcome,
            terminal_reason,
            restarts: fields.restarts,
            eof_retries: fields.eof_retries,
            block_code: fields.block_code.map(|code| sanitize_code(code, 32)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(old_part: u32, new_part: u32, overlap_ms: i64) -> Cut {
        Cut {
            old_part,
            keep_video: 10,
            keep_audio: 10,
            new_part,
            audio_shift_us: 0,
            overlap_ms,
            video_offset_us: 0,
        }
    }

    fn snapshot(
        elapsed_ms: i64,
        first_mono: Option<Instant>,
        first_ms: i64,
        last_ms: i64,
    ) -> ProgressSnapshot {
        ProgressSnapshot {
            elapsed_ms,
            last_ms,
            last_mono: first_mono,
            first_ms,
            first_mono,
        }
    }

    fn with_detailed_outcome(
        tracker: &mut Tracker,
        decision: Decision,
        closed: bool,
        queue_ms: i64,
        elapsed_ms: i64,
        unknown_reason: Option<&'static str>,
    ) {
        *tracker.result.lock().unwrap() = Some(InspectOutcome {
            id: tracker.id,
            closed,
            decision,
            queue_ms,
            elapsed_ms,
            unknown_reason,
        });
    }

    fn with_outcome(tracker: &mut Tracker, decision: Decision, closed: bool) {
        with_detailed_outcome(tracker, decision, closed, 0, 0, None);
    }

    fn with_timed_out_unknown(tracker: &mut Tracker, elapsed_ms: i64) {
        with_detailed_outcome(
            tracker,
            Decision::Unknown,
            false,
            0,
            elapsed_ms,
            Some(overlap::reasons::TOTAL_TIMEOUT),
        );
    }

    #[test]
    fn cdn_codes_are_short_and_never_leak_raw_urls() {
        assert_eq!(cdn_code("华为云"), "HS");
        assert_eq!(cdn_code("华为云 2"), "HS2");
        assert_eq!(cdn_code("腾讯云 15"), "TX15");
        assert_eq!(cdn_code("阿里云 13"), "AL13");
        assert_eq!(cdn_code("TX15"), "TX15");
        let raw = "https://cdn.example.com/live/secret?token=abc";
        let code = cdn_code(raw);
        assert!(code.starts_with("cdn-"));
        assert!(!code.contains("http"));
        assert!(!code.contains("secret"));
        assert_eq!(code, cdn_code(raw));
        assert_eq!(sanitize_code("../token url", 16), "tokenurl");
    }

    #[test]
    fn process_diagnostic_carries_platform_rebuild_egress_and_sanitized_reason() {
        let diag = ProcessDiagnostic::from_fields(DiagnosticFields {
            seq: 3,
            media_seq: Some(12),
            platform: "douyu",
            rebuild: "resume",
            egress: "proxy",
            cdn_label: "https://cdn.example.com/live/secret?token=abc",
            codec: "h264",
            format: "flv",
            start_part: 8,
            exit_code: Some(0),
            exit_ok: true,
            runtime_ms: 9_100,
            effective_new_ms: 4_200,
            boundary: "unverified",
            boundary_ms: Some(7_500),
            boundary_queue_ms: Some(320),
            degrade_reason: Some("total_timeout ../?token=abc"),
            outcome: "clean_eof",
            terminal_reason: Some("quality_upgrade /home/user"),
            restarts: 1,
            eof_retries: 2,
            block_code: Some("proxy_unknown"),
        });
        assert_eq!(diag.platform, "douyu");
        assert_eq!(diag.rebuild, "resume");
        assert_eq!(diag.egress, "proxy");
        assert_eq!(diag.boundary, "unverified");
        assert_eq!(diag.boundary_ms, Some(7_500));
        assert_eq!(diag.boundary_queue_ms, Some(320));
        assert_eq!(
            diag.terminal_reason.as_deref(),
            Some("quality_upgradehomeuser")
        );
        let reason = diag.degrade_reason.as_deref().unwrap();
        assert!(reason.starts_with("total_timeout"));
        assert!(
            reason
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')),
            "降级原因只允许安全短字符: {reason}"
        );
        assert!(!reason.contains(['/', '?', '.', ' ']));
        assert!(diag.cdn.starts_with("cdn-"));
        assert!(!diag.cdn.contains("http") && !diag.cdn.contains("secret"));
        assert_eq!(diag.block_code.as_deref(), Some("proxy_unknown"));
    }

    #[tokio::test]
    async fn tracker_records_degrade_reason_and_last_inspect_elapsed() {
        let base = Instant::now();
        let wall = 5_000_000_i64;
        let observe = |tracker: &mut Tracker, now: Instant| {
            tracker.observe(
                snapshot(2_000, Some(base), wall, wall + 2_000),
                8_000,
                0,
                3,
                false,
                now,
                wall + 2_000,
            );
        };

        let mut timed_out = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        timed_out.last_launch_at = Some(base);
        timed_out.last_launch_bytes = 8_000;
        with_timed_out_unknown(&mut timed_out, 7_432);
        observe(&mut timed_out, base + Duration::from_millis(7_432));
        assert_eq!(timed_out.phase_code(), "unverified");
        assert_eq!(timed_out.degrade_reason(), Some("total_timeout"));
        assert_eq!(timed_out.last_inspect_queue_ms(), Some(0));
        assert_eq!(timed_out.last_inspect_ms(), Some(7_432));

        // 实际 Unknown 的具体原因、排队时间和总耗时必须原样进入跟踪状态。
        let mut codec = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        codec.last_launch_at = Some(base);
        codec.last_launch_bytes = 8_000;
        with_detailed_outcome(
            &mut codec,
            Decision::Unknown,
            false,
            150,
            640,
            Some(overlap::reasons::CODEC_MISMATCH),
        );
        observe(&mut codec, base + Duration::from_millis(1_200));
        assert_eq!(codec.phase_code(), "unverified");
        assert_eq!(codec.degrade_reason(), Some("codec_mismatch"));
        assert_eq!(codec.last_inspect_queue_ms(), Some(150));
        assert_eq!(codec.last_inspect_ms(), Some(640));

        // 未知结果与错误 Cut 都明确落到脱敏降级原因，不降低原有保全语义。
        let mut unknown = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        unknown.last_launch_at = Some(base);
        unknown.last_launch_bytes = 8_000;
        with_outcome(&mut unknown, Decision::Unknown, false);
        observe(&mut unknown, base + Duration::from_millis(1_200));
        assert_eq!(unknown.phase_code(), "unverified");
        assert_eq!(unknown.degrade_reason(), Some("unknown"));

        let mut bad_cut = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        bad_cut.last_launch_at = Some(base);
        bad_cut.last_launch_bytes = 8_000;
        with_outcome(&mut bad_cut, Decision::Partial(cut(9, 3, 1_000)), false);
        observe(&mut bad_cut, base + Duration::from_millis(1_200));
        assert_eq!(bad_cut.phase_code(), "unverified");
        assert_eq!(bad_cut.degrade_reason(), Some("cut_mismatch"));

        // 迟到/旧进程的结果不会覆盖当前进程的降级原因与用时。
        let mut fresh = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        fresh.last_launch_at = Some(base);
        fresh.last_launch_bytes = 8_000;
        with_outcome(&mut fresh, Decision::Fresh, false);
        observe(&mut fresh, base + Duration::from_millis(1_200));
        assert_eq!(fresh.degrade_reason(), None);
        fresh.force_fallback();
        assert_eq!(fresh.phase_code(), "fresh");
        assert_eq!(fresh.degrade_reason(), None);

        let mut stale = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        stale.degrade_reason = None;
        *stale.result.lock().unwrap() = Some(InspectOutcome {
            id: stale.id + 1,
            closed: false,
            decision: Decision::Unknown,
            queue_ms: 4_000,
            elapsed_ms: 9_999,
            unknown_reason: Some(overlap::reasons::TOOL_FAILED),
        });
        stale.drain_result();
        assert_eq!(stale.degrade_reason(), None);
        assert_eq!(stale.last_inspect_queue_ms(), None);
        assert_eq!(stale.last_inspect_ms(), None);
    }

    #[test]
    fn partial_overlap_only_counts_new_duration() {
        let overlap = cut(3, 4, 4_000);
        assert_eq!(effective_new_ms(Some(&overlap), 10_000), 6_000);
        assert_eq!(effective_new_ms(Some(&overlap), 4_000), 0);
        assert_eq!(effective_new_ms(Some(&overlap), 1_000), 0);
        assert_eq!(effective_new_ms(None, 10_000), 10_000);
        assert_eq!(effective_new_ms(Some(&overlap), -5), 0);
    }

    #[test]
    fn deadline_accepts_299_rejects_300_and_301_even_when_judged_later() {
        let base = Instant::now();
        let anchor_wall = 1_000_000_i64;
        let deadline = anchor_wall + 300_000;
        let mk = |wall_ms: i64| ProgressSample {
            elapsed_ms: 1,
            wall_ms,
            mono: base + Duration::from_millis((wall_ms - anchor_wall) as u64),
        };
        assert!(sample_before_deadline(
            mk(anchor_wall + 299_000),
            base,
            anchor_wall,
            deadline
        ));
        assert!(!sample_before_deadline(
            mk(anchor_wall + 300_000),
            base,
            anchor_wall,
            deadline
        ));
        assert!(!sample_before_deadline(
            mk(anchor_wall + 301_000),
            base,
            anchor_wall,
            deadline
        ));
        // 墙钟回拨：单调用单调时钟仍按真实经过时间判定。
        let rolled_back = ProgressSample {
            elapsed_ms: 1,
            wall_ms: anchor_wall + 299_000,
            mono: base + Duration::from_millis(301_000),
        };
        assert!(!sample_before_deadline(
            rolled_back,
            base,
            anchor_wall,
            deadline
        ));
    }

    #[test]
    fn partial_ignores_duplicate_prefix_for_first_new_time() {
        let base = Instant::now();
        let anchor_wall = 1_000_000_i64;
        let deadline = anchor_wall + 300_000;
        let overlap = cut(1, 2, 3_000);
        let duplicate_only = ProgressSample {
            elapsed_ms: 2_500,
            wall_ms: anchor_wall + 299_000,
            mono: base + Duration::from_millis(299_000),
        };
        assert!(first_new_sample(Some(&overlap), &[duplicate_only], None, false).is_none());

        let new_at_299 = ProgressSample {
            elapsed_ms: 3_500,
            wall_ms: anchor_wall + 299_000,
            mono: base + Duration::from_millis(299_000),
        };
        let found = first_new_sample(Some(&overlap), &[duplicate_only, new_at_299], None, false)
            .expect("越过重叠区应找到首次新增");
        assert!(sample_before_deadline(found, base, anchor_wall, deadline));

        let new_at_301 = ProgressSample {
            elapsed_ms: 3_500,
            wall_ms: anchor_wall + 301_000,
            mono: base + Duration::from_millis(301_000),
        };
        let found = first_new_sample(Some(&overlap), &[duplicate_only, new_at_301], None, false)
            .expect("迟到的首次新增仍可定位");
        assert!(!sample_before_deadline(found, base, anchor_wall, deadline));

        // 退回旧判定（工具不可用）沿用进程首次进度采样。
        let first = ProgressSample {
            elapsed_ms: 1_000,
            wall_ms: anchor_wall + 299_000,
            mono: base + Duration::from_millis(299_000),
        };
        let fallback = first_new_sample(Some(&overlap), &[duplicate_only], Some(first), true)
            .expect("fallback 必须保留旧判定");
        assert!(sample_before_deadline(
            fallback,
            base,
            anchor_wall,
            deadline
        ));
    }

    #[tokio::test]
    async fn tracker_fresh_only_accepts_after_real_result_and_records_nothing_else() {
        let base = Instant::now();
        let wall = 5_000_000_i64;
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        let snap = snapshot(2_000, Some(base), wall, wall + 2_000);

        // 未收到结果前：比对尚未返回，不能算新增，也不能先登记分片。
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = u64::MAX;
        tracker.observe(
            snap,
            4_096,
            0,
            3,
            false,
            base + Duration::from_millis(2_000),
            wall + 2_000,
        );
        assert_eq!(tracker.phase_code(), "pending");
        assert!(tracker.acceptance(2_000).is_none());
        assert!(tracker.take_skipped_parts(3).is_empty());

        with_outcome(&mut tracker, Decision::Fresh, false);
        tracker.observe(
            snap,
            4_096,
            0,
            3,
            false,
            base + Duration::from_millis(2_001),
            wall + 2_001,
        );
        let acc = tracker.acceptance(2_000).expect("Fresh 应接受有效新增");
        assert_eq!(acc.effective_local_ms, 2_000);
        assert_eq!(acc.cut, None);
        assert_eq!(tracker.phase_code(), "fresh");
        assert_eq!(acc.sample.wall_ms, wall);
        assert_eq!(tracker.effective_new_ms(2_000), 2_000);
        assert!(tracker.take_cut().is_none());
    }

    #[tokio::test]
    async fn tracker_partial_waits_for_progress_past_overlap_and_returns_cut_once() {
        let base = Instant::now();
        let wall = 7_000_000_i64;
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        // 重叠 3 秒，首次比对结果在进度 2 秒（只有重放）时到达：绝不能提前接受。
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = u64::MAX;
        tracker.observe(
            snapshot(2_000, Some(base), wall, wall + 2_000),
            1_000,
            0,
            3,
            false,
            base + Duration::from_millis(2_000),
            wall + 2_000,
        );
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = 1_000;
        with_outcome(&mut tracker, Decision::Partial(cut(2, 3, 3_000)), false);
        tracker.observe(
            snapshot(2_000, Some(base), wall, wall + 2_000),
            1_000,
            0,
            3,
            false,
            base + Duration::from_millis(2_100),
            wall + 2_100,
        );
        assert!(tracker.acceptance(2_000).is_none());
        assert_eq!(tracker.effective_new_ms(2_000), 0);

        // 进度越过重叠区：只把超出部分算作有效新增，并登记一次 Cut。
        tracker.observe(
            snapshot(10_000, Some(base), wall, wall + 10_000),
            9_000,
            0,
            3,
            false,
            base + Duration::from_millis(10_000),
            wall + 10_000,
        );
        let acc = tracker.acceptance(10_000).expect("越过重叠区后应接受");
        assert_eq!(acc.effective_local_ms, 7_000);
        assert_eq!(acc.cut, Some(cut(2, 3, 3_000)));
        assert_eq!(tracker.take_cut(), Some(cut(2, 3, 3_000)));
        assert_eq!(tracker.take_cut(), None);
        assert_eq!(tracker.effective_new_ms(10_000), 7_000);
    }

    #[tokio::test]
    async fn tracker_duplicate_while_running_waits_then_skips_only_single_confirmed_part() {
        let base = Instant::now();
        let wall = 9_000_000_i64;
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = 8_000;
        with_outcome(&mut tracker, Decision::Duplicate, false);
        tracker.observe(
            snapshot(6_000, Some(base), wall, wall + 6_000),
            8_000,
            0,
            3,
            false,
            base + Duration::from_millis(6_000),
            wall + 6_000,
        );
        assert_eq!(tracker.phase_code(), "duplicate_seen");
        assert!(tracker.acceptance(6_000).is_none());
        assert!(tracker.take_skipped_parts(3).is_empty());

        // 退出：闭合比对确认唯一新分片整段重复，登记 3 为跳过分片，只登记一次。
        with_outcome(&mut tracker, Decision::Duplicate, true);
        tracker.observe(
            snapshot(6_000, Some(base), wall, wall + 6_000),
            9_000,
            0,
            3,
            true,
            base + Duration::from_millis(6_100),
            wall + 6_100,
        );
        assert_eq!(tracker.phase_code(), "duplicate_only");
        assert!(tracker.acceptance(6_000).is_none());
        assert_eq!(tracker.take_skipped_parts(3), vec![3]);
        assert!(tracker.take_skipped_parts(3).is_empty());
    }

    #[tokio::test]
    async fn duplicate_with_later_part_or_huge_span_is_not_skipped() {
        let base = Instant::now();
        let wall = 9_100_000_i64;
        for last_part in [4u32, u32::MAX] {
            let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1, 2], 3);
            tracker.last_launch_at = Some(base);
            tracker.last_launch_bytes = 8_000;
            with_outcome(&mut tracker, Decision::Duplicate, true);
            tracker.observe(
                snapshot(6_000, Some(base), wall, wall + 6_000),
                9_000,
                0,
                last_part,
                true,
                base + Duration::from_millis(6_100),
                wall + 6_100,
            );
            // 首片匹配不能覆盖同进程后续分片：保全退回旧判定，不丢后续内容也不分配大数组。
            assert_eq!(tracker.phase_code(), "unverified");
            assert!(tracker.take_skipped_parts(last_part).is_empty());
            assert_eq!(
                tracker.acceptance(6_000).unwrap().sample.wall_ms,
                wall,
                "fallback 使用事件采样的首次进度"
            );
        }
    }

    #[tokio::test]
    async fn partial_uses_progress_event_sample_not_poll_estimate() {
        let base = Instant::now();
        let anchor_wall = 3_000_000_i64;
        let deadline = anchor_wall + 300_000;
        let before_overlap = ProgressSample {
            elapsed_ms: 2_500,
            wall_ms: anchor_wall + 298_000,
            mono: base + Duration::from_millis(298_000),
        };
        // 事件发生的单调时钟故意与墙钟差不对应：必须原样保存，不能靠墙钟差推算。
        let crossing = ProgressSample {
            elapsed_ms: 3_500,
            wall_ms: anchor_wall + 299_000,
            mono: base + Duration::from_millis(260_000),
        };
        let progress = Progress::from_samples(vec![before_overlap, crossing]);
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0], 1);
        tracker.attach_progress(progress.clone());
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = 1_000;
        with_outcome(&mut tracker, Decision::Partial(cut(0, 1, 3_000)), false);
        // 结果在 301 秒才被轮询吸收；首次越过重叠区的采样仍是 299 秒事件当刻。
        tracker.observe(
            progress.snapshot(),
            3_001,
            1_000,
            1,
            false,
            base + Duration::from_millis(301_000),
            anchor_wall + 301_000,
        );
        let acc = tracker.acceptance(3_500).expect("越过重叠区");
        assert_eq!(acc.sample, crossing);
        assert_eq!(acc.effective_local_ms, 500);
        assert!(sample_before_deadline(
            acc.sample,
            base,
            anchor_wall,
            deadline
        ));
    }

    #[tokio::test]
    async fn tracker_closed_pending_or_unknown_or_bad_cut_falls_back_to_existing() {
        let base = Instant::now();
        let wall = 11_000_000_i64;
        for decision in [Decision::Pending, Decision::Unknown] {
            let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1], 2);
            with_outcome(&mut tracker, decision, true);
            tracker.observe(
                snapshot(1_500, Some(base), wall, wall + 1_500),
                4_000,
                0,
                2,
                true,
                base + Duration::from_millis(1_500),
                wall + 1_500,
            );
            let acc = tracker
                .acceptance(1_500)
                .expect("不确定时退回旧判定保全媒体");
            assert_eq!(tracker.phase_code(), "unverified");
            assert_eq!(acc.effective_local_ms, 1_500);
            assert_eq!(acc.sample.wall_ms, wall);
            assert!(tracker.take_skipped_parts(2).is_empty());
        }

        // Cut 指向未知旧片/错误新片号：不能裁剪。
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0, 1], 2);
        with_outcome(&mut tracker, Decision::Partial(cut(9, 2, 1_000)), false);
        tracker.observe(
            snapshot(3_000, Some(base), wall, wall + 3_000),
            4_000,
            0,
            2,
            false,
            base + Duration::from_millis(3_000),
            wall + 3_000,
        );
        assert!(tracker.take_cut().is_none());
        assert_eq!(tracker.phase_code(), "unverified");
        assert_eq!(tracker.acceptance(3_000).unwrap().effective_local_ms, 3_000);
    }

    #[tokio::test]
    async fn delayed_partial_uses_sample_before_deadline_not_result_time() {
        let base = Instant::now();
        let anchor_wall = 2_000_000_i64;
        let deadline = anchor_wall + 300_000;
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0], 1);

        // 299 秒采样时进度已越过重叠区，但比对结果尚未返回（进度未前进、字节不涨不触发比对）。
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = 1_000;
        tracker.observe(
            snapshot(
                4_000,
                Some(base),
                anchor_wall + 290_000,
                anchor_wall + 299_000,
            ),
            1_000,
            1_000,
            1,
            false,
            base + Duration::from_millis(299_100),
            anchor_wall + 299_100,
        );
        assert!(tracker.acceptance(4_000).is_none());

        // 301 秒结果才到：首次新增采样应仍是 299 秒那次，允许按时恢复。
        with_outcome(&mut tracker, Decision::Partial(cut(0, 1, 2_000)), false);
        tracker.observe(
            snapshot(
                5_000,
                Some(base),
                anchor_wall + 290_000,
                anchor_wall + 301_000,
            ),
            2_000,
            1_000,
            1,
            false,
            base + Duration::from_millis(301_100),
            anchor_wall + 301_100,
        );
        let acc = tracker.acceptance(5_000).expect("延迟结果仍可确认新增");
        assert!(
            sample_before_deadline(acc.sample, base, anchor_wall, deadline),
            "299 秒已写入新内容，301 秒完成比对仍应接受"
        );
        assert_eq!(acc.effective_local_ms, 3_000);
    }

    #[tokio::test]
    async fn deadline_defers_only_while_inspection_can_still_prove_new() {
        let base = Instant::now();
        let wall = 5_000_000_i64;
        let mut tracker = Tracker::new(PathBuf::from("/tmp/live.flv"), vec![0], 1);
        assert!(!tracker.can_defer_deadline());
        // 模拟此前已发起过一轮比对：字节未再增长。
        tracker.last_launch_at = Some(base);
        tracker.last_launch_bytes = 1_000;
        with_outcome(&mut tracker, Decision::Duplicate, false);
        tracker.observe(
            snapshot(2_000, Some(base), wall, wall + 2_000),
            1_000,
            0,
            1,
            false,
            base + Duration::from_millis(2_000),
            wall + 2_000,
        );
        assert_eq!(tracker.phase_code(), "duplicate_seen");
        assert!(
            !tracker.can_defer_deadline(),
            "已确认只有旧内容且没有新字节时，到期必须收尾而不是空等"
        );
    }
}
