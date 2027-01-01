//! Business requests only signal a suspect session. The platform's account
//! probe decides expiry, never a CDN rejection or a failed media download.
use crate::{credential, db::Db, platform::PlatformError};
use futures_util::{
    future::{BoxFuture, Shared},
    FutureExt,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tauri::AppHandle;

static RUNTIME: OnceLock<(AppHandle, Arc<Db>)> = OnceLock::new();
pub(crate) fn init(app: &AppHandle, db: &Arc<Db>) {
    let _ = RUNTIME.set((app.clone(), db.clone()));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Session {
    pub(crate) identity: u64,
    generation: u64,
    pub(crate) logged_in: bool,
}

impl Session {
    pub(crate) fn capture(platform: &str) -> Self {
        // Capture the committed account and generation atomically with login/logout.
        let _guard = slot(platform).map(|_| super::credential_write_guard());
        Self {
            identity: identity(platform),
            generation: credential::generation(platform),
            logged_in: credential::is_ok(platform),
        }
    }

    pub(crate) fn check_identity(self, platform: &str) -> Result<(), PlatformError> {
        if self.identity == identity(platform) {
            Ok(())
        } else {
            Err(PlatformError::AccountChanged)
        }
    }

    fn changed_to_valid(self, next: Self) -> bool {
        self.identity == next.identity && self.generation != next.generation && next.logged_in
    }

    pub(crate) fn check_replay(self, platform: &str) -> Result<(), PlatformError> {
        if self.changed_to_valid(Self::capture(platform)) {
            Ok(())
        } else {
            Err(PlatformError::AccountChanged)
        }
    }
}

type Check = Shared<BoxFuture<'static, ()>>;
struct Flight {
    session: Session,
    done: Check,
    started: Instant,
}
const REPLAY_LIMIT: usize = 6;
struct Slot {
    identity: AtomicU64,
    active: Mutex<Option<Flight>>,
    retries: tokio::sync::Semaphore,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            identity: AtomicU64::new(0),
            active: Mutex::new(None),
            retries: tokio::sync::Semaphore::new(REPLAY_LIMIT),
        }
    }
}
static SLOTS: std::sync::LazyLock<[Slot; 4]> = std::sync::LazyLock::new(Default::default);

impl Slot {
    /// Detached so cancelling the first caller cannot interrupt a ticket exchange.
    fn join(
        &self,
        session: Session,
        current: impl Fn() -> Session,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<Check> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if current() != session {
            return None;
        }
        if let Some(flight) = active.as_ref() {
            if flight.session == session
                && (flight.done.peek().is_none()
                    || flight.started.elapsed() < Duration::from_secs(60))
            {
                return Some(flight.done.clone());
            }
        }
        let task = tokio::spawn(work);
        let done = async move {
            if task.await.is_err() {
                tracing::warn!("账号复验任务中断");
            }
        }
        .boxed()
        .shared();
        *active = Some(Flight {
            session,
            done: done.clone(),
            started: Instant::now(),
        });
        Some(done)
    }

    async fn recover(
        &self,
        session: Session,
        current: impl Fn() -> Session,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<tokio::sync::SemaphorePermit<'_>> {
        if !session.logged_in {
            return None;
        }
        if let Some(done) = self.join(session, &current, work) {
            done.await;
        }
        if !session.changed_to_valid(current()) {
            return None;
        }
        let permit = self.retries.acquire().await.ok()?;
        session.changed_to_valid(current()).then_some(permit)
    }
}

fn slot(platform: &str) -> Option<(&'static str, &'static Slot)> {
    match platform {
        "bilibili" => Some(("bilibili", &SLOTS[0])),
        "douyu" => Some(("douyu", &SLOTS[1])),
        "douyin" => Some(("douyin", &SLOTS[2])),
        "huya" => Some(("huya", &SLOTS[3])),
        _ => None,
    }
}

