//! Local background polling safeguards, not a claim about SOOP quotas.
//! Only scheduled checks share this gate. User actions and active media never wait on it.
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{sleep_until, Instant},
};
const PER_MINUTE: u64 = 120;
const MIN_GAP_MS: u64 = 500;
static NEXT: Mutex<Option<Instant>> = Mutex::const_new(None);

pub(super) type Deadline = Arc<SyncMutex<Option<std::time::Instant>>>;
pub(super) type Cursor = Arc<SyncMutex<Option<String>>>;

pub(super) fn cooling(deadline: &Deadline) -> Option<std::time::Instant> {
    deadline
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .filter(|until| *until > std::time::Instant::now())
}

pub(super) fn extend(deadline: &Deadline, until: std::time::Instant) -> std::time::Instant {
    let mut current = deadline.lock().unwrap_or_else(|e| e.into_inner());
    let until = current.map_or(until, |old| old.max(until));
    *current = Some(until);
    until
}

/// Count list and station dispatches separately from the per-room outcomes.
/// A single list page may settle hundreds of room states.
#[derive(Default)]
pub(crate) struct Round {
    base: i64,
    cursor: Cursor,
    pub(super) deadline: Deadline,
    pages: AtomicUsize,
    singles: AtomicUsize,
}
impl Round {
    pub(super) fn new(base: i64, cursor: Cursor, deadline: Deadline) -> Self {
        Self {
            base,
            cursor,
            deadline,
            ..Default::default()
        }
    }
    // A failed list must not turn into an unbounded station sweep. Reserve the
    // page requests already spent, and cap recovery at four normal worker groups.
    pub(super) fn recovery_limit(&self) -> usize {
        let slots =
            (self.base.max(0) as u64).saturating_mul(1000) / spacing(PER_MINUTE, MIN_GAP_MS);
        // If pages alone filled the interval, extend this round by one slot
        // (period uses actual request count) instead of starving all stations.
        if slots == 0 {
            return 0;
        }
        (slots as usize)
            .saturating_sub(self.counts().0)
            .clamp(1, 24)
    }
    pub(super) fn rotate<T>(&self, rows: &mut [T], key: impl Fn(&T) -> &str) {
        rows.sort_unstable_by(|a, b| key(a).cmp(key(b)));
        if let Some(last) = self
            .cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
        {
            let next = rows.partition_point(|r| key(r) <= last);
            rows.rotate_left(next);
        }
    }
    pub(super) fn advance(&self, id: &str) {
        *self.cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_owned());
    }
    pub(crate) fn wait_secs(&self) -> Option<u64> {
        cooling(&self.deadline).map(|end| {
            end.saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .div_ceil(1000)
                .max(1) as u64
        })
    }
    pub(crate) fn page(&self) {
        self.pages.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn single(&self) {
        self.singles.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.pages.load(Ordering::Relaxed),
            self.singles.load(Ordering::Relaxed),
        )
    }
}
pub(crate) fn still_enabled(db: &crate::db::Db) -> bool {
    db.get_setting(crate::settings::KEY_MONITOR_INTERVAL)
        .is_ok_and(|setting| setting.and_then(|s| s.parse::<u32>().ok()) != Some(0))
}
fn spacing(rate: u64, gap_ms: u64) -> u64 {
    60_000u64.div_ceil(rate.max(1)).max(gap_ms)
}
pub(crate) async fn pace() {
    let mut slot = NEXT.lock().await;
    if let Some(next) = *slot {
        sleep_until(next).await;
    }
    *slot = Some(Instant::now() + Duration::from_millis(spacing(PER_MINUTE, MIN_GAP_MS)));
}
fn planned(base: u64, requests: usize, elapsed: Duration, rate: u64, gap_ms: u64) -> u64 {
    let k = requests as u64;
    base.max(k.saturating_mul(60).div_ceil(rate.max(1)))
        .max(k.saturating_mul(gap_ms).div_ceil(1000))
        .max(elapsed.as_secs() + u64::from(elapsed.subsec_nanos() > 0))
}
pub(super) fn period(base: i64, requests: usize, elapsed: Duration) -> i64 {
    planned(
        base.max(1) as u64,
        requests,
        elapsed,
        PER_MINUTE,
        MIN_GAP_MS,
    ) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soop_failed_list_rotates_fairly_and_respects_page_cost() {
        for (count, base, limit) in [(50, 5, 9), (100, 30, 24)] {
            let round = Round::new(base, Default::default(), Default::default());
            round.page();
            assert_eq!(round.recovery_limit(), limit);
            let mut rows: Vec<_> = (0..count).map(|i| format!("{i:03}")).collect();
            let mut seen = std::collections::HashSet::new();
            while seen.len() < count {
                rows.reverse();
                round.rotate(&mut rows, String::as_str);
                for id in rows.iter().take(limit.min(count - seen.len())) {
                    assert!(seen.insert(id.clone()));
                    round.advance(id);
                }
            }
            round.advance("002");
            rows.retain(|r| r != "002");
            round.rotate(&mut rows, String::as_str);
            assert_eq!(rows[0], "003");
        }
        let round = Round::new(5, Default::default(), Default::default());
        for _ in 0..10 {
            round.page();
        }
        assert_eq!(round.recovery_limit(), 1);
        assert_eq!(period(5, 11, Duration::ZERO), 6);
        let now = std::time::Instant::now();
        extend(&round.deadline, now + Duration::from_secs(80));
        extend(&round.deadline, now + Duration::from_secs(15));
        assert_eq!(
            cooling(&round.deadline),
            Some(now + Duration::from_secs(80))
        );
        assert_eq!(Round::default().recovery_limit(), 0);
    }
    #[test]
    fn soop_budget_accounts_for_pages_missing_rooms_latency_and_rate() {
        assert_eq!(planned(30, 100, Duration::ZERO, 90, 500), 67);
        assert_eq!(planned(30, 1 + 5, Duration::ZERO, 90, 500), 30);
        assert_eq!(planned(5, 12 + 3, Duration::ZERO, 120, 800), 12);
        assert_eq!(period(5, 5, Duration::from_millis(13001)), 14);
        assert_eq!(period(30, 100, Duration::ZERO), 50);
        assert_eq!(spacing(90, 500), 667);
        let round = Round::default();
        round.page();
        round.page();
        for _ in 0..98 {
            round.single();
        }
        let (pages, singles) = round.counts();
        assert_eq!((pages, singles), (2, 98));
        assert_eq!(period(30, pages + singles, Duration::ZERO), 50);
    }
}
