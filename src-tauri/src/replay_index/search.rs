//! 分页检索可回放轨。只缓存最近一次命中的字节位置，不保留消息、文件句柄或整轨副本。
use super::{decode, offset};
use omnirec_ipc::{MediaItem, ReplayChatHit, ReplayChatPage};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::SystemTime,
};

pub(crate) struct Track {
    id: String,
    clip_index: i64,
    path: PathBuf,
    duration: i64,
}

impl Track {
    pub(crate) fn from_clip(clip: MediaItem) -> Option<Self> {
        if !clip.has_file || clip.status == "recording" {
            return None;
        }
        let path = PathBuf::from(clip.danmaku_path?);
        path.is_absolute().then_some(Self {
            id: clip.id,
            clip_index: clip.clip_index,
            path,
            duration: clip.duration_ms,
        })
    }
}

#[derive(PartialEq, Eq)]
struct FileKey {
    path: PathBuf,
    duration: i64,
    size: u64,
    modified: Option<SystemTime>,
}

struct Cached {
    key: FileKey,
    positions: Vec<u64>,
}

static LAST: Mutex<(String, Vec<Arc<Cached>>)> = Mutex::new((String::new(), Vec::new()));
static REQUEST: AtomicU64 = AtomicU64::new(0);

pub(crate) fn new_request() -> u64 {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = Default::default();
    REQUEST.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) fn close(request: u64) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    // 旧组件迟到的清理不能中止新组件的查询。
    if REQUEST
        .compare_exchange(
            request,
            request.wrapping_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .is_ok()
    {
        *last = Default::default();
    }
}

pub(crate) fn active(request: u64) -> bool {
    request != 0 && REQUEST.load(Ordering::Relaxed) == request
}

fn check(request: u64) -> io::Result<()> {
    if !active(request) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(())
}

fn matches(message: &omnirec_ipc::DanmakuMessage, needle: &str) -> bool {
    // 搜索按事件类型排除礼物和开通消息，普通时间线仍保留两者供点击跳转。
    if matches!(message.kind.as_str(), "gift" | "guard") {
        return false;
    }
    let contains = |s: &str| s.to_lowercase().contains(needle);
    if message.kind == "super_chat" {
        if needle == "sc" {
            return true;
        }
        if let Some(card) = &message.super_chat {
            // 录像原文通常是「[100 元] …」，列表展示的是「¥100」。
            if contains(&card.message)
                || (card.price > 0
                    && format!("¥{}", card.price).contains(&needle.replace('￥', "¥")))
            {
                return true;
            }
        }
    }
    contains(&message.content)
        || (message.kind != "chat" && message.user.as_deref().is_some_and(contains))
        || message.emotes.iter().any(|e| contains(&e.alt))
}

fn scan(
    reader: &mut BufReader<File>,
    key: FileKey,
    needle: &str,
    request: u64,
) -> io::Result<Cached> {
    let mut hits = Vec::new();
    let mut line = Vec::new();
    let mut pos = 0;
    while pos < key.size {
        check(request)?;
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        if bytes == 0 {
            break;
        }
        let start = pos;
        pos += bytes as u64;
        let Ok(row) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        // 缺少可信时间的旧消息不能伪装成 0 秒跳转。
        let Some(t) = offset(&row) else {
            continue;
        };
        if key.duration > 0 && t >= key.duration {
            continue;
        }
        if decode(&row, t).is_some_and(|msg| matches(&msg, needle)) {
            hits.push((t, start));
        }
    }
    hits.sort_unstable();
    Ok(Cached {
        key,
        positions: hits.into_iter().map(|(_, position)| position).collect(),
    })
}

