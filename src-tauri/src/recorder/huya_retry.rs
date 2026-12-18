//! 虎牙断流重试与选线的短期状态（docs/266 §5.1–§5.2）。
//!
//! 本模块只保存纯状态与时间判定，不读文件、不访问网络，也不改其他平台的策略：
//! - 线路临时降权按「会话 + 出口」隔离，稳定写入或换出口后解除，不称永久故障；
//! - 真实时间内跨时段多次确认新增长满 60 秒才算稳定，重复字节/进程存活不算；
//! - 每场滚动 10 分钟最多 12 次普通进程重建，稳定后也不清空滚动记录；
//! - 普通重建延迟按连续失败次数 3/6/12 秒递增，等待试连与升级不调用。

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// 普通重建基础等待：连续第 1 次异常结束后的 3 秒。
pub(crate) const RESTART_DELAY_BASE_MS: i64 = 3_000;
/// 普通重建最长等待：连续第 3 次及以后封顶 12 秒。
pub(crate) const RESTART_DELAY_MAX_MS: i64 = 12_000;
/// 单次连接真实时间内持续写入新内容满 60 秒（毫秒）。
pub(crate) const STABLE_NEW_MS: i64 = 60_000;
/// 稳定写入至少需要跨多个时段的 3 次不同增长观测，首尾两次不足以判定稳定。
pub(crate) const STABLE_MIN_GROWTHS: u32 = 3;
/// 每房每场滚动窗口：10 分钟（毫秒）。
pub(crate) const ROLLING_WINDOW_MS: i64 = 10 * 60 * 1000;
/// 滚动窗口内最多发起的普通进程重建次数。
pub(crate) const ROLLING_MAX_RESTARTS: usize = 12;
/// 线路临时降权的存活时间；稳定写入会提前解除。
pub(crate) const LINE_DEMOTE_MS: i64 = 120_000;
/// 手选线路连续秒退/纯重复达到该次数才临时降低优先级。
pub(crate) const MANUAL_QUICK_DEMOTE_STREAK: u32 = 2;

/// 一次虎牙意外结束的分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitKind {
    /// 正常退出且已有真实新内容，不是秒退/重复。
    CleanEof,
    /// 正常退出但运行不足 EARLY_EXIT 秒。
    Early,
    /// 非零退出。
    Nonzero,
    /// 新段整段只有旧内容（纯重复）。
    Duplicate,
}

impl ExitKind {
    /// 按退出码、运行时长与纯重复结论归类；纯重复与秒退优先。
    pub(crate) fn classify(success: bool, early: bool, duplicate_only: bool) -> Self {
        if duplicate_only {
            Self::Duplicate
        } else if early {
            Self::Early
        } else if !success {
            Self::Nonzero
        } else {
            Self::CleanEof
        }
    }

    /// 秒退或纯重复：手选线路只有连续出现这类结束才会降权。
    pub(crate) fn is_quick(self) -> bool {
        matches!(self, Self::Early | Self::Duplicate)
    }
}

/// 普通重建延迟：连续 1 次 3 秒、2 次 6 秒、3 次及以上 12 秒。
pub(crate) fn restart_delay_ms(consecutive_failures: u32) -> i64 {
    match consecutive_failures {
        0 | 1 => RESTART_DELAY_BASE_MS,
        2 => 2 * RESTART_DELAY_BASE_MS,
        _ => RESTART_DELAY_MAX_MS,
    }
}

/// 同一条连接内的稳定写入判定：必须有跨时段的多次真实新增（至少 3 个不同
/// 单调时刻），且真实跨度满 60 秒；首尾两次观测或同一时刻重复调用都不算。
#[derive(Clone, Debug, Default)]
pub(crate) struct StabilityTracker {
    first_new_ms: Option<i64>,
    last_new_ms: i64,
    growths: u32,
    stable: bool,
}

