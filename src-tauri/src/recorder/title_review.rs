//! 仅对“仅排除词，无标题自动开录”的任务核对首次标题。
//! 计数跟随 Active，停止令牌和文件归属跟随首次会话，互不依赖房间当前的文件名。
use super::*;
use crate::monitor::{self, evidence};
use crate::platform::RoomInfo;

pub(super) const EXCLUDED: &str = "title_excluded";
const MAX_CHECKS: u8 = 3;

#[derive(Clone)]
pub(super) struct Review {
    root: String,
    epoch: u64,
    scene: u64,
    rules: Vec<String>,
    began: Instant,
    last_round: Option<Instant>,
    last_observation: u64,
    checks: u8,
    /// 本次任务首次标题已确认命中排除词。交接 clone 与旧段后台收尾共享，
    /// 用于取消尚未启动的自动后处理，不中断已开始的工作。
    excluded: Arc<AtomicBool>,
}

pub(super) struct ResultState {
    title: String,
    root: String,
    scene: u64,
    epoch: u64,
    state: &'static str,
    error: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Decision {
    Ignore,
    Counted,
    Keep,
    Reject,
}

use crate::monitor::normalized_keywords as words;

impl Review {
    pub(super) fn begin(
        room: &RoomRecord,
        session: &str,
        automatic: bool,
        title: &str,
    ) -> Option<Self> {
        if !automatic
            || !title.trim().is_empty()
            || !words(room.title_include.as_deref()).is_empty()
        {
            return None;
        }
        let rules = words(room.title_exclude.as_deref());
        if rules.is_empty() {
            return None;
        }
        Some(Self {
            root: session.to_owned(),
            epoch: monitor::room_epoch(&room.id),
            scene: evidence::scene_generation(&room.id),
            rules,
            began: Instant::now(),
            last_round: None,
            last_observation: 0,
            checks: 0,
            excluded: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(super) fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.excluded)
    }

    fn evaluate(
        &mut self,
        room: &RoomRecord,
        info: &RoomInfo,
        started: Instant,
        scheduled: bool,
        enabled: bool,
    ) -> Decision {
        if !info.is_live
            || started < self.began
            || !evidence::matches_room(room, info)
            || evidence::has_pending_scene(&room.id)
            || evidence::has_pending_offline(&room.id)
        {
            return Decision::Ignore;
        }
        if self.epoch != monitor::room_epoch(&room.id)
            || self.scene != evidence::scene_generation(&room.id)
            || room.removed_at.is_some()
            || !room.auto_record
            || !words(room.title_include.as_deref()).is_empty()
            || self.rules != words(room.title_exclude.as_deref())
        {
            return Decision::Keep;
        }
        let obs = crate::broker::observation_id(info);
        if (obs != 0 && obs <= self.last_observation)
            || self.last_round.is_some_and(|last| started <= last)
        {
            return Decision::Ignore;
        }
        // 仅用本条可信标题决策，不能把库中回填的旧标题当成首次命中。
        if let Some(title) = crate::scene::usable_title(info) {
            if !enabled || room.monitor_paused || monitor::auto_record_allowed(room, &title) {
                return Decision::Keep;
            }
            self.excluded.store(true, Ordering::SeqCst);
            return Decision::Reject;
        }
        if !enabled || room.monitor_paused || !scheduled {
            return Decision::Ignore;
        }
        self.last_round = Some(started);
        self.last_observation = self.last_observation.max(obs);
        self.checks += 1;
        if self.checks >= MAX_CHECKS {
            Decision::Keep
        } else {
            Decision::Counted
        }
    }
}

impl Recorder {
    pub(crate) fn cancel_title_review(&self, id: &str) {
        let mut results = self.title_results.lock().unwrap();
        if results.get(id).is_some_and(|r| r.state == "trashed") {
            results.remove(id);
        }
        drop(results);
        if let Some(active) = self.inner.lock().unwrap().get_mut(id) {
            if active.stop_reason.is_none() {
                active.title_review = None;
            }
        }
    }

