//! 304 实际视频显示宽高采集：正式媒体确认后异步、有界地探测首段 MPEG-TS 分片前缀。
//!
//! 约束：
//! - 不持有 `Recorder::inner` 锁执行文件或子进程 I/O；
//! - 只复制有限前缀到系统临时文件再复用 `post::probe_burn_source_with_timeout`，
//!   不修改录制目录，避免与 Windows 写入端产生文件锁竞争；
//! - 通过 `(session_id, process_seq, probe_gen)` 防止旧进程/切换前的晚到结果污染当前状态；
//! - 探测失败只保留 `None`，绝不根据配置、档位名或候选参数猜测。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use omnirec_ipc::RecordingInfo;
use tauri::AppHandle;
use tokio::sync::Semaphore;

use super::Recorder;
use crate::segment;

const TS_PACKET_BYTES: u64 = 188;
const MAX_LIVE_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;
const LIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LIVE_PROBE_ATTEMPTS: usize = 3;
const LIVE_PROBE_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(800), Duration::from_millis(1600)];

static LIVE_PROBE_SLOTS: Semaphore = Semaphore::const_new(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LiveProbeTarget {
    pub(super) room_id: String,
    pub(super) session_id: String,
    pub(super) process_seq: u32,
    pub(super) probe_gen: u64,
    pub(super) file_path: PathBuf,
    pub(super) first_part: u32,
}

pub(super) fn should_apply_probe(
    active_session_id: &str,
    active_process_seq: u32,
    active_probe_gen: u64,
    target: &LiveProbeTarget,
) -> bool {
    active_session_id == target.session_id
        && active_process_seq == target.process_seq
        && active_probe_gen == target.probe_gen
}

pub(super) fn apply_live_video_size(
    recording: &mut RecordingInfo,
    width: u32,
    height: u32,
) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let next_w = Some(width);
    let next_h = Some(height);
    if recording.video_width == next_w && recording.video_height == next_h {
        return false;
    }
    recording.video_width = next_w;
    recording.video_height = next_h;
    true
}

pub(super) fn clear_live_video_size(recording: &mut RecordingInfo) -> bool {
    if recording.video_width.is_none() && recording.video_height.is_none() {
        return false;
    }
    recording.video_width = None;
    recording.video_height = None;
    true
}

/// 从当前进程起始分片读取有界 MPEG-TS 前缀并写入自动清理的临时文件。
pub(super) fn snapshot_first_ts_part(
    master: &Path,
    first_part: u32,
) -> std::io::Result<Option<tempfile::NamedTempFile>> {
    let Some(part) = segment::collect_parts_range(master, first_part, None)
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let file = match std::fs::File::open(&part) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let len = file.metadata()?.len();
    let aligned = len.min(MAX_LIVE_SNAPSHOT_BYTES) / TS_PACKET_BYTES * TS_PACKET_BYTES;
    if aligned < TS_PACKET_BYTES * 2 {
        return Ok(None);
    }
    let mut tmp = tempfile::Builder::new()
        .prefix("omnirec-dim-")
        .suffix(".ts")
        .tempfile()?;
    let copied = std::io::copy(&mut file.take(aligned), &mut tmp)?;
    if copied < TS_PACKET_BYTES * 2 {
        return Ok(None);
    }
    Ok(Some(tmp))
}

