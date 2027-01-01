//! 同一个单查令牌只结算一次。只为实际在途的关注房保留接收端，
//! 新一拍命中时立即使用在播结果，缺项或整批失败时继续原来的单查。
use super::*;
use tokio::sync::watch;

#[derive(Clone)]
pub(super) struct Hit {
    pub started: Instant,
    pub room: Arc<omnirec_ipc::RoomRecord>,
    pub info: Arc<RoomInfo>,
}

#[derive(Clone)]
enum State {
    Checking,
    WaitingForList,
    Live(Hit),
    Settled,
}

pub(super) struct Probe {
    rx: watch::Receiver<State>,
    tx: watch::Sender<State>,
}

#[derive(Default)]
pub(super) struct Active(HashMap<String, (u64, u64, watch::Sender<State>)>);

impl Active {
    pub fn register(&mut self, id: &str, token: u64, account: u64) -> Probe {
        self.0.retain(|_, (_, _, tx)| !tx.is_closed());
        let (tx, rx) = watch::channel(State::Checking);
        self.0.insert(id.to_owned(), (token, account, tx.clone()));
        Probe { rx, tx }
    }

    pub fn overlap(
        &self,
        room: &omnirec_ipc::RoomRecord,
        entry: &Schedule,
        account: u64,
    ) -> Option<Overlap> {
        if !entry.inflight || entry.discard_inflight || entry.single_started.is_none() {
            return None;
        }
        let (token, owner, tx) = self.0.get(&room.id)?;
        if *token != entry.inflight_token || *owner != account || tx.is_closed() {
            return None;
        }
        tx.send_if_modified(|state| {
            if !matches!(state, State::Checking) {
                return false;
            }
            *state = State::WaitingForList;
            true
        })
        .then(|| Overlap {
            room: Arc::new(room.clone()),
            account,
            tx: tx.clone(),
        })
    }
}

pub(super) struct Overlap {
    pub room: Arc<omnirec_ipc::RoomRecord>,
    account: u64,
    tx: watch::Sender<State>,
}

impl Overlap {
    pub fn publish(
        &self,
        account: u64,
        started: Instant,
        live: &crate::platform::douyin_follow::DouyinLiveFollow,
    ) {
        if account == self.account {
            let info = crate::platform::douyin_follow::live_follow_to_room_info(
                live,
                Some(&self.room),
                None,
                None,
            );
            self.tx.send_replace(State::Live(Hit {
                started,
                room: self.room.clone(),
                info: Arc::new(info),
            }));
        }
    }
}

impl Drop for Overlap {
    fn drop(&mut self) {
        // 未发车、接口报错、取消和 panic 均不能让已经完成的单查永远等名单。
        self.tx.send_if_modified(|state| {
            if !matches!(state, State::WaitingForList) {
                return false;
            }
            *state = State::Checking;
            true
        });
    }
}

pub(super) enum Resolution<T> {
    Single(T),
    Live(Hit),
}

impl Probe {
    pub async fn resolve<T>(
        &mut self,
        single: impl std::future::Future<Output = T>,
    ) -> Resolution<T> {
        // 仅仲裁网络结果，不取消已经开始的落库或录制操作。
        let result = tokio::select! {
            biased;
            Ok(hit) = self.rx.wait_for(|s| matches!(s, State::Live(_))) => {
                if let State::Live(hit) = &*hit {return Resolution::Live(hit.clone());}
                unreachable!()
            }
            result = single => result,
        };
        // 同拍快速返回的单查也要等本次列表作出判断，不能提前累计取关。
        if let Ok(state) = self
            .rx
            .wait_for(|s| !matches!(s, State::WaitingForList))
            .await
        {
            if let State::Live(hit) = &*state {
                return Resolution::Live(hit.clone());
            }
        }
        Resolution::Single(result)
    }

    // 单查落库、取流或开录时可能又到一次批查。结束登记与 overlap 共用
    // watch 写锁，确保要么接到本轮名单，要么本次单查已经结算。
    async fn finish(mut self) -> Option<Hit> {
        loop {
            let mut hit = None;
            if self.tx.send_if_modified(|state| {
                if matches!(state, State::WaitingForList) {
                    return false;
                }
                if let State::Live(value) = std::mem::replace(state, State::Settled) {
                    hit = Some(value);
                }
                true
            }) {
                return hit;
            }
            let _ = self
                .rx
                .wait_for(|s| !matches!(s, State::WaitingForList))
                .await;
        }
    }
}

