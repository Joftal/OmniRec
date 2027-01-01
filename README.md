<p align="center">
  <img src="assets/banner.jpeg" alt="OmniRec" width="100%" />
</p>

<p align="center">
  <img src="assets/icons/common/png/app-icon/omnirec-icon-512.png" alt="OmniRec" width="128" />
</p>

<h1 align="center">OmniRec</h1>

<p align="center">桌面端直播监控、观看与自动录制工具</p>

<p align="center">
  <a href="https://joftal.github.io/OmniRec/site/">官网与交互演示</a> ·
  <a href="https://joftal.github.io/OmniRec/">更新日志</a>
</p>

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

监控列表和房间详情会按深浅主题显示统一的离线插画。直播封面与头像进入可视区域后才加载，动图头像只显示首个可见帧。应用会在本机缓存静态小头像约 24 小时，头像地址变化后重新加载。弹幕表情仍可播放动画。

使用 Fake-IP 时，若受信任的 HTTPS 图片域名或五个平台的 HTTPS 媒体域名只解析到 `198.18.0.0/15` 内的一个地址，且本机 TUN 隧道已接管该地址，OmniRec 会通过该隧道加载图片、播放或录制直播。若图片加载或取流失败，请检查代理软件的 TUN 模式，或在「设置 → 代理」中启用代理并勾选对应平台。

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

监控长时回归可以用虚拟时钟运行，无需修改系统时间或连接直播平台。前端按五个平台共 10,000 间房模拟 24 小时分散更新、72 小时集中更新，每小时隐藏 20 分钟。后端覆盖三天的监控排期、限流、恢复、滚动统计和头像缓存过期。桌面内存、绘制和系统休眠仍需实机验证。

```bash
node --expose-gc scripts/monitor-soak.mjs
cargo test --manifest-path src-tauri/Cargo.toml --locked --lib virtual_72h
```

在 macOS 上可单独运行弹幕烧录测试，覆盖旋转、竖屏、分辨率和像素宽高比。

```bash
cargo test --manifest-path src-tauri/Cargo.toml --locked --lib post::tests::burn_ -- --ignored --test-threads=1
```

## 数据和隐私

OmniRec 在本地保存应用数据库、账号状态、任务记录、弹幕文件和录像索引。账号凭据和 Cookie 只应在用户明确授权的环境中使用。请勿把 Cookie、访问令牌、个人录像或数据库文件提交到版本库。

运行时数据、日志和录制文件不属于源码的一部分。提交代码前请检查 Git 工作区，确认没有意外加入数据库、媒体文件、凭据或调试日志。

## 桌面更新

在「设置 → 关于」检查版本。默认每次启动后约 9 秒自动检查一次更新，持续运行时每 24 小时检查一次。关闭自动检查后，重启只读取本地下载进度，仍可手动检查。

默认使用 GitHub，选择「自动切换」或「GH-Proxy」后，第三方 gh-proxy.com 可以收到公开版本和安装包请求。请先确认服务条款适合你的场景。暂停会保留进度，丢弃下载会删除本次更新缓存。跳过版本或稍后提醒不会改变实际版本信息。录制期间允许后台下载，保存设置、等待任务结束后再确认重启。无法验证清单时可前往官方发布页手动安装。

选择「稍后安装」仍可检查更新。发现更高版本时，可选择安装已下载的版本，或下载新版替换旧包。断点不被服务器接受时会尝试完整下载。自动检查遇到断网或请求失败约 15 分钟后重试，清单不可用或仅能使用缓存时约 30 分钟后重试。手动检查不受此间隔限制。升级时，新版会在必要的任务恢复初始化和账号加载完成后才确认启动。

首次使用或从 0.1.0 升级，先自行安装应用。macOS 将应用拖入有写权限的应用程序目录，Windows 使用登记的安装目录。旧 Windows 便携用户先退出旧版，保留完整 data 文件夹，使用绝对路径设置 OMNIREC_DATA_DIR 指向原目录，后续启动沿用同一路径。不能确认归属时请保留原安装和档案，使用独立安装目录。不要单独替换数据库或密钥。

更新助手在旧进程退出后创建本地恢复点，保存数据库、配套密钥和仍存在的 SQLite 辅助文件。只自动轮换已确认且由应用管理的恢复点，保留最近两份。未确认事务、个人备份和录像不自动清除。出现中断先从原安装位置重启。若提示档案不完整，请保留原目录与恢复点，核对存储卷、原安装位置及环境变量，必要时使用同版或更新的官方完整包修复。默认卸载保留用户档案，明确选择清除配置时会包含可确认归属的更新恢复点。

更新清单的签名独立于操作系统开发者证书。程序默认无需 Apple Developer ID 或 Authenticode，系统仍可能显示安装或启动确认。GitHub 仓库变量 `OMNIREC_UPDATE_PUBLIC_KEY` 保存 Ed25519 的 32 字节原始公钥（标准 Base64）。仅允许 main 分支使用的 `update-signing` 环境保管 PKCS#8 PEM 私钥 `OMNIREC_UPDATE_PRIVATE_KEY`。正式发布生成有效期 90 天的 `update.json`。每月工作流验证当前稳定版原始清单，仅刷新有效期并写入独立的 `update-feed` 分支。原始 Release 及安装包保持不变。密钥变更需提前规划旧客户端兼容性。

非发布预览构建可指定独立的 `test_update_key` 公钥。仅此类客户端识别 `OMNIREC_TEST_UPDATE_ORIGIN=http://127.0.0.1:端口`。下载 Actions 工件并核对摘要后，用本地测试密钥和 `VERSION` 运行 `node scripts/ci/sign-update.mjs <安装包目录> [说明文件]`。测试源在 `/github/` 和 `/proxy/` 下提供 `latest/download/update.json` 和 `download/v<版本>/<文件名>`，仅对本机开放。测试密钥不得用于正式发布。

## 目录结构

```text
OmniRec/
├── src/             React + Vite 前端
├── src-tauri/       Rust + Tauri 桌面端与本地服务
├── assets/          应用图标、品牌资源和内置资源
├── website/         官网与交互演示
├── scripts/         构建、检查和开发辅助脚本
├── package.json     前端命令与依赖
└── src-tauri/       Rust 依赖和桌面端配置
```

## 贡献

提交代码前请先运行与改动相关的检查。涉及直播、录制、弹幕或代理的改动，应优先在隔离环境中使用真实公开直播数据验证，再使用构造数据覆盖真实环境无法安全触发的边界情况。测试产生的临时数据库、录像、日志和缓存不得提交。

提交 Issue 时请包含操作系统、应用版本、复现步骤和脱敏日志。请不要上传账号凭据、Cookie、访问令牌或未经授权的直播内容。

## 许可

本仓库当前未发布单独的开源许可证。使用、复制或再分发前，请先联系仓库维护者确认授权范围。
