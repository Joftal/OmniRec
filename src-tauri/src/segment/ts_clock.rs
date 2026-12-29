//! 从 MPEG-TS 中读取同一段录制的时间基准。
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub(crate) fn ts_payload(packet: &[u8]) -> Option<&[u8]> {
    if packet.len() != 188 || packet[0] != 0x47 {
        return None;
    }
    let afc = (packet[3] >> 4) & 3;
    if afc != 1 && afc != 3 {
        return None;
    }
    let mut start = 4usize;
    if afc == 3 {
        start = 5 + packet[4] as usize;
    }
    packet.get(start..).filter(|bytes| !bytes.is_empty())
}

pub(crate) fn parse_pes_pts(payload: &[u8]) -> Option<i64> {
    if payload.len() < 14 || (payload[6] & 0xC0) != 0x80 {
        return None;
    }
    let flags = (payload[7] >> 6) & 3;
    if flags != 2 && flags != 3 {
        return None;
    }
    parse_pts(&payload[9..14])
}

pub(crate) fn parse_pts(bytes: &[u8]) -> Option<i64> {
    if bytes.len() < 5 {
        return None;
    }
    let b0 = bytes[0];
    if (b0 & 0xE1) != 0x21 || bytes[2] & 1 != 1 || bytes[4] & 1 != 1 {
        return None;
    }
    let pts = ((b0 as i64 >> 1) & 0x07) << 30
        | (bytes[1] as i64) << 22
        | ((bytes[2] as i64 >> 1) & 0x7f) << 15
        | (bytes[3] as i64) << 7
        | ((bytes[4] as i64 >> 1) & 0x7f);
    Some(pts)
}

// TS 的 PTS 是 90 kHz 的 33 位计数器，约 26.5 小时回绕一次。
const PERIOD: i64 = 1 << 33;
fn delta(a: i64, b: i64) -> i64 {
    (b - a + PERIOD / 2).rem_euclid(PERIOD) - PERIOD / 2
}

// 录制器只映射各一条音视频轨。首包取两轨更早的 PTS，与 concat 解复用器
// 的 start_time 对齐。尾部只用来确认下一片确实与本片相邻。
fn scan(buf: &[u8], first: bool) -> Option<[Option<i64>; 2]> {
    let mut tracks = [None, None];
    for packet in buf.as_chunks::<188>().0 {
        if packet[0] != 0x47
            || packet[1] & 0x80 != 0
            || packet[3] & 0x30 == 0
            || (packet[3] & 0x20 != 0 && packet[4] > 183)
        {
            return None;
        }
        if packet[1] & 0xc0 != 0x40 {
            continue;
        }
        let Some(pes) = ts_payload(packet) else {
            continue;
        };
        let track = match pes {
            [0, 0, 1, 0xe0..=0xef, ..] => 0,
            [0, 0, 1, 0xc0..=0xdf, ..] => 1,
            _ => continue,
        };
        if !first || tracks[track].is_none() {
            if let Some(pts) = parse_pes_pts(pes) {
                tracks[track] = Some(pts);
            }
        }
    }
    Some(tracks)
}

#[derive(Clone, Copy)]
struct Clock {
    start: i64,
    last: i64,
    head: [Option<i64>; 2],
    tail: [Option<i64>; 2],
}

impl Clock {
    fn adjacent(self, next: Self) -> Result<i64, String> {
        for ((left, right), track) in self.tail.into_iter().zip(next.head).zip(["V", "A"]) {
            match (left, right) {
                (None, None) => {}
                (Some(end), Some(begin)) => {
                    let step = delta(end, begin);
                    if step.abs() > 22500 {
                        return Err(format!("{track} PTS {:+} ms", step / 90));
                    }
                }
                _ => return Err(format!("{track} PTS ?")),
            }
        }
        boundary((self.start, self.last), next.start)
            .ok_or_else(|| format!("PTS {:+} ms", delta(self.last, next.start) / 90))
    }
}

fn bounds(path: &Path, scratch: &mut [u8]) -> Option<Clock> {
    let mut input = File::open(path).ok()?;
    let size = input.metadata().ok()?.len();
    if size == 0 || !size.is_multiple_of(188) {
        return None;
    }
    let len = size.min(scratch.len() as u64) as usize;
    let buf = &mut scratch[..len];
    input.read_exact(buf).ok()?;
    let head = scan(buf, true)?;
    let start = head
        .into_iter()
        .flatten()
        .reduce(|a, b| if delta(a, b) < 0 { b } else { a })?;
    if size > buf.len() as u64 {
        input.seek(SeekFrom::End(-(buf.len() as i64))).ok()?;
        input.read_exact(buf).ok()?;
    }
    let tail = scan(buf, false)?;
    let last = tail
        .into_iter()
        .flatten()
        .reduce(|a, b| if delta(a, b) > 0 { b } else { a })?;
    if delta(start, last) < 0 || head.map(|v| v.is_some()) != tail.map(|v| v.is_some()) {
        return None;
    }
    Some(Clock {
        start,
        last,
        head,
        tail,
    })
}

fn boundary((start, last): (i64, i64), next: i64) -> Option<i64> {
    let ticks = delta(start, next);
    // 只有可信的相邻切点才覆盖 concat 解复用器时长，其余由 review 留存核对依据。
    // 允许 B 帧及音频先行，拒绝跨越明显间隙或重叠。
    if ticks <= 0 || !(-22500..=22500).contains(&delta(last, next)) {
        return None;
    }
    Some((ticks * 1_000_000 + 45_000) / 90_000)
}

