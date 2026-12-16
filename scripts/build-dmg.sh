#!/usr/bin/env bash
# 打 macOS 安装包（.dmg）。
#
# 为什么不用 tauri 自带的 dmg 打包：
#   tauri 的 bundle_dmg.sh 会用 AppleScript 指挥 Finder 摆图标/窗口大小，
#   在没有 Finder 自动化权限的环境（CI、tmux、被 MDM 管控的机器）里会等到
#   AppleEvent 超时（-1712），整个 build 直接失败。
# 这里改成「先出 .app，再用 hdiutil 压成 dmg」：没有花哨的窗口布局，
# 但任何机器/CI 都能稳定产出可双击安装的 dmg。
#
# 用法：scripts/build-dmg.sh                                          # 本机架构全量构建
#       scripts/build-dmg.sh --no-build                               # 复用本机架构 .app 重新打包
#       scripts/build-dmg.sh --target universal-apple-darwin          # 双架构 Universal 全量构建
#       scripts/build-dmg.sh --target universal-apple-darwin --no-build
set -euo pipefail

# Submit an artifact for Apple notarization and require an Accepted result.
# On failure (or any non-Accepted status) fetch and print Apple's detailed
# notary log for the submission ID before returning non-zero.
notary_submit() {
  local artifact="$1"
  shift
  local notary=("$@")
  local output rc id status
  set +e
  output="$(xcrun notarytool submit "$artifact" "${notary[@]}" --output-format json --wait)"
  rc=$?
  set -e
  id="$(printf '%s' "$output" | python3 -c 'import json, sys
try:
    print(json.load(sys.stdin).get("id", ""))
except Exception:
    print("")' 2>/dev/null || true)"
  status="$(printf '%s' "$output" | python3 -c 'import json, sys
try:
    print(json.load(sys.stdin).get("status", ""))
except Exception:
    print("")' 2>/dev/null || true)"
  if (( rc != 0 )) || [[ "$status" != "Accepted" ]]; then
    if [[ -n "$id" ]]; then
      xcrun notarytool log "$id" "${notary[@]}" >&2 || true
    fi
    printf '%s\n' "$output" >&2
    if (( rc != 0 )); then
      return "$rc"
    fi
    return 1
  fi
  printf '%s\n' "$output"
}

# Store notarytool credentials in a temporary keychain without exposing
# APPLE_PASSWORD on the command line. Uses a PTY with a bounded total runtime.
store_notary_credentials() {
  local profile="$1"
  local keychain="$2"
  NOTARY_PROFILE="$profile" NOTARY_KEYCHAIN="$keychain" \
  APPLE_ID="${APPLE_ID:-}" APPLE_TEAM_ID="${APPLE_TEAM_ID:-}" APPLE_PASSWORD="${APPLE_PASSWORD:-}" \
  python3 - <<'PY'
import os, pty, select, subprocess, sys, time
cmd = [
    "xcrun", "notarytool", "store-credentials", os.environ["NOTARY_PROFILE"],
    "--apple-id", os.environ["APPLE_ID"],
    "--team-id", os.environ["APPLE_TEAM_ID"],
    "--keychain", os.environ["NOTARY_KEYCHAIN"],
    "--no-validate",
]
master, slave = pty.openpty()
proc = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave, close_fds=True)
os.close(slave)
sent = False
buf = b""
deadline = time.monotonic() + float(os.environ.get("OMNIREC_NOTARY_PTY_TIMEOUT", "60"))
timed_out = False
try:
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            timed_out = True
            break
        r, _, _ = select.select([master], [], [], min(0.2, remaining))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk
            if not sent and b"password" in buf.lower():
                os.write(master, (os.environ["APPLE_PASSWORD"] + "\n").encode("utf-8"))
                sent = True
        if proc.poll() is not None and not r:
            break
finally:
    os.close(master)
if timed_out:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    sys.stderr.write(buf.decode("utf-8", errors="replace"))
    sys.stderr.write("notarytool store-credentials timed out\n")
    sys.exit(1)
try:
    rc = proc.wait(timeout=15)
except subprocess.TimeoutExpired:
    proc.kill()
    proc.wait()
    sys.stderr.write(buf.decode("utf-8", errors="replace"))
    sys.stderr.write("notarytool store-credentials did not exit after completion\n")
    sys.exit(1)
if rc != 0:
    sys.stderr.write(buf.decode("utf-8", errors="replace"))
    sys.exit(rc)
PY
}

