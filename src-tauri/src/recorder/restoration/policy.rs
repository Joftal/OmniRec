//! 主动恢复的纯策略状态：排期队列、同场目标暂停历史与输出阶段/原因词表。
//!
//! 本子模块不持有运行中的连接或文件句柄，便于对两类限制和公平出队做纯函数回归。

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(super) const MAX_TRIAL_FAILURES: u32 = 3;
pub(super) const MAX_PROMOTION_UNSTABLE: u32 = 2;
/// 主动接管后观察一次真实退档的时间窗（含边界）。
pub(super) const QUICK_FALLBACK_WINDOW: Duration = Duration::from_secs(10 * 60);
/// 同场同目标两次有效短时退档触发暂停的时间窗（含边界）。
pub(super) const QUICK_FALLBACK_PAUSE_WINDOW: Duration = Duration::from_secs(60 * 60);

/// 对外输出的恢复阶段（`RecordingInfo.restore_stage`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RestoreStage {
    Checking,
    Retrying,
    Deferred,
    Paused,
    Restored,
    CheckedOnce,
}

impl RestoreStage {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Retrying => "retrying",
            Self::Deferred => "deferred",
            Self::Paused => "paused",
            Self::Restored => "restored",
            Self::CheckedOnce => "checked_once",
        }
    }
}

/// 对外输出的最近原因（`RecordingInfo.restore_reason`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RestoreReason {
    Unavailable,
    Lag,
    Temporary,
    Unsafe,
    Limit,
    Unstable,
    QuickFallback,
    Credential,
}

impl RestoreReason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Lag => "lag",
            Self::Temporary => "temporary",
            Self::Unsafe => "unsafe",
            Self::Limit => "limit",
            Self::Unstable => "unstable",
            Self::QuickFallback => "quick_fallback",
            Self::Credential => "credential",
        }
    }
}

/// 同场同目标暂停的首次触发来源；两类规则独立记账，不合并计数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PromotionPause {
    Unstable,
    QuickFallback,
}

impl PromotionPause {
    pub(super) fn restore_reason(self) -> RestoreReason {
        match self {
            Self::Unstable => RestoreReason::Unstable,
            Self::QuickFallback => RestoreReason::QuickFallback,
        }
    }
}

/// 场次身份：平台、房间、可靠开播时间、共享房态代次与房间身份代次。
///
/// 同一任务内换文件、换线、换地址或换进程仍保持同一场次身份；独立新场、删除重加
/// 或无法确认同场的跨任务不会靠房号或标题继承暂停。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct SceneIdentity {
    pub(super) platform: String,
    pub(super) room_id: String,
    pub(super) live_started: Option<i64>,
    pub(super) generation: u64,
    pub(super) room_epoch: u64,
}

impl SceneIdentity {
    pub(super) fn new(
        platform: impl Into<String>,
        room_id: impl Into<String>,
        live_started: Option<i64>,
        generation: u64,
        room_epoch: u64,
    ) -> Self {
        Self {
            platform: platform.into(),
            room_id: room_id.into(),
            live_started,
            generation,
            room_epoch,
        }
    }

