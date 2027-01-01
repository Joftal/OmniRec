//! Local background polling safeguards, not a claim about SOOP quotas.
//! Only scheduled checks share this gate. User actions and active media never wait on it.
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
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

/// Count list requests and queued reviews separately from actual observations.
/// A single list page may settle hundreds of room states.
#[derive(Default)]
pub(crate) struct Round {
    base: i64,
    pub(super) cursor: Cursor,
    pub(super) deadline: Deadline,
    pages: AtomicUsize,
    queued: AtomicUsize,
    pub(super) owner: u64,
}
impl Round {
    pub(super) fn new(base: i64, owner: u64, cursor: Cursor, deadline: Deadline) -> Self {
        Self {
            base,
            owner,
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
        // Even a slow paginated list must allow one station to make progress.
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
    pub(super) fn list_cost(&self, elapsed: Duration) -> Option<(usize, Duration)> {
        let pages = self.pages.load(Ordering::Relaxed);
        (pages > 0).then_some((pages, elapsed))
    }

    pub(super) fn enqueue(
        &self,
        rooms: &[omnirec_ipc::RoomRecord],
        reporter: &super::BatchReporter,
    ) {
        let review = self.review(rooms.len());
        for room in rooms {
            reporter.send(&room.id, super::Outcome::SoopReview(review));
        }
    }

    fn review(&self, count: usize) -> Review {
        self.queued.fetch_add(count, Ordering::Relaxed);
        // 名单每轮优先使用实际页数的名额，剩余名额用于单房。只用于估计房态有效期。
        let capacity = (self.base.max(1) as u64 * 1000 / spacing(PER_MINUTE, MIN_GAP_MS))
            .saturating_sub(self.counts().0 as u64)
            .max(1);
        Review {
            owner: self.owner,
            period: self
                .base
                .max((count as u64 * self.base.max(1) as u64).div_ceil(capacity) as i64),
        }
    }
    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.pages.load(Ordering::Relaxed),
            self.queued.load(Ordering::Relaxed),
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
pub(super) fn advance(cursor: &Cursor, id: &str) {
    *cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_owned());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Review {
    pub owner: u64,
    pub period: i64,
}

pub(super) fn owner() -> Option<u64> {
    super::soop_batch_ready().then(crate::soop_auth::identity)
}

// 匿名房和登录后的缺项补查都只提前领取一拍的名额。其余房间留在调度表，按原到期时间轮转，
// 不在限速锁上挂成百上千个任务。已开始的网络请求不占等待名额。
#[derive(Default)]
pub(super) struct Stations {
    waiting: Vec<(String, u64, Arc<AtomicBool>)>,
}

pub(super) struct Ticket(Arc<AtomicBool>);

impl Stations {
    pub fn queue<'a>(
        &mut self,
        rooms: &'a [omnirec_ipc::RoomRecord],
        schedule: &HashMap<String, super::Schedule>,
        now: std::time::Instant,
        period: i64,
        owner: Option<u64>,
    ) -> HashMap<&'a str, super::QueueSlot> {
        self.waiting.retain(|(_, _, pending)| {
            pending.load(Ordering::Acquire) && Arc::strong_count(pending) > 1
        });
        let capacity =
            (super::TICK.as_millis() as usize).div_ceil(spacing(PER_MINUTE, MIN_GAP_MS) as usize);
        let mut free = capacity.saturating_sub(self.waiting.len());
        let mut active = 0;

        let mut due = Vec::new();
        for room in rooms
            .iter()
            .filter(|r| r.platform == "soop" && !r.monitor_paused)
        {
            if let Some(entry) = schedule.get(&room.id) {
                if entry.inflight && entry.single_started.is_some() {
                    active += 1;
                }
                let review = entry.soop_review.filter(|r| Some(r.owner) == owner);
                let eligible = owner.is_none()
                    || review.is_some()
                    || super::superseded_recheck_ready(entry, now);
                if eligible && !entry.inflight && entry.next_at <= now {
                    due.push((
                        entry.next_at,
                        room.id.as_str(),
                        review.map_or(period, |r| r.period),
                    ));
                }
            }
        }
        // 已登录时保留原有六路单查上限。等待限速的请求已经算在 active 内。
        if owner.is_some() {
            free = free.min(super::FOLLOW_SINGLE_LIMIT.saturating_sub(active));
        }
        due.sort_unstable();
        due.into_iter()
            .enumerate()
            .map(|(index, (_, id, period))| {
                let position = (index + 1).saturating_sub(free);
                (
                    id,
                    super::QueueSlot {
                        admitted: index < free,
                        position: (position > 0).then_some(position),
                        wait_secs: position.div_ceil(capacity) as i64,
                        period,
                    },
                )
            })
            .collect()
    }

    pub fn reserve(&mut self, id: &str, token: u64) -> Ticket {
        let pending = Arc::new(AtomicBool::new(true));
        self.waiting.push((id.to_owned(), token, pending.clone()));
        Ticket(pending)
    }

    pub fn cancel_waiting(
        &mut self,
        schedule: &mut HashMap<String, super::Schedule>,
        stats: &super::MonitorStats,
    ) {
        for (id, token, pending) in self.waiting.drain(..) {
            if !pending.swap(false, Ordering::AcqRel) {
                continue;
            }
            if let Some(s) = schedule
                .get_mut(&id)
                .filter(|s| s.inflight_token == token && !s.discard_inflight)
            {
                s.inflight = false;
                s.inflight_token = 0;
                s.single_started = None;
                stats.forget_room(&id);
            }
        }
    }
}

impl Ticket {
    pub async fn start(&self, expected: Option<u64>) -> bool {
        self.start_with(&NEXT, || owner() != expected).await
    }

