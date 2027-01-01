//! 监控检查统计：按平台聚合的本进程内近 24 小时检查结果。
//!
//! 只保存固定分钟桶的计数与耗时总和，以及等待结果配对的房间 ID/平台与单调时钟起点。
//! 不保存主播名、房间链接、凭据、媒体或请求/响应内容；应用到重启即清空。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::Outcome;

/// 统计窗口：近 24 小时。
pub(crate) const WINDOW_SECS: i64 = 24 * 60 * 60;
/// 固定分钟桶。
const BUCKET_SECS: i64 = 60;
/// 24 小时最多保留的分钟桶数。
const BUCKET_COUNT: usize = (WINDOW_SECS / BUCKET_SECS) as usize;
/// 平台数量上限，防止异常平台名让内存无界增长。
const MAX_PLATFORMS: usize = 32;

#[derive(Debug, Clone, Default)]
struct Bucket {
    minute: i64,
    count: u64,
    ok: u64,
    throttled: u64,
    failed: u64,
    retry: u64,
    unknown: u64,
    latency_sum_ms: u64,
    latency_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckClass {
    Ok,
    Throttled,
    Failed,
    Retry,
    Unknown,
}

impl CheckClass {
    fn from_outcome(outcome: Outcome) -> Option<Self> {
        match outcome {
            Outcome::Paused(..)
            | Outcome::Superseded
            | Outcome::ProbeDeferred
            | Outcome::SoopReview(_)
            | Outcome::DouyinReview(_) => None,
            Outcome::Ok | Outcome::DouyinHit => Some(Self::Ok),
            Outcome::Discarded => Some(Self::Unknown),
            Outcome::Throttled | Outcome::ThrottledUntil(_) => Some(Self::Throttled),
            Outcome::Failed | Outcome::DouyinNetwork => Some(Self::Failed),
            Outcome::Retry(_) | Outcome::RetryAt(_) => Some(Self::Retry),
            Outcome::Unknown | Outcome::BatchUnavailable(_) | Outcome::BatchFallback(_) => {
                Some(Self::Unknown)
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PlatformAgg {
    buckets: VecDeque<Bucket>,
}

impl PlatformAgg {
    fn prune(&mut self, now_unix: i64) {
        let now_minute = now_unix.div_euclid(BUCKET_SECS);
        let cutoff = now_minute - BUCKET_COUNT as i64;
        while self
            .buckets
            .front()
            .is_some_and(|bucket| bucket.minute <= cutoff)
        {
            self.buckets.pop_front();
        }
    }

    /// 仅统计当前观察时刻及之前的分钟桶；墙钟回拨时未来桶保留但不出现在快照里。
    fn summary(&self, now_unix: i64) -> PlatformSnapshot {
        let now_minute = now_unix.div_euclid(BUCKET_SECS);
        let mut count = 0u64;
        let mut ok = 0u64;
        let mut throttled = 0u64;
        let mut failed = 0u64;
        let mut retry = 0u64;
        let mut unknown = 0u64;
        let mut latency_sum_ms = 0u64;
        let mut latency_count = 0u64;
        for bucket in &self.buckets {
            if bucket.minute > now_minute {
                continue;
            }
            count = count.saturating_add(bucket.count);
            ok = ok.saturating_add(bucket.ok);
            throttled = throttled.saturating_add(bucket.throttled);
            failed = failed.saturating_add(bucket.failed);
            retry = retry.saturating_add(bucket.retry);
            unknown = unknown.saturating_add(bucket.unknown);
            latency_sum_ms = latency_sum_ms.saturating_add(bucket.latency_sum_ms);
            latency_count = latency_count.saturating_add(bucket.latency_count);
        }
        PlatformSnapshot {
            check_count_24h: saturating_i64(count),
            check_ok_24h: saturating_i64(ok),
            check_latency_ms: (latency_count > 0)
                .then(|| saturating_i64(latency_sum_ms / latency_count)),
            check_alerts_24h: saturating_i64(count.saturating_sub(ok)),
            check_throttled_24h: saturating_i64(throttled),
            check_failed_24h: saturating_i64(failed),
            check_retry_24h: saturating_i64(retry),
            check_unknown_24h: saturating_i64(unknown),
        }
    }

    fn add(&mut self, unix: i64, class: CheckClass, latency_ms: Option<u64>) {
        self.prune(unix);
        let minute = unix.div_euclid(BUCKET_SECS);
        let apply = |bucket: &mut Bucket| {
            bucket.count = bucket.count.saturating_add(1);
            match class {
                CheckClass::Ok => bucket.ok = bucket.ok.saturating_add(1),
                CheckClass::Throttled => bucket.throttled = bucket.throttled.saturating_add(1),
                CheckClass::Failed => bucket.failed = bucket.failed.saturating_add(1),
                CheckClass::Retry => bucket.retry = bucket.retry.saturating_add(1),
                CheckClass::Unknown => bucket.unknown = bucket.unknown.saturating_add(1),
            }
            if let Some(ms) = latency_ms {
                bucket.latency_sum_ms = bucket.latency_sum_ms.saturating_add(ms);
                bucket.latency_count = bucket.latency_count.saturating_add(1);
            }
        };

        if let Some(last) = self.buckets.back_mut() {
            if last.minute == minute {
                apply(last);
                return;
            }
            if minute > last.minute {
                let mut bucket = Bucket {
                    minute,
                    ..Default::default()
                };
                apply(&mut bucket);
                self.buckets.push_back(bucket);
            } else {
                // 墙钟向后调整时仍按分钟有序保存，避免出现重复桶。
                match self
                    .buckets
                    .binary_search_by_key(&minute, |bucket| bucket.minute)
                {
                    Ok(index) => apply(&mut self.buckets[index]),
                    Err(index) => {
                        let mut bucket = Bucket {
                            minute,
                            ..Default::default()
                        };
                        apply(&mut bucket);
                        self.buckets.insert(index, bucket);
                    }
                }
            }
        } else {
            let mut bucket = Bucket {
                minute,
                ..Default::default()
            };
            apply(&mut bucket);
            self.buckets.push_back(bucket);
        }
        while self.buckets.len() > BUCKET_COUNT {
            self.buckets.pop_front();
        }
    }
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// 最近一次有效派发实际走过的检查路径。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CheckRoute {
    Batch,
    Single,
    Fallback,
    Snapshot,
    #[default]
    Unknown,
}

impl CheckRoute {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::Single => "single",
            Self::Fallback => "fallback",
            Self::Snapshot => "snapshot",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PendingCheck {
    platform: String,
    /// 派发开始时刻；缺少起点时结果仍计样本，但不计入耗时。
    started: Option<Instant>,
    /// 每次派发独立令牌；旧回包不能配对到新派发。
    token: u64,
    route: CheckRoute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteRecord {
    platform: String,
    epoch: u64,
    route: CheckRoute,
}

struct Inner {
    start_unix: i64,
    platforms: HashMap<String, PlatformAgg>,
    /// 仅在途房间：房间 ID -> 平台 + 单调时钟起点。生命周期随调度器排期自然有界。
    pending: HashMap<String, PendingCheck>,
    /// 每房间最近一次有效派发的实际检查路径，带身份代次防止删除重加后复用。
    routes: HashMap<String, RouteRecord>,
    next_token: u64,
}

/// 监控统计句柄；`AppState` 与监控循环共享同一个实例。
#[derive(Clone)]
pub(crate) struct MonitorStats {
    inner: Arc<Mutex<Inner>>,
}

/// 单个平台的近 24 小时检查统计快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlatformSnapshot {
    pub(crate) check_count_24h: i64,
    pub(crate) check_ok_24h: i64,
    pub(crate) check_latency_ms: Option<i64>,
    pub(crate) check_alerts_24h: i64,
    pub(crate) check_throttled_24h: i64,
    pub(crate) check_failed_24h: i64,
    pub(crate) check_retry_24h: i64,
    pub(crate) check_unknown_24h: i64,
}

/// 所有平台统计与本次采集起始时间。
#[derive(Debug, Clone)]
pub(crate) struct MonitorStatsSnapshot {
    pub(crate) metrics_since: Option<i64>,
    pub(crate) platforms: HashMap<String, PlatformSnapshot>,
}

impl Default for MonitorStats {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorStats {
    pub(crate) fn new() -> Self {
        Self::new_at(crate::db::now_ts())
    }

    pub(crate) fn new_at(start_unix: i64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                start_unix,
                platforms: HashMap::new(),
                pending: HashMap::new(),
                routes: HashMap::new(),
                next_token: 0,
            })),
        }
    }

    /// 记录一次派发（单房排期或平台批量中的房间检查）的开始时刻。
    #[allow(dead_code)]
    pub(crate) fn dispatch(&self, platform: &str, room_id: &str, at: Instant) {
        let _ = self.remember_dispatch(platform, room_id, 0, Some(at), CheckRoute::Unknown);
    }

    /// 记录一次带实际路径与身份代次的派发，返回用于配对该次回包的令牌。
    pub(crate) fn dispatch_tracked(
        &self,
        platform: &str,
        room_id: &str,
        epoch: u64,
        at: Instant,
        route: CheckRoute,
    ) -> u64 {
        self.remember_dispatch(platform, room_id, epoch, Some(at), route)
    }

    fn remember_dispatch(
        &self,
        platform: &str,
        room_id: &str,
        epoch: u64,
        started: Option<Instant>,
        route: CheckRoute,
    ) -> u64 {
        let mut inner = self.lock();
        inner.next_token = inner.next_token.wrapping_add(1).max(1);
        let token = inner.next_token;
        inner.pending.insert(
            room_id.to_string(),
            PendingCheck {
                platform: platform.to_string(),
                started,
                token,
                route,
            },
        );
        inner.routes.insert(
            room_id.to_string(),
            RouteRecord {
                platform: platform.to_string(),
                epoch,
                route,
            },
        );
        token
    }

    /// 实际执行点确认了更具体的路径（批量回退单查 / 命中关注快照）时更新本次派发路径。
    pub(crate) fn note_route(&self, room_id: &str, token: u64, route: CheckRoute) -> bool {
        let mut inner = self.lock();
        let Some(pending) = inner.pending.get_mut(room_id) else {
            return false;
        };
        if pending.token != token {
            return false;
        }
        pending.route = route;
        let platform = pending.platform.clone();
        if let Some(record) = inner.routes.get_mut(room_id) {
            if record.platform == platform {
                record.route = route;
            }
        }
        true
    }

    /// 记录调度器收到的检查结果；兼容旧调用，每次派发只与第一个结果配对。
    #[allow(dead_code)]
    pub(crate) fn record_result(
        &self,
        room_id: &str,
        outcome: Outcome,
        received: Instant,
        now_unix: i64,
    ) {
        let mut inner = self.lock();
        let Some(check) = inner.pending.remove(room_id) else {
            return;
        };
        Self::record_sample_locked(
            &mut inner,
            &check.platform,
            outcome,
            check.started,
            received,
            now_unix,
        );
    }

    /// 仅当回包令牌与当前在途派发一致时配对；迟到/重复/跨派发回包完全忽略。
    pub(crate) fn record_result_tracked(
        &self,
        room_id: &str,
        token: u64,
        outcome: Outcome,
        received: Instant,
        now_unix: i64,
    ) -> bool {
        let mut inner = self.lock();
        if inner
            .pending
            .get(room_id)
            .is_none_or(|check| check.token != token)
        {
            return false;
        }
        let Some(check) = inner.pending.remove(room_id) else {
            return false;
        };
        Self::record_sample_locked(
            &mut inner,
            &check.platform,
            outcome,
            check.started,
            received,
            now_unix,
        );
        true
    }

    /// 结果到达时排期已不存在（房间被移除/暂停），丢弃配对与路径但不计入统计。
    pub(crate) fn forget_room(&self, room_id: &str) {
        let mut inner = self.lock();
        inner.pending.remove(room_id);
        inner.routes.remove(room_id);
    }

    /// 清理已移除房间的在途记录与路径，保持内存随现有房间有界。
    pub(crate) fn retain_rooms(&self, alive: &HashMap<String, usize>) {
        let mut inner = self.lock();
        inner
            .pending
            .retain(|room_id, _| alive.contains_key(room_id));
        inner
            .routes
            .retain(|room_id, _| alive.contains_key(room_id));
    }

    /// 监控关闭或进程停摆：旧派发不得跨关停配对或复用路径，已统计的 24h 样本保留。
    pub(crate) fn invalidate_inflight(&self) {
        let mut inner = self.lock();
        inner.pending.clear();
        inner.routes.clear();
    }

    /// 查询房间最近一次有效派发的实际路径；平台或身份代次不匹配时为 unknown。
    pub(crate) fn room_route(&self, platform: &str, room_id: &str, epoch: u64) -> &'static str {
        self.lock()
            .routes
            .get(room_id)
            .filter(|record| record.platform == platform && record.epoch == epoch)
            .map_or(CheckRoute::Unknown, |record| record.route)
            .as_str()
    }

    pub(crate) fn snapshot(&self, now_unix: i64) -> MonitorStatsSnapshot {
        let mut inner = self.lock();
        // 采集起始不晚于当前观察时刻；同时不早于近 24 小时窗口下界。
        let metrics_since = Some(
            inner
                .start_unix
                .max(now_unix.saturating_sub(WINDOW_SECS))
                .min(now_unix),
        );
        let mut platforms = HashMap::with_capacity(inner.platforms.len());
        for (platform, agg) in inner.platforms.iter_mut() {
            agg.prune(now_unix);
            platforms.insert(platform.clone(), agg.summary(now_unix));
        }
        MonitorStatsSnapshot {
            metrics_since,
            platforms,
        }
    }

    fn record_sample_locked(
        inner: &mut Inner,
        platform: &str,
        outcome: Outcome,
        started: Option<Instant>,
        received: Instant,
        now_unix: i64,
    ) {
        // Paused 是代理网络暂停，不产生检查样本；其余结果计入分母并按真实结果分类。
        let Some(class) = CheckClass::from_outcome(outcome) else {
            return;
        };
        let latency_ms = started
            .and_then(|started| received.checked_duration_since(started))
            .map(|elapsed| {
                let millis = elapsed.as_millis();
                u64::try_from(millis).unwrap_or(u64::MAX)
            });
        if !inner.platforms.contains_key(platform) && inner.platforms.len() >= MAX_PLATFORMS {
            return;
        }
        inner
            .platforms
            .entry(platform.to_string())
            .or_default()
            .add(now_unix, class, latency_ms);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::Purpose;
    use std::time::Duration;

    fn record(
        stats: &MonitorStats,
        platform: &str,
        room: &str,
        outcome: Outcome,
        started: Instant,
        elapsed: Duration,
        unix: i64,
    ) {
        stats.dispatch(platform, room, started);
        stats.record_result(room, outcome, started + elapsed, unix);
    }

    #[test]
    fn soop_throttle_and_subsequent_cooldown_have_different_causes() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 1);
        let start = Instant::now();
        let until = start + Duration::from_secs(30);
        for id in 0..107 {
            record(
                &stats,
                "soop",
                &format!("room-{id}"),
                Outcome::ThrottledUntil(until),
                start,
                Duration::ZERO,
                unix,
            );
        }
        let b = stats.snapshot(unix).platforms["soop"];
        assert_eq!(
            (b.check_count_24h, b.check_throttled_24h, b.check_retry_24h),
            (107, 107, 0)
        );
        assert_eq!(
            CheckClass::from_outcome(Outcome::RetryAt(until)),
            Some(CheckClass::Retry)
        );
    }