    /// 有可靠开播时间，或共享房态已确认具体场次代次时，才能跨任务确认同场。
    pub(super) fn confirmable(&self) -> bool {
        self.live_started.is_some() || self.generation > 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct PromotionKey {
    pub(super) scene: SceneIdentity,
    pub(super) target_qn: u32,
    /// 无法确认同场的连接按任务实例隔离，避免两个独立任务仅凭房号共用计数；
    /// 能确认同场时固定为 None，以便同场手动另开继承暂停。
    pub(super) scope: Option<u64>,
}

impl PromotionKey {
    pub(super) fn new(scene: SceneIdentity, target_qn: u32) -> Self {
        Self {
            scene,
            target_qn,
            scope: None,
        }
    }

    pub(super) fn for_instance(scene: SceneIdentity, target_qn: u32, instance: u64) -> Self {
        let mut key = Self::new(scene, target_qn);
        if !key.scene.confirmable() {
            key.scope = Some(instance);
        }
        key
    }
}

#[derive(Clone, Debug, Default)]
struct PromotionEntry {
    unstable: u32,
    paused: bool,
    /// 已触发暂停的首次原因；两类限制各记各的，不混合原因。
    pause_reason: Option<PromotionPause>,
    /// 本场本目标上一次有效短时退档对应的断流时刻。
    quick_fallback_at: Option<Instant>,
}

#[derive(Clone, Debug)]
struct PendingPromotion {
    key: PromotionKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PromotionFailure {
    pub(super) unstable: u32,
    pub(super) paused: bool,
    pub(super) pause_reason: Option<PromotionPause>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PromotionStable {
    pub(super) paused: bool,
    pub(super) pause_reason: Option<PromotionPause>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct QuickFallbackOutcome {
    pub(super) recorded: bool,
    pub(super) paused: bool,
    pub(super) pause_reason: Option<PromotionPause>,
}

/// Recorder 级跨任务状态：同场同目标连续主动升档未录稳记录与待观察交接。
///
/// 达到两次后 `paused` 对该场该目标保持到确认下播/换场；主动接管录稳只清连续次数，
/// 不解除已触发的暂停。新目标有独立记录，改回旧目标仍遵守旧目标已有暂停。
#[derive(Clone, Debug, Default)]
pub(crate) struct PromotionHistory {
    next_id: u64,
    entries: HashMap<PromotionKey, PromotionEntry>,
    pending: HashMap<u64, PendingPromotion>,
}

impl PromotionHistory {
    /// 每次正式主动接管登记一条待观察记录；旧未结算记录由调用方作废，不重复记账。
    pub(super) fn start(&mut self, key: PromotionKey) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.pending.insert(id, PendingPromotion { key });
        id
    }

    pub(super) fn abandon(&mut self, id: u64) {
        self.pending.remove(&id);
    }

    /// 确认同场短连接退出时结算一次；重复回调、已稳定或已作废记录返回 None。
    pub(super) fn fail(&mut self, id: u64) -> Option<PromotionFailure> {
        let pending = self.pending.remove(&id)?;
        let entry = self.entries.entry(pending.key).or_default();
        entry.unstable = entry.unstable.saturating_add(1);
        if entry.unstable >= MAX_PROMOTION_UNSTABLE {
            entry.paused = true;
            if entry.pause_reason.is_none() {
                entry.pause_reason = Some(PromotionPause::Unstable);
            }
        }
        Some(PromotionFailure {
            unstable: entry.unstable,
            paused: entry.paused,
            pause_reason: entry.pause_reason,
        })
    }

    /// 主动接管录稳：清空连续未稳次数；已触发的同场暂停保持不解除。
    pub(super) fn stable(&mut self, id: u64) -> Option<PromotionStable> {
        let pending = self.pending.remove(&id)?;
        let entry = self.entries.entry(pending.key).or_default();
        entry.unstable = 0;
        Some(PromotionStable {
            paused: entry.paused,
            pause_reason: entry.pause_reason,
        })
    }

    /// 记一次已经满足全部条件的短时退档。以断流时刻比较 60 分钟窗口（含边界），
    /// 记录时刻晚于重连完成不影响判断；同一场次目标最多触发一次暂停且不覆盖首次原因。
    pub(super) fn record_quick_fallback(
        &mut self,
        key: PromotionKey,
        disconnected_at: Instant,
    ) -> QuickFallbackOutcome {
        let entry = self.entries.entry(key).or_default();
        if entry
            .quick_fallback_at
            .is_some_and(|previous| disconnected_at < previous)
        {
            return QuickFallbackOutcome {
                recorded: false,
                paused: entry.paused,
                pause_reason: entry.pause_reason,
            };
        }
        let repeated = entry.quick_fallback_at.is_some_and(|previous| {
            disconnected_at.saturating_duration_since(previous) <= QUICK_FALLBACK_PAUSE_WINDOW
        });
        entry.quick_fallback_at = Some(disconnected_at);
        if repeated {
            entry.paused = true;
            if entry.pause_reason.is_none() {
                entry.pause_reason = Some(PromotionPause::QuickFallback);
            }
        }
        QuickFallbackOutcome {
            recorded: true,
            paused: entry.paused,
            pause_reason: entry.pause_reason,
        }
    }

    /// 当前场次身份与目标是否处于暂停。无法确认同场的新任务使用不同 scope，
    /// 因此不会靠房号或标题沿用上一任务的暂停状态。
    pub(super) fn is_paused(&self, key: &PromotionKey) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.paused)
    }

    /// 已暂停时对外展示的首次触发原因；未暂停返回 None。
    pub(super) fn pause_reason(&self, key: &PromotionKey) -> Option<PromotionPause> {
        self.entries
            .get(key)
            .filter(|entry| entry.paused)
            .and_then(|entry| entry.pause_reason)
    }

    /// 确认下播或换场：独立新场丢弃旧场暂停与待观察记录。
    pub(super) fn end_room(&mut self, room_id: &str) {
        self.entries.retain(|key, _| key.scene.room_id != room_id);
        self.pending
            .retain(|_, pending| pending.key.scene.room_id != room_id);
    }

    #[cfg(test)]
    pub(super) fn pending_count(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub(super) fn unstable(&self, key: &PromotionKey) -> u32 {
        self.entries.get(key).map_or(0, |entry| entry.unstable)
    }

    #[cfg(test)]
    pub(super) fn quick_fallback_at(&self, key: &PromotionKey) -> Option<Instant> {
        self.entries
            .get(key)
            .and_then(|entry| entry.quick_fallback_at)
    }
}

/// 一个房间在公平队列中的唯一待办（周期到期或凭据待办合并为一项）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QueuedWork {
    pub(super) room_id: String,
    pub(super) at: Instant,
}

/// 同一房间只保留一项：取周期到期与凭据到达中更早的时刻作为出队优先级。
pub(super) fn merge_room_work(
    credential_at: Option<Instant>,
    periodic_at: Option<Instant>,
) -> Option<Instant> {
    match (credential_at, periodic_at) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 多房间待办按到达/到期顺序轮转，同一时刻按房间标识稳定排序，避免饥饿。
pub(super) fn head_of_queue(items: &[QueuedWork]) -> Option<&QueuedWork> {
    items
        .iter()
        .min_by(|a, b| a.at.cmp(&b.at).then_with(|| a.room_id.cmp(&b.room_id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn scene(room: &str, live: Option<i64>, generation: u64) -> SceneIdentity {
        SceneIdentity::new("bilibili", room, live, generation, 0)
    }

    fn key(room: &str, target_qn: u32) -> PromotionKey {
        PromotionKey::new(scene(room, Some(100), 0), target_qn)
    }

    #[test]
    fn promotion_two_short_exits_pause_same_scene_target_until_scene_end() {
        let mut history = PromotionHistory::default();
        let target = key("r1", 10_000);
        let first = history.start(target.clone());
        let fail = history.fail(first).unwrap();
        assert_eq!(fail.unstable, 1);
        assert!(!fail.paused);
        // 重复结算同一交接不重复计数。
        assert!(history.fail(first).is_none());
        assert_eq!(history.unstable(&target), 1);

        let second = history.start(target.clone());
        let fail = history.fail(second).unwrap();
        assert_eq!(fail.unstable, 2);
        assert!(fail.paused);
        assert!(history.is_paused(&target));
        assert_eq!(history.pending_count(), 0);

        // 已触发暂停后，即使新一次自然/手动接管录稳，也不解除本场暂停。
        let third = history.start(target.clone());
        let stable = history.stable(third).unwrap();
        assert!(stable.paused);
        assert_eq!(history.unstable(&target), 0);
        assert!(history.is_paused(&target));

        // 不同目标互不放宽，旧目标改回仍暂停。
        let other_target = key("r1", 250);
        assert!(!history.is_paused(&other_target));
        assert!(history.is_paused(&target));

        history.end_room("r1");
        assert!(!history.is_paused(&target));
        assert_eq!(history.pending_count(), 0);
    }

    #[test]
    fn promotion_stable_clears_consecutive_count_without_pause() {
        let mut history = PromotionHistory::default();
        let target = key("r1", 10_000);
        let first = history.start(target.clone());
        assert_eq!(history.fail(first).unwrap().unstable, 1);
        let second = history.start(target.clone());
        let stable = history.stable(second).unwrap();
        assert!(!stable.paused);
        assert_eq!(history.unstable(&target), 0);
        // 连续次数已清零：下一次失败只算第 1 次。
        let third = history.start(target.clone());
        let fail = history.fail(third).unwrap();
        assert_eq!(fail.unstable, 1);
        assert!(!fail.paused);
        assert!(!history.is_paused(&target));
    }

    #[test]
    fn unconfirmed_scene_never_inherits_pause_across_tasks_or_rooms() {
        let mut history = PromotionHistory::default();
        let base = scene("r1", None, 0);
        let task_a = PromotionKey::for_instance(base.clone(), 10_000, 1);
        let a = history.start(task_a.clone());
        history.fail(a).unwrap();
        let b = history.start(task_a.clone());
        assert!(history.fail(b).unwrap().paused);
        assert!(history.is_paused(&task_a));
        // 新任务实例没有确认同场依据，使用独立 scope，不继承。
        let task_b = PromotionKey::for_instance(base.clone(), 10_000, 2);
        assert!(!history.is_paused(&task_b));
        // 同一任务内换连接仍使用同一 scope。
        assert_eq!(PromotionKey::for_instance(base.clone(), 10_000, 1), task_a);
        // 不同房间/平台/目标同样不匹配。
        assert!(!history.is_paused(&key("r2", 10_000)));
        let other_platform =
            PromotionKey::new(SceneIdentity::new("douyu", "r1", Some(100), 0, 0), 10_000);
        assert!(!history.is_paused(&other_platform));
        assert!(!history.is_paused(&key("r1", 250)));

        // 确认房态代次（或可靠开播时间）后可确认同场，跨任务共享暂停记录。
        let confirmed = key("r3", 40_000);
        let a = history.start(confirmed.clone());
        history.fail(a).unwrap();
        let b = history.start(confirmed.clone());
        assert!(history.fail(b).unwrap().paused);
        assert!(history.is_paused(&confirmed));
    }

    #[test]
    fn quick_fallback_two_valid_fallbacks_within_sixty_minutes_pause_first_reason() {
        let mut history = PromotionHistory::default();
        let target = key("r1", 10_000);
        let base = Instant::now();
        let first = history.record_quick_fallback(target.clone(), base);
        assert!(first.recorded);
        assert!(!first.paused);
        assert!(first.pause_reason.is_none());
        assert!(!history.is_paused(&target));
        assert_eq!(history.quick_fallback_at(&target), Some(base));

        let second_at = base + Duration::from_secs(59 * 60);
        let second = history.record_quick_fallback(target.clone(), second_at);
        assert!(second.recorded);
        assert!(second.paused);
        assert_eq!(second.pause_reason, Some(PromotionPause::QuickFallback));
        assert!(history.is_paused(&target));
        assert_eq!(
            history.pause_reason(&target),
            Some(PromotionPause::QuickFallback)
        );
        assert_eq!(history.quick_fallback_at(&target), Some(second_at));

        // 不同目标独立，旧目标暂停不影响新目标。
        let other_target = key("r1", 250);
        assert!(!history.is_paused(&other_target));
        // 确认下播/换场清空暂停与退档时刻。
        history.end_room("r1");
        assert!(!history.is_paused(&target));
        assert_eq!(history.quick_fallback_at(&target), None);
    }

    #[test]
    fn quick_fallback_sixty_minute_boundary_is_inclusive_and_old_record_expires() {
        let mut exact = PromotionHistory::default();
        let target = key("r1", 10_000);
        let base = Instant::now();
        assert!(exact.record_quick_fallback(target.clone(), base).recorded);
        let edge = base + Duration::from_secs(60 * 60);
        let second = exact.record_quick_fallback(target.clone(), edge);
        assert!(second.paused, "恰好 60 分钟应计入同一次暂停窗口");
        assert_eq!(second.pause_reason, Some(PromotionPause::QuickFallback));

        let mut late = PromotionHistory::default();
        assert!(late.record_quick_fallback(target.clone(), base).recorded);
        let too_late = edge + Duration::from_millis(1);
        let second = late.record_quick_fallback(target.clone(), too_late);
        assert!(second.recorded);
        assert!(!second.paused, "超过 60 分钟应丢弃旧记录");
        assert_eq!(late.quick_fallback_at(&target), Some(too_late));
        assert!(!late.is_paused(&target));
        // 新记录重新作为下一次比较基准。
        let third =
            late.record_quick_fallback(target.clone(), too_late + Duration::from_secs(60 * 60));
        assert!(third.paused);
    }

    #[test]
    fn unstable_and_quick_fallback_counts_stay_independent() {
        let mut history = PromotionHistory::default();
        let target = key("r1", 10_000);
        let base = Instant::now();
        // 一次未录稳 + 一次短时退档不得相加触发暂停。
        let first = history.start(target.clone());
        let fail = history.fail(first).unwrap();
        assert_eq!(fail.unstable, 1);
        assert!(!fail.paused);
        assert_eq!(history.unstable(&target), 1);
        let quick = history.record_quick_fallback(target.clone(), base);
        assert!(!quick.paused);
        assert!(!history.is_paused(&target));
        assert_eq!(history.unstable(&target), 1);

        // 后续连接录稳只清未录稳连续次数，不清有效退档记录。
        let second = history.start(target.clone());
        let stable = history.stable(second).unwrap();
        assert!(!stable.paused);
        assert_eq!(history.unstable(&target), 0);
        assert_eq!(history.quick_fallback_at(&target), Some(base));

        // 第二次有效短时退档触发暂停并展示 quick_fallback 原因。
        let quick =
            history.record_quick_fallback(target.clone(), base + Duration::from_secs(15 * 60));
        assert!(quick.paused);
        assert_eq!(quick.pause_reason, Some(PromotionPause::QuickFallback));
        assert_eq!(
            history.pause_reason(&target),
            Some(PromotionPause::QuickFallback)
        );
        assert_eq!(history.unstable(&target), 0);

        // 295 自身达到两次仍单独记账，且不覆盖首次暂停原因。
        let third = history.start(target.clone());
        assert_eq!(history.fail(third).unwrap().unstable, 1);
        let fourth = history.start(target.clone());
        let fail = history.fail(fourth).unwrap();
        assert_eq!(fail.unstable, 2);
        assert!(fail.paused);
        assert_eq!(fail.pause_reason, Some(PromotionPause::QuickFallback));
        assert_eq!(
            history.pause_reason(&target),
            Some(PromotionPause::QuickFallback)
        );
    }

    #[test]
    fn unstable_pause_reason_is_preserved_when_quick_fallback_also_records() {
        let mut history = PromotionHistory::default();
        let target = key("r1", 10_000);
        let base = Instant::now();
        let first = history.start(target.clone());
        history.fail(first).unwrap();
        let second = history.start(target.clone());
        let fail = history.fail(second).unwrap();
        assert!(fail.paused);
        assert_eq!(fail.pause_reason, Some(PromotionPause::Unstable));
        let quick = history.record_quick_fallback(target.clone(), base);
        assert!(quick.paused);
        assert_eq!(quick.pause_reason, Some(PromotionPause::Unstable));
        assert_eq!(
            history.pause_reason(&target),
            Some(PromotionPause::Unstable)
        );
    }

    #[test]
    fn queue_is_fair_by_due_time_one_item_per_room() {
        let now = Instant::now();
        let items = vec![
            QueuedWork {
                room_id: "r3".into(),
                at: now + Duration::from_secs(12),
            },
            QueuedWork {
                room_id: "r1".into(),
                at: now + Duration::from_secs(10),
            },
            QueuedWork {
                room_id: "r2".into(),
                at: now + Duration::from_secs(10),
            },
        ];
        assert_eq!(head_of_queue(&items).unwrap().room_id, "r1");
        let mut rest: Vec<_> = items
            .into_iter()
            .filter(|item| item.room_id != "r1")
            .collect();
        assert_eq!(head_of_queue(&rest).unwrap().room_id, "r2");
        rest.retain(|item| item.room_id != "r2");
        assert_eq!(head_of_queue(&rest).unwrap().room_id, "r3");
        assert!(head_of_queue(&[]).is_none());

        assert_eq!(
            merge_room_work(
                Some(now + Duration::from_secs(20)),
                Some(now + Duration::from_secs(10))
            ),
            Some(now + Duration::from_secs(10))
        );
        assert_eq!(merge_room_work(Some(now), None), Some(now));
        assert_eq!(merge_room_work(None, None), None);
    }
}
