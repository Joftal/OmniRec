//! 标题规则关键词归一、保存后重判队列与自动开录限制判断。
//!
//! 286 第 5.4 节：保存规则只改变后续自动开录判定，不解除用户手停、冷却、
//! 滚动或代理限制；同一房间的快速连续保存合并为串行重判，每次执行前重读
//! 最新落库规则，避免旧保存吞掉最新结果。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use omnirec_ipc::RoomRecord;
use tauri::AppHandle;

use crate::broker::StreamBroker;
use crate::db::Db;
use crate::recorder::Recorder;

use crate::monitor::normalized_keywords;

pub(crate) fn include_active(room: &RoomRecord) -> bool {
    !normalized_keywords(room.title_include.as_deref()).is_empty()
}

pub(crate) fn exclude_active(room: &RoomRecord) -> bool {
    !normalized_keywords(room.title_exclude.as_deref()).is_empty()
}

pub(crate) fn keywords_active(room: &RoomRecord) -> bool {
    include_active(room) || exclude_active(room)
}

/// 分别比较保存前后两栏的有效词集合；顺序、大小写、空白、逗号形式与重复项不算变化。
pub(crate) fn keywords_changed(
    before_include: Option<&str>,
    before_exclude: Option<&str>,
    after_include: Option<&str>,
    after_exclude: Option<&str>,
) -> bool {
    normalized_keywords(before_include) != normalized_keywords(after_include)
        || normalized_keywords(before_exclude) != normalized_keywords(after_exclude)
}

pub(crate) fn rules_changed(
    room: &RoomRecord,
    after_include: Option<&str>,
    after_exclude: Option<&str>,
) -> bool {
    keywords_changed(
        room.title_include.as_deref(),
        room.title_exclude.as_deref(),
        after_include,
        after_exclude,
    )
}

/// 准备自动开录前，标题规则是否允许继续进入现有开录入口（含唯一一次补查）。
///
/// 仅排除词且暂时无标题允许继续，由录制器按本场补查进度决定等待或开录；
/// 包含词仍缺标题且本场补查已结束则只能等待后续监控，不能靠库中旧标题开录。
pub(crate) fn title_gate_allows_start(room: &RoomRecord, trusted_title: Option<&str>) -> bool {
    if let Some(title) = trusted_title {
        return crate::monitor::auto_record_allowed(room, title);
    }
    if include_active(room) {
        return !crate::monitor::evidence::title_refetch_completed(&room.id);
    }
    true
}

/// 本轮运行时房态证据是否能证明当前仍在播（不只依赖库里的 is_live 旧标记）。
pub(crate) fn has_current_live_evidence(room_id: &str) -> bool {
    crate::monitor::evidence::committed_title_state(room_id).is_some()
        && crate::monitor::evidence::live_judgment_usable(room_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleReviewAction {
    /// 离线、暂停、关闭、删除、正式录制或退出：不查房也不开录。
    Skip,
    /// 只有库里旧在播标记：先走正常监控查询核实，不直接开录。
    VerifyLive,
    /// 复用本轮仍有效的在播证据，交给既有开录入口。
    Start,
}

pub(crate) fn review_action(
    room: &RoomRecord,
    monitor_interval_sec: u32,
    shutting_down: bool,
    recording: bool,
    has_live_evidence: bool,
) -> RuleReviewAction {
    if shutting_down
        || room.removed_at.is_some()
        || !room.auto_record
        || room.monitor_paused
        || monitor_interval_sec == 0
        || recording
        || !room.is_live
    {
        return RuleReviewAction::Skip;
    }
    if has_live_evidence {
        RuleReviewAction::Start
    } else {
        RuleReviewAction::VerifyLive
    }
}

fn start_limits_allow(
    suppressed: bool,
    blocked: bool,
    failure_cooldown: bool,
    start_cooldown: bool,
    rolling_limited: bool,
    finalizing: bool,
) -> bool {
    !(suppressed || blocked || failure_cooldown || start_cooldown || rolling_limited || finalizing)
}

/// 保存规则不解除本场手停、自然结束静默、启动/失败冷却、滚动重建上限或收尾中状态。
pub(crate) fn auto_start_limited(recorder: &Recorder, room: &RoomRecord) -> bool {
    let start_source = crate::monitor::evidence::session_started_source(&room.id, room.started_at);
    let live_started =
        crate::scene::reliable_start_seconds(&room.platform, room.started_at, start_source, true);
    !start_limits_allow(
        recorder.auto_suppressed(&room.id),
        recorder.auto_blocked(&room.id, live_started),
        recorder.in_failure_cooldown(&room.id),
        recorder.in_start_cooldown(&room.id),
        recorder.auto_start_rolling_remaining_ms(&room.id).is_some(),
        recorder.is_finalizing(&room.id),
    )
}

#[derive(Clone, Copy)]
struct RuleReviewRequest {
    revision: u64,
    epoch: u64,
}

#[derive(Default)]
struct RuleReviewQueue {
    entries: HashMap<String, RuleReviewRequest>,
}

impl RuleReviewQueue {
    /// 返回是否启动新的房间重判任务；已有任务时只提升修订号并更新身份代次。
    fn request(&mut self, room_id: &str, epoch: u64) -> bool {
        if let Some(entry) = self.entries.get_mut(room_id) {
            entry.revision = entry.revision.wrapping_add(1).max(1);
            entry.epoch = epoch;
            false
        } else {
            self.entries.insert(
                room_id.to_string(),
                RuleReviewRequest { revision: 1, epoch },
            );
            true
        }
    }

    fn snapshot(&self, room_id: &str) -> Option<(u64, u64)> {
        self.entries
            .get(room_id)
            .map(|entry| (entry.revision, entry.epoch))
    }

    /// 本次重判结束：若期间又有新保存则保留队列项并返回 true，继续按最新规则重判。
    fn complete(&mut self, room_id: &str, revision: u64) -> bool {
        match self.entries.get(room_id) {
            Some(entry) if entry.revision == revision => {
                self.entries.remove(room_id);
                false
            }
            Some(_) => true,
            None => false,
        }
    }
}

fn review_queue() -> &'static Mutex<RuleReviewQueue> {
    static QUEUE: OnceLock<Mutex<RuleReviewQueue>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(RuleReviewQueue::default()))
}

