//! One independently owned account check per login operation and account route.
//! Dropping a view or cancelling an import must never cancel a password submission.
use super::*;
use std::collections::HashSet;
use std::time::Instant;
use tokio::sync::watch;

type Key = (u64, u64);
pub(super) fn key() -> Key {
    (
        account::current_login_operation(ID),
        proxy::manager().revision(ID, Purpose::Account),
    )
}

pub(super) struct Flight {
    pub(super) key: Key,
    result: watch::Sender<Option<Arc<Result<()>>>>,
    rooms: Mutex<HashSet<String>>,
}

impl Flight {
    pub(super) fn affected(&self) -> u32 {
        self.rooms.lock().unwrap_or_else(|e| e.into_inner()).len() as u32
    }
    fn track(&self, room: Option<&str>) {
        if let Some(id) = room {
            self.rooms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_owned());
        }
    }
    async fn wait(&self) -> Result<()> {
        let mut rx = self.result.subscribe();
        let result = rx.wait_for(Option::is_some).await.map_err(|_| stale())?;
        result
            .as_ref()
            .unwrap()
            .as_ref()
            .as_ref()
            .map(|_| ())
            .map_err(|e| AppError::Platform {
                code: e.code(),
                message: e.localized_message(),
            })
    }
}

#[derive(Default)]
struct Checks {
    current: Option<Arc<Flight>>,
    last: Option<(Key, u64, Instant)>,
}
static CHECKS: std::sync::LazyLock<Mutex<Checks>> = std::sync::LazyLock::new(Default::default);

impl Checks {
    fn active(&self, key: Key) -> Option<Arc<Flight>> {
        self.current
            .as_ref()
            .filter(|c| c.key == key && c.result.borrow().is_none())
            .cloned()
    }
    fn start<F: std::future::Future<Output = Result<()>> + Send + 'static>(
        &mut self,
        key: Key,
        business_generation: Option<u64>,
        room: Option<&str>,
        work: impl FnOnce(Arc<Flight>) -> F + Send + 'static,
    ) -> Option<Arc<Flight>> {
        if let Some(flight) = self.active(key) {
            if let Some(generation) = business_generation {
                self.last = Some((key, generation, Instant::now()));
            }
            flight.track(room);
            return Some(flight);
        }
        if let Some(generation) = business_generation {
            if self.last.is_some_and(|(k, g, at)| {
                k == key && g == generation && at.elapsed() < Duration::from_secs(60)
            }) {
                return None;
            }
            self.last = Some((key, generation, Instant::now()));
        }
        let flight = Arc::new(Flight {
            key,
            result: watch::channel(None).0,
            rooms: Mutex::default(),
        });
        flight.track(room);
        self.current = Some(flight.clone());
        let task = flight.clone();
        tokio::spawn(async move {
            let result = Box::pin(work(task.clone())).await;
            task.result.send_replace(Some(Arc::new(result)));
            if let Some(app) = APP.get() {
                account::emit_account_refresh(app);
            }
        });
        Some(flight)
    }
}

pub(super) async fn check(db: &Arc<Db>, app: &AppHandle) -> Result<()> {
    let (db, app) = (db.clone(), app.clone());
    let flight = {
        let mut checks = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
        let key = key();
        checks
            .start(key, None, None, move |flight| async move {
                check_once(&db, &app, &flight).await
            })
            .expect("manual and scheduled checks are never throttled")
    };
    flight.wait().await
}

pub(super) fn checking() -> bool {
    let checks = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
    let key = key();
    checks.active(key).is_some()
}

/// Called outside room password locks and outside the account route scope.
/// Even an already revoked session can join the check which revoked it.
pub(crate) async fn recover(
    generation: u64,
    room: Option<&str>,
) -> std::result::Result<bool, PlatformError> {
    let (key, flight) = {
        let mut checks = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
        let key = key();
        if checks.active(key).is_some()
            || (generation == credential::generation(ID) && credential::is_ok(ID))
        {
            let (Some(app), Some(db)) = (APP.get(), DB.get().and_then(|d| d.upgrade())) else {
                return Ok(false);
            };
            let flight = checks.start(key, Some(generation), room, move |flight| async move {
                check_once(&db, app, &flight).await
            });
            if flight.is_none()
                && checks.current.as_ref().is_some_and(|c| {
                    c.result
                        .borrow()
                        .as_ref()
                        .is_some_and(|result| result.is_err())
                })
            {
                return Err(PlatformError::Network("SOOP 暂时无法验证".into()));
            }
            (key, flight)
        } else {
            (key, None)
        }
    };
    if let Some(flight) = flight {
        let checked = flight.wait().await;
        if checked.is_err() && credential::is_ok(ID) {
            // An inconclusive account check must not install a 30-minute room prohibition.
            return Err(PlatformError::Network("SOOP 暂时无法验证".into()));
        }
    }
    if key != self::key() {
        return Err(PlatformError::Network(
            "SOOP 登录操作已取消或账号已变化".into(),
        ));
    }
    Ok(credential::is_ok(ID) && generation != credential::generation(ID))
}

pub(crate) async fn wait_for_session(room: Option<&str>) {
    if identity_pending() {
        let _ = recover(credential::generation(ID), room).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn soop_concurrent_checks_share_one_result_and_allow_the_next_generation() {
        for success in [true, false] {
            let checks = Arc::new(Mutex::new(Checks::default()));
            let calls = Arc::new(AtomicUsize::new(0));
            let release = Arc::new(tokio::sync::Notify::new());
            let mut clients = Vec::new();
            for index in 0..1032 {
                let (checks, calls, release) = (checks.clone(), calls.clone(), release.clone());
                clients.push(tokio::spawn(async move {
                    let room = (index < 1000).then(|| index.to_string());
                    let mut guard = checks.lock().unwrap();
                    guard
                        .start(
                            (1, 1),
                            room.as_ref().map(|_| 42),
                            room.as_deref(),
                            move |_| async move {
                                calls.fetch_add(1, Ordering::SeqCst);
                                release.notified().await;
                                if success {
                                    Ok(())
                                } else {
                                    Err(required())
                                }
                            },
                        )
                        .unwrap()
                }));
            }
            let mut flights: Vec<_> = futures_util::future::join_all(clients)
                .await
                .into_iter()
                .map(|r| r.unwrap())
                .collect();
            let first = flights.remove(0);
            assert!(flights.iter().all(|c| Arc::ptr_eq(c, &first)));
            assert_eq!(first.affected(), 1000);
            let dropped = tokio::spawn(async move { first.wait().await });
            dropped.abort();
            release.notify_one();
            let results = futures_util::future::join_all(flights.iter().map(|f| f.wait())).await;
            assert!(results.iter().all(|r| if success {
                r.is_ok()
            } else {
                r.as_ref().unwrap_err().code() == "soop_login"
            }));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let mut checks = checks.lock().unwrap();
            assert!(checks.active((1, 1)).is_none());
            assert!(checks
                .start((1, 1), Some(42), None, |_| async { panic!("throttled") })
                .is_none());
            assert!(checks
                .start((1, 1), Some(43), None, |_| async { Ok(()) })
                .is_some());
            assert!(checks.active((2, 1)).is_none());
            assert!(checks.active((1, 2)).is_none());
        }
    }
}
