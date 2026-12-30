#!/usr/bin/env python3
"""Build the macOS ICNS and sync Vite's public web favicons from the OmniRec icon pack."""

from pathlib import Path
from shutil import copyfile, which
import struct
from subprocess import run
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[1]
ICONS = ROOT / "assets" / "icons"
COMMON_APP = ICONS / "common" / "png" / "app-icon"
WIN_APP = ICONS / "windows" / "app-icon" / "png"
MACOS = ICONS / "macos" / "app-icon"
ICONSET = MACOS / "OmniRec.iconset"
PUBLIC = ROOT / "public"
PORCELAIN_BG = (0xF8, 0xF9, 0xF4)


def build_icns():
    iconutil = which("iconutil")
    if iconutil is None:
        raise SystemExit("生成 macOS ICNS 需要 iconutil；请在 macOS 上运行此脚本。")

    # iconutil 把 16/32 px 写成 ARGB 块（ic04/ic05）。不要手工把它们
    # 写成 PNG 块（icp4/icp5）：macOS 27 会把后者渲染成彩色噪声。
    run(
        [iconutil, "-c", "icns", str(ICONSET), "-o", str(MACOS / "OmniRec.icns")],
        check=True,
    )


def build_favicon_ico(out_path: Path, png_paths: list[Path]):
    """Pack PNG frames into a standard multi-size ICO container (16/32/48px)."""
    frames = []
    for path in png_paths:
        data = path.read_bytes()
        if data[:8] != b"\x89PNG\r\n\x1a\n":
            raise ValueError(f"Expected PNG image: {path}")
        width, height = struct.unpack(">II", data[16:24])
        frames.append((width, height, data))

    header = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = bytearray()
    payload = bytearray()
    for width, height, data in frames:
        w = 0 if width >= 256 else width
        h = 0 if height >= 256 else height
        entries.extend(struct.pack("<BBBBHHII", w, h, 0, 0, 1, 32, len(data), offset))
        payload.extend(data)
        offset += len(data)
    out_path.write_bytes(header + bytes(entries) + bytes(payload))


def _decode_rgba_png(path: Path) -> tuple[int, int, bytearray]:
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"Expected PNG image: {path}")
    pos = 8
    idat = bytearray()
    w = h = ct = bd = 0
    while pos < len(data):
        length, typ = struct.unpack(">I4s", data[pos : pos + 8])
        chunk = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if typ == b"IHDR":
            w, h, bd, ct = struct.unpack(">IIBB", chunk[:10])
        elif typ == b"IDAT":
            idat.extend(chunk)
    if bd != 8 or ct != 6:
        raise ValueError(f"Expected 8-bit RGBA PNG: {path} (bd={bd}, ct={ct})")
    raw = zlib.decompress(bytes(idat))
    bpp = 4
    stride = w * bpp
    recon = bytearray(h * stride)
    for y in range(h):
        filt = raw[y * (stride + 1)]
        row = raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)]
        for x in range(stride):
            a = recon[y * stride + x - bpp] if x >= bpp else 0
            b = recon[(y - 1) * stride + x] if y > 0 else 0
            c = recon[(y - 1) * stride + x - bpp] if (x >= bpp and y > 0) else 0
            v = row[x]
            if filt == 1:
                v = (v + a) & 0xFF
            elif filt == 2:
                v = (v + b) & 0xFF
            elif filt == 3:
                v = (v + ((a + b) >> 1)) & 0xFF
            elif filt == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                v = (v + pr) & 0xFF
            recon[y * stride + x] = v
    return w, h, recon


def _encode_rgb_png(w: int, h: int, rgb: bytes) -> bytes:
    def chunk(typ: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + typ + body + struct.pack(">I", zlib.crc32(typ + body) & 0xFFFFFFFF)

    raw = bytearray()
    stride = w * 3
    for y in range(h):
        raw.append(0)
        raw.extend(rgb[y * stride : (y + 1) * stride])
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(raw), 9)) + chunk(b"IEND", b"")


def build_apple_touch_icon(src_1024: Path, out_path: Path):
    """Build opaque 180x180 apple-touch-icon.png without transparent corners (iOS fills alpha with black)."""
    sips = which("sips")
    if sips is None:
        raise SystemExit("生成 180x180 apple-touch-icon.png 需要 sips；请在 macOS 上运行此脚本。")

    w, h, rgba = _decode_rgba_png(src_1024)
    if (w, h) != (1024, 1024):
        raise ValueError(f"Expected 1024x1024 icon source: {src_1024} ({w}x{h})")

    # Crop the inner 824x824 card (x=100..924, y=100..924) from the macOS Big Sur grid and
    # composite onto solid #F8F9F4 so iOS applies its own mask without black corner artifacts.
    crop_x, crop_y, crop_size = 100, 100, 824
    br, bg, bb = PORCELAIN_BG
    flat_rgb = bytearray(crop_size * crop_size * 3)
    dst = 0
    for y in range(crop_y, crop_y + crop_size):
        row_off = y * w * 4
        for x in range(crop_x, crop_x + crop_size):
            i = row_off + x * 4
            r, g, b, a = rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]
            if a == 255:
                flat_rgb[dst] = r
                flat_rgb[dst + 1] = g
                flat_rgb[dst + 2] = b
            elif a == 0:
                flat_rgb[dst] = br
                flat_rgb[dst + 1] = bg
                flat_rgb[dst + 2] = bb
            else:
                inv = 255 - a
                flat_rgb[dst] = (r * a + br * inv + 127) // 255
                flat_rgb[dst + 1] = (g * a + bg * inv + 127) // 255
                flat_rgb[dst + 2] = (b * a + bb * inv + 127) // 255
            dst += 3

    with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as tf:
        tf.write(_encode_rgb_png(crop_size, crop_size, bytes(flat_rgb)))
        tmp_path = Path(tf.name)
    try:
        run(
            [sips, "-z", "180", "180", "-s", "format", "png", str(tmp_path), "--out", str(out_path)],
            check=True,
        )
    finally:
        tmp_path.unlink(missing_ok=True)


def main():
    build_icns()

    PUBLIC.mkdir(parents=True, exist_ok=True)
    # Use full-bleed Windows-proportion PNGs (94%-100% fill) for crisp 16/32/48px browser favicons.
    copyfile(WIN_APP / "omnirec-win-16.png", PUBLIC / "favicon-16x16.png")
    copyfile(WIN_APP / "omnirec-win-32.png", PUBLIC / "favicon-32x32.png")
    build_favicon_ico(
        PUBLIC / "favicon.ico",
        [
            WIN_APP / "omnirec-win-16.png",
            WIN_APP / "omnirec-win-32.png",
            WIN_APP / "omnirec-win-48.png",
        ],
    )
    build_apple_touch_icon(COMMON_APP / "omnirec-icon-1024.png", PUBLIC / "apple-touch-icon.png")


if __name__ == "__main__":
    main()