    /// 已确认本房仍在播且观测已提交。无需重新请求平台，不从分割轮询中扣次数。
    pub(crate) fn review_live_title(
        &self,
        app: Option<&AppHandle>,
        room: &RoomRecord,
        info: &RoomInfo,
        started: Instant,
        scheduled: bool,
    ) {
        let id = &room.id;
        if self.is_shutting_down()
            || !self
                .inner
                .lock()
                .unwrap()
                .get(id)
                .is_some_and(|a| a.title_review.is_some())
        {
            return;
        }
        let Ok(Some(current)) = self.db.get_room(id) else {
            return;
        };
        let Ok(settings) = crate::settings::load_strict(&self.db) else {
            return;
        };
        let enabled = settings.monitor_interval_sec > 0;
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(active) = inner.get_mut(id) else {
                return;
            };
            if active.stop_reason.is_some() || self.is_shutting_down() {
                return;
            }
            let Some(review) = active.title_review.as_mut() else {
                return;
            };
            match review.evaluate(&current, info, started, scheduled, enabled) {
                Decision::Ignore => return,
                Decision::Counted => (),
                Decision::Keep => active.title_review = None,
                Decision::Reject => {
                    self.title_results.lock().unwrap().insert(
                        id.clone(),
                        ResultState {
                            title: info.room_name.trim().to_string(),
                            root: review.root.clone(),
                            epoch: review.epoch,
                            scene: review.scene,
                            state: "moving",
                            error: None,
                        },
                    );
                    active.stop_reason = Some(EXCLUDED.into());
                    active.request_stop();
                }
            }
        }
        if let Some(app) = app {
            self.broadcast_room(app, id);
        }
    }

