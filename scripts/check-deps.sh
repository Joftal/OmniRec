#!/usr/bin/env bash
# 依赖升级后的固定检查。默认只跑本地可重复项；审计、过期检查与打包需显式开启。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

audit=0
outdated=0
release=0

usage() {
  cat <<'EOF'
用法: bash scripts/check-deps.sh [--audit] [--outdated] [--release]

  --audit     运行 pnpm audit 与 cargo audit（macOS/Windows 两个目标）
  --outdated  列出前端与 Rust 直接依赖的可用更新（cargo-upgrade 需已安装）
  --release   额外构建 macOS .app 与 DMG
  -h, --help  显示本帮助

默认检查：冻结安装、前端 i18n/docs/build、Rust fmt/clippy/test。
EOF
}

for arg in "$@"; do
  case "$arg" in
    --audit) audit=1 ;;
    --outdated) outdated=1 ;;
    --release) release=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "未知参数: $arg" >&2; usage >&2; exit 2 ;;
  esac
done

step() { printf '\n== %s ==\n' "$1"; }

step "工具链"
node --version
pnpm --version
rustc --version
cargo --version

step "冻结安装"
pnpm install --frozen-lockfile

step "前端检查与构建"
pnpm check:i18n
pnpm check:docs
pnpm check:design:strict
pnpm build
node --test scripts/ci/release-regression.test.mjs scripts/watch-layout.test.mjs scripts/ui-regression.test.mjs scripts/proxy-*.test.mjs

for manifest in src-tauri/Cargo.toml src-tauri/ipc-types/Cargo.toml src-tauri/installer-win/Cargo.toml; do
  step "Rust $manifest"
  cargo fmt --manifest-path "$manifest" --check
  cargo clippy --manifest-path "$manifest" --all-targets --locked -- -D warnings
  cargo test --manifest-path "$manifest" --locked
done

# ts-rs 单测会重写 bindings，去掉可能的行尾空格差异，避免留下脏工作区。
step "重新生成 TypeScript 绑定"
pnpm gen:bindings

if ((outdated)); then
  step "前端过期检查"
  pnpm outdated || true

  step "Rust 过期检查"
  if command -v cargo-upgrade >/dev/null 2>&1; then
    for dir in src-tauri src-tauri/ipc-types src-tauri/installer-win; do
      (cd "$dir" && cargo upgrade --dry-run --ignore-rust-version -vv)
    done
  else
    echo "未安装 cargo-upgrade；执行 cargo install cargo-upgrade 后再试" >&2
    exit 1
  fi
fi

if ((audit)); then
  step "npm 安全审计"
  pnpm audit

  step "Rust 安全审计（macOS / Windows）"
  for target in macos windows; do
    echo "-- target-os $target"
    for dir in src-tauri src-tauri/ipc-types src-tauri/installer-win; do
      (cd "$dir" && cargo audit --target-os "$target")
    done
  done
fi

if ((release)); then
  step "release 构建"
  pnpm tauri build --bundles app

  step "DMG"
  bash scripts/build-dmg.sh --no-build
fi

step "完成"