    async fn start_with(
        &self,
        gate: &Mutex<Option<Instant>>,
        changed: impl FnOnce() -> bool,
    ) -> bool {
        pace_if(gate, || !changed() && self.0.swap(false, Ordering::AcqRel)).await
    }
}

async fn pace_if(gate: &Mutex<Option<Instant>>, claim: impl FnOnce() -> bool) -> bool {
    let mut slot = gate.lock().await;
    if let Some(next) = *slot {
        sleep_until(next).await;
    }
    if !claim() {
        return false;
    }
    *slot = Some(Instant::now() + Duration::from_millis(spacing(PER_MINUTE, MIN_GAP_MS)));
    true
}

pub(crate) async fn pace() {
    pace_if(&NEXT, || true).await;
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

    #[tokio::test]
    async fn soop_login_skips_waiting_requests_without_spending_list_slots() {
        use crate::monitor::{BatchState, MonitorStats, Schedule};
        let gate = Mutex::new(None);
        let mut state = BatchState::new();
        let stats = MonitorStats::new();
        let mut schedule: HashMap<_, _> = ["started", "waiting", "obsolete"]
            .into_iter()
            .map(|id| {
                (
                    id.to_owned(),
                    Schedule {
                        inflight: true,
                        inflight_token: if id == "obsolete" { 2 } else { 1 },
                        single_started: Some(std::time::Instant::now()),
                        ..Default::default()
                    },
                )
            })
            .collect();
        state.sync_soop_mode(None, &mut schedule, &stats, std::time::Instant::now());
        let started = state.soop_stations.reserve("started", 1);
        assert!(started.start_with(&gate, || false).await);
        let earliest = gate.lock().await.unwrap();
        let waiting = state.soop_stations.reserve("waiting", 1);
        let obsolete = state.soop_stations.reserve("obsolete", 1);
        // 第一个请求已经发出，后续两个正在同一限速锁上等待，此时登录恢复。
        let a = waiting.start_with(&gate, || false);
        let b = obsolete.start_with(&gate, || false);
        tokio::pin!(a, b);
        assert!(futures_util::poll!(&mut a).is_pending());
        assert!(futures_util::poll!(&mut b).is_pending());
        state.sync_soop_mode(Some(1), &mut schedule, &stats, std::time::Instant::now());
        assert!(schedule["started"].inflight);
        assert!(!schedule["waiting"].inflight);
        assert_eq!(schedule["obsolete"].inflight_token, 2);
        // 撤销的两项都不能推进下一次请求时间，即使登录状态又发生变化。
        assert!(!a.await);
        assert!(!b.await);
        assert_eq!(*gate.lock().await, Some(earliest));
        assert!(pace_if(&gate, || Instant::now() >= earliest).await);
        let before = *gate.lock().await;
        let fresh = state.soop_stations.reserve("fresh", 3);
        assert!(!fresh.start_with(&gate, || true).await);
        assert_eq!(*gate.lock().await, before);
    }
    #[test]
    fn soop_failed_list_rotates_fairly_and_respects_page_cost() {
        for (count, base, limit) in [(50, 5, 9), (100, 30, 24)] {
            let round = Round::new(base, 1, Default::default(), Default::default());
            round.page();
            assert_eq!(round.recovery_limit(), limit);
            let mut rows: Vec<_> = (0..count).map(|i| format!("{i:03}")).collect();
            let mut seen = std::collections::HashSet::new();
            while seen.len() < count {
                rows.reverse();
                round.rotate(&mut rows, String::as_str);
                for id in rows.iter().take(limit.min(count - seen.len())) {
                    assert!(seen.insert(id.clone()));
                    advance(&round.cursor, id);
                }
            }
            advance(&round.cursor, "002");
            rows.retain(|r| r != "002");
            round.rotate(&mut rows, String::as_str);
            assert_eq!(rows[0], "003");
        }
        let round = Round::new(5, 1, Default::default(), Default::default());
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
        let round = Round::new(30, 1, Default::default(), Default::default());
        round.page();
        round.page();
        assert_eq!(round.review(98).period, 51);
        assert_eq!(round.counts(), (2, 98));
        let (pages, elapsed) = round.list_cost(Duration::from_secs(1)).unwrap();
        assert_eq!(period(30, pages, elapsed), 30);
    }
}
