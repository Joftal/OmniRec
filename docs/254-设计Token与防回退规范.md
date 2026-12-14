# 254 · 设计 Token 与防回退规范

本文件记录 OmniRec 前端设计 token 的唯一定义源、使用约定，以及 `pnpm check:design:strict` 的自动检查范围，供后续页面改动和视觉回归排查时对照。

---

## 1. Token 定义源与层次

设计 token 统一定义在 `src/styles/index.css`，通过两层协作：

1. **`@theme inline`**：向 Tailwind CSS v4 注册可生成工具类的语义 token（颜色、字号、圆角、阴影、字体、缓动）。
2. **`:root` / `[data-theme="dark"]`**：按浅色（默认）和深色（暖黑 + 琥珀）主题提供实际 CSS 变量值。
3. **`src/styles/arc-bridge.css`**：把 Arc 底层组件（`src/components/arc/**`）使用的 `--background` / `--surface` / `--accent` / `--shadow-resting` / `--shadow-floating` 桥接到 OmniRec 的 `--c-*` 与 `--shadow-*`。

> **重要**：Tailwind v4 只有写在 `@theme inline` 里的 `--shadow-*` 才会生成 `.shadow-*` 工具类。`--shadow-card` 与 `--shadow-pop` 通过 `--sh-card` / `--sh-pop` 中转，既生成真实 `.shadow-card` / `.shadow-pop` 工具类，又保留 `--shadow-card` / `--shadow-pop` CSS 变量供样式表和 `shadow-[var(--shadow-control)]` 这类变量引用使用，避免死类或循环变量。

---

## 2. Token 清单

### 2.1 字号（`--text-*`）

| Token / 工具类 | 尺寸 | 用途 |
|---|---|---|
| `text-micro` / `--text-micro` | `9.5px` | 极小标签、`.tag-badge`、紧凑徽章 |
| `text-meta` / `--text-meta` | `10.5px` | 辅助元信息、时间戳、技术标识、默认徽章 |
| `text-caption` / `--text-caption` | `11.5px` | 次级说明、表单提示、次级行文案 |
| `text-field` / `--text-field` | `12px` | 统一输入控件字号（所有 `<input>` / `<textarea>` 均通过 `fieldClass()` 复用） |
| `text-body` / `--text-body` | `12.5px` | 正文、列表主文案、按钮/导航正文 |
| `text-strong` / `--text-strong` | `13.5px` | 强调标题、卡片主标题、抽屉头部标题 |
| `text-heading` / `--text-heading` | `15px` | 区块标题、详情主标题 |
| `text-metric` / `--text-metric` | `18px` | 统计数值 |
| `text-display` / `--text-display` | `20px` | 页面主标题、`PageHeader` 标题、大号品牌字标 |

> `.app-wordmark`（顶栏 17px）属于品牌字标光学尺寸例外，在 `src/styles/index.css` 中以 `/* design-ignore */` 显式标注。

### 2.2 圆角（`--radius-*`）

| Token / 工具类 | 尺寸 | 用途 |
|---|---|---|
| `rounded-badge` / `--radius-badge` | `4px` | 徽章、标签、视频角标 |
| `rounded-ctl` / `--radius-ctl` | `6px` | 按钮、输入框、下拉项、图标按钮 |
| `rounded-card` / `--radius-card` | `8px` | 卡片、内嵌面板、分段控件滑块 |
| `rounded-panel` / `--radius-panel` | `10px` | 分组容器、设置面板、悬浮菜单 |
| `rounded-hero` / `--radius-hero` | `14px` | 关于页 Hero、空态主面板、二维码容器 |

### 2.3 阴影（`--shadow-*`）

