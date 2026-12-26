//! Sparse byte ranges for the current playback track. Min/max covers unordered legacy JSONL too.
use omnirec_ipc::{DanmakuEmote, DanmakuMessage, SuperChatInfo};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

struct Block {
    start: u64,
    end: u64,
    min: i64,
    max: i64,
}

struct Index {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    blocks: Vec<Block>,
}

static CURRENT: Mutex<Option<Arc<Index>>> = Mutex::new(None);
const BLOCK_BYTES: u64 = 64 * 1024;

#[derive(serde::Deserialize)]
struct Timestamp {
    #[serde(default)]
    t: serde_json::Value,
}

// 缺失或无效的时间戳不能充当零秒。普通回放和搜索只接受同一套可定位时间。
fn offset(value: &serde_json::Value) -> Option<i64> {
    value.get("t")?.as_i64().filter(|&t| t >= 0)
}

fn index(file: &File, path: &Path) -> io::Result<Arc<Index>> {
    let meta = file.metadata()?;
    let modified = meta.modified().ok();
    let mut cached = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = cached.as_ref() {
        if modified.is_some()
            && old.path == path
            && old.size == meta.len()
            && old.modified == modified
        {
            return Ok(old.clone());
        }
    }
    let mut reader = BufReader::new(file.take(meta.len()));
    let mut blocks = Vec::<Block>::new();
    let mut line = Vec::new();
    let mut pos = 0;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if blocks.last().is_none_or(|b| pos - b.start >= BLOCK_BYTES) {
            blocks.push(Block {
                start: pos,
                end: pos,
                min: i64::MAX,
                max: i64::MIN,
            });
        }
        pos += n as u64;
        let b = blocks.last_mut().unwrap();
        b.end = pos;
        if let Ok(row) = serde_json::from_slice::<Timestamp>(&line) {
            let Some(t) = row.t.as_i64() else { continue };
            b.min = b.min.min(t);
            b.max = b.max.max(t);
        }
    }
    let new = Arc::new(Index {
        path: path.to_owned(),
        size: meta.len(),
        modified,
        blocks,
    });
    *cached = Some(new.clone());
    Ok(new)
}

fn sanitize_emote(mut emote: DanmakuEmote) -> Option<DanmakuEmote> {
    emote.url = crate::danmaku::bilibili_asset_url(&emote.url)?;
    Some(emote)
}

fn sanitize_super_chat(mut card: SuperChatInfo) -> SuperChatInfo {
    let asset = |raw: &str| crate::danmaku::bilibili_asset_url(raw).unwrap_or_default();
    card.background_image = asset(&card.background_image);
    card.background_icon = asset(&card.background_icon);
    card.face = asset(&card.face);
    card.face_frame = asset(&card.face_frame);
    card
}

pub(crate) mod search;

/// read 的右端包含在内，视频的有效时间范围则为 [0, duration)。
pub(crate) fn read_playable(
    path: &Path,
    from: Option<i64>,
    to: Option<i64>,
    duration: i64,
) -> io::Result<Vec<DanmakuMessage>> {
    let end = if duration > 0 {
        Some(to.unwrap_or(i64::MAX).min(duration - 1))
    } else {
        to
    };
    read(path, from, end)
}