    /// 原任务和所有同任务另存段都结束写入以后，才可将本次文件放入废纸篓。
    async fn cleanup_title_group(
        &self,
        id: &str,
        session: &str,
        root: &str,
    ) -> Result<Vec<String>, String> {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            if self.is_shutting_down() || Instant::now() >= deadline {
                return Err("未能确认全部分段已完成收尾，保留录像和历史".into());
            }
            // 等待期间旧段可能继续分割出新的片段；每次都按完整分组核对占用。
            let ids = self
                .db
                .session_group_ids(root)
                .map_err(|e| e.localized_message())?;
            if !ids.iter().any(|s| s == session) || !ids.iter().any(|s| s == root) {
                return Err("无法确认本次录制分组，已保留录像".into());
            }
            let finalizing = {
                let all = self.background_finalizes.lock().unwrap();
                ids.iter().any(|s| s != session && all.contains_key(s))
            };
            let pending_close = {
                let pending = self.pending_capture_closes.lock().unwrap();
                ids.iter().any(|s| s != session && pending.contains_key(s))
            };
            if !finalizing && !pending_close {
                return title_cleanup::trash_mistaken_recording(&self.db, id, root).await;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    pub(super) async fn finish_title_cleanup(
        &self,
        app: &AppHandle,
        id: &str,
        session: &str,
        review: &Review,
    ) {
        let result = self.cleanup_title_group(id, session, &review.root).await;
        if let Ok(ids) = &result {
            let state = app.state::<crate::state::AppState>();
            for session in ids {
                state.thumbs.remove(session);
            }
        }
        let _ = app.emit(EVENT_MEDIA_CHANGED, ());
        if let Err(err) = &result {
            tracing::warn!(%err, "标题误录清理未全部完成");
        }
        {
            let mut results = self.title_results.lock().unwrap();
            let Some(state) = results.get_mut(id).filter(|x| x.root == review.root) else {
                return;
            };
            state.state = if result.is_ok() {
                "trashed"
            } else {
                "incomplete"
            };
            state.error = result.err();
        }
        self.broadcast_room(app, id);
    }

    pub(crate) fn view_for_room(&self, mut room: RoomRecord) -> RoomView {
        let id = &room.id;
        let (recording, checks) =
            self.inner
                .lock()
                .unwrap()
                .get(id)
                .map_or((None, None), |active| {
                    (
                        Some(active.recording.clone()),
                        active
                            .title_review
                            .as_ref()
                            .filter(|_| active.stop_reason.is_none())
                            .map(|r| r.checks),
                    )
                });
        let title = evidence::committed_title(id);
        let title_missing = room.is_live && title.is_none();
        if room.is_live {
            if let Some(current) = title.as_ref() {
                room.title.clone_from(current);
            }
        }
        let mut error = self.last_error(id).filter(|e| {
            e != "等待确认本场标题" && e != &crate::i18n::translate_to_english("等待确认本场标题")
        });
        let mut state = checks.map(|n| format!("checking{n}"));
        let epoch = monitor::room_epoch(id);
        let scene = evidence::scene_generation(id);
        if let Some(outcome) = self.title_results.lock().unwrap().get(id).filter(|r| {
            r.epoch == epoch
                && r.scene == scene
                && (r.state != "trashed"
                    || (room.is_live
                        && title.as_ref() == Some(&r.title)
                        && monitor::title_mismatch(&room, &r.title) == Some("excluded")))
        }) {
            state = Some(outcome.state.to_string());
            if let Some(detail) = outcome.error.as_ref() {
                error = Some(match error {
                    Some(message) => format!("{message}\n{detail}"),
                    None => detail.clone(),
                });
            }
        }
        if state.is_none()
            && recording.is_none()
            && room.is_live
            && room.auto_record
            && !room.monitor_paused
            && !self.auto_suppressed(id)
            && !evidence::has_pending_scene(id)
        {
            if let Some(current) = title {
                state = monitor::title_mismatch(&room, &current).map(str::to_owned);
            } else if !words(room.title_include.as_deref()).is_empty()
                && evidence::title_refetch_completed(id)
            {
                state = Some("waiting".into());
            }
        }
        let recording_transition = if recording.is_none() {
            self.recording_transition(id).map(str::to_owned)
        } else {
            None
        };
        RoomView {
            soop_access: crate::platform::soop::access::status(&room),
            recording_transition,
            room,
            recording,
            error,
            title_state: state,
            title_missing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::tests::{dummy_child, stop_test_active, test_active, test_recorder};

    fn room(rec: &Recorder, platform: &str) -> RoomRecord {
        let id = uuid::Uuid::new_v4().to_string();
        rec.db.exec_batch_for_test(&format!("INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,auto_record,title_exclude,created_at,updated_at) VALUES('{id}','{platform}','123','https://example.org/123','昨日重播','host',1,1,'重播， VOD',1,1)")).unwrap();
        rec.db.get_room(&id).unwrap().unwrap()
    }

    fn info(title: &str) -> RoomInfo {
        RoomInfo {
            room_name: title.into(),
            host_name: "host".into(),
            is_live: true,
            stable_id: Some("123".into()),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            started_at: None,
            online: None,
            extra: serde_json::json!({}),
        }
    }

    #[test]
    fn t01_all_platforms_filter_only_confirmed_live_titles() {
        let rec = test_recorder("title-t01");
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            let mut r = room(&rec, platform);
            for (idx, (include, exclude)) in [
                (" ， ,", ""),
                ("决赛，LPL,lpl", ""),
                ("", " 重播,重播 "),
                ("决赛，LPL", "重播"),
            ]
            .into_iter()
            .enumerate()
            {
                r.title_include = Some(include.into());
                r.title_exclude = Some(exclude.into());
                for (title, expected) in [
                    ("今晚决赛", [true, true, true, true]),
                    ("lPl半决赛", [true, true, true, true]),
                    ("决赛重播", [true, true, false, false]),
                    ("昨日重播", [true, false, false, false]),
                    ("今晚排位", [true, false, true, false]),
                    ("今天不是重播", [true, false, false, false]),
                    ("", [true, false, true, false]),
                ] {
                    assert_eq!(
                        monitor::auto_record_allowed(&r, title),
                        expected[idx],
                        "{platform} {title} {idx}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_previous_cleanup_does_not_hide_the_next_title_or_real_errors() {
        let rec = test_recorder("title-result");
        let mut row = room(&rec, "douyin");
        let id = row.id.clone();
        let epoch = monitor::room_epoch(&id);
        let _ = evidence::observe(&row, &info("昨日重播"));
        rec.title_results.lock().unwrap().insert(
            id.clone(),
            ResultState {
                title: "昨日重播".into(),
                root: "s".into(),
                epoch,
                scene: evidence::scene_generation(&id),
                state: "trashed",
                error: None,
            },
        );
        assert_eq!(
            rec.view_for_room(row.clone()).title_state.as_deref(),
            Some("trashed")
        );
        let _ = evidence::observe(&row, &info("真人决赛"));
        row.title_include = Some("上分".into());
        rec.set_error(&id, "磁盘空间不足");
        rec.report_scene_title_waiting(None, &row);
        let view = rec.view_for_room(row);
        assert_eq!(view.title_state.as_deref(), Some("notIncluded"));
        assert_eq!(view.error.as_deref(), Some("磁盘空间不足"));
        evidence::forget(&id);
    }

    #[test]
    fn t14_t15_first_title_including_third_but_never_fourth() {
        let rec = test_recorder("title-t14");
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            let r = room(&rec, platform);
            assert!(Review::begin(&r, "s", false, "").is_none());
            assert!(Review::begin(&r, "s", true, "决赛").is_none());
            for every in [5u64, 30, 300, 3600, 86400] {
                for first in 1..=4 {
                    let mut rev = Review::begin(&r, "s", true, "").unwrap();
                    for i in 1..=3 {
                        let observation = if i == first { "赛事 VoD" } else { "--" };
                        let result = rev.evaluate(
                            &r,
                            &info(observation),
                            rev.began + Duration::from_secs(i * every),
                            true,
                            true,
                        );
                        if i == first {
                            assert_eq!(result, Decision::Reject);
                            break;
                        }
                        if i == 3 {
                            assert_eq!(result, Decision::Keep);
                        } else {
                            assert_eq!(result, Decision::Counted);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn t16_old_responses_refresh_duplicates_and_pause() {
        let rec = test_recorder("title-t16");
        let mut r = room(&rec, "douyin");
        let mut review = Review::begin(&r, "s", true, "").unwrap();
        let t = review.began + Duration::from_secs(1);
        assert_eq!(
            review.evaluate(
                &r,
                &info("重播"),
                review.began - Duration::from_secs(1),
                true,
                true
            ),
            Decision::Ignore
        );
        let mut wrong = info("重播");
        wrong.stable_id = Some("900".into());
        assert_eq!(review.evaluate(&r, &wrong, t, true, true), Decision::Ignore);
        assert_eq!(
            review.evaluate(&r, &info(""), t, false, true),
            Decision::Ignore
        );
        assert_eq!(
            review.evaluate(&r, &info(""), t, true, false),
            Decision::Ignore
        );
        let mut old = info("重播");
        crate::scene::mark_title_from_response(&mut old.extra, false);
        assert_eq!(review.evaluate(&r, &old, t, true, true), Decision::Counted);
        assert_eq!(review.evaluate(&r, &old, t, true, true), Decision::Ignore);
        assert_eq!(review.checks, 1);
        let later = t + Duration::from_secs(86400);
        assert_eq!(
            review.evaluate(&r, &info("重播"), later, false, true),
            Decision::Reject
        );
        assert_eq!(
            review.evaluate(&r, &info("重播"), later, true, false),
            Decision::Keep
        );
        r.title_exclude = Some("录播".into());
        assert_eq!(
            review.evaluate(&r, &info("录播"), later, true, true),
            Decision::Keep
        );
    }

    #[test]
    fn t19_exclusion_marker_is_shared_with_old_segment_clones() {
        let rec = test_recorder("title-t19");
        let r = room(&rec, "douyin");
        let review = Review::begin(&r, "old-root", true, "").unwrap();
        let old_segment = review.clone();
        let mut current = review;
        let old_token = old_segment.cancel_token();
        assert!(!old_token.load(Ordering::SeqCst));
        assert!(!current.cancel_token().load(Ordering::SeqCst));
        let t = current.began + Duration::from_secs(1);
        assert_eq!(
            current.evaluate(&r, &info("昨日重播"), t, true, true),
            Decision::Reject
        );
        assert!(current.cancel_token().load(Ordering::SeqCst));
        assert!(
            old_token.load(Ordering::SeqCst),
            "旧段 clone 与当前段必须共享同一误录标记"
        );
    }

    #[tokio::test]
    async fn t18_only_the_reviewed_task_can_be_stopped() {
        for initial in ["比赛进行中", "", "stopped", "edited", "expired"] {
            let rec = test_recorder("title-t18");
            let r = room(&rec, "huya");
            let mut active = test_active(&r.id, "s", Path::new("unused"), dummy_child(), "");
            active.title_review = Review::begin(&r, "s", true, "");
            rec.inner.lock().unwrap().insert(r.id.clone(), active);
            let t = Instant::now();
            let check = |title: &str, i| {
                rec.review_live_title(None, &r, &info(title), t + Duration::from_secs(i), true)
            };
            assert_eq!(
                rec.room_view(&r.id).unwrap().title_state.as_deref(),
                Some("checking0")
            );
            match initial {
                "stopped" => {
                    rec.stop_observed_session(&r.id, "s", "stopped");
                }
                "edited" => rec.cancel_title_review(&r.id),
                "expired" => {
                    check("", 1);
                    check("", 2);
                    check("", 3);
                }
                s => check(s, 1),
            }
            check("比赛重播", 4);
            check("比赛重播", 5);
            let expected = match initial {
                "" => Some(EXCLUDED),
                "stopped" => Some("stopped"),
                _ => None,
            };
            assert_eq!(rec.stop_reason(&r.id).as_deref(), expected);
            assert!(!rec.auto_suppressed(&r.id));
            let mut active = rec.inner.lock().unwrap().remove(&r.id).unwrap();
            stop_test_active(&mut active).await;
        }
    }
}
