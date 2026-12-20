#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/detach-dmg.sh

calls=0
succeed=3
hdiutil() {
  [[ "$1" == detach && "$2" == "/test volume" ]] || return 1
  calls=$((calls + 1))
  (( calls == succeed ))
}
sleep() { :; }
detach_dmg "/test volume"
[[ "$calls" == 3 ]]
calls=0
succeed=0
if detach_dmg "/test volume"; then exit 1; fi
[[ "$calls" == 4 ]]

# Record the gate's actual invocations without network, installs, or builds.
repo_name=${PWD##*/}
trace=$(mktemp)
pnpm_trace=$(mktemp)
trap 'rm -f "$trace" "$pnpm_trace"' EXIT
node() { :; }
rustc() { :; }
pnpm() { printf '%s\n' "$*" >> "$pnpm_trace"; }
cargo() { printf '%s|%s\n' "${PWD##*/}" "$*" >> "$trace"; }
cargo-upgrade() { :; }
(source scripts/check-deps.sh --audit --outdated >/dev/null)
for expected in "install --frozen-lockfile" "check:i18n" "check:docs" "check:design:strict" "build" "test" "gen:bindings" "outdated" "audit"; do
  grep -Fqx "$expected" "$pnpm_trace"
done
for dir in src-tauri src-tauri/ipc-types src-tauri/installer-win; do
  name=${dir##*/}
  grep -Fqx "$repo_name|fmt --manifest-path $dir/Cargo.toml --check" "$trace"
  grep -Fqx "$repo_name|clippy --manifest-path $dir/Cargo.toml --all-targets --locked -- -D warnings" "$trace"
  grep -Fqx "$repo_name|test --manifest-path $dir/Cargo.toml --locked" "$trace"
  for os in macos windows; do grep -Fqx "$name|audit --target-os $os" "$trace"; done
  grep -Fqx "$name|upgrade --dry-run --ignore-rust-version -vv" "$trace"
done

# macOS DMG background must contain both 1x (680x420 @ 72 DPI) and 2x Retina
# (1360x840 @ 144 DPI) directories in the same multi-resolution TIFF.
if [[ "$(uname -s)" == Darwin ]] && command -v tiffutil >/dev/null 2>&1; then
  tiff_info="$(tiffutil -info src-tauri/installer/macos/dmg-bg.tiff)"
  awk '
    function check_dir() {
      if (w == "680x420" && r == "72") one = 1
      if (w == "1360x840" && r == "144") two = 1
      if (!((w == "680x420" && r == "72") || (w == "1360x840" && r == "144"))) bad = 1
    }
    /^Directory at / {
      if (have) check_dir()
      have = 1; w = ""; r = ""; next
    }
    /Image Width: 680 Image Length: 420/ { w = "680x420" }
    /Image Width: 1360 Image Length: 840/ { w = "1360x840" }
    /Resolution: 72, 72/ { r = "72" }
    /Resolution: 144, 144/ { r = "144" }
    END {
      if (have) check_dir()
      exit !(one && two && !bad)
    }
  ' <<<"$tiff_info"
fi

# build-dmg.sh: notarization failures fetch and print Apple's detailed log.
grep -Fq -- '--output-format json' scripts/build-dmg.sh
grep -Fq 'proc.wait(timeout=15)' scripts/build-dmg.sh
source scripts/build-dmg.sh
notary_trace="$(mktemp)"
trap 'rm -f "$trace" "$pnpm_trace" "$notary_trace"' EXIT
xcrun() {
  printf '%s\n' "$*" >> "$notary_trace"
  if [[ "$1" == notarytool && "$2" == submit ]]; then
    if [[ "$*" == *"submit-fail"* ]]; then
      printf '{"id":"submit-fail-id","status":"Invalid"}\n'
      return 3
    elif [[ "$*" == *"invalid.zip"* ]]; then
      printf '{"id":"sub-42","status":"Invalid"}\n'
      return 0
    fi
    printf '{"id":"sub-42","status":"Accepted"}\n'
    return 0
  fi
  if [[ "$1" == notarytool && "$2" == log ]]; then
    printf 'Apple detailed rejection log for %s\n' "$3"
    return 0
  fi
  return 1
}
if output="$(notary_submit "invalid.zip" --keychain-profile prof --keychain kc 2>&1)"; then
  exit 1
fi
grep -Fq "Apple detailed rejection log for sub-42" <<<"$output"
grep -Fq "notarytool log sub-42 --keychain-profile prof --keychain kc" "$notary_trace"
grep -Fq '"status":"Invalid"' <<<"$output"
: > "$notary_trace"
if output="$(notary_submit "submit-fail.zip" --keychain-profile prof 2>&1)"; then
  exit 1
fi
grep -Fq "Apple detailed rejection log for submit-fail-id" <<<"$output"
grep -Fq "notarytool log submit-fail-id --keychain-profile prof" "$notary_trace"
: > "$notary_trace"
if output="$(notary_submit "accepted.zip" --keychain-profile prof 2>&1)"; then
  grep -Fq '"status":"Accepted"' <<<"$output"
else
  exit 1
fi
if grep -Fq "notarytool log" "$notary_trace"; then exit 1; fi

# store_notary_credentials PTY loop must enforce a bounded total timeout.
fakebin="$(mktemp -d)"
cat > "$fakebin/xcrun" <<'EOF'
#!/usr/bin/env bash
exec sleep 30
EOF
chmod +x "$fakebin/xcrun"
started_at="$(date +%s)"
if APPLE_ID=test APPLE_TEAM_ID=test APPLE_PASSWORD=test OMNIREC_NOTARY_PTY_TIMEOUT=0.3 \
  PATH="$fakebin:$PATH" store_notary_credentials test-profile test-keychain >/dev/null 2>&1; then
  rm -rf "$fakebin"
  exit 1
fi
elapsed=$(( $(date +%s) - started_at ))
rm -rf "$fakebin"
[[ "$elapsed" -lt 5 ]]
printf '%s\n' "DMG retry, TIFF retina, notary timeout and three-crate gate regression passed"
