//! 主播头像和直播封面只向 WebView 交付静态小图。弹幕表情不经过这里。
use axum::body::Bytes;
use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    #[default]
    Original,
    Avatar,
    Cover,
    Detail,
}

const MAX_FRAMES: usize = 4;
const AVATAR_SIDE: u32 = 96;
const MAX_CACHE_FILES: usize = 8192;
const MAX_CACHE_BYTES: u64 = 96 * 1024 * 1024;
const PRUNE_INTERVAL: usize = 128;
const MAX_FILE_BYTES: u64 = 48 * 1024;
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);
pub const CACHE_DIR: &str = "avatars-v1";

fn visible_frame<'a>(decoder: impl AnimationDecoder<'a>) -> Option<DynamicImage> {
    for frame in decoder.into_frames().take(MAX_FRAMES) {
        let pixels = frame.ok()?.into_buffer();
        if pixels.pixels().any(|p| p[3] != 0) {
            return Some(DynamicImage::ImageRgba8(pixels));
        }
    }
    None
}

fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let format = image::guess_format(bytes).ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(96 * 1024 * 1024);
    let reader = Cursor::new(bytes);
    let mut header = ImageReader::with_format(reader.clone(), format);
    header.limits(limits.clone());
    let (w, h) = header.into_dimensions().ok()?;
    limits.check_dimensions(w, h).ok()?;
    if w == 0 || h == 0 || w * h > 8_388_608 {
        return None;
    }
    let image = match format {
        ImageFormat::Gif => {
            // 只检查可能用到的子帧边界，避免越界子帧在合成前申请超大缓冲。
            let mut options = gif::DecodeOptions::new();
            options.skip_frame_decoding(true);
            options.check_frame_consistency(true);
            let mut headers = options.read_info(reader.clone()).ok()?;
            for _ in 0..MAX_FRAMES {
                if headers.next_frame_info().ok()?.is_none() {
                    break;
                }
            }
            let mut decoder = GifDecoder::new(reader).ok()?;
            decoder.set_limits(limits).ok()?;
            return visible_frame(decoder);
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(reader).ok()?;
            decoder.set_limits(limits).ok()?;
            if decoder.has_animation() {
                decoder.set_background_color(image::Rgba([0; 4])).ok()?;
                return visible_frame(decoder);
            }
            DynamicImage::from_decoder(decoder).ok()?
        }
        ImageFormat::Png => {
            let decoder = PngDecoder::with_limits(reader, limits).ok()?;
            if decoder.is_apng().ok()? {
                return visible_frame(decoder.apng().ok()?);
            }
            DynamicImage::from_decoder(decoder).ok()?
        }
        ImageFormat::Jpeg => {
            let mut decoder = ImageReader::with_format(reader, format);
            decoder.limits(limits);
            decoder.decode().ok()?
        }
        _ => return None,
    };
    if image.color().has_alpha() {
        let pixels = image.into_rgba8();
        return pixels
            .pixels()
            .any(|p| p[3] != 0)
            .then_some(DynamicImage::ImageRgba8(pixels));
    }
    Some(image)
}

pub fn render(bytes: &[u8], kind: ImageKind) -> Option<(&'static str, Bytes)> {
    let (width, height) = match kind {
        ImageKind::Avatar => (AVATAR_SIDE, AVATAR_SIDE),
        ImageKind::Cover => (240, 135),
        ImageKind::Detail => (640, 360),
        ImageKind::Original => return None,
    };
    let image = decode(bytes)?;
    // 先按 object-cover 居中裁剪，再缩放，长条图也不会产生巨大的中间图。
    let (w, h) = (image.width(), image.height());
    let cw = w.min((h * width / height).max(1));
    let ch = h.min((w * height / width).max(1));
    let cropped = if (cw, ch) == (w, h) {
        image
    } else {
        image.crop_imm((w - cw) / 2, (h - ch) / 2, cw, ch)
    };
    let small = cropped.thumbnail_exact(width, height);
    let mut output = Vec::new();
    let mime = if kind == ImageKind::Avatar {
        DynamicImage::ImageRgba8(small.into_rgba8())
            .write_to(&mut Cursor::new(&mut output), ImageFormat::WebP)
            .ok()?;
        "image/webp"
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 85)
            .encode_image(&small.into_rgb8())
            .ok()?;
        "image/jpeg"
    };
    Some((mime, output.into()))
}