// Opening or cancelling a login dialog must not invalidate the current account.
pub(crate) fn replaced_locked(platform: &str) {
    if let Some((_, slot)) = slot(platform) {
        slot.identity.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) fn identity(platform: &str) -> u64 {
    slot(platform).map_or(0, |(_, slot)| slot.identity.load(Ordering::SeqCst))
}

pub(crate) fn signal(platform: &str, err: &PlatformError, follows: bool) -> bool {
    if matches!(err, PlatformError::PageAccessDenied(401 | 403)) {
        return platform == "huya";
    }
    let PlatformError::Upstream { code, message } = err else {
        return false;
    };
    if err.is_rate_limited() || err.is_risk_blocked() || slot(platform).is_none() {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    matches!(
        (platform, *code),
        ("bilibili", -101) | ("huya", 905) | ("douyin", 8 | 20003)
    ) || (follows && platform == "douyu" && *code == -1)
        || (matches!(code, 401 | 403) && (follows || platform != "huya"))
        || [
            "未登录",
            "登录态失效",
            "请登录",
            "not login",
            "doesn't login",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

async fn verify(platform: &'static str, session: Session) {
    let Some((app, db)) = RUNTIME.get() else {
        return;
    };
    if session != Session::capture(platform) {
        return;
    }
    let result = match platform {
        "bilibili" => super::recover_bilibili(db, app).await,
        "douyu" => crate::douyu_auth::revalidate_inner(db, app, true).await,
        "huya" => crate::huya_auth::revalidate_inner(db, app, true).await,
        "douyin" => crate::douyin_auth::revalidate_inner(db, app, true).await,
        _ => return,
    };
    if let Err(err) = result {
        tracing::warn!(platform, code = err.code(), "业务触发的账号复验未完成");
    }
}

// Only replay requests for the same account after a real credential change.
pub(crate) async fn recover(
    platform: &str,
    session: Session,
) -> Option<tokio::sync::SemaphorePermit<'static>> {
    let (platform, slot) = slot(platform)?;
    slot.recover(
        session,
        || Session::capture(platform),
        verify(platform, session),
    )
    .await
}

pub(crate) async fn follow<T, F, Fut>(platform: &str, fetch: F) -> Result<T, PlatformError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, PlatformError>>,
{
    let Some((platform, slot)) = slot(platform) else {
        return fetch().await;
    };
    follow_with(
        platform,
        slot,
        || Session::capture(platform),
        |s| verify(platform, s),
        fetch,
    )
    .await
}

async fn follow_with<T, Fut, Work>(
    platform: &str,
    slot: &Slot,
    current: impl Fn() -> Session,
    verify: impl FnOnce(Session) -> Work,
    fetch: impl Fn() -> Fut,
) -> Result<T, PlatformError>
where
    Fut: Future<Output = Result<T, PlatformError>>,
    Work: Future<Output = ()> + Send + 'static,
{
    let session = current();
    let mut result = fetch().await;
    if result.as_ref().is_err_and(|e| signal(platform, e, true)) {
        if let Some(_permit) = slot.recover(session, &current, verify(session)).await {
            result = fetch().await;
        }
    }
    if session.identity != current().identity {
        return Err(PlatformError::AccountChanged);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    const INITIAL: Session = Session {
        identity: 1,
        generation: 1,
        logged_in: true,
    };
    const PLATFORMS: [(&str, i64); 4] = [
        ("bilibili", -101),
        ("douyu", -1),
        ("douyin", 8),
        ("huya", 905),
    ];

    fn rejection(code: i64) -> PlatformError {
        PlatformError::Upstream {
            code,
            message: String::new(),
        }
    }

    #[test]
    fn only_account_signals_can_schedule_checks() {
        for (platform, code) in PLATFORMS {
            assert!(signal(platform, &rejection(code), true));
            for code in [412, 429, -352, 10011, 10012, 10013, 500, 22115] {
                assert!(!signal(platform, &rejection(code), true));
            }
            assert!(!signal(
                platform,
                &PlatformError::Network("timeout".into()),
                true
            ));
            assert!(!signal(
                platform,
                &PlatformError::Upstream {
                    code,
                    message: "访问频繁，请登录".into()
                },
                true
            ));
        }
        for code in [401, 403] {
            assert!(signal(
                "huya",
                &PlatformError::PageAccessDenied(code),
                false
            ));
            assert!(!signal("huya", &rejection(code.into()), false));
        }
        assert!(!signal("huya", &rejection(403), false)); // CDN quality probe
        assert!(!signal("douyu", &rejection(-1), false));
        assert!(!signal("soop", &rejection(403), true));
    }

    // Run the actual retry path. Only the platform response and account
    // publication are simulated. No user cookies or external requests.
    async fn wave(platform: &'static str, code: i64, next: Session, replay: bool) {
        const N: usize = 1000;
        let slot = Arc::new(Slot::default());
        let state = Arc::new(Mutex::new(INITIAL));
        let checks = Arc::new(AtomicUsize::new(0));
        let in_use = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(tokio::sync::Barrier::new(N));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..N {
            let (slot, state, checks, in_use, peak, start) = (
                slot.clone(),
                state.clone(),
                checks.clone(),
                in_use.clone(),
                peak.clone(),
                start.clone(),
            );
            tasks.spawn(async move {
                let write = state.clone();
                let attempts = AtomicUsize::new(0);
                let result = follow_with(
                    platform,
                    &slot,
                    || *state.lock().unwrap(),
                    move |_| async move {
                        checks.fetch_add(1, SeqCst);
                        tokio::task::yield_now().await;
                        *write.lock().unwrap() = next;
                    },
                    || async {
                        if attempts.fetch_add(1, SeqCst) == 0 {
                            start.wait().await;
                            return Err(rejection(code));
                        }
                        peak.fetch_max(in_use.fetch_add(1, SeqCst) + 1, SeqCst);
                        tokio::task::yield_now().await;
                        in_use.fetch_sub(1, SeqCst);
                        Ok(())
                    },
                )
                .await;
                assert_eq!(
                    matches!(result, Err(PlatformError::AccountChanged)),
                    next.identity != INITIAL.identity
                );
                (result.is_ok(), attempts.load(SeqCst))
            });
        }
        let mut count = 0;
        while let Some(result) = tasks.join_next().await {
            assert_eq!(result.unwrap(), (replay, if replay { 2 } else { 1 }));
            count += 1;
        }
        assert_eq!(count, N);
        assert_eq!(checks.load(SeqCst), 1);
        assert!(peak.load(SeqCst) <= REPLAY_LIMIT);
        assert_eq!(slot.retries.available_permits(), REPLAY_LIMIT);
        assert_eq!(peak.load(SeqCst) > 0, replay);
        println!(
            "{platform} next={next:?} rooms={count} checks=1 replay={replay} peak={}",
            peak.load(SeqCst)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_short_ticket_suspension_preserves_login_and_resumes_injection() {
        // 单独进程内使用内存库，避免改变其他并行测试看到的全局登录态。
        const CHILD: &str = "OMNIREC_TEST_SUSPEND_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "account::recovery::tests::simultaneous_short_ticket_suspension_preserves_login_and_resumes_injection"])
                .env(CHILD, "1").status().unwrap();
            assert!(status.success());
            return;
        }
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        for platform in ["douyu", "huya"] {
            let url = format!("https://www.{platform}.com/");
            let row = {
                let _guard = crate::account::credential_write_guard();
                crate::account::store_account_locked(
                    &db,
                    platform,
                    "fixture=short",
                    &crate::account::Account {
                        uid: "123".into(),
                        name: "fixture".into(),
                        avatar: None,
                    },
                    None,
                )
                .unwrap()
            };
            let original = Session::capture(platform);
            assert!(original.logged_in);
            assert!(credential::cookie_for_url(&url).is_some());
            let checks = Arc::new(AtomicUsize::new(0));
            let barrier = Arc::new(tokio::sync::Barrier::new(1000));
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..1000 {
                let db = db.clone();
                let (barrier, checks, row) = (barrier.clone(), checks.clone(), row.clone());
                tasks.spawn(async move {
                    let (_, slot) = slot(platform).unwrap();
                    let session = Session::capture(platform);
                    barrier.wait().await;
                    let permit = slot
                        .recover(session, || Session::capture(platform), async move {
                            checks.fetch_add(1, SeqCst);
                            assert!(crate::account::suspend_current(
                                &db,
                                &row,
                                session.generation
                            ));
                        })
                        .await;
                    assert!(permit.is_none());
                });
            }
            while let Some(result) = tasks.join_next().await {
                result.unwrap();
            }
            assert_eq!(checks.load(SeqCst), 1);
            assert!(credential::is_suspended(platform));
            assert!(!Session::capture(platform).logged_in);
            assert!(credential::cookie_for_url(&url).is_none());
            let stored = db
                .credentials()
                .unwrap()
                .into_iter()
                .find(|item| item.platform == platform)
                .unwrap();
            assert_eq!(stored.status, "suspended");
            assert_eq!(stored.updated_at, row.updated_at);
            credential::remove(platform);
            credential::try_load_from_db(&db).unwrap();
            assert!(credential::is_suspended(platform));
            assert!(!Session::capture(platform).logged_in);
            assert!(credential::cookie_for_url(&url).is_none());
            assert_eq!(crate::account::info_for_row(&db, &stored).status, "ok");
            assert_eq!(
                crate::account::info_for_row(&db, &stored)
                    .refresh_status
                    .outcome,
                "suspended"
            );
            {
                let _guard = crate::account::credential_write_guard();
                assert!(db
                    .update_credential_profile(
                        platform,
                        "ok",
                        &stored.account_name,
                        None,
                        stored.updated_at
                    )
                    .unwrap());
                credential::set_status(platform, "ok");
            }
            credential::try_load_from_db(&db).unwrap();
            assert!(credential::cookie_for_url(&url).is_some());
            assert!(original.changed_to_valid(Session::capture(platform)));
            assert!(!crate::account::suspend_current(
                &db,
                &row,
                original.generation
            ));
            {
                let _guard = crate::account::credential_write_guard();
                replaced_locked(platform);
                credential::remove(platform);
            }
            assert!(original.check_identity(platform).is_err());
            assert!(!credential::is_suspended(platform));
            assert!(credential::cookie_for_url(&url).is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_launch_uses_replayed_plan_without_outer_refetch() {
        use crate::{
            broker::RoutedPlan,
            platform::StreamPlan,
            proxy::{Purpose, Route},
            recorder::launch_generation,
        };
        for (platform, _) in PLATFORMS {
            let slot = Arc::new(Slot::default());
            let plan = Arc::new(RoutedPlan::for_test(
                StreamPlan {
                    groups: vec![],
                    qualities: vec![],
                },
                Route::new(platform, Purpose::Media, None, true, 1, None),
            ));
            let valid = Session {
                generation: plan.credential_generation(),
                ..INITIAL
            };
            let old = Session {
                generation: valid.generation.wrapping_sub(1),
                ..INITIAL
            };
            let state = Arc::new(Mutex::new(old));
            let checks = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let barrier = Arc::new(tokio::sync::Barrier::new(1000));
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..1000 {
                let (slot, state, checks, peak, barrier, plan) = (
                    slot.clone(),
                    state.clone(),
                    checks.clone(),
                    peak.clone(),
                    barrier.clone(),
                    plan.clone(),
                );
                tasks.spawn(async move {
                    barrier.wait().await;
                    let write = state.clone();
                    let _permit = slot
                        .recover(old, || *state.lock().unwrap(), async move {
                            checks.fetch_add(1, SeqCst);
                            tokio::task::yield_now().await;
                            *write.lock().unwrap() = valid;
                        })
                        .await
                        .unwrap();
                    peak.fetch_max(REPLAY_LIMIT - slot.retries.available_permits(), SeqCst);
                    tokio::task::yield_now().await;
                    let current = state.lock().unwrap().generation;
                    launch_generation(old.generation, Some(&plan), current).is_none()
                });
            }
            let mut refetches = 0;
            while let Some(result) = tasks.join_next().await {
                refetches += usize::from(result.unwrap());
            }
            assert_eq!(refetches, 0);
            assert_eq!(checks.load(SeqCst), 1);
            assert!((1..=REPLAY_LIMIT).contains(&peak.load(SeqCst)));
            assert_eq!(slot.retries.available_permits(), REPLAY_LIMIT);
            assert!(launch_generation(old.generation, None, valid.generation).is_none());
            assert!(launch_generation(
                old.generation,
                Some(&plan),
                valid.generation.wrapping_add(1)
            )
            .is_none());
            println!(
                "{platform} launches=1000 checks=1 outer_refetches={refetches} peak={}",
                peak.load(SeqCst)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_expiry_and_recovery_four_platforms() {
        let renewed = Session {
            generation: 2,
            ..INITIAL
        };
        for (next, replay) in [
            (
                Session {
                    logged_in: false,
                    ..renewed
                },
                false,
            ),
            (renewed, true),
            (INITIAL, false),
            (
                Session {
                    identity: 2,
                    ..renewed
                },
                false,
            ),
        ] {
            let waves = PLATFORMS.map(|(platform, code)| wave(platform, code, next, replay));
            tokio::time::timeout(
                Duration::from_secs(30),
                futures_util::future::join_all(waves),
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn cancelled_leader_and_rejected_replay_never_start_a_second_check() {
        let slot = Slot::default();
        let generation = Arc::new(Mutex::new(INITIAL));
        let write = generation.clone();
        let start = Arc::new(tokio::sync::Notify::new());
        let unblock = start.clone();
        let current = || *generation.lock().unwrap();
        let first = slot
            .join(INITIAL, current, async move {
                unblock.notified().await;
                write.lock().unwrap().generation += 1;
            })
            .unwrap();
        drop(first);
        let calls = AtomicUsize::new(0);
        let request = follow_with(
            "douyu",
            &slot,
            current,
            |_| async { panic!("duplicate") },
            || async {
                calls.fetch_add(1, SeqCst);
                start.notify_one();
                Err::<(), _>(rejection(-1))
            },
        );
        assert!(request.await.is_err());
        assert_eq!(calls.load(SeqCst), 2);
        let disabled = Session {
            logged_in: false,
            ..INITIAL
        };
        assert!(slot
            .recover(disabled, || disabled, async { panic!("anonymous") })
            .await
            .is_none());
    }

    #[tokio::test]
    async fn waiting_replays_cancel_on_logout() {
        let slot = Slot::default();
        let all = slot
            .retries
            .acquire_many(REPLAY_LIMIT as u32)
            .await
            .unwrap();
        let state = Mutex::new(Session {
            generation: 2,
            ..INITIAL
        });
        let work = slot.recover(INITIAL, || *state.lock().unwrap(), async {
            panic!("already recovered")
        });
        tokio::pin!(work);
        assert!(futures_util::poll!(&mut work).is_pending());
        state.lock().unwrap().logged_in = false;
        drop(all);
        assert!(work.await.is_none());
    }
}