| Token / 工具类 | 浅色 / 深色覆盖 | 用途 |
|---|---|---|
| `shadow-card` / `--shadow-card` | 浅色细描边+柔和投影；深色顶边内高光+深色落影 | 卡片、统计卡、设置模块 |
| `shadow-pop` / `--shadow-pop` | 浅/深色均独立覆盖 | 悬浮菜单、侧边抽屉（监控详情、任务详情、观看选房面板）、拖拽浮标、缩略图播放按钮 |
| `--shadow-panel-soft` | 浅/深色均独立覆盖 | 设置分组容器、观看页空态主面板 |
| `--shadow-control` | 浅/深色均独立覆盖 | `Segmented` 滑动滑块 |
| `--shadow-brand-glow` | 浅色蓝晕 / 深色琥珀晕 | 关于页应用图标光晕 |
| `--shadow-qr` | 浅/深色均独立覆盖 | 扫码登录二维码容器 |
| `--shadow-player-*` | 播放器独立深色区 | 视频控制条、音量浮层、弹幕设置面板与滑块 |
| `--shadow-embedded-panel` / `--shadow-embedded-tab` | 浅/深色均独立覆盖 | 设置页内嵌弹幕设置面板 |

### 2.4 颜色语义

- 常规界面只使用语义色：`canvas` / `surface` / `raised` / `line` / `line-strong` / `ink` / `ink-soft` / `muted` / `faint` / `accent` / `accent-ink` / `accent-soft` / `accent-line` / `accent-text` / `live` / `rec` / `warn` / `ok`。
- 播放器/剧院深色区域使用独立语义色：`player-bg` / `player-chrome` / `player-danger` / `player-warning` 与 `--c-player-panel`。

---

## 3. 交互与控件约定

- **输入框字号统一**：业务表单输入统一复用 `fieldClass(size)`（`src/components/ui/Controls.tsx`），保证全站输入控件字号一致为 `text-field`（12px）。
- **按钮加载态**：`Button` 在 `loading={true}` 时（无论是否提供 `loadingLabel`）自动设置 `disabled`、`aria-busy="true"`、`aria-disabled="true"` 并在点击时调用 `event.preventDefault()`，防止 `type="submit"` 按钮或异步操作在加载期间重复触发。
- **自定义全屏覆盖层焦点陷阱**：非 Radix Dialog 的覆盖层（如媒体库剧院）必须使用 `src/lib/focusTrap.ts` 的 `activateFocusTrap` 锁定背景 `#root` 为 `inert` 并循环 Tab 焦点，同时通过 `layerHandlesKey` 放行嵌套弹窗/菜单。

---

## 4. 自动防回退检查（`pnpm check:design:strict`）

`scripts/check-design-system.mjs` 在 CI（`.github/workflows/ci.yml`）与依赖检查脚本（`scripts/check-deps.sh`）中均以 `--strict` 模式运行，发现违例即失败退出：

1. **CSS 检查**（`src/features/**`、`src/components/ui/**`、`src/styles/index.css`）：
   - 禁止固定 `font-size: Npx|rem|em`（需使用 `var(--text-*)`）
   - 禁止非 `0` / `50%` / `999px` / `9999px` 的固定 `border-radius: Npx`（需使用 `var(--radius-*)`）
   - 业务 CSS 禁止字面 `box-shadow`（需使用 `var(--shadow-*)` 或 `none`）
2. **TSX 检查**（`src/features/**`、`src/components/ui/**`、`src/App.tsx`，跨平台统一按 POSIX 路径排除 `src/features/design/`）：
   - 禁止任意字号 `text-[11px]`
   - 禁止任意圆角 `rounded-[7px]`
   - 禁止任意阴影 `shadow-[0_...]`（允许 `shadow-[var(--shadow-token)]` 与图标文字 `drop-shadow-[...]`）
   - 禁止 Tailwind 默认或未定义阴影类 `shadow-sm/md/lg/xl/2xl/inner/resting`
   - 禁止内联字面 `boxShadow: "..."`（允许 `var(--shadow-*)`）
   - 禁止硬编码十六进制颜色工具类 `bg-[#fff]` / `text-[#...]` / `border-[#...]` 等
3. **刻意例外**：同行标注 `/* design-ignore */` 或 `// design-ignore` 并写明原因。