fn decode(row: &serde_json::Value, t: i64) -> Option<DanmakuMessage> {
    let content = row["c"].as_str().unwrap_or("");
    // 新录像把 e 写成数组；旧录像写的是单个对象，这里都兼容。
    let emotes = match row.get("e") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| serde_json::from_value::<DanmakuEmote>(item.clone()).ok())
            .filter_map(sanitize_emote)
            .collect::<Vec<_>>(),
        Some(value) => serde_json::from_value::<DanmakuEmote>(value.clone())
            .ok()
            .and_then(sanitize_emote)
            .into_iter()
            .collect(),
        None => Vec::new(),
    };
    if content.is_empty() && emotes.is_empty() {
        return None;
    }
    // 新录像写 SC 卡片样式；旧录像没有 sc，回放时按普通文字展示。
    let super_chat = row
        .get("sc")
        .cloned()
        .and_then(|value| serde_json::from_value::<SuperChatInfo>(value).ok())
        .map(sanitize_super_chat);
    Some(DanmakuMessage {
        offset_ms: t,
        content: content.into(),
        kind: row["k"].as_str().unwrap_or("chat").into(),
        // 旧录像没有 p 字段，默认滚动；新录像只给顶部/底部固定弹幕写 p。
        position: row["p"].as_str().unwrap_or("scroll").into(),
        user: row["u"].as_str().map(str::to_owned),
        color: row["col"].as_u64().unwrap_or(0xffffff) as u32,
        emotes,
        super_chat,
    })
}