impl Recorder {
    pub(super) fn live_probe_target_current(&self, target: &LiveProbeTarget) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(&target.room_id)
            .is_some_and(|active| {
                active.stop_reason.is_none()
                    && should_apply_probe(
                        &active.recording.session_id,
                        active.process_seq,
                        active.media_probe_gen,
                        target,
                    )
            })
    }

    pub(super) fn schedule_live_media_probe(
        self: &Arc<Self>,
        app: AppHandle,
        target: LiveProbeTarget,
    ) {
        let rec = Arc::downgrade(self);
        tokio::spawn(async move {
            if crate::process::shutting_down() {
                return;
            }
            let Some(probe_rec) = rec.upgrade() else {
                return;
            };
            if !probe_rec.live_probe_target_current(&target) {
                return;
            }
            // 无 ffprobe 时直接退出，避免为每场录制白等重试窗口。
            if crate::ffmpeg::probe_binary_async().await.is_none() {
                return;
            }
            drop(probe_rec);

            let mut shutdown_rx = crate::process::subscribe_shutdown();
            let permit = tokio::select! {
                _ = shutdown_rx.wait_for(|stopped| *stopped) => return,
                result = LIVE_PROBE_SLOTS.acquire() => match result {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            let _permit = permit;

            for attempt in 0..MAX_LIVE_PROBE_ATTEMPTS {
                if crate::process::shutting_down() {
                    return;
                }
                let Some(probe_rec) = rec.upgrade() else {
                    return;
                };
                if !probe_rec.live_probe_target_current(&target) {
                    return;
                }
                let master = target.file_path.clone();
                let first_part = target.first_part;
                let snapshot = tokio::task::spawn_blocking(move || {
                    snapshot_first_ts_part(&master, first_part)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();

                let measured = if let Some(tmp) = snapshot {
                    let size = tokio::select! {
                        _ = shutdown_rx.wait_for(|stopped| *stopped) => None,
                        result = crate::post::probe_burn_source_with_timeout(
                            tmp.path(),
                            LIVE_PROBE_TIMEOUT,
                        ) => result.ok().and_then(|info| info.display_size()),
                    };
                    drop(tmp);
                    size
                } else {
                    None
                };
                if crate::process::shutting_down() {
                    return;
                }

                if let Some((width, height)) = measured {
                    // 与切流清空分辨率串行，避免旧探测结果在数据库里覆盖刚提交的重置。
                    let changed = {
                        let _sync = probe_rec
                            .video_size_sync
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let changed = {
                            let mut inner = probe_rec.inner.lock().expect("录制状态被污染");
                            match inner.get_mut(&target.room_id) {
                                Some(active)
                                    if active.stop_reason.is_none()
                                        && should_apply_probe(
                                            &active.recording.session_id,
                                            active.process_seq,
                                            active.media_probe_gen,
                                            &target,
                                        ) =>
                                {
                                    apply_live_video_size(&mut active.recording, width, height)
                                }
                                _ => return,
                            }
                        };
                        if let Err(err) = probe_rec
                            .db
                            .update_recording_video_size(&target.session_id, Some((width, height)))
                        {
                            tracing::debug!(
                                room_id = %target.room_id,
                                session_id = %target.session_id,
                                %err,
                                "写入实时视频分辨率失败"
                            );
                        }
                        changed
                    };
                    if changed {
                        probe_rec.broadcast_room(&app, &target.room_id);
                    }
                    return;
                }

                if let Some(delay) = LIVE_PROBE_RETRY_DELAYS.get(attempt) {
                    if probe_rec.sleep_or_shutdown(*delay).await {
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::tests::{dummy_child, stop_test_active, test_active};

    #[tokio::test]
    async fn live_size_helpers_reject_zero_and_stale_probe_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &path, dummy_child(), "title");
        assert!(!apply_live_video_size(&mut active.recording, 0, 1080));
        assert!(!apply_live_video_size(&mut active.recording, 1920, 0));
        assert_eq!(active.recording.video_width, None);
        assert_eq!(active.recording.video_height, None);

        assert!(apply_live_video_size(&mut active.recording, 1920, 1080));
        assert!(!apply_live_video_size(&mut active.recording, 1920, 1080));
        assert_eq!(active.recording.video_width, Some(1920));
        assert_eq!(active.recording.video_height, Some(1080));

        let target = LiveProbeTarget {
            room_id: "r1".into(),
            session_id: "s1".into(),
            process_seq: 1,
            probe_gen: 0,
            file_path: path.clone(),
            first_part: 0,
        };
        assert!(should_apply_probe("s1", 1, 0, &target));
        assert!(!should_apply_probe("s2", 1, 0, &target));
        assert!(!should_apply_probe("s1", 2, 0, &target));
        assert!(!should_apply_probe("s1", 1, 1, &target));

        assert!(clear_live_video_size(&mut active.recording));
        assert!(!clear_live_video_size(&mut active.recording));
        assert_eq!(active.recording.video_width, None);
        assert_eq!(active.recording.video_height, None);
        stop_test_active(&mut active).await;
    }

    #[test]
    fn snapshot_aligns_ts_packets_and_ignores_tiny_parts() {
        let dir = tempfile::tempdir().unwrap();
        let master = dir.path().join("live.flv");
        let part0 = segment::part_name(&master, 0);
        std::fs::write(&part0, vec![0x47u8; 188]).unwrap();
        assert!(snapshot_first_ts_part(&master, 0).unwrap().is_none());

        std::fs::write(&part0, vec![0x47u8; 188 * 3 + 55]).unwrap();
        let snap = snapshot_first_ts_part(&master, 0).unwrap().unwrap();
        assert_eq!(snap.as_file().metadata().unwrap().len(), 188 * 3);
        assert!(snapshot_first_ts_part(&master, 1).unwrap().is_none());
    }
}