/// 仅存无动画的头像衍生图。目录不可用时仍可正常显示内存中的结果。
pub struct AvatarCache {
    dir: PathBuf,
    writes: AtomicUsize,
}

pub fn owned_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix(".webp"))
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl AvatarCache {
    pub fn new(root: &Path) -> Self {
        Self {
            dir: root.join(CACHE_DIR),
            writes: AtomicUsize::new(0),
        }
    }

    fn path(&self, key: &str) -> Option<PathBuf> {
        let metadata = fs::symlink_metadata(&self.dir).ok()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return None;
            }
        }
        if !metadata.is_dir() {
            return None;
        }
        let digest: String = Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Some(self.dir.join(format!("{digest}.webp")))
    }

    pub fn read(&self, key: &str) -> Option<Bytes> {
        let path = self.path(key)?;
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file()
            || meta.len() > MAX_FILE_BYTES
            || meta.modified().ok()?.elapsed().ok()? >= MAX_AGE
        {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        // 只接收本模块编码的单帧无损 WebP，损坏的缓存按未命中处理。
        let decoder = WebPDecoder::new(Cursor::new(&bytes)).ok()?;
        if bytes.get(8..16)? != b"WEBPVP8L"
            || decoder.dimensions() != (AVATAR_SIDE, AVATAR_SIDE)
            || DynamicImage::from_decoder(decoder).is_err()
        {
            return None;
        }
        Some(bytes.into())
    }

    pub fn write(&self, key: &str, body: &[u8]) -> Option<()> {
        if body.len() as u64 > MAX_FILE_BYTES {
            return None;
        }
        fs::create_dir_all(&self.dir).ok()?;
        let path = self.path(key)?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir).ok()?;
        temp.write_all(body).ok()?;
        temp.persist(path).ok()?;
        // 首次和每 128 次写入整理一次，避免一次滚动反复扫描目录。
        if self
            .writes
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(PRUNE_INTERVAL)
        {
            self.prune();
        }
        Some(())
    }

    fn prune(&self) {
        self.prune_to(MAX_CACHE_FILES, MAX_CACHE_BYTES);
    }

    fn prune_to(&self, max_files: usize, max_bytes: u64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                if !owned_file(&entry.path()) || !entry.file_type().ok()?.is_file() {
                    return None;
                }
                let meta = entry.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), entry.path()))
            })
            .collect();
        files.sort_unstable_by_key(|file| std::cmp::Reverse(file.0));
        let mut remaining = max_bytes;
        for (i, (mtime, len, path)) in files.into_iter().enumerate() {
            if i >= max_files || len > remaining || mtime.elapsed().is_ok_and(|age| age >= MAX_AGE)
            {
                let _ = fs::remove_file(path);
            } else {
                remaining -= len;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::gif::GifEncoder, Frame, Rgba, RgbaImage};

    fn gif(colors: &[[u8; 4]]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut encoder = GifEncoder::new(&mut data);
        for color in colors {
            encoder
                .encode_frame(Frame::new(RgbaImage::from_pixel(8, 8, Rgba(*color))))
                .unwrap();
        }
        drop(encoder);
        data
    }

    #[test]
    fn first_visible_frame_only_and_bounded_search() {
        let clear = [0; 4];
        let red = [255, 0, 0, 255];
        let source = gif(&[clear, red, [0, 255, 0, 255]]);
        let (mime, data) = render(&source, ImageKind::Avatar).unwrap();
        assert_eq!(mime, "image/webp");
        let webp = WebPDecoder::new(Cursor::new(&data)).unwrap();
        assert!(!webp.has_animation());
        assert_eq!(webp.dimensions(), (96, 96));
        assert_eq!(
            DynamicImage::from_decoder(webp)
                .unwrap()
                .into_rgba8()
                .get_pixel(48, 48)
                .0,
            red
        );
        assert!(render(&gif(&[clear, clear, clear, clear, red]), ImageKind::Avatar).is_none());
        let first = decode(include_bytes!("../emote_frames/testdata/dispose.webp"))
            .unwrap()
            .into_rgba8();
        assert_eq!(first.get_pixel(0, 5).0[3], 255);
        assert_eq!(first.get_pixel(5, 5).0[3], 0);
    }

    #[test]
    fn animated_png_skips_the_transparent_opening_frame() {
        use base64::Engine as _;
        // 三张 4×4 纯色帧：透明、绿色、红色。
        let bytes = base64::engine::general_purpose::STANDARD.decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAACGFjVEwAAAADAAAAAM7tusAAAAAaZmNUTAAAAAAAAAAEAAAABAAAAAAAAAAAAAEACgAAV3ID4QAAAAxJREFUeJxjYKAcAAAARAAB1+NI/QAAABpmY1RMAAAAAQAAAAQAAAAEAAAAAAAAAAAAAQAKAADMAek1AAAAGWZkQVQAAAACeJxjZPjP8J8BCTAhc4gTAACC0gIGSlxWuQAAABpmY1RMAAAAAwAAAAQAAAAEAAAAAAAAAAAAAQAKAAAhlzrcAAAAGWZkQVQAAAAEeJxj/M/A8J8BCTAhc4gTAACD0QIGgkRxZgAAAABJRU5ErkJggg=="
        ).unwrap();
        let (_, data) = render(&bytes, ImageKind::Avatar).unwrap();
        let pixels = image::load_from_memory(&data).unwrap().into_rgba8();
        assert_eq!(pixels.get_pixel(48, 48).0, [0, 255, 0, 255]);
    }

    #[test]
    fn static_sizes_and_malformed_payloads() {
        let mut data = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(160, 100)
            .write_to(&mut data, ImageFormat::Jpeg)
            .unwrap();
        for (kind, size) in [
            (ImageKind::Cover, (240, 135)),
            (ImageKind::Detail, (640, 360)),
        ] {
            let (mime, bytes) = render(data.get_ref(), kind).unwrap();
            assert_eq!(mime, "image/jpeg");
            assert_eq!(
                ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg)
                    .into_dimensions()
                    .unwrap(),
                size
            );
        }
        assert!(render(b"GIF89a", ImageKind::Avatar).is_none());
        let mut data = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(4097, 1)
            .write_to(&mut data, ImageFormat::Png)
            .unwrap();
        assert!(render(data.get_ref(), ImageKind::Avatar).is_none());
    }

    #[test]
    fn virtual_72h_cache_reuses_fresh_files_and_refreshes_each_day() {
        let root = tempfile::tempdir().unwrap();
        let cache = AvatarCache::new(root.path());
        let (_, data) = render(&gif(&[[7, 4, 1, 255]]), ImageKind::Avatar).unwrap();
        for day in 1..=3 {
            cache.write("avatar", &data).unwrap();
            let path = cache.path("avatar").unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            let now = std::time::SystemTime::now();
            file.set_modified(now - (MAX_AGE - Duration::from_secs(60)))
                .unwrap();
            assert_eq!(cache.read("avatar").unwrap(), data);
            file.set_modified(now - MAX_AGE).unwrap();
            drop(file);
            assert!(cache.read("avatar").is_none(), "day {day}");
            cache.prune();
            assert!(!path.exists());
        }
    }

    #[test]
    fn cache_expires_and_only_prunes_owned_files() {
        let root = tempfile::tempdir().unwrap();
        let cache = AvatarCache::new(root.path());
        let (_, data) = render(&gif(&[[1, 2, 3, 255]]), ImageKind::Avatar).unwrap();
        cache.write("key", &data).unwrap();
        let path = cache.path("key").unwrap();
        assert_eq!(cache.read("key").unwrap(), data);
        assert!(cache.read("other").is_none());
        fs::write(&path, b"GIF89a").unwrap();
        assert!(cache.read("key").is_none());
        cache.write("key", &data).unwrap();
        let foreign = cache.dir.join("foreign.webp");
        fs::write(&foreign, b"keep").unwrap();
        for file in [&path, &foreign] {
            fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - MAX_AGE)
                .unwrap();
        }
        assert!(cache.read("key").is_none());
        cache.prune();
        assert!(!path.exists());
        assert!(foreign.exists());
        for key in ["1", "2", "3"] {
            cache.write(key, &data).unwrap();
        }
        let count = || {
            ["1", "2", "3"]
                .iter()
                .filter(|key| cache.read(key).is_some())
                .count()
        };
        cache.prune_to(2, MAX_CACHE_BYTES);
        assert_eq!(count(), 2);
        cache.prune_to(3, data.len() as u64);
        assert_eq!(count(), 1);
        assert!(foreign.exists());
    }
}
