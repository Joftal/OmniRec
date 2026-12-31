#[cfg(debug_assertions)]
pub mod demo;
pub(crate) mod images;
pub(crate) mod preview;
pub mod server;

pub use server::StreamServer;

/// FFmpeg publishes its playlist by rename. Require a segment URI following EXTINF.
pub async fn playlist_has_media(dir: &std::path::Path) -> bool {
    let Ok(text) = tokio::fs::read_to_string(dir.join("index.m3u8")).await else {
        return false;
    };
    let mut duration = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXTINF:") {
            duration = true;
        } else if duration && !line.is_empty() && !line.starts_with('#') {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn ready_playlist_requires_media_after_duration() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("index.m3u8");
        for (contents, ready) in [
            ("", false),
            ("#EXTM3U\n#EXTINF:3,\n", false),
            ("#EXTM3U\n#EXTINF:3,\nseg_00001.ts\n", true),
        ] {
            std::fs::write(&file, contents).unwrap();
            assert_eq!(super::playlist_has_media(root.path()).await, ready);
        }
    }
}
