//! A preload URI in a full EXTINF record is distinct from LL-HLS PRELOAD-HINT.
//! Keep the source sequence numbers. Never register a placeholder in the local proxy.
use super::hls::{ManifestError as Error, MAX_MANIFEST_BYTES};
use std::borrow::Cow;
use url::Url;

fn placeholder(base: &Url, uri: &str) -> bool {
    let Ok(u) = base.join(uri) else { return false };
    u.path_segments().is_some_and(|parts| {
        parts.into_iter().any(|part| {
            let lower = part.to_ascii_lowercase();
            lower == "preloading"
                || lower == "preloading.ts"
                || lower == "preloading.m4s"
                || lower
                    .strip_prefix("preloading_")
                    .and_then(|s| s.strip_suffix(".ts"))
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}
pub(super) fn media<'a>(body: &'a [u8], base: &Url) -> Result<Cow<'a, [u8]>, Error> {
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(Error::TooLarge);
    }
    let text = std::str::from_utf8(body).map_err(|_| Error::InvalidUtf8)?;
    let text = text.trim_start_matches('\u{feff}');
    if !text.trim_start().starts_with("#EXTM3U") {
        return Err(Error::NotPlaylist);
    }
    let mut pending = None;
    let mut segment_tags = Vec::new();
    let mut omitted_tags = std::collections::HashSet::new();
    let mut usable_part = false;
    let mut header = None;
    let mut first = None;
    let mut trailing = false;
    let mut leading = 0u64;
    let mut sequence = None;
    let mut skip = Vec::new();
    let lines: Vec<_> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim();
        if line == "#EXTM3U" {
            header = Some(i);
        }
        if line.starts_with("#EXT-X-PROGRAM-DATE-TIME:") || line == "#EXT-X-GAP" {
            segment_tags.push(i);
        }
        if line.starts_with("#EXT-X-PART:") {
            let uri = line
                .split_once("URI=\"")
                .and_then(|(_, s)| s.split_once('"'))
                .map(|(uri, _)| uri)
                .filter(|s| !s.is_empty())
                .ok_or(Error::MalformedUriAttribute)?;
            if placeholder(base, uri) {
                return Err(Error::NotReady);
            }
            usable_part |= !line.contains("GAP=YES");
        }
        if let Some(seq) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = Some((i, seq.trim().parse::<u64>().map_err(|_| Error::Incomplete)?));
        }
        if line.starts_with("#EXT-X-STREAM-INF:") || line.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
        {
            return Ok(Cow::Borrowed(body));
        }
        if line.starts_with("#EXTINF:") {
            pending = Some(i)
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(begin) = pending.take() {
            if placeholder(base, line) {
                omitted_tags.extend(segment_tags.drain(..));
                // These tags change the decoding state of subsequent media. Never
                // drop a key rotation or initialization segment along with a URI.
                if lines[begin + 1..i].iter().any(|tag| {
                    let tag = tag.trim();
                    tag.starts_with("#EXT-X-KEY:") || tag.starts_with("#EXT-X-MAP:")
                }) {
                    return Err(Error::NotReady);
                }
                if first.is_none() {
                    leading += 1;
                } else {
                    trailing = true;
                }
                skip.push((begin, i));
            } else {
                // Dropping an interior segment would silently compress a time gap.
                if trailing {
                    return Err(Error::NotReady);
                }
                first.get_or_insert(i);
            }
            segment_tags.clear();
        }
    }
    if pending.is_some() || (first.is_none() && !usable_part) {
        return Err(Error::NotReady);
    }
    if skip.is_empty() {
        return Ok(Cow::Borrowed(body));
    }
    if lines.iter().any(|s| {
        let s = s.trim();
        s.starts_with("#EXT-X-BYTERANGE:")
            || s.starts_with("#EXT-X-SKIP:")
            || s == "#EXT-X-DISCONTINUITY"
            || s.starts_with("#EXT-X-PART:")
    }) {
        return Err(Error::NotReady);
    }
    let (seq_at, number) = sequence.unwrap_or((header.ok_or(Error::NotPlaylist)?, 0));
    let number = number.checked_add(leading).ok_or(Error::Incomplete)?;
    let mut out = String::with_capacity(body.len());
    let mut skip = skip.into_iter().peekable();
    for (i, s) in lines.iter().enumerate() {
        if skip.peek().is_some_and(|&(a, b)| a <= i && i <= b) {
            if skip.peek().is_some_and(|&(_, b)| i == b) {
                skip.next();
            }
            continue;
        }
        if omitted_tags.contains(&i) {
            continue;
        }
        if sequence.is_none() || i != seq_at {
            out.push_str(s);
            out.push('\n');
        }
        if i == seq_at {
            out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{number}\n"))
        }
    }
    Ok(Cow::Owned(out.into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soop_special_playlists_keep_media_context_and_reject_unsafe_gaps() {
        let base = Url::parse("https://cdn.sooplive.com/live/a.m3u8").unwrap();
        let audio = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="audio",URI="audio.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=200,AUDIO="a"
video.m3u8
"#;
        assert_eq!(
            media(audio.as_bytes(), &base).unwrap().as_ref(),
            audio.as_bytes()
        );
        let fmp4 = r#"#EXTM3U
#EXT-X-MAP:URI="init.mp4"
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z
#EXT-X-GAP
#EXTINF:2,
preloading.m4s
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:02Z
#EXTINF:2,
1.m4s
"#;
        let clean = media(fmp4.as_bytes(), &base).unwrap();
        let output = std::str::from_utf8(&clean).unwrap();
        assert!(
            output.contains("init.mp4")
                && output.contains("1.m4s")
                && output.contains("SEQUENCE:1\n")
        );
        assert!(
            !output.contains("00:00:00Z")
                && !output.contains("GAP")
                && output.contains("00:00:02Z")
        );
        for body in [
            "#EXTM3U\n#EXTINF:2,\nlive.ts\n#EXTINF:2,\npreloading.ts\n#EXTINF:2,\nlive2.ts",
            "#EXTM3U\n#EXTINF:2,\n#EXT-X-KEY:METHOD=AES-128,URI=\"secret.key\"\npreloading.ts\n#EXTINF:2,\na.ts",
            "#EXTM3U\n#EXT-X-PART:DURATION=1,URI=\"preloading.m4s\"",
            "#EXTM3U\n#EXTINF:2,\npreloading.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\na.ts",
        ] {
            assert_eq!(media(body.as_bytes(),&base),Err(Error::NotReady));
        }
        let parts = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART:DURATION=1,URI=\"part.m4s\"\n";
        assert_eq!(media(parts, &base).unwrap().as_ref(), parts);
    }
    #[test]
    fn soop_preload_only_then_live_preserves_sequence_and_hints() {
        let base = Url::parse("https://cdn.sooplive.com/live/a.m3u8").unwrap();
        let initial = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:11\n#EXTINF:2,\npreloading.ts?x=1\n";
        assert_eq!(media(initial.as_bytes(), &base), Err(Error::NotReady));
        assert_eq!(
            media(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n", &base),
            Err(Error::NotReady)
        );
        let real=format!("{initial}#EXTINF:2,\nnot_preloading.ts?name=preloading\n#EXTINF:2,\npreloading/1.ts\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"next.ts\"\n");
        let cleaned = media(real.as_bytes(), &base).unwrap();
        let output = std::str::from_utf8(&cleaned).unwrap();
        assert!(output.contains("SEQUENCE:12\n"));
        assert_eq!(output.matches("#EXTINF:").count(), 1);
        assert!(
            output.contains("not_preloading.ts?name=preloading")
                && output.contains("#EXT-X-PRELOAD-HINT")
        );
        let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\npreloading/index.m3u8\n";
        assert_eq!(media(master, &base).unwrap().as_ref(), master);
        let live = b"#EXTM3U\n#EXTINF:2,\nsegment.ts\n";
        assert_eq!(media(live, &base).unwrap().as_ref(), live);
    }
}