fn search_track(
    track: &Track,
    needle: &str,
    request: u64,
    cached: &[Arc<Cached>],
    range: std::ops::Range<usize>,
) -> io::Result<(Arc<Cached>, Vec<ReplayChatHit>)> {
    let file = File::open(&track.path)?;
    let meta = file.metadata()?;
    let key = FileKey {
        path: track.path.clone(),
        size: meta.len(),
        duration: track.duration,
        modified: meta.modified().ok(),
    };
    let mut reader = BufReader::new(file);
    let found = match cached
        .iter()
        .find(|entry| key.modified.is_some() && key == entry.key)
    {
        Some(entry) => Arc::clone(entry),
        None => Arc::new(scan(&mut reader, key, needle, request)?),
    };
    let mut line = Vec::new();
    let mut hits = Vec::new();
    for &position in found.positions.iter().take(range.end).skip(range.start) {
        check(request)?;
        reader.seek(SeekFrom::Start(position))?;
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        let row: serde_json::Value = serde_json::from_slice(&line)?;
        let message = offset(&row)
            .and_then(|t| decode(&row, t))
            .filter(|msg| matches(msg, needle))
            .ok_or(io::ErrorKind::InvalidData)?;
        hits.push(ReplayChatHit {
            session_id: track.id.clone(),
            clip_index: track.clip_index,
            message,
        });
    }
    Ok((found, hits))
}

