//! 四平台断流重试与选线的短期状态（docs/273）。
//!
//! 本模块只保存纯状态与时间判定，不读文件、不访问网络，各平台共用以下规则：
//! - 线路临时降权按「会话 + 出口」隔离，稳定写入或换出口后解除，不称永久故障；
//! - 真实时间内跨时段多次确认新增长满 60 秒才算稳定，重复字节/进程存活不算；
//! - 每场滚动 10 分钟最多 12 次普通进程重建，稳定后也不清空滚动记录；
//! - 普通重建延迟按连续失败次数 3/6/12 秒递增，等待试连与升级不调用。

use std::collections::{HashMap, VecDeque};

use crate::platform::{Codec, StreamFormat};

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
/// 同一实际档位/组合连续未录稳达到该次数后才尝试下一档或同档替代。
pub(crate) const SELECTION_UNSTABLE_DEMOTE_STREAK: u32 = 2;

/// 普通重建延迟：连续 1 次 3 秒、2 次 6 秒、3 次及以上 12 秒。
pub(crate) fn restart_delay_ms(consecutive_failures: u32) -> i64 {
    match consecutive_failures {
        0 | 1 => RESTART_DELAY_BASE_MS,
        2 => 2 * RESTART_DELAY_BASE_MS,
        _ => RESTART_DELAY_MAX_MS,
    }
}

/// 同一条连接内的稳定写入判定：至少 3 个不同单调时刻的有效增长、真实跨度满
/// 60 秒，且当前进程累计有效媒体新增满 60 秒；同一时刻、单次大块写入或时钟回退都不算。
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

    pub(crate) fn is_stable(&self) -> bool {
        self.stable
    }

    /// 记录一次「形成新字节且有效媒体进度推进」的观测；`effective_new_ms` 是当前进程
    /// 累计有效新增（重叠前缀已扣除），不是每次采样增量之和。
    /// 同一连接只在首次同时达到三项门槛时返回 true。
    pub(crate) fn note_new_growth(&mut self, now_ms: i64, effective_new_ms: i64) -> bool {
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
        if self.growths >= STABLE_MIN_GROWTHS
            && now_ms.saturating_sub(first) >= STABLE_NEW_MS
            && effective_new_ms.max(0) >= STABLE_NEW_MS
        {
            self.stable = true;
            return true;
        }
        false
    }
}

fn codec_key(codec: Option<Codec>) -> u8 {
    match codec {
        None => 0,
        Some(Codec::H264) => 1,
        Some(Codec::H265) => 2,
        Some(Codec::Av1) => 3,
        Some(Codec::Aac) => 4,
        Some(Codec::Unknown) => 5,
    }
}

