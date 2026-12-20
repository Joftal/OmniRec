#!/usr/bin/env python3
"""Build the macOS ICNS and sync Vite's public files from the OmniRec icon suite."""

from pathlib import Path
from shutil import copyfile, which
from subprocess import run

ROOT = Path(__file__).resolve().parents[1]
ICONS = ROOT / "assets" / "icons"
MACOS = ICONS / "app_icon" / "macos"
ICONSET = MACOS / "OmniRec.iconset"
PUBLIC = ROOT / "public"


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


def main():
    build_icns()

    # index.html only references these four web favicon files.
    for name in (
        "favicon.ico",
        "favicon-16x16.png",
        "favicon-32x32.png",
        "apple-touch-icon.png",
    ):
        copyfile(ICONS / "web_favicon" / name, PUBLIC / name)


if __name__ == "__main__":
    main()
