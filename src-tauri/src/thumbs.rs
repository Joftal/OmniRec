//! 媒体库缩略图：把一段录像按时间平均切 9 帧，拼成一张 3x3 联系表。
//!
//! 为什么是九宫格而不是单帧：直播录像前几秒经常是黑屏或过场，
//! 单帧抽到黑屏就整张卡都认不出来；九帧能同时看到场景、弹幕、字幕，
//! 一眼就知道是哪一场。
//!
//! 为什么用 9 次 -ss 精确跳转，而不是 fps=9/时长 一次解码：
//! fps 滤镜按帧序号取帧，输出帧落在哪一帧取决于起始时间与取整方式，
//! 实测 150 秒的片子最后一格落在 141 秒，尾部 9 秒完全没覆盖。
//! 改成按 t = 时长 x (k + 0.5) / 9 逐点跳转，九格严格等距，
//! 且每次只解码目标帧附近，两小时的录像也不用整段解码。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;

use crate::error::AppError;
use crate::ffmpeg;
use crate::stream::StreamServer;

/// 缩略图生成完成后广播：前端按 sessionId 替换卡片封面。
pub const EVENT_THUMB: &str = "media://thumb";
/// 单格宽度；3 格加两条 4px 缝 = 968 宽，卡片里够清晰又不至于太大。
pub const CELL_WIDTH: u32 = 320;
/// 单格高度（统一按 16:9 裁进格子，竖屏素材左右补边）。
pub const CELL_HEIGHT: u32 = 180;
/// 格子之间的缝。
pub const PAD: u32 = 4;
/// 同时最多跑两个 ffmpeg，避免进媒体库时 CPU 飙满。
const CONCURRENCY: usize = 2;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbReady {
    pub session_id: String,
    /// 回环服务上的图片地址
    pub url: String,
}

pub struct Thumbs {
    dir: PathBuf,
    slots: Arc<Semaphore>,
    /// 同一 session_id 去重，避免并发列表刷新与收尾重复启动多份缩略图 FFmpeg。
    in_flight: Mutex<HashSet<String>>,
    /// 缩略图也走回环 HTTP：前端 img 直接吃 http://127.0.0.1，
    /// 不用为 asset 协议单独开权限，CSP 里现成的 img-src 就够。
    server: Arc<StreamServer>,
    jobs: Arc<crate::jobs::Jobs>,
}

struct InFlightGuard<'a> {
    set: &'a Mutex<HashSet<String>>,
    id: String,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.id);
        }
    }
}

/// 持锁重查得到的最新会话决定实际生成用的文件与时长：
/// 排队等待期间手动转封装/时长校准可能已更新 `file_path` / `duration_ms`，
/// 不能继续使用入队时的旧快照。路径口径与媒体库一致：优先 `file_path`，
/// 缺失时回落到未删除的源封装 `source_path`。
fn refreshed_thumbnail_target(session: &omnirec_ipc::RecordSession) -> Option<(PathBuf, i64)> {
    let file_path = session
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let source_path = if session.source_deleted {
        None
    } else {
        session
            .source_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
    };
    file_path
        .or(source_path)
        .map(PathBuf::from)
        .map(|path| (path, session.duration_ms.max(0)))
}

pub(crate) fn remove_image(dir: &Path, session_id: &str) {
    if !crate::session_cache::session_id(session_id) {
        return;
    }
    let path = dir.join(format!("{session_id}.jpg"));
    if path.is_file() {
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::debug!(id = %session_id, "已删除录像缩略图"),
            Err(err) => tracing::warn!(id = %session_id, error = %err, "删除录像缩略图失败"),
        }
    }
}