impl StabilityTracker {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// 记录一次「已确认有真实新增、进度推进且文件增长」的观测。
    /// 同一连接只在首次达到门槛时返回 true；仅存活、单次大块写入、固定旧进度或重复观测都不会触发。
    pub(crate) fn note_new_growth(&mut self, now_ms: i64) -> bool {
        if self.stable {
            return false;
        }
        let Some(first) = self.first_new_ms else {
            self.first_new_ms = Some(now_ms);
            self.last_new_ms = now_ms;
            self.growths = 1;
            return false;
        };
        if now_ms <= self.last_new_ms {
            // 时钟回退、同一时刻重复观测不算新的增长时段。
            return false;
        }
        self.last_new_ms = now_ms;
        self.growths = self.growths.saturating_add(1);
        if self.growths >= STABLE_MIN_GROWTHS && now_ms.saturating_sub(first) >= STABLE_NEW_MS {
            self.stable = true;
            return true;
        }
        false
    }
}

#[derive(Clone, Debug)]
struct LineEntry {
    quick_streak: u32,
    last_exit_ms: i64,
    demoted_until_ms: i64,
}

/// 按出口隔离的线路短期降权表；只影响选线优先级，不阻止唯一合规线路复用。
#[derive(Clone, Debug)]
pub(crate) struct LineHealth {
    egress: u64,
    entries: HashMap<String, LineEntry>,
}

impl LineHealth {
    pub(crate) fn new(egress: u64) -> Self {
        Self {
            egress,
            entries: HashMap::new(),
        }
    }

    pub(crate) fn egress(&self) -> u64 {
        self.egress
    }

    /// 出口变化时丢弃旧判断；同一出口保持不变。
    pub(crate) fn switch_egress(&mut self, egress: u64) {
        if self.egress != egress {
            self.egress = egress;
            self.entries.clear();
        }
    }

    /// 记录刚异常结束的线路：自动模式立即短期降权；手选只在连续秒退/纯重复后降权。
    pub(crate) fn note_exit(
        &mut self,
        egress: u64,
        line: &str,
        kind: ExitKind,
        manual: bool,
        now_ms: i64,
    ) {
        self.switch_egress(egress);
        let entry = self.entries.entry(line.to_string()).or_insert(LineEntry {
            quick_streak: 0,
            last_exit_ms: now_ms,
            demoted_until_ms: i64::MIN,
        });
        // 太久以前或时钟倒退的失败不延续「连续」计数。
        if now_ms < entry.last_exit_ms || now_ms.saturating_sub(entry.last_exit_ms) > LINE_DEMOTE_MS
        {
            entry.quick_streak = 0;
        }
        entry.last_exit_ms = now_ms;
        if kind.is_quick() {
            entry.quick_streak = entry.quick_streak.saturating_add(1);
        } else {
            entry.quick_streak = 0;
        }
        let demote = if manual {
            kind.is_quick() && entry.quick_streak >= MANUAL_QUICK_DEMOTE_STREAK
        } else {
            // 自动模式下任何异常结束都只是短期降低该线路优先级，等待稳定写入解除。
            true
        };
        if demote {
            entry.demoted_until_ms = now_ms.saturating_add(LINE_DEMOTE_MS);
        }
    }

    /// 指定出口下当前仍处短期降权的线路；出口不同直接返回空。
    pub(crate) fn demoted_names(&self, egress: u64, now_ms: i64) -> Vec<String> {
        if self.egress != egress {
            return Vec::new();
        }
        let mut names: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.demoted_until_ms > now_ms)
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    #[cfg(test)]
    pub(crate) fn is_demoted(&self, egress: u64, line: &str, now_ms: i64) -> bool {
        self.egress == egress
            && self
                .entries
                .get(line)
                .is_some_and(|entry| entry.demoted_until_ms > now_ms)
    }

    /// 稳定写入后解除全部临时降权，恢复用户手选/自动偏好。
    pub(crate) fn clear_temporary(&mut self) {
        self.entries.clear();
    }
}

/// 启动时间统一到 Unix 秒；未知/非正值按 None 处理，避免单位不同造成误判换场。
fn known_live_start(live_started_at: Option<i64>) -> Option<i64> {
    let value = live_started_at?;
    if value <= 0 {
        return None;
    }
    Some(if value >= 100_000_000_000 {
        value / 1000
    } else {
        value
    })
}

#[derive(Clone, Debug)]
struct RollingEntry {
    live_started_at: Option<i64>,
    events_ms: VecDeque<i64>,
}