pub fn read(path: &Path, from: Option<i64>, to: Option<i64>) -> io::Result<Vec<DanmakuMessage>> {
    let mut file = File::open(path)?;
    let idx = index(&file, path)?;
    let mut messages = Vec::new();
    let mut line = Vec::new();
    for b in &idx.blocks {
        if from.is_some_and(|v| v > b.max) || to.is_some_and(|v| v < b.min) {
            continue;
        }
        file.seek(SeekFrom::Start(b.start))?;
        let mut reader = BufReader::new((&mut file).take(b.end - b.start));
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let Ok(row) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };
            let Some(t) = offset(&row) else { continue };
            if from.is_some_and(|v| t < v) || to.is_some_and(|v| t > v) {
                continue;
            }
            if let Some(message) = decode(&row, t) {
                messages.push(message);
            }
        }
    }
    messages.sort_by_key(|m| m.offset_ms);
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn late_out_of_order_and_appended_rows_are_visible() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut file = File::create(&path).unwrap();
        for _ in 0..4000 {
            writeln!(file, r#"{{"t":9000,"c":"later"}}"#).unwrap();
        }
        writeln!(file, r#"{{"t":2,"c":"early"}}"#).unwrap();
        assert_eq!(read(&path, Some(0), Some(3)).unwrap().len(), 1);
        writeln!(file, r#"{{"t":1,"c":"appended"}}"#).unwrap();
        let rows = read(&path, None, Some(3)).unwrap();
        assert_eq!(rows.iter().map(|m| m.offset_ms).collect::<Vec<_>>(), [1, 2]);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn reads_emote_rows_for_replay() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"t":5,"k":"chat","c":"[表情]","col":16777215,"e":{{"url":"https://i0.hdslb.com/bfs/live/emote.png","width":183,"height":60,"alt":"表情","animated":true}}}}"#
        )
        .unwrap();
        let rows = read(&path, None, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].emotes.len(), 1);
        let emote = &rows[0].emotes[0];
        assert_eq!(emote.url, "https://i0.hdslb.com/bfs/live/emote.png");
        assert_eq!(emote.width, 183);
        assert_eq!(emote.height, 60);
        assert_eq!(emote.alt, "表情");
        assert!(emote.animated);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_new_emote_array_rows_for_replay() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"t":6,"k":"chat","c":"前[狗头]后[笑哭]","col":16777215,"e":[{{"url":"https://i0.hdslb.com/bfs/live/dog.png","width":162,"height":162,"alt":"狗头","animated":false}},{{"url":"https://i0.hdslb.com/bfs/live/laugh.png","width":162,"height":162,"alt":"笑哭","animated":false}}]}}"#
        )
        .unwrap();
        let rows = read(&path, None, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].emotes.len(), 2);
        assert_eq!(rows[0].emotes[0].alt, "狗头");
        assert_eq!(rows[0].emotes[1].alt, "笑哭");
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_super_chat_style_for_replay() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r##"{{"t":7,"k":"super_chat","c":"[30 元] 加油","col":3061728,"u":"乙","sc":{{"price":30,"message":"加油","backgroundColor":"#2EA7E0","backgroundBottomColor":"#1565C0","face":"https://i0.hdslb.com/bfs/face/avatar.jpg","nameColor":"#FFD700"}}}}"##
        )
        .unwrap();
        let rows = read(&path, None, None).unwrap();
        assert_eq!(rows.len(), 1);
        let card = rows[0].super_chat.as_ref().expect("sc style");
        assert_eq!(card.price, 30);
        assert_eq!(card.background_color, "#2EA7E0");
        assert_eq!(card.background_bottom_color, "#1565C0");
        assert_eq!(card.face, "https://i0.hdslb.com/bfs/face/avatar.jpg");
        assert_eq!(card.name_color, "#FFD700");
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replay_upgrades_and_filters_emote_and_super_chat_asset_urls() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"t":1,"k":"chat","c":"[a][b][bad]","col":16777215,"e":[{{"url":"http://i0.hdslb.com/bfs/live/a.png","width":10,"height":10,"alt":"a","animated":false}},{{"url":"//i0.hdslb.com/bfs/live/b.png","width":10,"height":10,"alt":"b","animated":false}},{{"url":"javascript:alert(1)","width":10,"height":10,"alt":"bad","animated":false}},{{"url":"https://evil.example/c.png","width":10,"height":10,"alt":"bad2","animated":false}}]}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"t":2,"k":"super_chat","c":"[30 元] hi","col":3061728,"sc":{{"price":30,"message":"hi","backgroundImage":"http://i0.hdslb.com/bfs/live/bg.png","backgroundIcon":"//i0.hdslb.com/bfs/live/icon.png","face":"javascript:alert(1)","faceFrame":"https://evil.example/frame.png"}}}}"#
        )
        .unwrap();
        let rows = read(&path, None, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].emotes.len(), 2, "非白名单表情必须过滤");
        assert_eq!(rows[0].emotes[0].url, "https://i0.hdslb.com/bfs/live/a.png");
        assert_eq!(rows[0].emotes[1].url, "https://i0.hdslb.com/bfs/live/b.png");
        let card = rows[1].super_chat.as_ref().expect("sc style");
        assert_eq!(
            card.background_image,
            "https://i0.hdslb.com/bfs/live/bg.png"
        );
        assert_eq!(
            card.background_icon,
            "https://i0.hdslb.com/bfs/live/icon.png"
        );
        assert_eq!(card.face, "");
        assert_eq!(card.face_frame, "");
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replay_filters_single_legacy_emote_with_disallowed_url() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"t":3,"k":"chat","c":"","col":16777215,"e":{{"url":"javascript:alert(1)","width":10,"height":10,"alt":"表情","animated":false}}}}"#
        )
        .unwrap();
        let rows = read(&path, None, None).unwrap();
        assert!(rows.is_empty(), "仅含非法表情且正文为空的旧行应跳过");
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[ignore = "百万行弹幕性能验收"]
    fn million_message_seek() {
        use std::time::Instant;
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut out = std::io::BufWriter::new(File::create(&path).unwrap());
        for n in 0..1_000_000 {
            writeln!(out, r#"{{"t":{},"c":"abc","k":"chat"}}"#, n * 50).unwrap();
        }
        out.flush().unwrap();
        drop(out);
        for start in [0, 120_000, 240_000, 48_000_000, 0] {
            let timer = Instant::now();
            let rows = read(&path, Some(start), Some(start + 120_000)).unwrap();
            assert_eq!(rows.len(), 2401);
            assert_eq!(rows[0].offset_ms, start);
            println!(
                "window={start} count={} elapsed_ms={} bytes={}",
                rows.len(),
                timer.elapsed().as_millis(),
                path.metadata().unwrap().len()
            );
        }
        std::fs::remove_file(path).unwrap();
    }
}
