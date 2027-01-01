//! 公开流验收专用。录制样本只写入独立临时目录，测试结束即释放。
use crate::proxy::media::MediaInput;
use axum::body::Bytes;
use reqwest::Client;
use std::time::{Duration, Instant};

struct Window {
    first: u64,
    urls: Vec<String>,
    observed: Instant,
}

impl Window {
    fn parse(text: &str) -> Self {
        assert!(text.starts_with("#EXTM3U") && !text.contains("aid="));
        let first = text
            .lines()
            .find_map(|l| l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
            .expect("missing media sequence")
            .trim()
            .parse()
            .expect("invalid media sequence");
        let mut urls = Vec::new();
        let mut pending = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with("#EXTINF:") {
                assert!(!pending, "missing segment URI");
                pending = true;
            } else if !line.is_empty() && !line.starts_with('#') {
                assert!(
                    pending && line.starts_with("http://127.0.0.1:"),
                    "invalid local segment"
                );
                urls.push(line.to_owned());
                pending = false;
            }
        }
        assert!(!pending && !urls.is_empty(), "incomplete media playlist");
        Self {
            first,
            urls,
            observed: Instant::now(),
        }
    }

    fn last(&self) -> u64 {
        self.first + (self.urls.len() - 1) as u64
    }

    fn next(&self, expected: Option<u64>) -> Result<Option<(u64, &str)>, &'static str> {
        let seq = expected.unwrap_or_else(|| self.last().saturating_sub(1).max(self.first));
        let index = seq.checked_sub(self.first).ok_or("window_gap")?;
        Ok(self.urls.get(index as usize).map(|url| (seq, url.as_str())))
    }
}

#[derive(Debug)]
struct Failure {
    stage: &'static str,
    status: Option<u16>,
    timeout: bool,
    media: Option<&'static str>,
}

impl Failure {
    fn category(&self, seq: u64, refreshed: Option<&Window>) -> &'static str {
        if self.timeout || matches!(self.media, Some("media_transfer_timeout")) {
            "timeout"
        } else if self.status.is_none()
            || self.stage == "body"
            || self.media == Some("media_network")
        {
            "transport"
        } else if matches!(self.status, Some(400 | 404 | 410))
            && refreshed.is_some_and(|w| w.first > seq)
        {
            "http_outside_window"
        } else {
            "http"
        }
    }
}

async fn fetch(client: &Client, input: &MediaInput, url: &str) -> Result<Bytes, Failure> {
    assert!(url.starts_with("http://127.0.0.1:"));
    let response = client.get(url).send().await.map_err(|e| Failure {
        stage: "headers",
        status: e.status().map(|s| s.as_u16()),
        timeout: e.is_timeout(),
        media: input.failure(),
    })?;
    let status = Some(response.status().as_u16());
    if !response.status().is_success() {
        return Err(Failure {
            stage: "http",
            status,
            timeout: false,
            media: input.failure(),
        });
    }
    response.bytes().await.map_err(|e| Failure {
        stage: "body",
        status,
        timeout: e.is_timeout(),
        media: input.failure(),
    })
}

async fn playlist(
    client: &Client,
    input: &MediaInput,
    url: &mut String,
) -> Result<Window, Failure> {
    for _ in 0..3 {
        let bytes = fetch(client, input, url).await?;
        let text = std::str::from_utf8(&bytes).expect("playlist");
        if text.contains("#EXTINF:") {
            return Ok(Window::parse(text));
        }
        assert!(text.contains("#EXT-X-STREAM-INF:") && !text.contains("aid="));
        *url = text
            .lines()
            .find(|line| line.starts_with("http://127.0.0.1:"))
            .expect("local variant")
            .to_owned();
    }
    panic!("too many playlist levels");
}

pub(super) async fn read(
    client: &Client,
    input: &MediaInput,
    role: &str,
    count: usize,
) -> Vec<Bytes> {
    let mut url = input.url.clone();
    let mut expected = None;
    let mut parts = Vec::new();
    let start = Instant::now();
    let run = async {
        while parts.len() < count {
            let request = Instant::now();
            let window = playlist(client, input, &mut url).await.unwrap_or_else(|e| {
                panic!(
                    "{role} playlist elapsed={:?} expected={expected:?} {e:?}",
                    request.elapsed()
                )
            });
            let bounds = (window.first, window.last());
            let Some((seq, segment)) = window.next(expected).unwrap_or_else(|reason| {
                panic!(
                    "{role} {reason} expected={expected:?} window={bounds:?} elapsed={:?}",
                    start.elapsed()
                )
            }) else {
                // 直播清单缓存为 800ms。重复窗口只等待，不重复取上一片。
                tokio::time::sleep(Duration::from_millis(900)).await;
                continue;
            };
            let sent = Instant::now();
            let bytes = match fetch(client, input, segment).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    let elapsed = sent.elapsed();
                    let age = window.observed.elapsed();
                    // 只复查清单。HTTP 400 本身不能证明过期，也不重试或跳过坏片。
                    let refreshed = if matches!(err.status, Some(400 | 404 | 410)) {
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        Some(playlist(client, input, &mut url).await)
                    } else {
                        None
                    };
                    let latest = refreshed.as_ref().and_then(|r| r.as_ref().ok());
                    let range = latest.map(|w| (w.first, w.last()));
                    let check = refreshed.as_ref().and_then(|r| r.as_ref().err());
                    let category = err.category(seq, latest);
                    panic!("{role} segment {category} seq={seq} elapsed={elapsed:?} observed_age={age:?} window={bounds:?} refreshed={range:?} refresh_error={check:?} {err:?}");
                }
            };
            assert!(
                bytes.len() > 188 * 5
                    && bytes.len() % 188 == 0
                    && bytes.as_chunks::<188>().0.iter().all(|p| p[0] == 0x47),
                "{role} invalid TS seq={seq} window={bounds:?}"
            );
            println!(
                "{role} seq={seq} window={bounds:?} observed_age={:?} elapsed={:?}",
                window.observed.elapsed(),
                sent.elapsed()
            );
            parts.push(bytes);
            expected = Some(seq + 1);
        }
    };
    tokio::time::timeout(Duration::from_secs(45), run)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{role} live window deadline expected={expected:?} received={}",
                parts.len()
            )
        });
    assert_eq!(parts.len(), count);
    parts
}