impl Thumbs {
    pub fn new(dir: PathBuf, server: Arc<StreamServer>, jobs: Arc<crate::jobs::Jobs>) -> Self {
        Self {
            dir,
            slots: Arc::new(Semaphore::new(CONCURRENCY)),
            in_flight: Mutex::new(HashSet::new()),
            server,
            jobs,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 已经生成过的直接返回可访问地址，省一次 ffmpeg。
    pub fn url_for(&self, session_id: &str) -> Option<String> {
        let path = self.dir.join(format!("{session_id}.jpg"));
        has_image(&path).then(|| {
            self.server
                .asset_url("thumbs", &format!("{session_id}.jpg"))
        })
    }

    /// 删掉一条录像时顺手清掉它的缩略图，避免缓存越积越多。
    pub fn remove(&self, session_id: &str) {
        remove_image(&self.dir, session_id);
    }

    /// 给这一页里缺缩略图的录像排队生成；调用方不等结果，完成后走事件。
    pub fn ensure(self: &Arc<Self>, app: AppHandle, items: Vec<(String, String, i64)>) {
        self.ensure_inner(app, items, false);
    }

    /// 录制收尾自带的封面：同时把 thumbnail 阶段写进任务时间线。
    pub fn ensure_tracked(self: &Arc<Self>, app: AppHandle, items: Vec<(String, String, i64)>) {
        self.ensure_inner(app, items, true);
    }

    fn ensure_inner(
        self: &Arc<Self>,
        app: AppHandle,
        items: Vec<(String, String, i64)>,
        tracked: bool,
    ) {
        for (session_id, queued_source, queued_duration_ms) in items {
            if self.url_for(&session_id).is_some() {
                if tracked {
                    self.jobs.emit_session(
                        &session_id,
                        "thumbnail",
                        "thumbnail",
                        "done",
                        100,
                        None,
                    );
                }
                continue;
            }
            {
                let mut set = self.in_flight.lock().expect("缩略图去重表被污染");
                if !set.insert(session_id.clone()) {
                    continue;
                }
            }
            tracing::debug!(
                id = %session_id,
                source = %queued_source,
                duration_ms = queued_duration_ms,
                "缩略图已排队"
            );
            if tracked {
                self.jobs.emit_session(
                    &session_id,
                    "thumbnail",
                    "thumbnail",
                    "running",
                    0,
                    Some("生成封面缩略图"),
                );
            }
            let this = self.clone();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let _guard = InFlightGuard {
                    set: &this.in_flight,
                    id: session_id.clone(),
                };
                let emit_early_terminal = |state: &str, msg: Option<&str>| {
                    if tracked {
                        this.jobs.emit_session(
                            &session_id,
                            "thumbnail",
                            "thumbnail",
                            state,
                            0,
                            msg,
                        );
                    }
                };
                let Ok(_permit) = this.slots.acquire().await else {
                    tracing::warn!(id = %session_id, "缩略图队列已关闭，跳过生成");
                    emit_early_terminal("cancelled", Some("缩略图队列已关闭"));
                    return;
                };
                // 排队期间可能已经被别的请求生成好了。
                if this.url_for(&session_id).is_some() {
                    if tracked {
                        this.jobs.emit_session(
                            &session_id,
                            "thumbnail",
                            "thumbnail",
                            "done",
                            100,
                            None,
                        );
                    }
                    return;
                }
                use tauri::Manager;
                let Some(state) = app.try_state::<crate::state::AppState>() else {
                    emit_early_terminal("cancelled", Some("应用状态不可用"));
                    return;
                };
                let Ok(group) = state.db.session_media_lock(&session_id) else {
                    emit_early_terminal("failed", Some("无法获取录像缩略图读锁"));
                    return;
                };
                let _media = group.read_owned().await;
                let session = match state.db.get_session(&session_id) {
                    Ok(Some(session)) => session,
                    Ok(None) => {
                        emit_early_terminal("cancelled", Some("录像已移除"));
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(id = %session_id, error = %err, "缩略图：持锁后重查录像记录失败");
                        emit_early_terminal("failed", Some("无法读取录像记录"));
                        return;
                    }
                };
                let Some((source, duration_ms)) = refreshed_thumbnail_target(&session) else {
                    emit_early_terminal("cancelled", Some("录像文件不存在"));
                    return;
                };
                match this.generate(&session_id, &source, duration_ms).await {
                    Ok(_) => {
                        if tracked {
                            this.jobs.emit_session(
                                &session_id,
                                "thumbnail",
                                "thumbnail",
                                "done",
                                100,
                                None,
                            );
                        }
                        if let Some(url) = this.url_for(&session_id) {
                            let event = ThumbReady {
                                session_id: session_id.clone(),
                                url,
                            };
                            if let Err(err) = app.emit(EVENT_THUMB, event) {
                                tracing::warn!(id = %session_id, error = %err, "缩略图完成事件发送失败");
                            } else {
                                tracing::debug!(id = %session_id, "缩略图已生成");
                            }
                        }
                    }
                    Err(err) => {
                        if tracked {
                            this.jobs.emit_session(
                                &session_id,
                                "thumbnail",
                                "thumbnail",
                                "failed",
                                0,
                                Some(&err.localized_message()),
                            );
                        }
                        tracing::warn!(id = %session_id, error = %err, "缩略图生成失败");
                    }
                }
            });
        }
    }