/// Recorder 级虎牙普通重建滚动记录，按 room_id 记忆并按同场开播时间区分预算；
/// 跨 Active 重建（监控新任务、同场另存等）保持上限，换场获得新预算，未知开播
/// 时间保守沿用同房记录。仅内存状态，不写库也不记录房号到日志之外的位置。
#[derive(Clone, Debug, Default)]
pub(crate) struct RollingRestarts {
    rooms: HashMap<String, RollingEntry>,
}

impl RollingRestarts {
    fn prune_events(events: &mut VecDeque<i64>, now_ms: i64) {
        while let Some(&oldest) = events.front() {
            // 正好满 10 分钟的旧记录不再占用名额；时钟倒退时保留保守判断。
            if now_ms >= oldest && now_ms.saturating_sub(oldest) >= ROLLING_WINDOW_MS {
                events.pop_front();
            } else {
                break;
            }
        }
    }

    fn entry_mut(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) -> &mut RollingEntry {
        let live = known_live_start(live_started_at);
        let entry = self
            .rooms
            .entry(room_id.to_string())
            .or_insert_with(|| RollingEntry {
                live_started_at: live,
                events_ms: VecDeque::new(),
            });
        Self::prune_events(&mut entry.events_ms, now_ms);
        match (entry.live_started_at, live) {
            // 已知换场：丢弃上一场剩余记录，新场从零开始。
            (Some(old), Some(new)) if old != new => {
                entry.live_started_at = Some(new);
                entry.events_ms.clear();
            }
            // 旧记录未知开播时间：保守沿用同房已有次数，再记住这次已知场次。
            (None, Some(new)) => entry.live_started_at = Some(new),
            // 本次未知开播时间：保守沿用该房原记录与场次标记。
            _ => {}
        }
        entry
    }

    /// 滚动 10 分钟内是否还允许发起普通进程重建（会先清理过期记录）。
    pub(crate) fn can_restart(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) -> bool {
        let entry = self.entry_mut(room_id, live_started_at, now_ms);
        entry.events_ms.len() < ROLLING_MAX_RESTARTS
    }

    /// 记录一次普通进程重建；只由普通续录发起处调用，等待试连与升级不调用。
    #[cfg(test)]
    pub(crate) fn record_restart(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) {
        let entry = self.entry_mut(room_id, live_started_at, now_ms);
        entry.events_ms.push_back(now_ms);
    }

    /// 原子检查并占用一次滚动名额，避免并发发起超过上限。
    pub(crate) fn try_record_restart(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) -> bool {
        let entry = self.entry_mut(room_id, live_started_at, now_ms);
        if entry.events_ms.len() >= ROLLING_MAX_RESTARTS {
            return false;
        }
        entry.events_ms.push_back(now_ms);
        true
    }

    /// 当前场次窗口内已发起的普通重建次数；稳定写入不清空，仅换场/过期/清理移除。
    #[cfg(test)]
    pub(crate) fn rolling_restarts(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) -> usize {
        let entry = self.entry_mut(room_id, live_started_at, now_ms);
        entry.events_ms.len()
    }

    /// 清理所有房间中已滑出 10 分钟窗口的记录（录制清理/回收时调用）。
    pub(crate) fn prune_expired(&mut self, now_ms: i64) {
        self.rooms.retain(|_, entry| {
            Self::prune_events(&mut entry.events_ms, now_ms);
            !entry.events_ms.is_empty()
        });
    }

    /// 房间移除或录制状态清理时丢弃该房滚动记录。
    pub(crate) fn clear_room(&mut self, room_id: &str) {
        self.rooms.remove(room_id);
    }
}

/// 一个虎牙录制会话（与 Active 同生命周期）的重试状态。
#[derive(Clone, Debug)]
pub(crate) struct SessionRetry {
    lines: LineHealth,
    stability: StabilityTracker,
    consecutive_failures: u32,
}

impl SessionRetry {
    pub(crate) fn new(egress: u64) -> Self {
        Self {
            lines: LineHealth::new(egress),
            stability: StabilityTracker::default(),
            consecutive_failures: 0,
        }
    }

    pub(crate) fn lines(&self) -> &LineHealth {
        &self.lines
    }