// 这些字段只随本次单查存活，不把整个平台的调度表带进异步任务。
pub(super) struct Dispatch {
    gate: DouyinProbes,
    account: u64,
    identity: CheckIdentity,
    token: u64,
    review: bool,
    unfollow_misses: Arc<Mutex<HashMap<String, u32>>>,
    missing: Arc<Mutex<HashMap<String, u32>>>,
    probe: Probe,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl Dispatch {
    pub fn new(
        state: &mut BatchState,
        id: &str,
        entry: &Schedule,
        account: u64,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        let token = entry.inflight_token;
        Self {
            gate: state.douyin_probes.clone(),
            account,
            identity: CheckIdentity {
                epoch: entry.epoch,
                generation: entry.check_generation,
            },
            token,
            review: entry.douyin_review.is_some(),
            unfollow_misses: state.unfollow_misses.clone(),
            missing: state.missing.clone(),
            probe: state.active_probes.register(id, token, account),
            _slot: slot,
        }
    }

    pub async fn run(
        self,
        app: &AppHandle,
        db: &Db,
        broker: &Arc<StreamBroker>,
        recorder: &Arc<Recorder>,
        room: &omnirec_ipc::RoomRecord,
        stats: &MonitorStats,
    ) -> Outcome {
        let account = self.account;
        let identity = self.identity;
        let gate = self.gate.clone();
        let fetch = async {
            if gate.cooling(Instant::now()).is_some() {
                return None;
            }
            let result = fetch_room_info_fresh(broker, room).await;
            if let Err(err) = &result {
                if account == crate::account::recovery::identity("douyin") {
                    gate.observe(err, Instant::now());
                }
            }
            Some(result)
        };
        self.settle(
            db,
            room,
            stats,
            fetch,
            |response| {
                check_room_with_live(app, db, broker, recorder, room, identity, account, response)
            },
            |hit| async move {
                let source = ObservationSource::FollowBatch(hit.started, identity.epoch, account);
                check_room_info_deferred(
                    app,
                    db,
                    broker,
                    recorder,
                    &hit.room,
                    hit.info,
                    (source, identity.generation),
                )
                .await
            },
        )
        .await
    }

    pub(super) async fn settle<T, Single, Batch>(
        self,
        db: &Db,
        room: &omnirec_ipc::RoomRecord,
        stats: &MonitorStats,
        fetch: impl std::future::Future<Output = Option<T>>,
        apply_single: impl FnOnce(T) -> Single,
        apply_batch: impl FnOnce(Hit) -> Batch,
    ) -> Outcome
    where
        Single: std::future::Future<Output = (Outcome, Option<bool>)>,
        Batch: std::future::Future<Output = Outcome>,
    {
        let Self {
            identity,
            account,
            token,
            review,
            mut probe,
            missing,
            unfollow_misses,
            _slot,
            ..
        } = self;
        if review {
            let validation =
                batch_dispatch_snapshot_outcome(db, room, identity.epoch, identity.generation);
            if validation != Outcome::Ok {
                return validation;
            }
            if !stats.note_route(&room.id, token, CheckRoute::Fallback) {
                return Outcome::Discarded;
            }
        }
        if account != crate::account::recovery::identity("douyin") {
            return Outcome::Discarded;
        }
        let hit = match probe.resolve(fetch).await {
            Resolution::Live(hit) => hit,
            Resolution::Single(result) => {
                let (outcome, live) = match result {
                    Some(response) => apply_single(response).await,
                    None => (Outcome::ProbeDeferred, None),
                };
                let Some(hit) = probe.finish().await else {
                    if review && outcome == Outcome::Ok {
                        commit_douyin_review(db, room, identity, account, live, &unfollow_misses);
                    }
                    return outcome;
                };
                // 已成功处理在播的单查只撤销缺项证据。不要重放开录、通知或标题核对。
                if outcome == Outcome::Ok && live == Some(true) {
                    return finish_hit(
                        &room.id,
                        identity,
                        account,
                        &missing,
                        &unfollow_misses,
                        outcome,
                    );
                }
                hit
            }
        };
        if !stats.note_route(&room.id, token, CheckRoute::Batch) {
            return Outcome::Discarded;
        }
        let outcome = apply_batch(hit).await;
        finish_hit(
            &room.id,
            identity,
            account,
            &missing,
            &unfollow_misses,
            outcome,
        )
    }
}

pub(super) fn finish_hit(
    id: &str,
    identity: CheckIdentity,
    account: u64,
    missing: &Mutex<HashMap<String, u32>>,
    unfollow_misses: &Mutex<HashMap<String, u32>>,
    outcome: Outcome,
) -> Outcome {
    if outcome != Outcome::Ok {
        return outcome;
    }
    douyin_commit(account, || {
        if identity.epoch != room_epoch(id) || identity.generation != room_check_generation(id) {
            return Outcome::Discarded;
        }
        clear_batch_missing(missing, id);
        clear_batch_missing(unfollow_misses, id);
        Outcome::DouyinHit
    })
    .unwrap_or(Outcome::Discarded)
}