    async fn generate(
        &self,
        session_id: &str,
        source: &Path,
        duration_ms: i64,
    ) -> Result<PathBuf, AppError> {
        if !source.is_file() {
            return Err(AppError::Path(format!(
                "源文件不存在：{}",
                source.display()
            )));
        }
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|err| AppError::from_io(err, &self.dir))?;
        let out = self.dir.join(format!("{session_id}.jpg"));
        let duration_ms = if duration_ms > 0 {
            duration_ms
        } else {
            crate::post::media_duration_ms(source)
                .await
                .and_then(|ms| i64::try_from(ms).ok())
                .unwrap_or(0)
        };
        let image = if duration_ms > 0 {
            match render(source, &self.dir, duration_ms).await {
                Ok(image) => image,
                Err(AppError::Ffmpeg(err)) => {
                    tracing::debug!(id = %session_id, %err, "定位抽帧失败，改为顺序抽帧");
                    render(source, &self.dir, 0).await?
                }
                Err(err) => return Err(err),
            }
        } else {
            render(source, &self.dir, 0).await?
        };
        image
            .persist(&out)
            .map_err(|err| AppError::from_io(err.error, &out))?;
        Ok(out)
    }
}

fn has_image(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

async fn render(
    source: &Path,
    dir: &Path,
    duration_ms: i64,
) -> Result<tempfile::TempPath, AppError> {
    let image = tempfile::Builder::new()
        .prefix(".thumb-")
        .suffix(".jpg")
        .tempfile_in(dir)
        .map_err(|err| AppError::from_io(err, dir))?
        .into_temp_path();
    let mut command = crate::process::background_async(ffmpeg::binary());
    command.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
    if duration_ms > 0 {
        // 每个采样点各开一个输入：-ss 放在 -i 前面走快速跳转，只解到目标帧。
        for point in seek_points(duration_ms) {
            command
                .arg("-ss")
                .arg(format!("{:.3}", point as f64 / 1000.0))
                .arg("-i")
                .arg(source);
        }
        command.arg("-filter_complex").arg(grid_filter());
    } else {
        command.arg("-i").arg(source).arg("-vf").arg(tile_filter());
    }
    command
        .args(["-frames:v", "1", "-pix_fmt", "yuvj420p", "-q:v", "4"])
        .arg(&image);
    let output = crate::process::media_probe(&mut command, std::time::Duration::from_secs(45))
        .await
        .map_err(|err| AppError::Internal(format!("运行缩略图 ffmpeg 失败：{err}")))?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::Ffmpeg(format!("缩略图生成失败：{}", text.trim())));
    }
    if !has_image(&image) {
        return Err(AppError::Ffmpeg("缩略图生成失败：没有有效输出文件".into()));
    }
    Ok(image)
}

/// 九个采样点：每格取该段的中点，t = 时长 x (k + 0.5) / 9。
///
/// 取中点而不是等分端点：第一格不会是 0 秒的黑屏，最后一格也不会贴着
/// 文件尾（录像结尾常常是断开连接的黑帧）。
pub fn seek_points(duration_ms: i64) -> Vec<i64> {
    let last = (duration_ms - 1).max(0);
    (0..9)
        .map(|k| {
            let point = (duration_ms as f64) * (k as f64 + 0.5) / 9.0;
            (point.round() as i64).clamp(0, last)
        })
        .collect()
}

/// 九格在 968x548 画布上的位置：每格 320x180，缝 4px。
pub fn xstack_layout() -> String {
    let mut parts = Vec::with_capacity(9);
    for row in 0..3u32 {
        for col in 0..3u32 {
            let x = col * (CELL_WIDTH + PAD);
            let y = row * (CELL_HEIGHT + PAD);
            parts.push(format!("{x}_{y}"));
        }
    }
    parts.join("|")
}

/// 每格统一缩到 320x180 并补边，保持偶数尺寸以便输出 YUV 4:2:0。
fn cell_filter() -> String {
    format!(
        "scale={CELL_WIDTH}:{CELL_HEIGHT}:force_original_aspect_ratio=decrease:force_divisible_by=2,\
pad={CELL_WIDTH}:{CELL_HEIGHT}:(ow-iw)/2:(oh-ih)/2:color=0x101010,setsar=1"
    )
}

/// 完整滤镜图：9 路输入各自取 1 帧，再按固定坐标拼成 3x3。
pub fn grid_filter() -> String {
    let mut graph = String::new();
    let cell = cell_filter();
    for index in 0..9 {
        graph.push_str(&format!(
            "[{index}:v]{cell},trim=end_frame=1,setpts=PTS-STARTPTS[v{index}];"
        ));
    }
    for index in 0..9 {
        graph.push_str(&format!("[v{index}]"));
    }
    graph.push_str(&format!(
        "xstack=inputs=9:layout={}:fill=0x101010",
        xstack_layout()
    ));
    graph
}