    #[cfg(test)]
    pub(crate) fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// 记录一次虎牙异常结束，返回下一次普通重建的等待时长。
    pub(crate) fn note_exit(
        &mut self,
        line: &str,
        kind: ExitKind,
        manual: bool,
        now_ms: i64,
    ) -> Duration {
        let egress = self.lines.egress();
        self.lines.note_exit(egress, line, kind, manual, now_ms);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.restart_delay()
    }

    /// 当前连续失败对应的普通重建延迟。
    pub(crate) fn restart_delay(&self) -> Duration {
        Duration::from_millis(restart_delay_ms(self.consecutive_failures).max(0) as u64)
    }

    /// 新子进程接管：重置本条连接的稳定判定；出口变化时清理旧线路判断。
    /// 普通续录、等待试连、升级都调用，但不触碰 restarts/eof/滚动记录/连续失败。
    pub(crate) fn begin_connection(&mut self, egress: u64) {
        self.lines.switch_egress(egress);
        self.stability.reset();
    }

    /// 记录一次已确认的真实新增增长；满 60 秒且跨多个时段增长时返回 true（每连接一次），
    /// 同时清零连续失败并解除线路临时降权。调用方据此同时重置 restarts 与 eof_retries。
    pub(crate) fn note_new_growth(&mut self, now_ms: i64, _line: &str) -> bool {
        if !self.stability.note_new_growth(now_ms) {
            return false;
        }
        self.consecutive_failures = 0;
        self.lines.clear_temporary();
        true
    }

    /// 指定出口下当前被临时降权的线路（出口不同返回空）。
    #[cfg(test)]
    pub(crate) fn demoted_names(&self, egress: u64, now_ms: i64) -> Vec<String> {
        self.lines.demoted_names(egress, now_ms)
    }