    #[test]
    fn classification_counts_success_and_alerts_and_excludes_paused() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        record(
            &stats,
            "bilibili",
            "ok",
            Outcome::Ok,
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "throttled",
            Outcome::Throttled,
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "failed",
            Outcome::Failed,
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "retry",
            Outcome::Retry(10),
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "retry_at",
            Outcome::RetryAt(now + Duration::from_secs(10)),
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "unknown",
            Outcome::Unknown,
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "discarded",
            Outcome::Discarded,
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "paused",
            Outcome::Paused(now, Purpose::Room, 0),
            now,
            Duration::from_millis(100),
            unix,
        );
        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 7, "Paused 不进入分母");
        assert_eq!(bili.check_ok_24h, 1, "忽略结果不计成功");
        assert_eq!(bili.check_alerts_24h, 6);
        assert_eq!(bili.check_throttled_24h, 1);
        assert_eq!(bili.check_failed_24h, 1);
        assert_eq!(bili.check_retry_24h, 2, "Retry + RetryAt");
        assert_eq!(bili.check_unknown_24h, 2, "Unknown + Discarded");
        assert_eq!(bili.check_latency_ms, Some(100));
    }

    #[test]
    fn superseded_outcome_releases_pending_without_sampling() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        stats.dispatch("bilibili", "r-sup", now);
        let received = now + Duration::from_millis(500);
        stats.record_result("r-sup", Outcome::Superseded, received, unix);
        let snap = stats.snapshot(unix);
        assert!(
            !snap.platforms.contains_key("bilibili"),
            "Superseded must not add a 24h sample or alert"
        );
        let inner = stats.lock();
        assert!(inner.pending.is_empty());
    }

    #[test]
    fn superseded_first_dispatch_keeps_route_without_sampling_or_fabricating_timing() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let start = Instant::now();
        // 首检没有派发前结果时间（started = None），路径仍按实际派发记录。
        let token = stats.remember_dispatch("bilibili", "first", 0, None, CheckRoute::Single);
        assert_eq!(stats.room_route("bilibili", "first", 0), "single");
        // 执行点细化路径后，被本地更新取代仍保留最近一次有效派发路径。
        assert!(stats.note_route("first", token, CheckRoute::Snapshot));
        assert!(stats.record_result_tracked(
            "first",
            token,
            Outcome::Superseded,
            start + Duration::from_millis(25),
            unix,
        ));
        assert_eq!(stats.room_route("bilibili", "first", 0), "snapshot");
        assert!(stats.lock().pending.is_empty());
        assert!(
            !stats.snapshot(unix).platforms.contains_key("bilibili"),
            "首检在途被取代不得采样、告警或伪造耗时/结果"
        );
        // 路径仍绑定平台与身份代次，不能跨平台或删除重加继承。
        assert_eq!(stats.room_route("douyu", "first", 0), "unknown");
        assert_eq!(stats.room_route("bilibili", "first", 1), "unknown");
    }

    #[test]
    fn result_pairs_with_dispatch_once_and_paused_consumes_pending() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        stats.dispatch("bilibili", "r1", now);
        let received = now + Duration::from_millis(200);
        stats.record_result("r1", Outcome::Ok, received, unix);
        // 同一结果重复到达不得重复计样本。
        stats.record_result("r1", Outcome::Ok, received, unix);

        stats.dispatch("bilibili", "r2", now);
        stats.record_result("r2", Outcome::Paused(now, Purpose::Room, 0), received, unix);
        // Paused 后的迟到结果不归属任何平台。
        stats.record_result("r2", Outcome::Ok, received, unix);

        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_ok_24h, 1);
        assert_eq!(bili.check_alerts_24h, 0);
        assert_eq!(bili.check_latency_ms, Some(200));
    }

    #[test]
    fn no_samples_report_zero_counts_and_null_latency() {
        let start = 1_000_000;
        let stats = MonitorStats::new_at(start);
        let snap = stats.snapshot(start + 30);
        assert!(snap.platforms.is_empty());
        assert_eq!(snap.metrics_since, Some(start));
    }

    #[test]
    fn latency_averages_only_valid_samples_with_start() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let start = Instant::now();
        record(
            &stats,
            "bilibili",
            "r1",
            Outcome::Ok,
            start,
            Duration::from_millis(250),
            unix,
        );
        record(
            &stats,
            "bilibili",
            "r2",
            Outcome::Throttled,
            start,
            Duration::from_millis(750),
            unix,
        );
        // 缺少单调时钟起点的结果：计入分母/告警，但不进入耗时分母。
        stats.remember_dispatch("bilibili", "r3", 0, None, CheckRoute::Unknown);
        stats.record_result("r3", Outcome::Unknown, start + Duration::from_secs(5), unix);
        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 3);
        assert_eq!(bili.check_ok_24h, 1);
        assert_eq!(bili.check_alerts_24h, 2);
        assert_eq!(bili.check_latency_ms, Some(500));

        // 只有缺少起点的样本时耗时为 null，不伪造。
        let only_missing = MonitorStats::new_at(unix - 10);
        only_missing.remember_dispatch("douyu", "r4", 0, None, CheckRoute::Unknown);
        only_missing.record_result("r4", Outcome::Ok, start, unix);
        let snap = only_missing.snapshot(unix);
        let douyu = snap.platforms.get("douyu").copied().unwrap();
        assert_eq!(douyu.check_count_24h, 1);
        assert_eq!(douyu.check_ok_24h, 1);
        assert_eq!(douyu.check_latency_ms, None);
    }

    #[test]
    fn samples_expire_after_the_24_hour_window() {
        let start = 1_000_000;
        let sample_unix = 1_000_020; // 对齐分钟
        let stats = MonitorStats::new_at(start);
        let now = Instant::now();
        stats.dispatch("bilibili", "r1", now);
        stats.record_result(
            "r1",
            Outcome::Ok,
            now + Duration::from_millis(100),
            sample_unix,
        );

        let before = stats.snapshot(sample_unix + WINDOW_SECS - 1);
        let bili = before.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_latency_ms, Some(100));

        let expired = stats.snapshot(sample_unix + WINDOW_SECS);
        let bili = expired.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 0);
        assert_eq!(bili.check_ok_24h, 0);
        assert_eq!(bili.check_alerts_24h, 0);
        assert_eq!(bili.check_latency_ms, None);

        let clamped_since = stats.snapshot(start + WINDOW_SECS + 100).metrics_since;
        assert_eq!(clamped_since, Some(start + 100));
    }

    #[test]
    fn platforms_are_isolated_and_buckets_are_bounded() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        record(
            &stats,
            "bilibili",
            "b1",
            Outcome::Ok,
            now,
            Duration::from_millis(100),
            unix,
        );
        record(
            &stats,
            "douyu",
            "d1",
            Outcome::Failed,
            now,
            Duration::from_millis(300),
            unix,
        );
        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        let douyu = snap.platforms.get("douyu").copied().unwrap();
        assert_eq!(
            (
                bili.check_count_24h,
                bili.check_ok_24h,
                bili.check_alerts_24h
            ),
            (1, 1, 0)
        );
        assert_eq!(bili.check_latency_ms, Some(100));
        assert_eq!(
            (
                douyu.check_count_24h,
                douyu.check_ok_24h,
                douyu.check_alerts_24h
            ),
            (1, 0, 1)
        );
        assert_eq!(douyu.check_latency_ms, Some(300));

        // 跨多天写入后桶数量不超过 24 小时固定分钟桶上限，且只淘汰最旧分钟。
        let total = BUCKET_COUNT as i64 + 120;
        for index in 0..total {
            let ts = unix + index * BUCKET_SECS;
            record(
                &stats,
                "huya",
                &format!("h{index}"),
                Outcome::Ok,
                now,
                Duration::from_millis(10),
                ts,
            );
        }
        let last_ts = unix + (total - 1) * BUCKET_SECS;
        let snap = stats.snapshot(last_ts);
        let huya_snap = snap.platforms.get("huya").copied().unwrap();
        assert_eq!(huya_snap.check_count_24h, BUCKET_COUNT as i64);
        assert_eq!(huya_snap.check_latency_ms, Some(10));
        let inner = stats.lock();
        let huya = inner.platforms.get("huya").unwrap();
        assert_eq!(huya.buckets.len(), BUCKET_COUNT);
    }

    #[test]
    fn pending_tracks_many_inflight_rooms_without_eviction() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        let total = 4200usize;
        for index in 0..total {
            stats.dispatch("bilibili", &format!("room-{index}"), now);
        }
        for index in 0..total {
            stats.record_result(
                &format!("room-{index}"),
                Outcome::Ok,
                now + Duration::from_millis(100),
                unix,
            );
        }
        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, total as i64);
        assert_eq!(bili.check_ok_24h, total as i64);
        assert_eq!(bili.check_alerts_24h, 0);
        assert_eq!(bili.check_latency_ms, Some(100));
        assert!(stats.lock().pending.is_empty());
    }

    #[test]
    fn platform_capacity_bound_keeps_existing_platforms() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        for index in 0..MAX_PLATFORMS {
            record(
                &stats,
                &format!("platform-{index}"),
                &format!("room-{index}"),
                Outcome::Ok,
                now,
                Duration::from_millis(10),
                unix,
            );
        }
        record(
            &stats,
            "overflow-platform",
            "overflow-room",
            Outcome::Ok,
            now,
            Duration::from_millis(10),
            unix,
        );
        let snap = stats.snapshot(unix);
        assert_eq!(snap.platforms.len(), MAX_PLATFORMS);
        assert_eq!(
            snap.platforms
                .get("platform-0")
                .copied()
                .unwrap()
                .check_count_24h,
            1
        );
        assert!(!snap.platforms.contains_key("overflow-platform"));
    }

    #[test]
    fn clock_rollback_excludes_future_buckets_and_clamps_metrics_since() {
        let start = 1_000_000;
        let stats = MonitorStats::new_at(start);
        let now_unix = 1_000_020;
        let future_unix = 1_003_620; // 一小时后，对齐分钟
        let now = Instant::now();
        record(
            &stats,
            "bilibili",
            "future",
            Outcome::Ok,
            now,
            Duration::from_millis(80),
            future_unix,
        );
        record(
            &stats,
            "bilibili",
            "present",
            Outcome::Ok,
            now,
            Duration::from_millis(50),
            now_unix,
        );

        let rolled = stats.snapshot(now_unix);
        let bili = rolled.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 1, "未来分钟桶不能进入当前快照");
        assert_eq!(bili.check_ok_24h, 1);
        assert_eq!(bili.check_latency_ms, Some(50));
        assert!(rolled.metrics_since.unwrap() <= now_unix);
        assert_eq!(rolled.metrics_since, Some(start));

        // 未来桶只是不进入回拨后的快照，时钟恢复后仍可统计。
        let restored = stats.snapshot(future_unix);
        let bili = restored.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 2);
        assert_eq!(bili.check_latency_ms, Some(65));

        // 采集起点也晚于回拨后的 now 时，metricsSince 不得晚于 now。
        let future_start = MonitorStats::new_at(future_unix);
        assert_eq!(
            future_start.snapshot(now_unix).metrics_since,
            Some(now_unix)
        );
    }

    #[test]
    fn removed_or_paused_room_ignores_late_results() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        stats.dispatch("bilibili", "removed", now);
        stats.dispatch("bilibili", "kept", now);
        let alive = HashMap::from([("kept".to_string(), 0)]);
        stats.retain_rooms(&alive);
        stats.record_result(
            "removed",
            Outcome::Ok,
            now + Duration::from_millis(300),
            unix,
        );
        stats.record_result(
            "kept",
            Outcome::Failed,
            now + Duration::from_millis(50),
            unix,
        );

        stats.dispatch("bilibili", "paused", now);
        stats.forget_room("paused");
        stats.record_result(
            "paused",
            Outcome::Ok,
            now + Duration::from_millis(100),
            unix,
        );

        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_ok_24h, 0);
        assert_eq!(bili.check_alerts_24h, 1);
        assert_eq!(bili.check_latency_ms, Some(50));
    }

    #[test]
    fn tracked_dispatch_records_route_and_rejects_stale_or_foreign_results() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let start = Instant::now();
        let first = stats.dispatch_tracked("bilibili", "r1", 0, start, CheckRoute::Batch);
        assert_eq!(stats.room_route("bilibili", "r1", 0), "batch");
        assert_eq!(stats.room_route("bilibili", "r1", 1), "unknown");
        assert_eq!(stats.room_route("douyu", "r1", 0), "unknown");
        assert!(!stats.note_route("r1", first + 1, CheckRoute::Fallback));
        assert_eq!(stats.room_route("bilibili", "r1", 0), "batch");
        assert!(stats.note_route("r1", first, CheckRoute::Fallback));
        assert_eq!(stats.room_route("bilibili", "r1", 0), "fallback");

        // 旧派发在新派发之后到达：令牌不匹配，不消费新 pending、不计数、不改路径。
        let second = stats.dispatch_tracked("bilibili", "r1", 0, start, CheckRoute::Single);
        assert_eq!(stats.room_route("bilibili", "r1", 0), "single");
        assert!(!stats.record_result_tracked(
            "r1",
            first,
            Outcome::Failed,
            start + Duration::from_millis(900),
            unix,
        ));
        assert!(stats.record_result_tracked(
            "r1",
            second,
            Outcome::Ok,
            start + Duration::from_millis(120),
            unix,
        ));
        assert!(!stats.record_result_tracked(
            "r1",
            second,
            Outcome::Failed,
            start + Duration::from_millis(999),
            unix,
        ));
        let snap = stats.snapshot(unix);
        let bili = snap.platforms.get("bilibili").copied().unwrap();
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_ok_24h, 1);
        assert_eq!(bili.check_latency_ms, Some(120));

        // 暂停/移除清掉在途与路径；重加代次不同也不能继承旧路径。
        let third = stats.dispatch_tracked("bilibili", "r2", 0, start, CheckRoute::Batch);
        stats.forget_room("r2");
        assert_eq!(stats.room_route("bilibili", "r2", 0), "unknown");
        assert!(!stats.record_result_tracked(
            "r2",
            third,
            Outcome::Ok,
            start + Duration::from_millis(50),
            unix,
        ));
        let readded = stats.dispatch_tracked("bilibili", "r2", 1, start, CheckRoute::Snapshot);
        assert_eq!(stats.room_route("bilibili", "r2", 1), "snapshot");
        assert_eq!(stats.room_route("bilibili", "r2", 0), "unknown");
        assert!(stats.record_result_tracked(
            "r2",
            readded,
            Outcome::Ok,
            start + Duration::from_millis(60),
            unix,
        ));
        assert_eq!(stats.room_route("bilibili", "r2", 1), "snapshot");

        // 监控关闭：在途作废、路径清空，但已完成样本仍保留。
        let before_disable = stats.snapshot(unix).platforms["bilibili"].check_count_24h;
        let fourth = stats.dispatch_tracked("bilibili", "r3", 0, start, CheckRoute::Batch);
        assert_eq!(stats.room_route("bilibili", "r3", 0), "batch");
        stats.invalidate_inflight();
        assert_eq!(stats.room_route("bilibili", "r3", 0), "unknown");
        assert!(!stats.record_result_tracked(
            "r3",
            fourth,
            Outcome::Ok,
            start + Duration::from_millis(20),
            unix,
        ));
        assert_eq!(
            stats.snapshot(unix).platforms["bilibili"].check_count_24h,
            before_disable
        );
    }

    #[test]
    fn legacy_dispatch_keeps_unknown_route_and_retain_cleans_paths() {
        let unix = 1_000_020;
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        stats.dispatch("douyu", "legacy", now);
        stats.dispatch("douyu", "removed", now);
        assert_eq!(stats.room_route("douyu", "legacy", 0), "unknown");
        assert_eq!(stats.room_route("douyu", "removed", 0), "unknown");
        let alive = HashMap::from([("legacy".to_string(), 0)]);
        stats.retain_rooms(&alive);
        stats.record_result("legacy", Outcome::Ok, now + Duration::from_millis(30), unix);
        stats.record_result(
            "removed",
            Outcome::Ok,
            now + Duration::from_millis(30),
            unix,
        );
        let snap = stats.snapshot(unix);
        let douyu = snap.platforms.get("douyu").copied().unwrap();
        assert_eq!(douyu.check_count_24h, 1);
        assert_eq!(douyu.check_ok_24h, 1);
        assert_eq!(douyu.check_latency_ms, Some(30));
    }

    #[test]
    fn large_sample_24h_aggregates_by_platform_route_and_outcome() {
        let unix = (1_000_020 / 60) * 60;
        let stats = MonitorStats::new_at(unix - 3600);
        let start = Instant::now();
        let platforms = ["bilibili", "douyu", "douyin", "huya"];
        let routes = [
            CheckRoute::Batch,
            CheckRoute::Single,
            CheckRoute::Fallback,
            CheckRoute::Snapshot,
        ];
        let per_platform = 2500usize;
        let mut expected_counts = HashMap::new();
        let mut expected_ok = HashMap::new();
        let mut expected_latency_sum = HashMap::new();
        for (platform_index, platform) in platforms.iter().enumerate() {
            let mut count = 0i64;
            let mut ok = 0i64;
            let mut latency_sum = 0u64;
            for index in 0..per_platform {
                let room = format!("{platform}-{index}");
                let route = routes[(index + platform_index) % routes.len()];
                let token = stats.dispatch_tracked(platform, &room, 0, start, route);
                assert_eq!(stats.room_route(platform, &room, 0), route.as_str());
                let elapsed = 10 + (index as u64 % 90);
                let outcome = match index % 8 {
                    0 | 1 => Outcome::Ok,
                    2 => Outcome::Throttled,
                    3 => Outcome::Failed,
                    4 => Outcome::Retry(5),
                    5 => Outcome::RetryAt(start + Duration::from_secs(5)),
                    6 => Outcome::Unknown,
                    7 => Outcome::Discarded,
                    _ => unreachable!(),
                };
                // 每个平台每 50 个房间混入一次网络暂停：消费派发但不计入样本。
                let paused = index % 50 == 49;
                let outcome = if paused {
                    Outcome::Paused(start, Purpose::Room, 0)
                } else {
                    outcome
                };
                assert!(stats.record_result_tracked(
                    &room,
                    token,
                    outcome,
                    start + Duration::from_millis(elapsed),
                    unix + (index % 60) as i64,
                ));
                if !paused {
                    count += 1;
                    if index % 8 < 2 {
                        ok += 1;
                    }
                    latency_sum += elapsed;
                }
            }
            expected_counts.insert((*platform).to_string(), count);
            expected_ok.insert((*platform).to_string(), ok);
            expected_latency_sum.insert((*platform).to_string(), latency_sum);
        }
        let snap = stats.snapshot(unix + 60);
        assert_eq!(snap.metrics_since, Some(unix - 3600));
        assert_eq!(snap.platforms.len(), platforms.len());
        for platform in platforms {
            let p = snap.platforms.get(platform).copied().unwrap();
            let expected_count = expected_counts[platform];
            assert_eq!(p.check_count_24h, expected_count, "{platform} count");
            assert_eq!(p.check_ok_24h, expected_ok[platform], "{platform} ok");
            assert_eq!(
                p.check_alerts_24h,
                expected_count - expected_ok[platform],
                "{platform} alerts"
            );
            assert_eq!(
                p.check_latency_ms,
                Some((expected_latency_sum[platform] / expected_count as u64) as i64),
                "{platform} average latency"
            );
            let throttled = (0..per_platform)
                .filter(|i| i % 50 != 49 && i % 8 == 2)
                .count() as i64;
            let failed = (0..per_platform)
                .filter(|i| i % 50 != 49 && i % 8 == 3)
                .count() as i64;
            let retry = (0..per_platform)
                .filter(|i| i % 50 != 49 && (i % 8 == 4 || i % 8 == 5))
                .count() as i64;
            let unknown = (0..per_platform)
                .filter(|i| i % 50 != 49 && i % 8 >= 6)
                .count() as i64;
            assert_eq!(p.check_throttled_24h, throttled);
            assert_eq!(p.check_failed_24h, failed);
            assert_eq!(p.check_retry_24h, retry);
            assert_eq!(p.check_unknown_24h, unknown);
            assert_eq!(
                p.check_throttled_24h
                    + p.check_failed_24h
                    + p.check_retry_24h
                    + p.check_unknown_24h
                    + p.check_ok_24h,
                p.check_count_24h
            );
        }
        assert!(stats.lock().pending.is_empty());
        assert_eq!(stats.lock().routes.len(), per_platform * platforms.len());

        let expired = stats.snapshot(unix + WINDOW_SECS + 60);
        for platform in platforms {
            let p = expired.platforms.get(platform).copied().unwrap();
            assert_eq!(p.check_count_24h, 0);
            assert_eq!(p.check_ok_24h, 0);
            assert_eq!(p.check_alerts_24h, 0);
            assert_eq!(p.check_latency_ms, None);
        }
    }
}
