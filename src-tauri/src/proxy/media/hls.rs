//! HLS 清单解析与改写：把变体、分片、密钥、初始化段等远端 URI 换成短期本机资源地址。

use url::Url;

/// 清单正文上限（含改写前的远端清单）。
pub(crate) const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// 改写后清单上限，避免本地地址把正文放大到失控。
const MAX_REWRITTEN_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ResourceKind {
    /// 需要再次解析改写的清单（主清单、变体、媒体清单、iframes 清单）。
    Playlist,
    /// 直接流式转发的媒体分片、初始化段或密钥。
    Raw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManifestError {
    NotPlaylist,
    NotReady,
    Incomplete,
    InvalidUtf8,
    TooLarge,
    InvalidUri,
    UnsupportedScheme,
    MalformedUriAttribute,
    Denied(&'static str),
}

impl ManifestError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            ManifestError::NotReady => "SOOP 媒体尚未就绪",
            ManifestError::NotPlaylist => "媒体源返回的不是 HLS 清单",
            ManifestError::Incomplete => "HLS 清单缺少必要的媒体信息",
            ManifestError::InvalidUtf8 => "HLS 清单编码无效",
            ManifestError::TooLarge => "HLS 清单超出大小限制",
            ManifestError::InvalidUri => "HLS 清单包含无效地址",
            ManifestError::UnsupportedScheme => "HLS 清单包含不支持的地址协议",
            ManifestError::MalformedUriAttribute => "HLS 清单属性格式无效",
            ManifestError::Denied(message) => message,
        }
    }
}

/// 判断正文开头是否为 HLS 清单（允许 UTF-8 BOM 与前置空白）。
pub(crate) fn looks_like_playlist(bytes: &[u8]) -> bool {
    let text = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let trimmed = text
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|idx| &text[idx..])
        .unwrap_or(&[]);
    trimmed.starts_with(b"#EXTM3U")
}

/// 解析并改写清单。`link` 负责校验并把远端 URI 注册成本机资源地址。
pub(crate) fn rewrite_manifest<F>(
    body: &[u8],
    base: &Url,
    link: &mut F,
) -> Result<String, ManifestError>
where
    F: FnMut(&Url, ResourceKind) -> Result<String, ManifestError>,
{
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let text = std::str::from_utf8(body).map_err(|_| ManifestError::InvalidUtf8)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + 256);
    let mut saw_header = false;
    let mut meaningful = false;
    let mut expect_variant = false;

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !saw_header {
            if line.trim().is_empty() {
                // 容错前导空行，继续等待 #EXTM3U。
                continue;
            }
            if line.trim() != "#EXTM3U" {
                return Err(ManifestError::NotPlaylist);
            }
            saw_header = true;
            out.push_str("#EXTM3U");
            out.push_str(newline);
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            out.push_str(line);
            out.push_str(newline);
            continue;
        }
        if let Some(tag) = trimmed.strip_prefix('#') {
            if tag.starts_with("EXT-X-STREAM-INF") {
                expect_variant = true;
                meaningful = true;
            } else if tag.starts_with("EXT-X-TARGETDURATION")
                || tag.starts_with("EXT-X-MEDIA:")
                || tag.starts_with("EXT-X-I-FRAME-STREAM-INF")
                || tag.starts_with("EXT-X-ENDLIST")
                || tag.starts_with("EXTINF")
            {
                meaningful = true;
            }
            if tag.starts_with("EXT-X-")
                && trimmed.contains("URI=\"")
                && !tag.starts_with("EXT-X-SESSION-DATA")
            {
                let kind = attribute_kind(tag);
                let rewritten = rewrite_uri_attributes(trimmed, base, kind, link)?;
                out.push_str(&rewritten);
            } else {
                out.push_str(line);
            }
            out.push_str(newline);
            continue;
        }
        // 非注释行：变体地址（紧跟 EXT-X-STREAM-INF）或媒体分片地址。
        let joined = resolve_remote(base, trimmed)?;
        let kind = if expect_variant {
            ResourceKind::Playlist
        } else {
            ResourceKind::Raw
        };
        if expect_variant {
            meaningful = true;
        }
        expect_variant = false;
        let local = link(&joined, kind)?;
        out.push_str(&local);
        out.push_str(newline);
        if out.len() > MAX_REWRITTEN_BYTES {
            return Err(ManifestError::TooLarge);
        }
    }
    if !saw_header {
        return Err(ManifestError::NotPlaylist);
    }
    if !meaningful {
        return Err(ManifestError::Incomplete);
    }
    Ok(out)
}

fn attribute_kind(tag: &str) -> ResourceKind {
    if tag.starts_with("EXT-X-MEDIA:")
        || tag.starts_with("EXT-X-I-FRAME-STREAM-INF")
        || tag.starts_with("EXT-X-RENDITION-REPORT")
    {
        ResourceKind::Playlist
    } else {
        ResourceKind::Raw
    }
}

