//! SOOP 的短直播窗口可能在 FFmpeg 串行取片时滑走。只为普通直播 TS
//! 根清单按序取片，复用原代理的授权、下载合并、缓存和流式大分片路径。
use super::*;
use futures_util::{StreamExt, TryStreamExt};
use std::collections::VecDeque;
use std::io::{Error, ErrorKind};

const DEPTH: usize = 3;

struct Window {
    first: u64,
    parts: VecDeque<Resource>,
    end: bool,
    refresh: Duration,
    retry_window: Duration,
}

impl Window {
    // 只接受刚经 controlled_manifest 改写、已登记的完整 TS。特殊 HLS 仍由 FFmpeg 处理。
    fn parse(core: &Core, bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut first = None;
        let mut end = false;
        let mut parts = VecDeque::new();
        let mut pending = false;
        let mut target = 2u64;
        let resources = core.resources.lock().ok()?;
        for line in text.lines().map(str::trim) {
            if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                first = Some(value.trim().parse::<u64>().ok()?);
            } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                target = value.trim().parse().ok()?;
            } else if line == "#EXT-X-ENDLIST" {
                end = true;
            } else if line.starts_with("#EXTINF:") {
                if pending {
                    return None;
                }
                pending = true;
            } else if [
                "#EXT-X-KEY:",
                "#EXT-X-MAP:",
                "#EXT-X-BYTERANGE:",
                "#EXT-X-PART:",
                "#EXT-X-DISCONTINUITY",
                "#EXT-X-STREAM-INF:",
                "#EXT-X-SKIP:",
                "#EXT-X-GAP",
                "#EXT-X-I-FRAMES-ONLY",
                "#EXT-X-PLAYLIST-TYPE:",
            ]
            .iter()
            .any(|tag| line.starts_with(tag))
            {
                return None;
            } else if !line.is_empty() && !line.starts_with('#') {
                let id = line.strip_suffix("/segment.ts")?.rsplit('/').next()?;
                if !pending || core.local_url(id, "segment.ts") != line {
                    return None;
                }
                let resource = resources.get(id)?;
                if resource.kind != ResourceKind::Raw {
                    return None;
                }
                parts.push_back(resource);
                pending = false;
            }
        }
        let first = first?;
        first.checked_add(parts.len() as u64)?;
        if pending || parts.is_empty() {
            return None;
        }
        Some(Self {
            first,
            parts,
            end,
            retry_window: Duration::from_secs(target.saturating_mul(2).clamp(2, 5)),
            refresh: Duration::from_millis((target.clamp(1, 6) * 500).max(850)),
        })
    }

    fn advance(&mut self, expected: u64) -> std::io::Result<()> {
        if expected < self.first {
            tracing::warn!(
                expected,
                available = self.first,
                "SOOP 录制所需分片已滑出直播窗口"
            );
            return Err(Error::other("SOOP live window gap"));
        }
        let skip = (expected - self.first).min(self.parts.len() as u64);
        self.parts.drain(..skip as usize);
        self.first += skip;
        Ok(())
    }
}

// 仅在交付第一字节之前补拉原分片一次。超大分片开始透传后发生的
// 断流仍由录制器处理，不能把整片重新拼接到已交付的半片后面。
async fn fetch(
    core: &Arc<Core>,
    resource: Resource,
    retry_window: Option<Duration>,
) -> std::io::Result<Body> {
    let attempt = || {
        super::super::session::RETRYABLE_FETCH.scope(
            (),
            serve_upstream(core, resource.clone(), false, false, None, None),
        )
    };
    let mut response = attempt().await;
    if let Some(budget) = retry_window.filter(|_| can_retry(&response)) {
        // 首次请求可能已排队或等待慢源站。补拉从确认失败开始独立计时，
        // 退避、重新排队及取片共用一次预算，仍受录制器的开录和停录控制。
        let retry = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if core.is_shutdown() || !core.policy.identity_current() {
                return None;
            }
            Some(attempt().await)
        };
        drop(response);
        match tokio::time::timeout(budget, retry).await {
            Ok(Some(next)) => response = next,
            Ok(None) => return Err(Error::other("SOOP media stopped")),
            Err(_) => {
                core.set_failure("media_transfer_timeout");
                return Err(Error::other("SOOP segment retry timed out"));
            }
        }
    }
    if response.status() != StatusCode::OK {
        if let Some(failure) = response.extensions().get::<UpstreamFailure>() {
            core.set_failure(failure.code);
        } else {
            core.note_upstream_http_error();
        }
        return Err(Error::other("SOOP media download failed"));
    }
    Ok(response.into_body())
}