/// 顺序抽帧从第一帧开始。时间戳停滞时按帧数推进，短片用末帧补满。
fn tile_filter() -> String {
    format!(
        "select='isnan(prev_selected_t)+gte(t-prev_selected_t,1)+gte(n-prev_selected_n,120)',{},\
tpad=stop_mode=clone:stop=8,tile=3x3:padding={PAD}:margin=0:color=0x101010",
        cell_filter()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nine_seeks_sit_in_the_middle_of_equal_slices() {
        assert_eq!(
            seek_points(150_000),
            vec![8_333, 25_000, 41_667, 58_333, 75_000, 91_667, 108_333, 125_000, 141_667]
        );
    }

    #[test]
    fn seeks_never_leave_the_file() {
        for duration in [1_i64, 900, 5_000, 600_000, 10_800_000] {
            let points = seek_points(duration);
            assert_eq!(points.len(), 9);
            assert!(points[0] >= 0, "首点越界：{points:?}");
            assert!(
                points[8] <= (duration - 1).max(0),
                "末点越界：{points:?} / {duration}"
            );
        }
    }

    #[test]
    fn grid_places_nine_cells_with_four_pixel_gaps() {
        let filter = grid_filter();
        assert!(filter.contains("[8:v]"), "{filter}");
        assert!(filter.contains("xstack=inputs=9"), "{filter}");
        assert!(
            filter.contains("0_0|324_0|648_0|0_184|324_184|648_184|0_368|324_368|648_368"),
            "{filter}"
        );
    }

    #[test]
    fn refreshed_session_after_lock_uses_latest_path_and_duration() {
        let db = crate::db::Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES ('r','bilibili','1','fixture',0,0);
             INSERT INTO record_session (id,room_id,started_at,status,file_path,duration_ms)
             VALUES ('s','r',1,'finished','/tmp/old.flv',5000);",
        )
        .expect("播种失败");
        let stale = db.get_session("s").expect("查询失败").expect("会话存在");
        let (stale_path, stale_duration) =
            refreshed_thumbnail_target(&stale).expect("旧快照应有路径");
        assert_eq!(stale_path, PathBuf::from("/tmp/old.flv"));
        assert_eq!(stale_duration, 5_000);

        // 等锁期间后处理完成转封装并校准时长：持锁后重查必须选用新路径与新时长。
        db.exec_batch_for_test(
            "UPDATE record_session SET file_path='/tmp/new.mp4', duration_ms=93000 WHERE id='s';",
        )
        .expect("更新失败");
        let latest = db.get_session("s").expect("重查失败").expect("会话存在");
        let (path, duration_ms) = refreshed_thumbnail_target(&latest).expect("最新会话应有路径");
        assert_eq!(path, PathBuf::from("/tmp/new.mp4"));
        assert_eq!(duration_ms, 93_000);
        assert_ne!(path, stale_path, "不能继续传陈旧路径给 generate");

        let mut fallback = latest;
        fallback.file_path = Some("   ".into());
        fallback.source_path = Some("/tmp/source.flv".into());
        fallback.source_deleted = false;
        assert_eq!(
            refreshed_thumbnail_target(&fallback).map(|(path, _)| path),
            Some(PathBuf::from("/tmp/source.flv"))
        );
    }

    #[tokio::test]
    #[ignore = "需要真实 FFmpeg"]
    async fn unknown_duration_fallback_fills_grid_from_one_portrait_frame() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("one-frame.h264");
        let mut ffmpeg = crate::process::background_async(ffmpeg::binary());
        let status = ffmpeg
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=white:s=80x120:r=25",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
            ])
            .arg(&source)
            .status()
            .await
            .unwrap();
        assert!(status.success());

        let image = render(&source, dir.path(), 0).await.unwrap();
        let decoded = crate::process::background_async(crate::ffmpeg::binary())
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&image)
            .args(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
            .output()
            .await
            .unwrap();
        assert!(decoded.status.success(), "{decoded:?}");
        assert_eq!(decoded.stdout.len(), 968 * 548);
        for y in [90, 274, 458] {
            for x in [160, 484, 808] {
                assert!(decoded.stdout[y * 968 + x] > 230);
            }
        }
        assert!(decoded.stdout[90 * 968 + 20] < 32);
    }
}
