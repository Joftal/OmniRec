<p align="center">
  <img src="assets/banner.jpeg" alt="OmniRec" width="100%" />
</p>

<p align="center">
  <img src="assets/icons/common/png/app-icon/omnirec-icon-512.png" alt="OmniRec" width="128" />
</p>

<h1 align="center">OmniRec</h1>

<p align="center">桌面端直播监控、观看与自动录制工具</p>

OmniRec 面向需要长期跟踪直播间的用户，提供跨平台房间监控、自动录制、弹幕记录、本地回放和录制文件管理。应用使用本地数据库保存房间、账号设置、任务和媒体索引，录像文件由用户自行管理。

> 当前版本处于开发预览阶段。功能和界面仍可能调整，请在使用前备份重要录像和应用数据。

## 功能

- 监控哔哩哔哩、斗鱼、虎牙、抖音和 SOOP 直播间
- 支持手动录制与开播自动录制
- 按目标画质和可用线路取流，支持断流恢复与分片录制
- 记录直播弹幕，支持回放、导出和字幕文件生成
- 四路分屏观看、本地回放和观看计时
- 管理录制文件、分片、合并成片和后台任务
- 支持平台账号登录、Cookie 维护和关注列表导入
- 支持按平台启用 HTTP/HTTPS 代理

## 平台支持

| 平台 | 房间监控 | 录制 | 弹幕 | 登录与关注 |
| --- | --- | --- | --- | --- |
| 哔哩哔哩 | 支持 | 支持 | 支持 | 支持 |
| 斗鱼 | 支持 | 支持 | 支持 | 支持 |
| 虎牙 | 支持 | 支持 | 支持 | 支持 |
| 抖音 | 支持 | 支持 | 支持 | 支持 |
| SOOP | 支持 | 支持 | 不支持 | 支持 |

SOOP 可添加公开直播链接或输入 `soop:频道ID`。导入关注时使用账号和密码登录，可选择在本机记住密码。观看和录制分别核验权限，SOOP 不提供弹幕采集、回放或字幕导出。

平台接口由第三方平台提供。平台的登录、限流、线路、画质和直播协议变化可能影响功能可用性。

## 系统要求

OmniRec 支持 macOS 13.3 或更高版本和 Windows 桌面环境。录制、回放等媒体功能需要 FFmpeg 和 ffprobe。将弹幕烧录到视频画面还需要 FFmpeg 提供 `ass` 滤镜（libass）和 `libx264` 编码器。单独导出 `.ass` 字幕文件无需 libass。

macOS 推荐安装 Homebrew 的完整版，与 CI 和发布构建使用同一套工具。

```bash
brew install ffmpeg-full
"$(brew --prefix ffmpeg-full)/bin/ffmpeg" -hide_banner -filters | grep -w ass
```

OmniRec 会自动查找 Homebrew 默认安装位置中的 `ffmpeg-full`。若未识别，可在「设置 → 存储」中指定 FFmpeg 路径。

- Apple 芯片的 Mac 通常使用 `/opt/homebrew/opt/ffmpeg-full/bin/ffmpeg`。
- Intel 芯片的 Mac 通常使用 `/usr/local/opt/ffmpeg-full/bin/ffmpeg`。
- Windows 用户可选择带上述功能的 `ffmpeg.exe`，并将 `ffprobe.exe` 放在同一目录。

## 开始开发

开发和构建需要以下工具。使用 Node.js 官方发行版在 macOS 上开发时，系统版本至少为 13.5。

- Node.js 26.15.1（与 `.node-version` 和 CI 一致）
- pnpm 12.23.0
- Rust 工具链和 Tauri 所需的系统编译工具（见 [Tauri 开发准备](https://v2.tauri.app/zh-cn/start/prerequisites/)）

```bash
pnpm install --frozen-lockfile
pnpm app:dev
```

常用命令如下。

```bash
pnpm dev              # 只启动前端开发服务器
pnpm build            # 类型检查并构建前端
pnpm app:build        # 构建桌面应用
pnpm check:i18n       # 检查中英文案键
pnpm check:design     # 检查界面设计约束
```

在 macOS 上可单独运行弹幕烧录测试，覆盖旋转、竖屏、分辨率和像素宽高比。

```bash
cargo test --manifest-path src-tauri/Cargo.toml --locked --lib post::tests::burn_ -- --ignored --test-threads=1
```

## 数据和隐私

OmniRec 在本地保存应用数据库、账号状态、任务记录、弹幕文件和录像索引。账号凭据和 Cookie 只应在用户明确授权的环境中使用。请勿把 Cookie、访问令牌、个人录像或数据库文件提交到版本库。

运行时数据、日志和录制文件不属于源码的一部分。提交代码前请检查 Git 工作区，确认没有意外加入数据库、媒体文件、凭据或调试日志。

## 桌面更新

在「设置 → 关于」检查版本。默认使用 GitHub，选择「自动切换」或「GH-Proxy」后，第三方 gh-proxy.com 可以收到公开版本和安装包请求。请先确认服务条款适用于你的分发场景。取消下载会保留可续传的部分，后台下载不会中断录制。安装前请保存设置，等待任务完成后再确认重启。未签名或无法核验的更新仅提供官方手动入口。

维护者在 GitHub 仓库变量 `OMNIREC_UPDATE_PUBLIC_KEY` 配置 Ed25519 的 32 字节原始公钥（标准 Base64），在受保护的发布环境中保管同一密钥对的 PKCS#8 PEM 私钥 `OMNIREC_UPDATE_PRIVATE_KEY`。从 main 正式发布时，工作流为完整安装包生成独立签名的 `update.json`，有效期 90 天。macOS 自动替换还要求同一团队的 Developer ID 签名和公证。请在首个公开版本编译前配置公钥，旧版客户端需要手动升级一次。

非发布预览构建可指定独立的 `test_update_key` 公钥。仅此类客户端识别 `OMNIREC_TEST_UPDATE_ORIGIN=http://127.0.0.1:端口`。下载 Actions 工件并核对摘要后，用本地测试密钥和 `VERSION` 运行 `node scripts/ci/sign-update.mjs <安装包目录> [说明文件]`。测试源在 `/github/` 和 `/proxy/` 下提供 `latest/download/update.json` 和 `download/v<版本>/<文件名>`，仅对本机开放。测试密钥不得用于正式发布。

## 目录结构

```text
OmniRec/
├── src/             React + Vite 前端
├── src-tauri/       Rust + Tauri 桌面端与本地服务
├── assets/          应用图标、品牌资源和内置资源
├── scripts/         构建、检查和开发辅助脚本
├── package.json     前端命令与依赖
└── src-tauri/       Rust 依赖和桌面端配置
```

## 贡献

提交代码前请先运行与改动相关的检查。涉及直播、录制、弹幕或代理的改动，应优先在隔离环境中使用真实公开直播数据验证，再使用构造数据覆盖真实环境无法安全触发的边界情况。测试产生的临时数据库、录像、日志和缓存不得提交。

提交 Issue 时请包含操作系统、应用版本、复现步骤和脱敏日志。请不要上传账号凭据、Cookie、访问令牌或未经授权的直播内容。

## 许可

本仓库当前未发布单独的开源许可证。使用、复制或再分发前，请先联系仓库维护者确认授权范围。