fn can_retry(response: &AxumResponse) -> bool {
    if let Some(err) = response.extensions().get::<UpstreamFailure>() {
        if matches!(err.code, "media_network" | "media_transfer_timeout") {
            return true;
        }
        if err.code != "media_upstream" {
            return false;
        }
    }
    matches!(response.status().as_u16(), 500 | 502 | 503 | 504)
}

struct Cursor {
    core: Arc<Core>,
    root: Resource,
    window: Window,
    expected: u64,
    reload: tokio::time::Instant,
}

impl Cursor {
    async fn next(&mut self) -> std::io::Result<Option<Resource>> {
        loop {
            if let Some(part) = self.window.parts.pop_front() {
                self.expected += 1;
                return Ok(Some(part));
            }
            if self.window.end {
                return Ok(None);
            }
            tokio::time::sleep_until(self.reload).await;
            let body = fetch(&self.core, self.root.clone(), None).await?;
            let bytes = axum::body::to_bytes(body, MAX_MANIFEST_BYTES * 2)
                .await
                .map_err(Error::other)?;
            self.window = Window::parse(&self.core, &bytes)
                .ok_or_else(|| Error::other("SOOP playlist changed"))?;
            self.reload = tokio::time::Instant::now() + self.window.refresh;
            self.window.advance(self.expected)?;
        }
    }
}

pub(super) async fn ordered(
    core: Arc<Core>,
    root: Resource,
    response: AxumResponse,
    flush: soop_flush::Flush,
) -> AxumResponse {
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_MANIFEST_BYTES * 2).await else {
        return local_failure(&core, "media_incompatible", 403, "媒体清单过大");
    };
    let Some(mut window) = Window::parse(&core, &bytes) else {
        return AxumResponse::from_parts(parts, Body::from(bytes));
    };
    // 滚动直播沿用 FFmpeg 的 live_start_index=-3。若首次取到清单时直播已经结束，
    // 从首片完整交付，同样对空片、短暂传输失败补拉一次，不再刷新清单。
    let skip = if window.end {
        0
    } else {
        window.parts.len().saturating_sub(DEPTH)
    };
    let expected = window.first + skip as u64;
    window.parts.drain(..skip);
    tracing::debug!(expected, "SOOP 录制按序拉取 TS 分片");
    let cursor = Cursor {
        core: core.clone(),
        root,
        expected,
        reload: tokio::time::Instant::now() + window.refresh,
        window,
    };
    // 在响应体中驱动有限个 future；下游停读时施加背压，断开时直接取消，不留后台轮询。
    let requests = stream::unfold(Some(cursor), |state| async move {
        let mut cursor = state?;
        let part = cursor
            .next()
            .await
            .inspect_err(|_| {
                if !cursor.core.is_shutdown() {
                    cursor.core.note_upstream_http_error();
                }
            })
            .transpose()?;
        let core = cursor.core.clone();
        // 不跨越两个目标分片时长重试，也不给短窗增加额外的 8 秒排队。
        let retry_window = cursor.window.retry_window;
        let next = part.is_ok().then_some(cursor);
        Some((
            async move {
                let body = fetch(&core, part?, Some(retry_window)).await?;
                Ok::<_, Error>(body.into_data_stream().map_err(Error::other))
            },
            next,
        ))
    });
    let shutdown = wait_shutdown(core.subscribe_shutdown());
    let pending = flush.clone();
    let data = requests
        .buffered(DEPTH)
        .try_flatten()
        // 预取失败可能紧跟最后一块有效数据就绪。先让 HTTP 写完前序数据，
        // 再传递原错误；不把断流改成正常 EOF，也不在每个分片之间串行等待。
        .inspect_ok(move |_| pending.queued())
        .or_else(move |err| {
            let flush = flush.clone();
            async move {
                flush.drain().await;
                Err(err)
            }
        })
        .and_then(move |chunk| {
            let valid = core.policy.identity_current();
            if !valid {
                core.set_failure("soop_login");
            }
            std::future::ready(if valid {
                Ok(chunk)
            } else {
                Err(Error::from(ErrorKind::PermissionDenied))
            })
        })
        .take_until(shutdown);
    let mut out = AxumResponse::new(Body::from_stream(data));
    out.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    out.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    out
}