pub(crate) fn page(
    tracks: &[Track],
    query: &str,
    offset: usize,
    limit: usize,
    request: u64,
) -> io::Result<ReplayChatPage> {
    let mut page = ReplayChatPage {
        hits: vec![],
        total: 0,
        failed_clips: 0,
    };
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(page);
    }
    let previous = {
        let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.0 == needle {
            last.1.clone()
        } else {
            Vec::new()
        }
    };
    let mut next = Vec::new();
    let end = offset.saturating_add(limit.clamp(1, 100));
    for track in tracks {
        check(request)?;
        let range = offset.saturating_sub(page.total)..end.saturating_sub(page.total);
        match search_track(track, &needle, request, &previous, range) {
            Ok((found, hits)) => {
                page.total += found.positions.len();
                page.hits.extend(hits);
                next.push(found);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => return Err(err),
            Err(_) => page.failed_clips += 1,
        }
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    check(request)?;
    *last = (needle, next);
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn identical_text_is_filtered_by_event_kind_only() {
        for (kind, searchable) in [
            ("chat", true),
            ("super_chat", true),
            ("gift", false),
            ("guard", false),
        ] {
            let row = serde_json::json!({"t": 1000, "k": kind, "c": "火箭"});
            let message = decode(&row, 1000).unwrap();
            assert_eq!(matches(&message, "火箭"), searchable, "{kind}");
        }
    }

    #[test]
    fn searches_only_timed_replay_rows_and_pages_across_tracks() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let tracks = [0, 1, 2].map(|n| Track {
            id: format!("session-{n}"),
            clip_index: n,
            path: dir.join(format!("{n}.jsonl")),
            duration: 1000,
        });
        std::fs::write(
            &tracks[0].path,
            r#"{"t":999,"c":"ADC 绕后"}
{"t":-1,"c":"adc"}
{"t":1000,"c":"adc"}
{"c":"adc"}
{"t":"9","c":"adc"}
invalid
{"t":0,"c":"adc1"}
{"t":0,"c":"aDc2"}
{"t":220,"u":"Adc","k":"chat","c":"no"}
{"t":365,"u":"Adc","k":"gift","c":"赠送 辣条 × 3"}
{"t":366,"u":"乙","k":"gift","c":"Adc x405"}
{"t":367,"u":"Adc","k":"super_chat","c":"[100 元] 加油","sc":{"price":100,"message":"加油"}}
{"t":368,"u":"甲","k":"super_chat","c":"没带卡片的留言"}
{"t":369,"k":"chat","c":"感谢礼物"}
{"t":370,"u":"Adc","k":"guard","c":"开通了 舰长 × 1"}
{"t":371,"u":"舰队账号","k":"guard","c":"开通了 提督 × 2"}
{"t":372,"u":"SC","k":"guard","c":"开通了 总督 × 3"}
{"t":373,"k":"chat","c":"谢谢舰长上舰"}
{"t":374,"u":"乙","k":"super_chat","c":"欢迎舰长"}
"#,
        )
        .unwrap();
        std::fs::write(&tracks[2].path, r#"{"t":138,"k":"chat","c":"adc 绕后"}"#).unwrap();
        let current = new_request();
        let opening = super::super::read(&tracks[0].path, None, Some(0)).unwrap();
        assert_eq!(
            opening
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["adc1", "aDc2"]
        );
        let p = page(&tracks, " ADC ", 0, 3, current).unwrap();
        assert_eq!((p.total, p.failed_clips), (5, 1));
        assert_eq!(
            p.hits
                .iter()
                .map(|h| h.message.content.as_str())
                .collect::<Vec<_>>(),
            ["adc1", "aDc2", "[100 元] 加油"]
        );
        assert_eq!(p.hits[2].message.offset_ms, 367);
        let p = page(&tracks, "adc", 3, 3, current).unwrap();
        assert_eq!(p.hits.len(), 2);
        assert_eq!(p.hits[0].message.offset_ms, 999);
        assert_eq!(p.hits[1].message.offset_ms, 138);
        assert_eq!(p.hits[1].session_id, "session-2");
        assert_eq!(p.hits[1].clip_index, 2);
        let clip = &tracks[..1];
        for query in ["辣条", "x405", "赠送", "开通了", "舰队账号", "提督", "总督"] {
            assert_eq!(page(clip, query, 0, 1, current).unwrap().total, 0);
        }
        let captains = page(clip, "舰长", 0, 10, current).unwrap();
        assert_eq!(captains.total, 2);
        assert_eq!(captains.hits[0].message.kind, "chat");
        assert_eq!(captains.hits[1].message.kind, "super_chat");
        for query in ["¥100", "￥100", "100", "加油", "元"] {
            let found = page(clip, query, 0, 1, current).unwrap();
            assert_eq!(found.total, 1);
            assert_eq!(found.hits[0].message.offset_ms, 367);
        }
        let sc = page(clip, "SC", 1, 1, current).unwrap();
        assert_eq!(sc.total, 3);
        assert_eq!(sc.hits[0].message.offset_ms, 368);
        assert_eq!(
            page(clip, "礼物", 0, 1, current).unwrap().hits[0]
                .message
                .kind,
            "chat"
        );
        let timeline = super::super::read(&tracks[0].path, Some(365), Some(366)).unwrap();
        assert_eq!(timeline.len(), 2);
        assert!(timeline.iter().all(|row| row.kind == "gift"));
        assert_eq!(timeline[1].offset_ms, 366);
        let guards = super::super::read(&tracks[0].path, Some(370), Some(372)).unwrap();
        assert!(guards.iter().all(|row| row.kind == "guard"));
        assert_eq!(
            guards.iter().map(|row| row.offset_ms).collect::<Vec<_>>(),
            [370, 371, 372]
        );
        assert_eq!(page(&tracks[..1], "绕后", 0, 2, current).unwrap().total, 1);
        assert!(page(&tracks, "绕后", usize::MAX, 2, current)
            .unwrap()
            .hits
            .is_empty());
        let mut f = File::options().append(true).open(&tracks[0].path).unwrap();
        for n in 0..120 {
            writeln!(f, r#"{{"t":{n},"k":"gift","c":"绕后 x1"}}"#).unwrap();
            writeln!(
                f,
                r#"{{"t":{n},"k":"guard","u":"绕后","c":"开通了 舰长 × 1"}}"#
            )
            .unwrap();
            writeln!(f, r#"{{"t":{n},"c":"绕后"}}"#).unwrap();
        }
        drop(f);
        let p = page(&tracks, "绕后", 0, 1000, current).unwrap();
        assert_eq!((p.total, p.hits.len()), (122, 100));
        let last = page(&tracks, "绕后", 100, 100, current).unwrap();
        assert_eq!((last.total, last.hits.len()), (122, 22));
        assert_eq!(last.hits[0].message.offset_ms, 100);
        assert_eq!(last.hits[21].session_id, "session-2");
        assert_eq!(page(&tracks, "  ", 0, 10, current).unwrap().total, 0);
        let newer = new_request();
        close(current);
        assert!(active(newer));
        assert_eq!(page(&tracks, "绕后", 0, 3, newer).unwrap().total, 122);
        assert!(!LAST.lock().unwrap().1.is_empty());
        close(newer);
        assert!(!active(newer));
        assert!(LAST.lock().unwrap().1.is_empty());
        assert!(LAST.lock().unwrap().0.is_empty());
        assert_eq!(
            page(&tracks, "adc", 0, 2, current).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