/// 保存成功且关键词有效变化后异步安排一次房间重判；只做入队与派生任务，不等待查房或取流。
pub(crate) fn schedule_rule_review(
    app: &AppHandle,
    db: Arc<Db>,
    broker: Arc<StreamBroker>,
    recorder: Arc<Recorder>,
    room_id: &str,
) {
    let epoch = crate::monitor::room_epoch(room_id);
    let spawn = {
        let mut queue = review_queue()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.request(room_id, epoch)
    };
    if !spawn {
        return;
    }
    let app = app.clone();
    let room_id = room_id.to_string();
    tokio::spawn(async move {
        rule_review_worker(app, db, broker, recorder, room_id).await;
    });
}

async fn rule_review_worker(
    app: AppHandle,
    db: Arc<Db>,
    broker: Arc<StreamBroker>,
    recorder: Arc<Recorder>,
    room_id: String,
) {
    loop {
        let Some((revision, epoch)) = ({
            let queue = review_queue()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.snapshot(&room_id)
        }) else {
            return;
        };
        rule_review_once(&app, &db, &broker, &recorder, &room_id, epoch).await;
        let rerun = {
            let mut queue = review_queue()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.complete(&room_id, revision)
        };
        if !rerun {
            return;
        }
    }
}

async fn rule_review_once(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room_id: &str,
    scheduled_epoch: u64,
) {
    if crate::monitor::room_epoch(room_id) != scheduled_epoch
        || recorder.is_shutting_down()
        || crate::process::shutting_down()
    {
        return;
    }
    let room = match db.get_room(room_id) {
        Ok(Some(room)) if room.removed_at.is_none() => room,
        _ => return,
    };
    let settings = match crate::settings::load_strict(db) {
        Ok(settings) => settings,
        Err(_) => return,
    };
    let action = review_action(
        &room,
        settings.monitor_interval_sec,
        recorder.is_shutting_down() || crate::process::shutting_down(),
        recorder.is_recording(room_id),
        has_current_live_evidence(room_id),
    );
    if action == RuleReviewAction::Skip || auto_start_limited(recorder, &room) {
        return;
    }
    if crate::monitor::room_epoch(room_id) != scheduled_epoch
        || db.room_removed(room_id).unwrap_or(true)
    {
        return;
    }
    match action {
        RuleReviewAction::VerifyLive => {
            // 只有旧库在播标记，没有本轮有效在播证据：走正常监控查询核实并落库/调度。
            crate::monitor::check_room(app, db, broker, recorder, &room).await;
        }
        RuleReviewAction::Start => {
            // 执行前再次重读最新已保存规则与开关，避免使用入队时快照。
            let current = match db.get_room(room_id) {
                Ok(Some(current))
                    if current.removed_at.is_none()
                        && current.is_live
                        && current.auto_record
                        && !current.monitor_paused =>
                {
                    current
                }
                _ => return,
            };
            let settings = match crate::settings::load_strict(db) {
                Ok(settings) => settings,
                Err(_) => return,
            };
            if settings.monitor_interval_sec == 0
                || crate::monitor::room_epoch(room_id) != scheduled_epoch
                || db.room_removed(room_id).unwrap_or(true)
                || recorder.is_recording(room_id)
                || auto_start_limited(recorder, &current)
            {
                return;
            }
            if recorder.scene_start_tracked(room_id)
                && recorder.reactivate_scene_start(app, room_id)
            {
                return;
            }
            // 规则保存不是关注导入。复用已核实的本场房态，避免抖音在标题补查
            // 已结束但缺少可靠开播时间时又请求一次单房。真正缺依据仍由 VerifyLive 核实。
            if has_current_live_evidence(room_id) {
                super::start_from_command_parts(app, db, broker, recorder, &current, true).await;
            }
        }
        RuleReviewAction::Skip => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_normalization_matches_286_equivalence_rules() {
        assert_eq!(
            normalized_keywords(Some(" LPL，决赛 , lpl,, ")),
            vec!["lpl".to_string(), "决赛".to_string()]
        );
        assert!(normalized_keywords(None).is_empty());
        assert!(normalized_keywords(Some("  , ， ")).is_empty());
        assert!(!keywords_changed(
            Some("LPL，决赛"),
            Some("重播"),
            Some(" lpl , 决赛 , lpl "),
            Some("重播,重播")
        ));
        assert!(!keywords_changed(Some(""), Some(" , "), None, Some("，")));
        assert!(keywords_changed(
            Some("决赛"),
            None,
            Some("决赛,直播"),
            None
        ));
        assert!(keywords_changed(
            Some("决赛"),
            Some("重播"),
            Some("决赛"),
            Some("录播")
        ));
        assert!(keywords_changed(
            None,
            Some("重播"),
            Some("决赛"),
            Some("重播")
        ));
    }

    fn rules_room(id: &str, include: Option<&str>, exclude: Option<&str>) -> RoomRecord {
        RoomRecord {
            soop_start_source: None,
            id: id.into(),
            platform: "bilibili".into(),
            room_key: "100".into(),
            canonical_url: "https://live.bilibili.com/100".into(),
            title: "标题".into(),
            host_name: "主播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1),
            online: None,
            auto_record: true,
            monitor_paused: false,
            record_qn: 0,
            view_qn: 0,
            record_line: None,
            last_checked_at: None,
            last_session_id: None,
            last_session_started_at: None,
            last_session_duration_ms: 0,
            last_session_status: None,
            last_session_reason: None,
            last_session_file_size: 0,
            last_session_quality: None,
            last_session_video_width: None,
            last_session_video_height: None,
            last_session_specs_mixed: false,
            note: String::new(),
            tags: String::new(),
            title_include: include.map(str::to_string),
            title_exclude: exclude.map(str::to_string),
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: 1,
            updated_at: 1,
            platform_uid: None,
            batch_follow: false,
            internal_room_id: None,
            removed_at: None,
        }
    }

    #[test]
    fn title_gate_waits_for_include_until_refetch_completed_and_releases_exclude_only() {
        use crate::monitor::evidence;
        let id = "rule-gate-286";
        evidence::forget(id);
        let room = rules_room(id, Some("决赛"), Some("重播"));
        assert!(title_gate_allows_start(&room, None));
        let permit = evidence::begin_title_refetch(id).expect("首次应能占用补查");
        assert!(
            title_gate_allows_start(&room, None),
            "补查在途仍交给启动入口等待合并，不得当成已查空"
        );
        assert!(evidence::complete_title_refetch(id, permit));
        assert!(
            !title_gate_allows_start(&room, None),
            "包含词仍缺标题且补查结束只能等待后续监控"
        );
        let mut exclude_only = room.clone();
        exclude_only.title_include = None;
        assert!(
            title_gate_allows_start(&exclude_only, None),
            "删掉包含词只留排除且已补查结束，可立即重判开录"
        );
        assert!(title_gate_allows_start(&room, Some("决赛直播")));
        assert!(!title_gate_allows_start(&room, Some("决赛重播")));
        evidence::forget(id);
    }

    #[test]
    fn live_evidence_requires_current_observation_not_only_database_flag() {
        use crate::monitor::evidence::{self, Verdict};
        let id = "rule-evidence-286";
        evidence::forget(id);
        assert!(
            !has_current_live_evidence(id),
            "只有库里旧在播标记时必须通过监控核实"
        );
        assert_eq!(
            evidence::observe_parts(id, 1, true, Some(100)),
            Verdict::Live
        );
        assert!(has_current_live_evidence(id));
        assert_eq!(
            evidence::observe_parts(id, 2, false, None),
            Verdict::OfflinePending
        );
        assert!(
            !has_current_live_evidence(id),
            "出现更新离线信号后不得复用旧在播证据直接开录"
        );
        evidence::forget(id);
    }

    #[test]
    fn review_action_respects_switches_identity_and_live_evidence() {
        let room = rules_room("rule-action-room", None, None);
        assert_eq!(
            review_action(&room, 30, false, false, true),
            RuleReviewAction::Start
        );
        assert_eq!(
            review_action(&room, 30, false, false, false),
            RuleReviewAction::VerifyLive
        );
        let mut offline = room.clone();
        offline.is_live = false;
        assert_eq!(
            review_action(&offline, 30, false, false, true),
            RuleReviewAction::Skip
        );
        let mut paused = room.clone();
        paused.monitor_paused = true;
        assert_eq!(
            review_action(&paused, 30, false, false, true),
            RuleReviewAction::Skip
        );
        let mut auto_off = room.clone();
        auto_off.auto_record = false;
        assert_eq!(
            review_action(&auto_off, 30, false, false, true),
            RuleReviewAction::Skip
        );
        let mut removed = room.clone();
        removed.removed_at = Some(2);
        assert_eq!(
            review_action(&removed, 30, false, false, true),
            RuleReviewAction::Skip
        );
        assert_eq!(
            review_action(&room, 0, false, false, true),
            RuleReviewAction::Skip
        );
        assert_eq!(
            review_action(&room, 30, true, false, true),
            RuleReviewAction::Skip
        );
        assert_eq!(
            review_action(&room, 30, false, true, true),
            RuleReviewAction::Skip
        );
    }

    #[test]
    fn start_limits_are_authoritative() {
        assert!(start_limits_allow(false, false, false, false, false, false));
        for (suppressed, blocked, failure, start, rolling, finalizing) in [
            (true, false, false, false, false, false),
            (false, true, false, false, false, false),
            (false, false, true, false, false, false),
            (false, false, false, true, false, false),
            (false, false, false, false, true, false),
            (false, false, false, false, false, true),
        ] {
            assert!(!start_limits_allow(
                suppressed, blocked, failure, start, rolling, finalizing
            ));
        }
    }

    #[test]
    fn rapid_saves_coalesce_and_keep_latest_rule_revision() {
        let mut queue = RuleReviewQueue::default();
        assert!(queue.request("room-fast", 10));
        // 第一次重判尚未执行或正在执行时的连续保存只标记新修订，不另起并发任务。
        assert!(!queue.request("room-fast", 10));
        assert!(!queue.request("room-fast", 11));
        assert_eq!(queue.snapshot("room-fast"), Some((3, 11)));
        // 旧修订完成不能丢掉最新保存，还要再按最新已落库规则重判一次。
        assert!(queue.complete("room-fast", 1));
        assert_eq!(queue.snapshot("room-fast"), Some((3, 11)));
        assert!(!queue.complete("room-fast", 3));
        assert_eq!(queue.snapshot("room-fast"), None);
        // 任务退出后的新保存重新派生任务。
        assert!(queue.request("room-fast", 11));
        assert!(!queue.complete("room-fast", 1));
        assert_eq!(queue.snapshot("room-fast"), None);
    }

    #[test]
    fn review_queue_is_per_room() {
        let mut queue = RuleReviewQueue::default();
        assert!(queue.request("room-a", 1));
        assert!(queue.request("room-b", 1));
        assert!(!queue.complete("room-a", 1));
        assert_eq!(queue.snapshot("room-a"), None);
        assert_eq!(queue.snapshot("room-b"), Some((1, 1)));
        assert!(!queue.complete("room-b", 1));
    }
}