fn format_key(format: StreamFormat) -> u8 {
    match format {
        StreamFormat::Flv => 1,
        StreamFormat::Hls => 2,
        StreamFormat::Dash => 3,
        StreamFormat::HttpTs => 4,
        StreamFormat::AudioOnly => 5,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SelectionComboKey {
    qn: u32,
    line: String,
    codec: u8,
    format: u8,
}

impl SelectionComboKey {
    fn new(qn: u32, line: &str, codec: Option<Codec>, format: StreamFormat) -> Self {
        Self {
            qn,
            line: line.to_string(),
            codec: codec_key(codec),
            format: format_key(format),
        }
    }
}

#[derive(Clone, Debug)]
struct SelectionComboEntry {
    unstable_streak: u32,
    last_exit_ms: i64,
    demoted_until_ms: i64,
}

#[derive(Clone, Debug)]
struct SelectionQualityEntry {
    unstable_streak: u32,
    last_exit_ms: i64,
}

/// 按出口隔离的短期记录。档位计数决定是否可尝试降档，只有具体的失败组合才暂让。
#[derive(Clone, Debug, Default)]
pub(crate) struct LineHealth {
    egress: u64,
    combos: HashMap<SelectionComboKey, SelectionComboEntry>,
    qualities: HashMap<u32, SelectionQualityEntry>,
}

impl LineHealth {
    pub(crate) fn new(egress: u64) -> Self {
        Self {
            egress,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn egress(&self) -> u64 {
        self.egress
    }

    /// 出口变化时丢弃旧判断；同一出口保持不变。
    pub(crate) fn switch_egress(&mut self, egress: u64) {
        if self.egress != egress {
            self.egress = egress;
            self.clear_temporary();
        }
    }

    /// 新四平台选择器使用的未录稳记录：
    /// - 同一实际档位累计连续未录稳次数，用于连续两次后才尝试下一档；
    /// - 具体组合 (`档位 + 线路 + 编码 + 源格式`) 单独记录，自动线路首次即暂让，
    ///   手选组合连续两次才暂让；
    /// - 刚稳定的连接结束不计未录稳，仅自动模式仍允许临时换到同档其他线路。
    fn note_selection_exit(
        &mut self,
        key: SelectionComboKey,
        manual: bool,
        stable: bool,
        now_ms: i64,
    ) {
        if stable {
            if !manual {
                let entry = self.combos.entry(key).or_insert(SelectionComboEntry {
                    unstable_streak: 0,
                    last_exit_ms: now_ms,
                    demoted_until_ms: i64::MIN,
                });
                entry.last_exit_ms = now_ms;
                entry.demoted_until_ms = now_ms.saturating_add(LINE_DEMOTE_MS);
            }
            return;
        }
        let quality = self
            .qualities
            .entry(key.qn)
            .or_insert(SelectionQualityEntry {
                unstable_streak: 0,
                last_exit_ms: now_ms,
            });
        if now_ms < quality.last_exit_ms
            || now_ms.saturating_sub(quality.last_exit_ms) >= LINE_DEMOTE_MS
        {
            // 太久以前或时钟倒退的失败不延续「连续」计数。
            quality.unstable_streak = 0;
        }
        quality.last_exit_ms = now_ms;
        quality.unstable_streak = quality.unstable_streak.saturating_add(1);

        let entry = self.combos.entry(key).or_insert(SelectionComboEntry {
            unstable_streak: 0,
            last_exit_ms: now_ms,
            demoted_until_ms: i64::MIN,
        });
        if now_ms < entry.last_exit_ms
            || now_ms.saturating_sub(entry.last_exit_ms) >= LINE_DEMOTE_MS
        {
            entry.unstable_streak = 0;
        }
        entry.last_exit_ms = now_ms;
        entry.unstable_streak = entry.unstable_streak.saturating_add(1);
        if !manual || entry.unstable_streak >= SELECTION_UNSTABLE_DEMOTE_STREAK {
            entry.demoted_until_ms = now_ms.saturating_add(LINE_DEMOTE_MS);
        }
    }

    /// 指定组合在临时让位期内返回 true；出口不同、过期或未达到让位条件返回 false。
    pub(crate) fn selection_combo_demoted(
        &self,
        egress: u64,
        qn: u32,
        codec: Option<Codec>,
        format: StreamFormat,
        line: &str,
        now_ms: i64,
    ) -> bool {
        if self.egress != egress {
            return false;
        }
        !line.is_empty()
            && self
                .combos
                .get(&SelectionComboKey::new(qn, line, codec, format))
                .is_some_and(|entry| entry.demoted_until_ms > now_ms)
    }

    /// 指定实际档位在 120 秒临时记录内的连续未录稳次数。
    pub(crate) fn selection_quality_streak(&self, egress: u64, qn: u32, now_ms: i64) -> u32 {
        if self.egress != egress {
            return 0;
        }
        self.qualities
            .get(&qn)
            .filter(|entry| {
                now_ms >= entry.last_exit_ms
                    && now_ms.saturating_sub(entry.last_exit_ms) < LINE_DEMOTE_MS
            })
            .map_or(0, |entry| entry.unstable_streak)
    }

    /// 稳定写入后解除全部临时降权，恢复用户手选/自动偏好。
    pub(crate) fn clear_temporary(&mut self) {
        self.combos.clear();
        self.qualities.clear();
    }

    /// 同场另存交接：只有实际出口一致才带入组合与档位记录，保留原失败时刻和期限。
    /// 出口变化时复用 begin_connection 的清空规则，不把旧判断带进新段。
    fn inherit_temporary_from(&mut self, previous: &Self) {
        if self.egress != previous.egress {
            self.clear_temporary();
            return;
        }
        self.combos = previous.combos.clone();
        self.qualities = previous.qualities.clone();
    }
}

#[derive(Clone, Debug)]
struct RollingEntry {
    live_started_at: Option<i64>,
    /// `commit_offline_end` 已确认当前场次下播：下一次有效在播按新场处理。
    offline_confirmed: bool,
    events_ms: VecDeque<i64>,
}

/// Recorder 级四平台普通重建滚动记录，按 room_id 记忆并按同场开播时间区分预算；
/// 跨 Active 重建（监控新任务、同场另存等）保持上限，换场获得新预算，未知开播
/// 时间保守沿用同房记录。仅内存状态，不写库、不记录房号。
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

    /// 场次开播时间统一到 Unix 秒。抖音只在两端都有可靠 start_time 时才能判换场，
    /// create_time/来源缺失按未知处理；其他平台沿用数值归一化。未知/非正值返回 None。
    pub(crate) fn reliable_scene_start(
        platform: &str,
        live_started_at: Option<i64>,
        live_started_source: Option<&str>,
    ) -> Option<i64> {
        crate::scene::reliable_start_seconds(platform, live_started_at, live_started_source, true)
    }

    fn prune_room(&mut self, room_id: &str, now_ms: i64) -> Option<&mut RollingEntry> {
        let entry = self.rooms.get_mut(room_id)?;
        Self::prune_events(&mut entry.events_ms, now_ms);
        Some(entry)
    }

    /// 只读预查：只清理过期记录，不创建条目也不改变场次归属。
    pub(crate) fn can_restart(&mut self, room_id: &str, now_ms: i64) -> bool {
        self.remaining_ms(room_id, now_ms).is_none()
    }

    /// 满额时返回最早一条到期前剩余毫秒，否则返回 None；预查不改变场次归属。
    pub(crate) fn remaining_ms(&mut self, room_id: &str, now_ms: i64) -> Option<i64> {
        let entry = self.prune_room(room_id, now_ms)?;
        if entry.events_ms.len() < ROLLING_MAX_RESTARTS {
            return None;
        }
        let oldest = *entry.events_ms.front()?;
        Some(
            oldest
                .saturating_add(ROLLING_WINDOW_MS)
                .saturating_sub(now_ms)
                .max(0),
        )
    }

    /// 正式确认当前有效在播场次（调用方须先通过房间身份、代次与共享证据校验）。
    /// 可靠时间变化或确认下播后再次在播才清空旧场记录；缺时间沿用同房预算，
    /// 时间更早的旧回包不得清空或回退新场。返回是否清空了旧场记录。
    pub(crate) fn confirm_scene(
        &mut self,
        room_id: &str,
        platform: &str,
        live_started_at: Option<i64>,
        live_started_source: Option<&str>,
        now_ms: i64,
    ) -> bool {
        let incoming = Self::reliable_scene_start(platform, live_started_at, live_started_source);
        let Some(entry) = self.prune_room(room_id, now_ms) else {
            return false;
        };
        match (entry.live_started_at, incoming) {
            // 迟到的旧场回包：不得清空当前场次记录，也不得回退场次归属。
            (Some(stored), Some(new)) if new < stored => return false,
            _ => {}
        }
        let offline = entry.offline_confirmed;
        let scene_changed = matches!(
            (entry.live_started_at, incoming),
            (Some(old), Some(new)) if new != old
        );
        let mut cleared = false;
        if offline || scene_changed {
            cleared = !entry.events_ms.is_empty();
            entry.events_ms.clear();
        }
        match (entry.live_started_at, incoming) {
            (_, Some(new)) if scene_changed || offline || entry.live_started_at.is_none() => {
                entry.live_started_at = Some(new);
            }
            (Some(_), None) if offline => entry.live_started_at = None,
            _ => {}
        }
        entry.offline_confirmed = false;
        cleared
    }

    /// `commit_offline_end` 成功后登记：下一次有效在播按新场清空旧场记录。
    /// 旧令牌会被共享证据拒绝，不会调用到此处，因而不会误清新场。
    pub(crate) fn note_offline_confirmed(&mut self, room_id: &str, now_ms: i64) {
        if let Some(entry) = self.prune_room(room_id, now_ms) {
            entry.offline_confirmed = true;
        }
    }

    /// 记录一次普通进程重建；只由普通续录发起处调用，等待试连与升级不调用。
    #[cfg(test)]
    pub(crate) fn record_restart(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) {
        let _ = self.try_record_restart(room_id, live_started_at, now_ms);
    }

    /// 原子检查并占用一次滚动名额，避免并发发起超过上限。新场必须先经正式确认，
    /// 这里不偷偷清场；更早的旧任务调用不会占用或重置当前新场记录。
    pub(crate) fn try_record_restart(
        &mut self,
        room_id: &str,
        live_started_at: Option<i64>,
        now_ms: i64,
    ) -> bool {
        let live = live_started_at.and_then(super::usable_start_seconds);
        let entry = self
            .rooms
            .entry(room_id.to_string())
            .or_insert_with(|| RollingEntry {
                live_started_at: live,
                offline_confirmed: false,
                events_ms: VecDeque::new(),
            });
        Self::prune_events(&mut entry.events_ms, now_ms);
        match (entry.live_started_at, live) {
            // 旧任务的迟到占用：不触碰当前新场记录。
            (Some(stored), Some(incoming)) if incoming < stored => return false,
            // 旧记录未知开播时间：保守沿用同房已有次数，再记住这次已知场次。
            (None, Some(incoming)) => entry.live_started_at = Some(incoming),
            _ => {}
        }
        if entry.events_ms.len() >= ROLLING_MAX_RESTARTS {
            return false;
        }
        entry.events_ms.push_back(now_ms);
        true
    }

    /// 当前场次窗口内已发起的普通重建次数；稳定写入不清空，仅换场/过期/清理移除。
    #[cfg(test)]
    pub(crate) fn rolling_restarts(&mut self, room_id: &str, now_ms: i64) -> usize {
        self.prune_room(room_id, now_ms)
            .map_or(0, |entry| entry.events_ms.len())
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

/// 一个录制会话（与 Active 同生命周期）的重试状态。
#[derive(Clone, Debug)]
pub(crate) struct SessionRetry {
    lines: LineHealth,
    stability: StabilityTracker,
}

impl SessionRetry {
    pub(crate) fn is_stable(&self) -> bool {
        self.stability.is_stable()
    }
    pub(crate) fn new(egress: u64) -> Self {
        Self {
            lines: LineHealth::new(egress),
            stability: StabilityTracker::default(),
        }
    }

    pub(crate) fn lines(&self) -> &LineHealth {
        &self.lines
    }

    /// 新四平台选择器共用的失败记忆入口。连接刚稳定后结束不计未录稳，
    /// 仅自动模式仍记录一次临时换线让位；其余普通失败按档位/组合累计。
    pub(crate) fn note_selection_exit(
        &mut self,
        line: &str,
        qn: u32,
        codec: Option<Codec>,
        format: StreamFormat,
        manual: bool,
        now_ms: i64,
    ) {
        let key = SelectionComboKey::new(qn, line, codec, format);
        self.lines
            .note_selection_exit(key, manual, self.stability.is_stable(), now_ms);
    }

    pub(crate) fn growth_stats(&self) -> (u32, i64) {
        let span = self
            .stability
            .first_new_ms
            .map_or(0, |first| self.stability.last_new_ms.saturating_sub(first));
        (self.stability.growths, span)
    }

    /// 新子进程接管：重置本条连接的稳定判定；出口变化时清理旧线路判断。
    /// 普通续录、等待试连、升级都调用，但不触碰 restarts/eof/滚动记录。
    pub(crate) fn begin_connection(&mut self, egress: u64) {
        self.lines.switch_egress(egress);
        self.stability.reset();
    }

    /// 同场换文件交接专用：从旧任务继承仍有效的线路组合/档位记录，
    /// 但稳定判定、增长基准和当前进程状态由新连接重新计算。
    pub(crate) fn inherit_segment_handoff(&mut self, previous: &Self) {
        let egress = self.lines.egress;
        self.lines.inherit_temporary_from(&previous.lines);
        self.begin_connection(egress);
    }

    #[cfg(test)]
    pub(crate) fn note_new_growth(&mut self, now_ms: i64, _line: &str) -> bool {
        // 老用例按一倍速持续写入，精确的时间边界用例显式指定有效时长。
        let elapsed = self
            .stability
            .first_new_ms
            .map_or(0, |first| now_ms.saturating_sub(first));
        self.note_new_growth_with_progress(now_ms, elapsed)
    }

    /// 记录一次已确认的真实新增增长；满 60 秒、跨多个时段且当前进程有效新增满 60 秒时
    /// 返回 true（每连接一次），解除线路临时降权。
    /// 调用方据此同时重置 restarts 与 eof_retries。
    pub(crate) fn note_new_growth_with_progress(
        &mut self,
        now_ms: i64,
        effective_new_ms: i64,
    ) -> bool {
        if !self.stability.note_new_growth(now_ms, effective_new_ms) {
            return false;
        }
        self.lines.clear_temporary();
        true
    }

    #[cfg(test)]
    pub(super) fn note_test_exit(&mut self, line: &str, manual: bool, now_ms: i64) {
        self.note_selection_exit(
            line,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            manual,
            now_ms,
        );
    }

    #[cfg(test)]
    pub(super) fn test_combo_demoted(&self, egress: u64, line: &str, now_ms: i64) -> bool {
        self.lines.selection_combo_demoted(
            egress,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            line,
            now_ms,
        )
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
        // 只有首尾两次，即使跨满 60 秒、有效时长充足也不够。
        let mut two = StabilityTracker::default();
        assert!(!two.note_new_growth(0, 60_000));
        assert!(!two.note_new_growth(60_000, 60_000));
        // 同一时刻重复观测不增加增长时段。
        let mut duplicate = StabilityTracker::default();
        assert!(!duplicate.note_new_growth(0, 60_000));
        assert!(!duplicate.note_new_growth(0, 60_000));
        assert!(!duplicate.note_new_growth(60_000, 60_000));
        assert!(!duplicate.note_new_growth(60_000, 90_000));
        // 跨多个时段的三次不同观测且跨度满 60 秒才稳定。
        let mut boundary = StabilityTracker::default();
        assert!(!boundary.note_new_growth(0, 60_000));
        assert!(!boundary.note_new_growth(30_000, 60_000));
        assert!(!boundary.note_new_growth(59_999, 60_000));
        assert!(boundary.note_new_growth(60_000, 60_000));
        // 同一连接只结算一次。
        assert!(!boundary.note_new_growth(120_000, 90_000));
        // 时钟倒退不提前触发，也不累积虚假时段。
        let mut rollback = StabilityTracker::default();
        assert!(!rollback.note_new_growth(10_000, 60_000));
        assert!(!rollback.note_new_growth(9_000, 60_000));
        assert!(!rollback.note_new_growth(60_000, 60_000));
        assert!(rollback.note_new_growth(70_001, 60_000));
    }

    #[test]
    fn stability_requires_span_and_effective_duration_at_sixty_seconds() {
        for (span, effective, expected) in [
            (59_999, 60_000, false),
            (60_000, 59_999, false),
            (60_000, 60_000, true),
            (60_000, 60_001, true),
            (60_001, 59_999, false),
            (60_001, 60_000, true),
        ] {
            let mut tracker = StabilityTracker::default();
            assert!(!tracker.note_new_growth(0, effective));
            assert!(!tracker.note_new_growth(30_000, effective));
            assert_eq!(
                tracker.note_new_growth(span, effective),
                expected,
                "span={span} effective={effective}"
            );
            if expected {
                assert!(!tracker.note_new_growth(span + 1, effective + 1));
            }
        }
        // 三次不同增长但累计有效新增不足 60 秒（例如 65 秒只新增 5 秒）不结算。
        let mut sparse = StabilityTracker::default();
        assert!(!sparse.note_new_growth(0, 1_000));
        assert!(!sparse.note_new_growth(30_000, 3_000));
        assert!(!sparse.note_new_growth(65_000, 5_000));
        // 有效时长已满但真实单调跨度不足（2 秒下载 90 秒缓存）也不结算。
        let mut cache = StabilityTracker::default();
        assert!(!cache.note_new_growth(0, 30_000));
        assert!(!cache.note_new_growth(1_000, 60_000));
        assert!(!cache.note_new_growth(2_000, 90_000));
    }

    #[test]
    fn session_retry_progress_gate_only_clears_line_penalty_when_effective_ready() {
        let mut retry = SessionRetry::new(3);
        retry.note_test_exit("线路A", false, 0);
        assert!(retry.test_combo_demoted(3, "线路A", 1));
        assert!(!retry.note_new_growth_with_progress(0, 1_000));
        assert!(!retry.note_new_growth_with_progress(30_000, 30_000));
        assert!(!retry.note_new_growth_with_progress(65_000, 59_999));
        assert!(retry.test_combo_demoted(3, "线路A", 65_000));
        assert!(retry.note_new_growth_with_progress(70_000, 60_000));
        assert!(!retry.test_combo_demoted(3, "线路A", 70_000));
    }

    #[test]
    fn two_growths_never_trigger_stability_before_third_distinct_observation() {
        let mut retry = SessionRetry::new(7);
        retry.note_test_exit("线路A", false, 0);
        // 两次确认增长跨 60 秒只是首尾两次，还不算稳定。
        assert!(!retry.note_new_growth(0, "线路A"));
        assert!(!retry.note_new_growth(60_001, "线路A"));
        // 第三次不同时段增长才稳定并清零连续失败。
        assert!(retry.note_new_growth(60_002, "线路A"));
    }

    #[test]
    fn stable_new_content_clears_failures_and_line_penalty_but_not_rolling() {
        let mut retry = SessionRetry::new(1);
        let mut rolling = RollingRestarts::default();
        for step in 0..3 {
            retry.note_test_exit("线路A", false, step * 1_000);
            rolling.record_restart("r1", Some(100), step * 1_000);
        }
        assert!(retry.test_combo_demoted(1, "线路A", 2_000));
        assert_eq!(rolling.rolling_restarts("r1", 2_000), 3);

        assert!(!retry.note_new_growth(10_000, "线路B"));
        assert!(!retry.note_new_growth(40_000, "线路B"));
        assert!(retry.note_new_growth(70_000, "线路B"));
        assert!(!retry.test_combo_demoted(1, "线路A", 70_000));
        // 滚动记录不被稳定写入清空。
        assert_eq!(rolling.rolling_restarts("r1", 70_000), 3);
    }

    #[test]
    fn rolling_window_is_keyed_by_room_and_live_start() {
        let mut rolling = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            let now = i as i64 * 1_000;
            assert!(rolling.can_restart("r1", now));
            rolling.record_restart("r1", Some(100), now);
        }
        assert_eq!(rolling.rolling_restarts("r1", 11_000), 12);
        assert!(!rolling.can_restart("r1", 11_001));
        assert!(!rolling.try_record_restart("r1", Some(100), 11_001));
        // 同一场即使换 Active / 同房未知开播时间也保守沿用旧预算。
        assert!(!rolling.can_restart("r1", 11_002));
        assert_eq!(rolling.rolling_restarts("r1", 11_002), 12);
        // 其他房间不共享预算。
        assert!(rolling.can_restart("r2", 11_002));
        // 未经正式确认的新场时间不能通过预查释放旧场限制。
        assert!(!rolling.can_restart("r1", 11_003));
        assert_eq!(rolling.rolling_restarts("r1", 11_003), 12);
        // 正式确认新场才获得新预算。
        assert!(rolling.confirm_scene("r1", "huya", Some(200), None, 11_003));
        assert_eq!(rolling.rolling_restarts("r1", 11_003), 0);
        assert!(rolling.can_restart("r1", 11_003));
        let _ = rolling.try_record_restart("r1", Some(200), 11_003);
        // 同场开播时间统一到秒，毫秒表示仍视为同一场。
        assert!(rolling.confirm_scene("r1", "huya", Some(1_700_000_000), None, 11_004));
        assert_eq!(rolling.rolling_restarts("r1", 11_004), 0);
        let _ = rolling.try_record_restart("r1", Some(1_700_000_000), 11_004);
        assert_eq!(rolling.rolling_restarts("r1", 11_005), 1);
        // 重演时间边界仍释放旧记录。
        let mut boundary = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            boundary.record_restart("r1", Some(100), i as i64 * 1_000);
        }
        assert!(!boundary.can_restart("r1", 599_999));
        assert!(boundary.can_restart("r1", 600_000));
        boundary.record_restart("r1", Some(100), 600_000);
        assert!(!boundary.can_restart("r1", 600_001));
        assert!(boundary.can_restart("r1", 601_000));
        // 未知开播时间起步的旧记录，遇到已知同场也沿用；之后换场才重置。
        let mut unknown = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            unknown.record_restart("r1", None, i as i64);
        }
        assert!(!unknown.can_restart("r1", 20));
        // 从无时间补到可用时间只记住场次标记，不清空保守沿用的旧预算。
        assert!(!unknown.confirm_scene("r1", "huya", Some(300), None, 20));
        assert_eq!(unknown.rolling_restarts("r1", 20), 12);
        assert!(!unknown.confirm_scene("r1", "huya", Some(300), None, 20));
        assert_eq!(unknown.rolling_restarts("r1", 20), 12);
        assert!(unknown.confirm_scene("r1", "huya", Some(400), None, 21));
        assert_eq!(unknown.rolling_restarts("r1", 21), 0);
        // 录制清理移除过期记录与指定房间。
        let mut cleanup = RollingRestarts::default();
        cleanup.record_restart("r1", Some(100), 0);
        cleanup.record_restart("r2", Some(100), 1);
        cleanup.prune_expired(ROLLING_WINDOW_MS + 1);
        assert!(cleanup.rooms.is_empty());
        cleanup.record_restart("r1", Some(100), 700_000);
        cleanup.record_restart("r2", Some(100), 700_000);
        cleanup.clear_room("r1");
        assert_eq!(cleanup.rolling_restarts("r1", 700_001), 0);
        assert_eq!(cleanup.rolling_restarts("r2", 700_001), 1);
    }

    #[test]
    fn remaining_ms_reports_earliest_expiry_without_changing_scene_owner() {
        let mut rolling = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            assert!(rolling.try_record_restart("r1", Some(100), i as i64 * 1_000));
        }
        // 预查新场时间也不改变场次归属，旧场限制仍然生效。
        assert_eq!(rolling.remaining_ms("r1", 599_999), Some(1));
        assert!(!rolling.can_restart("r1", 599_999));
        assert_eq!(rolling.rolling_restarts("r1", 599_999), 12);
        assert!(!rolling.confirm_scene("r1", "huya", Some(99), None, 599_999));
        assert_eq!(rolling.rolling_restarts("r1", 599_999), 12);
        // 600,000 恰好移出最早一条，只释放对应名额。
        assert_eq!(rolling.remaining_ms("r1", 600_000), None);
        assert!(rolling.can_restart("r1", 600_000));
        assert_eq!(rolling.remaining_ms("r1", 600_001), None);
        let mut other = RollingRestarts::default();
        assert_eq!(other.remaining_ms("fresh", 0), None);
        assert!(other.rooms.is_empty());
    }

    #[test]
    fn concurrent_last_rolling_slot_is_granted_once() {
        use std::sync::{Arc, Barrier, Mutex};
        let rolling = Arc::new(Mutex::new(RollingRestarts::default()));
        for i in 0..(ROLLING_MAX_RESTARTS - 1) {
            assert!(rolling
                .lock()
                .unwrap()
                .try_record_restart("r1", Some(100), i as i64 * 1_000));
        }
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let rolling = Arc::clone(&rolling);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    rolling
                        .lock()
                        .unwrap()
                        .try_record_restart("r1", Some(100), 20_000)
                })
            })
            .collect();
        let granted: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(granted.iter().filter(|ok| **ok).count(), 1);
        let mut guard = rolling.lock().unwrap();
        assert_eq!(guard.rolling_restarts("r1", 20_000), ROLLING_MAX_RESTARTS);
        assert!(!guard.try_record_restart("r1", Some(100), 20_001));
    }

    #[test]
    fn confirm_scene_requires_reliable_time_or_confirmed_offline_and_rejects_stale() {
        use crate::platform::douyin::{START_SOURCE_CREATE, START_SOURCE_START};
        let mut rolling = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            rolling.record_restart("r1", Some(100), i as i64);
        }
        // 缺时间 / 仅补时间不重置。
        assert!(!rolling.confirm_scene("r1", "huya", None, None, 20));
        assert_eq!(rolling.rolling_restarts("r1", 20), 12);
        // 旧回包更早时间不得清空或回退。
        assert!(!rolling.confirm_scene("r1", "huya", Some(90), None, 20));
        assert_eq!(rolling.rolling_restarts("r1", 20), 12);
        // 确认下播后再次在播（即使缺时间）按新场清空。
        rolling.note_offline_confirmed("r1", 20);
        assert!(rolling.confirm_scene("r1", "huya", None, None, 21));
        assert_eq!(rolling.rolling_restarts("r1", 21), 0);

        // 抖音 create_time 不能换场，只有可靠 start_time 才能判新场。
        let mut douyin = RollingRestarts::default();
        for i in 0..ROLLING_MAX_RESTARTS {
            douyin.record_restart("dy", Some(1_700_000_000), i as i64);
        }
        assert!(!douyin.confirm_scene(
            "dy",
            "douyin",
            Some(1_700_000_120),
            Some(START_SOURCE_CREATE),
            20
        ));
        assert_eq!(douyin.rolling_restarts("dy", 20), 12);
        assert!(douyin.confirm_scene(
            "dy",
            "douyin",
            Some(1_700_000_120),
            Some(START_SOURCE_START),
            21
        ));
        assert_eq!(douyin.rolling_restarts("dy", 21), 0);
        // 旧任务占用旧场时间不能消耗或重置新场记录。
        assert!(douyin.try_record_restart(
            "dy",
            RollingRestarts::reliable_scene_start(
                "douyin",
                Some(1_700_000_120),
                Some(START_SOURCE_START)
            ),
            22
        ));
        assert!(!douyin.try_record_restart("dy", Some(1_700_000_000), 23));
        assert_eq!(douyin.rolling_restarts("dy", 23), 1);
    }

    #[test]
    fn auto_line_is_short_term_demoted_and_restored_by_stability_or_egress() {
        let mut retry = SessionRetry::new(9);
        retry.note_test_exit("线路A", false, 1_000);
        assert!(retry.test_combo_demoted(9, "线路A", 1_001));
        // 出口改变后旧判断全部丢弃。
        assert!(!retry.test_combo_demoted(10, "线路A", 1_001));
        retry.begin_connection(10);
        assert!(!retry.test_combo_demoted(10, "线路A", 1_001));
        assert!(!retry.test_combo_demoted(9, "线路A", 1_001));
        // 短期降权会到期，不是永久故障。
        retry.note_test_exit("线路B", false, 2_000);
        assert!(retry.test_combo_demoted(10, "线路B", 2_000 + LINE_DEMOTE_MS - 1));
        assert!(!retry.test_combo_demoted(10, "线路B", 2_000 + LINE_DEMOTE_MS));
        // 稳定写入恢复偏好。
        retry.note_test_exit("线路B", false, 3_000);
        assert!(!retry.note_new_growth(3_100, "线路C"));
        assert!(!retry.note_new_growth(33_100, "线路C"));
        assert!(retry.note_new_growth(63_100, "线路C"));
        assert!(!retry.test_combo_demoted(10, "线路B", 63_100));
    }

    #[test]
    fn manual_line_yields_only_after_two_unstable_exits_of_the_same_combination() {
        let mut retry = SessionRetry::new(4);
        // 第一次秒退不降权，手选仍保持优先。
        retry.note_test_exit("手选A", true, 1_000);
        assert!(!retry.test_combo_demoted(4, "手选A", 1_001));
        // 第二次连续纯重复才降权。
        retry.note_test_exit("手选A", true, 2_000);
        assert!(retry.test_combo_demoted(4, "手选A", 2_001));
        // 同一手选线路切换编码，两个组合的失败互不叠加。
        retry.note_test_exit("手选B", true, 3_000);
        retry.note_selection_exit(
            "手选B",
            250,
            Some(Codec::H265),
            StreamFormat::Flv,
            true,
            4_000,
        );
        assert!(!retry.test_combo_demoted(4, "手选B", 4_001));
        assert!(!retry.lines().selection_combo_demoted(
            4,
            250,
            Some(Codec::H265),
            StreamFormat::Flv,
            "手选B",
            4_001
        ));
        // 稳定写入后手选偏好恢复。
        assert!(!retry.note_new_growth(6_000, "手选A"));
        assert!(!retry.note_new_growth(36_000, "手选A"));
        assert!(retry.note_new_growth(66_000, "手选A"));
        assert!(!retry.test_combo_demoted(4, "手选A", 66_000));
        // 连续计数超过 TTL 断档后重新积累，不把很久以前的秒退算作连续。
        retry.begin_connection(4);
        retry.note_test_exit("手选C", true, 70_000);
        let later = 70_000 + LINE_DEMOTE_MS + 1;
        retry.note_test_exit("手选C", true, later);
        assert!(!retry.test_combo_demoted(4, "手选C", later + 1));
        assert_eq!(retry.lines().selection_quality_streak(4, 250, later + 1), 1);
    }

    #[test]
    fn selection_exit_memory_distinguishes_auto_manual_combo_and_egress() {
        let mut retry = SessionRetry::new(11);
        let h264 = Some(Codec::H264);
        let flv = StreamFormat::Flv;
        // 自动线路首次未录稳即让位，且失败只作用在具体编码/格式组合。
        retry.note_selection_exit("cdn:a", 400, h264, flv, false, 1_000);
        assert!(retry
            .lines()
            .selection_combo_demoted(11, 400, h264, flv, "cdn:a", 1_001));
        assert!(!retry.lines().selection_combo_demoted(
            11,
            400,
            Some(Codec::H265),
            flv,
            "cdn:a",
            1_001
        ));
        assert!(!retry.lines().selection_combo_demoted(
            11,
            400,
            h264,
            StreamFormat::Hls,
            "cdn:a",
            1_001
        ));
        assert!(!retry
            .lines()
            .selection_combo_demoted(11, 400, h264, flv, "cdn:b", 1_001));
        assert_eq!(retry.lines().selection_quality_streak(11, 400, 1_001), 1);
        // 出口隔离；过期后不沿用。
        assert!(!retry
            .lines()
            .selection_combo_demoted(12, 400, h264, flv, "cdn:a", 1_001));
        assert_eq!(retry.lines().selection_quality_streak(12, 400, 1_001), 0);
        let expiry = 1_000 + LINE_DEMOTE_MS;
        assert!(retry
            .lines()
            .selection_combo_demoted(11, 400, h264, flv, "cdn:a", expiry - 1));
        assert!(!retry
            .lines()
            .selection_combo_demoted(11, 400, h264, flv, "cdn:a", expiry));
        assert_eq!(retry.lines().selection_quality_streak(11, 400, expiry), 0);
        // 同一出口新实例验证手选首次不降权、连续第二次才降权。
        let mut manual = SessionRetry::new(11);
        manual.note_selection_exit("cdn:a", 400, h264, flv, true, 2_000);
        assert!(!manual
            .lines()
            .selection_combo_demoted(11, 400, h264, flv, "cdn:a", 2_001));
        assert_eq!(manual.lines().selection_quality_streak(11, 400, 2_001), 1);
        manual.note_selection_exit("cdn:a", 400, h264, flv, true, 3_000);
        assert!(manual
            .lines()
            .selection_combo_demoted(11, 400, h264, flv, "cdn:a", 3_001));
        assert_eq!(manual.lines().selection_quality_streak(11, 400, 3_001), 2);
    }

    #[test]
    fn selection_quality_streak_is_per_qn_and_resets_after_ttl_or_rollback() {
        let mut retry = SessionRetry::new(3);
        retry.note_selection_exit("a", 250, Some(Codec::H264), StreamFormat::Flv, false, 1_000);
        retry.note_selection_exit("a", 150, Some(Codec::H264), StreamFormat::Flv, false, 2_000);
        assert_eq!(retry.lines().selection_quality_streak(3, 250, 2_001), 1);
        assert_eq!(retry.lines().selection_quality_streak(3, 150, 2_001), 1);
        retry.note_selection_exit("a", 250, Some(Codec::H264), StreamFormat::Flv, false, 3_000);
        assert_eq!(retry.lines().selection_quality_streak(3, 250, 3_001), 2);
        // 超过 120 秒后旧连续记录不再延续，重新从 1 计。
        let late = 3_000 + LINE_DEMOTE_MS;
        retry.note_selection_exit("a", 250, Some(Codec::H264), StreamFormat::Flv, false, late);
        assert_eq!(retry.lines().selection_quality_streak(3, 250, late), 1);
        // 时钟倒退既不返回旧计数，也不延续旧连续。
        assert_eq!(retry.lines().selection_quality_streak(3, 250, late - 1), 0);
    }

    #[test]
    fn stable_selection_exit_skips_unstable_count_but_keeps_auto_line_switch() {
        let mut auto = SessionRetry::new(5);
        assert!(!auto.note_new_growth_with_progress(0, 60_000));
        assert!(!auto.note_new_growth_with_progress(30_000, 60_000));
        assert!(auto.note_new_growth_with_progress(60_000, 60_000));
        auto.note_selection_exit(
            "cdn:a",
            400,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            70_000,
        );
        // 稳定连接结束不算未录稳，但自动模式仍让出当前组合临时换线。
        assert_eq!(auto.lines().selection_quality_streak(5, 400, 70_001), 0);
        assert!(auto.lines().selection_combo_demoted(
            5,
            400,
            Some(Codec::H264),
            StreamFormat::Flv,
            "cdn:a",
            70_001
        ));
        // 手选稳定结束不降权也不累计。
        let mut manual = SessionRetry::new(5);
        assert!(!manual.note_new_growth_with_progress(0, 60_000));
        assert!(!manual.note_new_growth_with_progress(30_000, 60_000));
        assert!(manual.note_new_growth_with_progress(60_000, 60_000));
        manual.note_selection_exit(
            "cdn:a",
            400,
            Some(Codec::H264),
            StreamFormat::Flv,
            true,
            70_000,
        );
        assert_eq!(manual.lines().selection_quality_streak(5, 400, 70_001), 0);
        assert!(!manual.lines().selection_combo_demoted(
            5,
            400,
            Some(Codec::H264),
            StreamFormat::Flv,
            "cdn:a",
            70_001
        ));
    }

    #[test]
    fn selection_memory_cleared_by_stability_egress_and_begin_connection() {
        let mut retry = SessionRetry::new(9);
        retry.note_selection_exit("a", 250, Some(Codec::H264), StreamFormat::Flv, false, 1_000);
        assert!(retry.lines().selection_combo_demoted(
            9,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "a",
            1_001
        ));
        retry.begin_connection(10);
        assert!(!retry.lines().selection_combo_demoted(
            10,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "a",
            1_001
        ));
        assert_eq!(retry.lines().selection_quality_streak(10, 250, 1_001), 0);
        // 稳定写入清空新记录。
        retry.note_selection_exit("a", 250, Some(Codec::H264), StreamFormat::Flv, false, 2_000);
        assert_eq!(retry.lines().selection_quality_streak(10, 250, 2_001), 1);
        assert!(!retry.note_new_growth_with_progress(3_000, 60_000));
        assert!(!retry.note_new_growth_with_progress(33_000, 60_000));
        assert!(retry.note_new_growth_with_progress(63_000, 60_000));
        assert_eq!(retry.lines().selection_quality_streak(10, 250, 63_001), 0);
        assert!(!retry.lines().selection_combo_demoted(
            10,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "a",
            63_001
        ));
    }

    #[test]
    fn segment_handoff_inherits_selection_memory_only_on_same_egress() {
        let mut old = SessionRetry::new(9);
        old.note_selection_exit(
            "cdn:a",
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            1_000,
        );
        old.note_selection_exit(
            "cdn:a",
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            2_000,
        );
        assert_eq!(old.lines.selection_quality_streak(9, 250, 2_001), 2);

        let mut next = SessionRetry::new(9);
        next.inherit_segment_handoff(&old);
        assert!(next.lines.selection_combo_demoted(
            9,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "cdn:a",
            2_001
        ));
        assert_eq!(next.lines.selection_quality_streak(9, 250, 2_001), 2);
        // 保留原失败时刻与 120 秒截止边界，不重新计满。
        let deadline = 2_000 + LINE_DEMOTE_MS;
        assert!(next.lines.selection_combo_demoted(
            9,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "cdn:a",
            deadline - 1
        ));
        assert!(!next.lines.selection_combo_demoted(
            9,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "cdn:a",
            deadline
        ));
        assert_eq!(next.lines.selection_quality_streak(9, 250, deadline - 1), 2);
        assert_eq!(next.lines.selection_quality_streak(9, 250, deadline), 0);

        // 出口不同：不带入旧组合/档位记录，仍保持新段自己的出口。
        let mut other = SessionRetry::new(10);
        other.inherit_segment_handoff(&old);
        assert!(!other.lines().selection_combo_demoted(
            10,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            "cdn:a",
            2_001
        ));
        assert_eq!(other.lines().selection_quality_streak(10, 250, 2_001), 0);
        assert_eq!(other.lines.egress(), 10);

        // 稳定判定属于旧连接，不能整体复制到新段。
        let mut stable = SessionRetry::new(9);
        assert!(!stable.note_new_growth_with_progress(0, 60_000));
        assert!(!stable.note_new_growth_with_progress(30_000, 60_000));
        assert!(stable.note_new_growth_with_progress(60_000, 60_000));
        let mut fresh = SessionRetry::new(9);
        fresh.inherit_segment_handoff(&stable);
        assert!(!fresh.is_stable());
    }
}