main() {
cd "$(dirname "$0")/.."
ROOT="$(pwd)"

NO_BUILD=false
TARGET=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build)
      NO_BUILD=true
      shift
      ;;
    --target)
      [[ $# -ge 2 ]] || { echo "--target 需要传入目标三元组（例如 universal-apple-darwin）" >&2; exit 1; }
      TARGET="$2"
      shift 2
      ;;
    *)
      echo "未知参数：$1" >&2
      exit 1
      ;;
  esac
done

case "$TARGET" in
  "")
    TARGET_BASE="$ROOT/src-tauri/target/release"
    ARCH="$(uname -m)"
    ;;
  universal-apple-darwin)
    TARGET_BASE="$ROOT/src-tauri/target/universal-apple-darwin/release"
    ARCH="universal"
    ;;
  aarch64-apple-darwin)
    TARGET_BASE="$ROOT/src-tauri/target/aarch64-apple-darwin/release"
    ARCH="arm64"
    ;;
  x86_64-apple-darwin)
    TARGET_BASE="$ROOT/src-tauri/target/x86_64-apple-darwin/release"
    ARCH="x64"
    ;;
  *)
    TARGET_BASE="$ROOT/src-tauri/target/${TARGET}/release"
    ARCH="$TARGET"
    ;;
esac

APP="$TARGET_BASE/bundle/macos/OmniRec.app"
OUT_DIR="$TARGET_BASE/bundle/dmg"
VERSION="$(node -p "require('./src-tauri/tauri.conf.json').version")"
DMG="$OUT_DIR/OmniRec_${VERSION}_${ARCH}.dmg"

if [[ "$NO_BUILD" != true ]]; then
  build_args=(tauri build --bundles app)
  if [[ -n "$TARGET" ]]; then
    build_args+=(--target "$TARGET")
  fi
  PATH="$HOME/.local/bin:$PATH" pnpm "${build_args[@]}"
fi

[[ -d "$APP" ]] || { echo "找不到 $APP，先跑一次构建" >&2; exit 1; }

PUBLIC="${OMNIREC_PUBLIC_MACOS:-false}"
case "$PUBLIC" in
  true|false) ;;
  *) echo "OMNIREC_PUBLIC_MACOS 必须是 true 或 false" >&2; exit 1 ;;
esac
source "$ROOT/scripts/detach-dmg.sh"

STAGE="$(mktemp -d)"
KEYCHAIN=""
MOUNT_DIR=""
cleanup() {
  local rc=$?
  if [[ -n "$MOUNT_DIR" ]]; then detach_dmg "$MOUNT_DIR" || hdiutil detach "$MOUNT_DIR" -force >/dev/null 2>&1 || true; fi
  if [[ -n "$KEYCHAIN" ]]; then security delete-keychain "$KEYCHAIN" >/dev/null || true; fi
  rm -rf "$STAGE"
  exit "$rc"
}
trap cleanup EXIT
require_env() {
  local name="$1"
  local message="$2"
  if [[ -z "${!name:-}" ]]; then
    echo "$name: $message" >&2
    exit 1
  fi
}

if [[ "$PUBLIC" == false ]] && ! codesign --verify --deep --strict "$APP" 2>/dev/null; then
  # 确保原始构建产物 OmniRec.app 与 DMG 内副本一致完成 ad-hoc 重签。
  codesign --force --deep --sign - "$APP"
fi

APP_COPY="$STAGE/payload/OmniRec.app"
mkdir -p "$STAGE/payload"
ditto "$APP" "$APP_COPY"