#[test]
fn live_window_never_skips_or_repeats_a_sequence() {
    let window = |n| {
        Window::parse(&format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{n}\n#EXTINF:2,\nhttp://127.0.0.1:1/a\n#EXTINF:2,\nhttp://127.0.0.1:1/b\n#EXTINF:2,\nhttp://127.0.0.1:1/c\n"))
    };
    let first = window(20);
    assert_eq!(first.next(None).unwrap().unwrap().0, 21);
    assert_eq!(first.next(Some(22)).unwrap().unwrap().0, 22);
    assert!(first.next(Some(23)).unwrap().is_none());
    assert_eq!(window(21).next(Some(23)).unwrap().unwrap().0, 23);
    assert!(matches!(window(24).next(Some(23)), Err("window_gap")));
    let mut err = Failure {
        stage: "http",
        status: Some(400),
        timeout: false,
        media: None,
    };
    assert_eq!(err.category(22, None), "http");
    assert_eq!(err.category(22, Some(&first)), "http");
    assert_eq!(err.category(22, Some(&window(23))), "http_outside_window");
    err.status = Some(403);
    assert_eq!(err.category(22, Some(&window(23))), "http");
    err.media = Some("media_network");
    assert_eq!(err.category(22, Some(&first)), "transport");
    err.timeout = true;
    assert_eq!(err.category(22, Some(&first)), "timeout");
}

/// 实际录制命令与手工读取清单的节奏不同，必须检查最终音视频包。
#[cfg(unix)]
#[tokio::test]
#[ignore = "SOOP_TEST_CHANNEL 指定可公开录制的在播频道，需要 FFmpeg 和 ffprobe"]
async fn soop_public_ordered_recording() {
    use super::{credential, http, plan, Purpose, ID};
    use crate::proxy::media::{
        prepare_shared,
        share::{ShareContext, ShareRole},
    };
    let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
    let id = std::env::var("SOOP_TEST_CHANNEL").unwrap();
    let target = std::env::var("SOOP_TEST_QUALITY")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1080);
    let route = http::route_for(ID, Purpose::Stream, None).unwrap();
    let p = crate::platform::for_recording(http::scoped(route.clone(), plan(&id, target, None)))
        .await
        .unwrap_or_else(|e| panic!("plan failed: {}", e.code()));
    let group = &p.groups[0];
    let c = &group.candidates[0];
    let ctx = ShareContext::new(
        ShareRole::Recorder,
        ID,
        &id,
        1,
        1,
        None,
        group,
        c,
        credential::generation(ID),
        false,
    );
    let input = prepare_shared(&route, c, ctx, |_, _| {})
        .await
        .unwrap_or_else(|e| panic!("media failed: {}", e.code()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.mp4");
    let mut child = crate::recorder::build_command(&path, &input.url, &[], Some(&input), 0, 300)
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_secs(54)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "early exit, failure={:?}",
        input.failure()
    );
    crate::process::send_graceful(&mut child);
    let result = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!String::from_utf8_lossy(&result.stderr).contains("skipping"));
    let file = crate::segment::part_name(&path, 0);
    let metadata = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,dts_time:format=duration:stream=height,codec_type,index",
            "-of",
            "json",
            &file,
        ])
        .output()
        .await
        .unwrap();
    assert!(metadata.status.success());
    let info: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
    let seconds = info["format"]["duration"]
        .as_str()
        .unwrap()
        .parse::<f64>()
        .unwrap();
    let mut height = None;
    let mut gaps = Vec::new();
    for stream in info["streams"].as_array().unwrap() {
        if stream["codec_type"] == "video" {
            height = stream["height"].as_u64();
        }
        let times: Vec<_> = info["packets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["stream_index"] == stream["index"])
            .filter_map(|p| p["dts_time"].as_str()?.parse::<f64>().ok())
            .collect();
        assert!(times.len() > 100);
        gaps.push(times.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max));
    }
    println!("target={target} height={height:?} seconds={seconds:.3} max_steps={gaps:?}");
    assert_eq!(height, Some(u64::from(target)));
    assert!(seconds >= 48.0 && gaps.len() == 2 && gaps.iter().all(|v| *v <= 0.25));
    let decoded = tokio::process::Command::new(crate::ffmpeg::binary())
        .args([
            "-v",
            "error",
            "-xerror",
            "-i",
            &file,
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "null",
            "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(decoded.status.success());
}
