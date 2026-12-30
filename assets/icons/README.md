# OmniRec Icon & Tray Asset Pack

基于「新瑞士极简扁平风」定稿规范生成的跨平台桌面图标与五态托盘图标素材包。所有 SVG 均采用纯解析 `<path>` 绘制（无 `<mask>` 依赖），可直接兼容 Electron、Tauri、Qt、Swift/AppKit、WinUI 及 Figma/Illustrator。

## 色彩规范
- 暖瓷白基底：`#F8F9F4`（描边 `#E5E6E0`）
- 曜石黑主色（浅色背景）：`#1E1E1E`
- 浅墨主色（深色背景）：`#F5F5F2`
- 朱红（录制中 / 异常）：`#FE3D30`
- 翡翠绿（监控中）：`#10B981`
- 琥珀黄（已暂停）：`#F59E0B`

## 目录结构

### `common/` — 跨平台通用素材
- `svg/omnirec-app-icon.svg`：1024×1024 桌面主图标纯矢量源文件
- `svg/omnirec-mark.svg`：透明底纯图形标记（适用于启动页、关于窗口、网页 Favicon）
- `svg/tray-*.svg`：24×24 五态托盘矢量（主笔触使用 `currentColor`，自动随主题变色）
- `svg/monochrome/tray-*-mono.svg`：纯单色五态托盘矢量
- `png/app-icon/`：主图标多分辨率 PNG（16～1024px）
- `png/mark/`：透明底纯图形 PNG（64～512px）
- `png/tray/{light,dark}/`：浅色/深色背景托盘 PNG（16 / 20 / 22 / 24 / 32 / 44 / 48 / 64px）

### `macos/` — macOS 专用素材
- `app-icon/OmniRec.icns`：遵循 Apple Big Sur+ 视觉留白网格（824/1024）的原生 `.icns`
- `app-icon/OmniRec.iconset/`：完整 10 尺寸标准 `.iconset` 目录（可执行 `iconutil -c icns OmniRec.iconset` 重新打包）
- `tray/template/`：遵循 macOS `Template` 命名规范的单色菜单栏图标（`22px @1x`、`44px @2x`、`66px @3x`），系统自动适配浅色/深色菜单栏
- `tray/color/{light,dark}/`：彩色状态点版本（`22px @1x`、`44px @2x`）

### `windows/` — Windows 专用素材
- `app-icon/OmniRec.ico`：针对 Windows 任务栏优化的满幅比例（960/1024）多分辨率 `.ico`（内含 16 / 24 / 32 / 48 / 64 / 128 / 256px）
- `app-icon/png/`：对应 Windows 比例的多分辨率 PNG（16～512px）
- `tray/ico/{light,dark}/`：五态多分辨率 `.ico`（内含 16 / 20 / 24 / 32 / 48px，覆盖 100%～300% DPI）
- `tray/png/{light,dark}/`：对应多 DPI PNG

## 托盘五态语义
| 状态 | 文件名 | 视觉特征 |
| --- | --- | --- |
| 空闲 | `tray-idle` | 播放三角 + 右上角空心圆环 |
| 监控中 | `tray-monitoring` | 播放三角 + 右上角翡翠绿实心点 |
| 录制中 | `tray-recording` | 朱红实心核 + 右上角朱红实心点 |
| 暂停 | `tray-paused` | 双竖杠暂停符 + 右上角琥珀黄实心点 |
| 异常 | `tray-error` | 朱红感叹号 + 右上角朱红实心点 |