/// 改写一行标签里的 `URI="..."`，其余属性与空白原样保留。
fn rewrite_uri_attributes<F>(
    line: &str,
    base: &Url,
    kind: ResourceKind,
    link: &mut F,
) -> Result<String, ManifestError>
where
    F: FnMut(&Url, ResourceKind) -> Result<String, ManifestError>,
{
    let mut out = String::with_capacity(line.len() + 64);
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = line[search..].find("URI=\"") {
        let start = search + rel;
        // 属性必须位于冒号或逗号之后（允许空白分隔），避免命中 X-ASSET-URI 之类的名字。
        let boundary = line[..start]
            .trim_end()
            .as_bytes()
            .last()
            .is_some_and(|b| *b == b':' || *b == b',');
        if !boundary {
            search = start + 5;
            continue;
        }
        let value_start = start + 5;
        let rest = &line[value_start..];
        let end_rel = rest.find('"').ok_or(ManifestError::MalformedUriAttribute)?;
        let value = &rest[..end_rel];
        if value.is_empty() {
            return Err(ManifestError::MalformedUriAttribute);
        }
        let joined = resolve_remote(base, value)?;
        let local = link(&joined, kind)?;
        out.push_str(&line[cursor..value_start]);
        out.push_str(&local);
        cursor = value_start + end_rel;
        search = cursor;
    }
    out.push_str(&line[cursor..]);
    Ok(out)
}

fn resolve_remote(base: &Url, raw: &str) -> Result<Url, ManifestError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ManifestError::InvalidUri);
    }
    let mut joined = match Url::parse(raw) {
        Ok(url) => url,
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            base.join(raw).map_err(|_| ManifestError::InvalidUri)?
        }
        Err(_) => return Err(ManifestError::InvalidUri),
    };
    if !matches!(joined.scheme(), "http" | "https") {
        return Err(ManifestError::UnsupportedScheme);
    }
    joined.set_fragment(None);
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(
        body: &str,
        base: &str,
    ) -> Result<(String, Vec<(String, ResourceKind)>), ManifestError> {
        let base = Url::parse(base).unwrap();
        let mut seen = Vec::new();
        let text = rewrite_manifest(body.as_bytes(), &base, &mut |url, kind| {
            let id = format!("R{}", seen.len());
            seen.push((url.to_string(), kind));
            Ok(id)
        })?;
        Ok((text, seen))
    }

    #[test]
    fn rewrites_master_variants_relative_and_cross_domain() {
        let body = "#EXTM3U\r\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\r\nlow/index.m3u8?k=1\r\n#EXT-X-STREAM-INF:BANDWIDTH=4000000\r\nhttps://other.cdn.example/high.m3u8\r\n";
        let (text, seen) = rewrite(body, "https://cdn.example/live/master.m3u8?auth=1").unwrap();
        assert!(text.contains("\r\nR0\r\n"));
        assert!(text.contains("\r\nR1\r\n"));
        assert_eq!(
            seen,
            vec![
                (
                    "https://cdn.example/live/low/index.m3u8?k=1".to_string(),
                    ResourceKind::Playlist
                ),
                (
                    "https://other.cdn.example/high.m3u8".to_string(),
                    ResourceKind::Playlist
                ),
            ]
        );
    }

    #[test]
    fn rewrites_keys_maps_media_and_preserves_other_attributes() {
        let body = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-TARGETDURATION:4\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"../keys/k.bin\",IV=0x1234\n",
            "#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\",URI=\"audio/a.m3u8\"\n",
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"none\"\n",
            "#EXTINF:3.2,\n",
            "seg-1.m4s\n",
            "#EXT-X-BYTERANGE:1000@0\n",
            "#EXTINF:3.2,\n",
            "https://cross.example/seg-2.m4s\n",
            "#EXT-X-KEY:METHOD=NONE\n",
            "#EXT-X-ENDLIST\n",
        );
        let (text, seen) = rewrite(body, "https://cdn.example/live/sub/index.m3u8").unwrap();
        assert!(text.contains("URI=\"R0\",IV=0x1234"));
        assert!(text.contains("#EXT-X-MAP:URI=\"R1\",BYTERANGE=\"720@0\""));
        assert!(text.contains("URI=\"R2\""));
        assert!(text.contains("#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"none\""));
        assert!(text.contains("\nR3\n#EXT-X-BYTERANGE:1000@0\n#EXTINF:3.2,\nR4\n"));
        assert!(text.contains("#EXT-X-KEY:METHOD=NONE"));
        assert!(text.contains("#EXT-X-BYTERANGE:1000@0"));
        assert_eq!(
            seen,
            vec![
                (
                    "https://cdn.example/live/keys/k.bin".to_string(),
                    ResourceKind::Raw
                ),
                (
                    "https://cdn.example/live/sub/init.mp4".to_string(),
                    ResourceKind::Raw
                ),
                (
                    "https://cdn.example/live/sub/audio/a.m3u8".to_string(),
                    ResourceKind::Playlist
                ),
                (
                    "https://cdn.example/live/sub/seg-1.m4s".to_string(),
                    ResourceKind::Raw
                ),
                (
                    "https://cross.example/seg-2.m4s".to_string(),
                    ResourceKind::Raw
                ),
            ]
        );
    }

    #[test]
    fn rejects_non_playlist_empty_and_bad_schemes() {
        assert_eq!(
            rewrite("not a playlist", "https://a.example/x"),
            Err(ManifestError::NotPlaylist)
        );
        assert_eq!(
            rewrite("#EXTM3U\n", "https://a.example/x"),
            Err(ManifestError::Incomplete)
        );
        assert_eq!(
            rewrite(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:1,\nfile:///etc/passwd\n",
                "https://a.example/x"
            ),
            Err(ManifestError::UnsupportedScheme)
        );
        assert_eq!(
            rewrite(
                "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"skd://drm\"\n#EXTINF:1,\na.ts\n",
                "https://a.example/x"
            ),
            Err(ManifestError::UnsupportedScheme)
        );
        assert!(looks_like_playlist(b"\xEF\xBB\xBF\n#EXTM3U\n"));
        assert!(!looks_like_playlist(b"FLV\x01\x05"));
    }
}