if [[ "$PUBLIC" == true ]]; then
  require_env APPLE_SIGNING_IDENTITY "需要 Developer ID Application 身份"
  case "$APPLE_SIGNING_IDENTITY" in "Developer ID Application:"*) ;; *) echo "需要 Developer ID Application 身份" >&2; exit 1;; esac
  signing_args=(--force --timestamp --sign "$APPLE_SIGNING_IDENTITY")
  if [[ -n "${APPLE_CERTIFICATE:-}" ]]; then
    require_env APPLE_CERTIFICATE_PASSWORD "需要证书密码"
    KEYCHAIN="$STAGE/signing.keychain-db"
    pass="$(openssl rand -hex 24)"
    security create-keychain -p "$pass" "$KEYCHAIN"
    security unlock-keychain -p "$pass" "$KEYCHAIN"
    security set-keychain-settings -lut 3600 "$KEYCHAIN"
    printf '%s' "$APPLE_CERTIFICATE" | base64 -D > "$STAGE/identity.p12"
    security import "$STAGE/identity.p12" -k "$KEYCHAIN" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
    security set-key-partition-list -S apple-tool:,apple: -s -k "$pass" "$KEYCHAIN" >/dev/null
    signing_args+=(--keychain "$KEYCHAIN")
  fi
  codesign --options runtime "${signing_args[@]}" "$APP_COPY"
  if [[ -n "${APPLE_NOTARY_PROFILE:-}" ]]; then
    notary=(--keychain-profile "$APPLE_NOTARY_PROFILE")
  elif [[ -n "${APPLE_API_KEY:-}" ]]; then
    require_env APPLE_API_KEY_ID "需要 App Store Connect API Key ID"
    require_env APPLE_API_ISSUER "需要 App Store Connect API Issuer ID"
    api_key_file="$STAGE/AuthKey.p8"
    (umask 077 && printf '%s' "$APPLE_API_KEY" | base64 -D > "$api_key_file")
    notary=(--key "$api_key_file" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER")
  else
    require_env APPLE_ID "需要公证账号"
    require_env APPLE_TEAM_ID "需要开发者团队 ID"
    require_env APPLE_PASSWORD "需要公证专用密码"
    if [[ -z "$KEYCHAIN" ]]; then
      KEYCHAIN="$STAGE/notary.keychain-db"
      pass="$(openssl rand -hex 24)"
      security create-keychain -p "$pass" "$KEYCHAIN"
      security unlock-keychain -p "$pass" "$KEYCHAIN"
      security set-keychain-settings -lut 3600 "$KEYCHAIN"
    fi
    notary_profile="omnirec-notary-$$"
    # 通过伪终端写入临时钥匙串配置，避免在命令行参数中暴露 APPLE_PASSWORD。
    store_notary_credentials "$notary_profile" "$KEYCHAIN"
    notary=(--keychain-profile "$notary_profile" --keychain "$KEYCHAIN")
  fi
  ditto -c -k --keepParent "$APP_COPY" "$STAGE/app.zip"
  notary_submit "$STAGE/app.zip" "${notary[@]}"
  xcrun stapler staple "$APP_COPY"
  xcrun stapler validate "$APP_COPY"
  spctl --assess --type execute "$APP_COPY"
elif ! codesign --verify --deep --strict "$APP_COPY" 2>/dev/null; then
  codesign --force --deep --sign - "$APP_COPY"
fi
codesign --verify --deep --strict "$APP_COPY"
ln -s /Applications "$STAGE/payload/Applications"

BG_TIFF="$ROOT/src-tauri/installer/macos/dmg-bg.tiff"
VOL_ICON="$ROOT/assets/icons/app_icon/macos/OmniRec.icns"
DS_GEN="$ROOT/scripts/installer/make-ds-store.py"
[[ -f "$BG_TIFF" ]] || { echo "找不到 DMG 背景图：$BG_TIFF" >&2; exit 1; }
[[ -f "$DS_GEN" ]] || { echo "找不到 .DS_Store 生成脚本：$DS_GEN" >&2; exit 1; }

mkdir -p "$STAGE/payload/.background"
cp "$BG_TIFF" "$STAGE/payload/.background/bg.tiff"
if [[ -f "$VOL_ICON" ]]; then
  cp "$VOL_ICON" "$STAGE/payload/.VolumeIcon.icns"
fi

mkdir -p "$OUT_DIR"
rm -f "$DMG"
RW_DMG="$STAGE/rw.dmg"
MOUNT_DIR="$STAGE/mnt"
mkdir -p "$MOUNT_DIR"
# 保留 hdiutil 以兼容 GitHub Actions macos-15 runner（macOS 26/27 才提供 diskutil image）。
# 先建 HFS+ 读写镜像，无 Finder / 无 AppleScript 直接写入 .DS_Store 与视网膜背景，再压成 UDZO。
hdiutil create -volname OmniRec -fs HFS+ -srcfolder "$STAGE/payload" -ov -format UDRW "$RW_DMG" >/dev/null
hdiutil attach -readwrite -noverify -noautoopen -nobrowse -mountpoint "$MOUNT_DIR" "$RW_DMG" >/dev/null
if command -v SetFile >/dev/null 2>&1; then
  SetFile -a V "$MOUNT_DIR/.background" || true
  if [[ -f "$MOUNT_DIR/.VolumeIcon.icns" ]]; then
    SetFile -a V "$MOUNT_DIR/.VolumeIcon.icns" || true
    SetFile -a C "$MOUNT_DIR" || true
  fi
fi
python3 "$DS_GEN" \
  --volume "$MOUNT_DIR" \
  --name OmniRec \
  --bg-dir .background \
  --bg-file bg.tiff \
  --width 680 \
  --height 452 \
  --icon-size 120 \
  --app-x 180 \
  --app-y 206 \
  --apps-x 500 \
  --apps-y 206 >/dev/null
sync
detach_dmg "$MOUNT_DIR"
MOUNT_DIR=""
hdiutil convert "$RW_DMG" -format UDZO -imagekey zlib-level=9 -ov -o "$DMG" >/dev/null
if [[ "$PUBLIC" == true ]]; then
  codesign "${signing_args[@]}" "$DMG"
  notary_submit "$DMG" "${notary[@]}"
  xcrun stapler staple "$DMG"
  xcrun stapler validate "$DMG"
  spctl --assess --type open --context context:primary-signature "$DMG"
fi
hdiutil verify "$DMG" >/dev/null
echo "dmg: $DMG"
du -h "$DMG" | awk '{print "size:", $1}'
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