    #[cfg(test)]
    pub(crate) fn line_demoted(&self, egress: u64, line: &str, now_ms: i64) -> bool {
        self.lines.is_demoted(egress, line, now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_grows_three_six_twelve_and_caps() {
        assert_eq!(restart_delay_ms(0), 3_000);
        assert_eq!(restart_delay_ms(1), 3_000);
        assert_eq!(restart_delay_ms(2), 6_000);
        assert_eq!(restart_delay_ms(3), 12_000);
        assert_eq!(restart_delay_ms(4), 12_000);
        assert_eq!(restart_delay_ms(99), 12_000);
    }

    #[test]
    fn stability_needs_distinct_growths_across_real_sixty_seconds() {
        // 只有首尾两次，即使跨满 60 秒也不够。
        let mut two = StabilityTracker::default();
        assert!(!two.note_new_growth(0));
        assert!(!two.note_new_growth(60_000));
        // 同一时刻重复观测不增加增长时段。
        let mut duplicate = StabilityTracker::default();
        assert!(!duplicate.note_new_growth(0));
        assert!(!duplicate.note_new_growth(0));
        assert!(!duplicate.note_new_growth(60_000));
        assert!(!duplicate.note_new_growth(60_000));
        // 跨多个时段的三次不同观测且跨度满 60 秒才稳定。
        let mut boundary = StabilityTracker::default();
        assert!(!boundary.note_new_growth(0));
        assert!(!boundary.note_new_growth(30_000));
        assert!(!boundary.note_new_growth(59_999));
        assert!(boundary.note_new_growth(60_000));
        // 同一连接只结算一次。
        assert!(!boundary.note_new_growth(120_000));
        // 时钟倒退不提前触发，也不累积虚假时段。
        let mut rollback = StabilityTracker::default();
        assert!(!rollback.note_new_growth(10_000));
        assert!(!rollback.note_new_growth(9_000));
        assert!(!rollback.note_new_growth(60_000));
        assert!(rollback.note_new_growth(70_001));
    }

    #[test]
    fn two_growths_never_trigger_stability_before_third_distinct_observation() {
        let mut retry = SessionRetry::new(7);
        retry.note_exit("线路A", ExitKind::Early, false, 0);
        // 两次确认增长跨 60 秒只是首尾两次，还不算稳定。
        assert!(!retry.note_new_growth(0, "线路A"));
        assert!(!retry.note_new_growth(60_001, "线路A"));
        assert_eq!(retry.consecutive_failures(), 1);
        // 第三次不同时段增长才稳定并清零连续失败。
        assert!(retry.note_new_growth(60_002, "线路A"));
        assert_eq!(retry.consecutive_failures(), 0);
    }

    #[test]
    fn stable_new_content_clears_failures_and_line_penalty_but_not_rolling() {
        let mut retry = SessionRetry::new(1);
        let mut rolling = RollingRestarts::default();
        for step in 0..3 {
            retry.note_exit("线路A", ExitKind::Early, false, step * 1_000);
            rolling.record_restart("r1", Some(100), step * 1_000);
        }
        assert!(retry.line_demoted(1, "线路A", 2_000));
        assert_eq!(retry.consecutive_failures(), 3);
        assert_eq!(rolling.rolling_restarts("r1", Some(100), 2_000), 3);

        assert!(!retry.note_new_growth(10_000, "线路B"));
        assert!(!retry.note_new_growth(40_000, "线路B"));
        assert!(retry.note_new_growth(70_000, "线路B"));
        assert_eq!(retry.consecutive_failures(), 0);
        assert!(!retry.line_demoted(1, "线路A", 70_000));
        assert_eq!(retry.restart_delay(), Duration::from_secs(3));
        // 滚动记录不被稳定写入清空。
        assert_eq!(rolling.rolling_restarts("r1", Some(100), 70_000), 3);
    }

    #[test]
    fn rolling_window_is_keyed_by_room_and_live_start() {
        let mut rolling = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            let now = i as i64 * 1_000;
            assert!(rolling.can_restart("r1", Some(100), now));
            rolling.record_restart("r1", Some(100), now);
        }
        assert_eq!(rolling.rolling_restarts("r1", Some(100), 11_000), 12);
        assert!(!rolling.can_restart("r1", Some(100), 11_001));
        assert!(!rolling.try_record_restart("r1", Some(100), 11_001));
        // 同一场即使换 Active / 同房未知开播时间也保守沿用旧预算。
        assert!(!rolling.can_restart("r1", None, 11_002));
        assert_eq!(rolling.rolling_restarts("r1", None, 11_002), 12);
        // 其他房间不共享预算。
        assert!(rolling.can_restart("r2", Some(100), 11_002));
        // 换场获得新预算。
        assert_eq!(rolling.rolling_restarts("r1", Some(200), 11_003), 0);
        assert!(rolling.can_restart("r1", Some(200), 11_003));
        let _ = rolling.try_record_restart("r1", Some(200), 11_003);
        // 同场开播时间统一到秒，毫秒表示仍视为同一场。
        assert_eq!(
            rolling.rolling_restarts("r1", Some(1_700_000_000), 11_004),
            0
        );
        let _ = rolling.try_record_restart("r1", Some(1_700_000_000), 11_004);
        assert_eq!(
            rolling.rolling_restarts("r1", Some(1_700_000_000_000), 11_005),
            1
        );
        // 重演时间边界仍释放旧记录。
        let mut boundary = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            boundary.record_restart("r1", Some(100), i as i64 * 1_000);
        }
        assert!(!boundary.can_restart("r1", Some(100), 599_999));
        assert!(boundary.can_restart("r1", Some(100), 600_000));
        boundary.record_restart("r1", Some(100), 600_000);
        assert!(!boundary.can_restart("r1", Some(100), 600_001));
        assert!(boundary.can_restart("r1", Some(100), 601_000));
        // 未知开播时间起步的旧记录，遇到已知同场也沿用；之后换场才重置。
        let mut unknown = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            unknown.record_restart("r1", None, i as i64);
        }
        assert!(!unknown.can_restart("r1", Some(300), 20));
        assert_eq!(unknown.rolling_restarts("r1", Some(300), 20), 12);
        assert_eq!(unknown.rolling_restarts("r1", Some(400), 21), 0);
        // 录制清理移除过期记录与指定房间。
        let mut cleanup = RollingRestarts::default();
        cleanup.record_restart("r1", Some(100), 0);
        cleanup.record_restart("r2", Some(100), 1);
        cleanup.prune_expired(ROLLING_WINDOW_MS + 1);
        assert!(cleanup.rooms.is_empty());
        cleanup.record_restart("r1", Some(100), 700_000);
        cleanup.record_restart("r2", Some(100), 700_000);
        cleanup.clear_room("r1");
        assert_eq!(cleanup.rolling_restarts("r1", Some(100), 700_001), 0);
        assert_eq!(cleanup.rolling_restarts("r2", Some(100), 700_001), 1);
    }

    #[test]
    fn auto_line_is_short_term_demoted_and_restored_by_stability_or_egress() {
        let mut retry = SessionRetry::new(9);
        retry.note_exit("线路A", ExitKind::CleanEof, false, 1_000);
        assert!(retry.line_demoted(9, "线路A", 1_001));
        assert_eq!(retry.demoted_names(9, 1_001), vec!["线路A".to_string()]);
        // 出口改变后旧判断全部丢弃。
        assert!(retry.demoted_names(10, 1_001).is_empty());
        assert!(!retry.line_demoted(10, "线路A", 1_001));
        retry.begin_connection(10);
        assert!(!retry.line_demoted(10, "线路A", 1_001));
        assert!(!retry.line_demoted(9, "线路A", 1_001));
        // 短期降权会到期，不是永久故障。
        retry.note_exit("线路B", ExitKind::Early, false, 2_000);
        assert!(retry.line_demoted(10, "线路B", 2_000 + LINE_DEMOTE_MS - 1));
        assert!(!retry.line_demoted(10, "线路B", 2_000 + LINE_DEMOTE_MS));
        // 稳定写入恢复偏好。
        retry.note_exit("线路B", ExitKind::Duplicate, false, 3_000);
        assert!(!retry.note_new_growth(3_100, "线路C"));
        assert!(!retry.note_new_growth(33_100, "线路C"));
        assert!(retry.note_new_growth(63_100, "线路C"));
        assert!(!retry.line_demoted(10, "线路B", 63_100));
    }

    #[test]
    fn manual_line_demotes_only_after_consecutive_quick_or_duplicate_exits() {
        let mut retry = SessionRetry::new(4);
        // 第一次秒退不降权，手选仍保持优先。
        retry.note_exit("手选A", ExitKind::Early, true, 1_000);
        assert!(!retry.line_demoted(4, "手选A", 1_001));
        // 第二次连续纯重复才降权。
        retry.note_exit("手选A", ExitKind::Duplicate, true, 2_000);
        assert!(retry.line_demoted(4, "手选A", 2_001));
        // 正常 EOF 不延续连续秒退计数，也不额外降权。
        retry.note_exit("手选B", ExitKind::Early, true, 3_000);
        retry.note_exit("手选B", ExitKind::CleanEof, true, 4_000);
        retry.note_exit("手选B", ExitKind::Early, true, 5_000);
        assert!(!retry.line_demoted(4, "手选B", 5_001));
        // 稳定写入后手选偏好恢复。
        assert!(!retry.note_new_growth(6_000, "手选A"));
        assert!(!retry.note_new_growth(36_000, "手选A"));
        assert!(retry.note_new_growth(66_000, "手选A"));
        assert!(!retry.line_demoted(4, "手选A", 66_000));
        // 连续计数超过 TTL 断档后重新积累，不把很久以前的秒退算作连续。
        retry.note_exit("手选C", ExitKind::Early, true, 10_000);
        retry.note_exit("手选C", ExitKind::Early, true, 10_000 + LINE_DEMOTE_MS + 1);
        assert!(!retry.line_demoted(4, "手选C", 20_000));
    }

    #[test]
    fn exit_kind_classification_prefers_duplicate_then_early() {
        assert_eq!(ExitKind::classify(true, true, true), ExitKind::Duplicate);
        assert_eq!(ExitKind::classify(false, true, false), ExitKind::Early);
        assert_eq!(ExitKind::classify(true, true, false), ExitKind::Early);
        assert_eq!(ExitKind::classify(false, false, false), ExitKind::Nonzero);
        assert_eq!(ExitKind::classify(true, false, false), ExitKind::CleanEof);
        assert!(ExitKind::Early.is_quick());
        assert!(ExitKind::Duplicate.is_quick());
        assert!(!ExitKind::CleanEof.is_quick());
        assert!(!ExitKind::Nonzero.is_quick());
    }
}