// Examine every original part before split planning can hide a bad seam at
// an output boundary. Only suspect originals use the recovery-copy lifecycle.
pub(crate) fn review(source: &Path) -> std::io::Result<Vec<String>> {
    let parts = super::collect_parts(source);
    let mut scratch = vec![0; 188 * 2048];
    let mut locations = Vec::new();
    let mut previous: Option<(u32, &PathBuf, Option<Clock>)> = None;
    let mut keep = std::collections::BTreeSet::new();
    for path in &parts {
        let Some(index) = super::part_index(path) else {
            continue;
        };
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(std::io::Error::other("分片不是普通文件"));
        }
        let clock = bounds(path, &mut scratch);
        if clock.is_none() {
            locations.push(format!("part{index:04} (TS/PTS ?)"));
            if meta.len() > 0 {
                keep.insert(path);
            }
        }
        if let Some((last, left, before)) = previous {
            let reason = if index != last + 1 {
                Some("SEQ".to_string())
            } else if let (Some(pair), Some(next)) = (before, clock) {
                pair.adjacent(next).err()
            } else {
                None
            };
            if let Some(reason) = reason {
                locations.push(format!("part{last:04} → part{index:04} ({reason})"));
                keep.insert(left);
                keep.insert(path);
            }
        }
        previous = Some((index, path, clock));
    }
    for path in keep {
        if path.metadata()?.len() > 0 {
            super::preserve_damaged_tail(path)?;
        }
    }
    Ok(locations)
}

pub(super) fn durations(parts: &[PathBuf]) -> Vec<Option<i64>> {
    let mut scratch = vec![0u8; 188 * 2048];
    let clocks: Vec<_> = parts.iter().map(|p| bounds(p, &mut scratch)).collect();
    clocks
        .windows(2)
        .enumerate()
        .map(|(index, pair)| {
            if let (Some(a), Some(b)) = (
                super::part_index(&parts[index]),
                super::part_index(&parts[index + 1]),
            ) {
                if a.checked_add(1) != Some(b) {
                    return None;
                }
            }
            pair[0]?.adjacent(pair[1]?).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soop_review_preserves_only_suspect_parts_and_never_overwrites_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("sample.mp4");
        let packet = |pts: u64| {
            let mut p = [0xffu8; 188];
            p[..13].copy_from_slice(&[0x47, 0x41, 0, 0x10, 0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5]);
            p[13..18].copy_from_slice(&[
                0x21 | ((pts >> 29) as u8 & 14),
                (pts >> 22) as u8,
                1 | ((pts >> 14) as u8 & 254),
                (pts >> 7) as u8,
                1 | ((pts << 1) as u8),
            ]);
            p
        };
        let part = |n| PathBuf::from(super::super::part_name(&source, n));
        let write = |n, pts: u64| {
            std::fs::write(part(n), [packet(pts), packet(pts + 87000)].concat()).unwrap()
        };
        write(0, 0);
        write(1, 90000);
        assert!(review(&source).unwrap().is_empty());
        write(2, 0);
        write(3, 270000);
        write(5, 360000);
        std::fs::write(part(6), [0; 187]).unwrap();
        let issues = review(&source).unwrap();
        assert_eq!(issues.len(), 4);
        for (issue, label) in issues
            .iter()
            .zip(["PTS -1966", "PTS +2033", "SEQ", "TS/PTS ?"])
        {
            assert!(issue.contains(label), "{issue}");
        }
        assert_eq!(review(&source).unwrap(), issues);
        let copies = super::super::verified_recovery_copies(&source, 0, None).unwrap();
        assert_eq!(copies.len(), 5);
        std::fs::write(part(6), [1; 187]).unwrap();
        assert!(review(&source).is_err());
        assert_eq!(
            std::fs::read(super::super::recovery_copy_path(&part(6))).unwrap(),
            [0; 187]
        );
    }
    #[test]
    fn soop_audio_gap_cannot_hide_behind_a_continuous_video_clock() {
        let first = Clock {
            start: 0,
            last: 87000,
            head: [Some(0), Some(0)],
            tail: [Some(87000), Some(60000)],
        };
        let next = Clock {
            start: 90000,
            last: 177000,
            head: [Some(90000), Some(90000)],
            tail: [Some(177000), Some(177000)],
        };
        assert!(first.adjacent(next).unwrap_err().contains("A PTS +333"));
        assert!(first
            .adjacent(Clock {
                head: [Some(90000), None],
                ..next
            })
            .is_err());
    }
    #[test]
    fn soop_join_uses_common_clock_only_for_adjacent_parts() {
        assert_eq!(boundary((126000, 5526960), 5527920), Some(60_021_333));
        assert_eq!(boundary((126000, 5526960), 126000), None);
        assert_eq!(boundary((126000, 5526960), 10927920), None);
        assert_eq!(
            boundary((PERIOD - 90000, PERIOD - 1920), 0),
            Some(1_000_000)
        );
        let mut bad = [0x47; 188];
        bad[3] = 0x30;
        bad[4] = 255;
        assert!(ts_payload(&bad).is_none());
    }
}
