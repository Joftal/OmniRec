# 分平台 HTTPS 代理架构设计文档

> **状态**：设计稿 v8（已按第七轮审查补充，待确认） · **适用基线**：`8432c74` · **配套开发方案**：[262-分平台HTTPS代理功能开发实施方案](262-分平台HTTPS代理功能开发实施方案.md)

---

## 1. 背景、目标与已确认的产品口径

### 1.1 背景与目标

OmniRec 当前支持 B 站、抖音、斗鱼、虎牙四个国内平台，后续将扩展海外直播平台（如 Twitch、YouTube、Kick、TikTok、SOOP）。不同地区平台对网络环境的要求差异明显：

- 国内平台误走海外代理，常见降画质、限流、高延迟、拉流失败，甚至触发账号异地风控；
- 海外平台在没有系统级 VPN 的情况下，必须经代理才能完成链接解析、登录、监控、观看、录制、弹幕与图片加载。

本设计在「设置」中新增 **「网络与代理」**，实现**按直播平台精确分流**：勾选的平台全链路走代理，未勾选的平台严格直连；同时建立统一网络底座，后续新增平台只需登记元数据并按约定调用网络接口，即可自动获得完整代理能力。

### 1.2 已确认的产品口径

| 决策项 | 最终口径 | 工程含义 |
| --- | --- | --- |
| **协议与认证范围** | 支持 `https://host:port`（远端 TLS 代理）与 `http://host:port`（Clash / Mihomo / v2rayN / Surge 等本地工具的 HTTP 代理端口）；**只支持 HTTP Basic 认证** | 底层统一为 `HTTP CONNECT` 隧道；不支持 SOCKS5、Shadowsocks、PAC、Digest/NTLM/Negotiate、系统代理导入，也不支持按平台绑定不同代理服务器 |
| **总开关与优先级** | 总开关关闭：应用内自建通道（平台 API/认证/弹幕/录制/观看/更新器）全部严格直连；**WebView 图片维持原地址、保持现状（可能跟随操作系统系统代理，不属于应用可绕过的范围）**；总开关开启：平台路由只看 `proxyPlatforms`，图片统一走本地通道并按平台路由，更新器只看 `proxyUpdater` | 平台列表为空时允许保存：所有平台直连，图片仍经本地 `/p` 直接回源，更新器仍按独立开关生效，不启动健康探测；详见 §6.1 优先级矩阵与 §3.3 能力边界；总开关关闭不承诺 WebView 图片绕过系统/全局代理 |
| **环境变量代理** | **应用永远忽略进程代理环境变量**，即使代理功能关闭也不使用 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | 直连客户端全部 `.no_proxy()`；子进程统一清空 8 个代理相关环境变量；升级说明需提示原本依赖终端环境变量代理的用户到设置中配置 |
| **未勾选平台行为** | **严格强制直连** | 应用内所有出网通道显式忽略环境变量代理；开启代理功能后图片也经本地通道直连（见 §5.5）；TUN / 全局 VPN 属于系统路由层，应用无法绕过（见 §3.3） |
| **凭据与地址绑定** | 代理用户名/密码按 **origin 分条保存**（有界 map，如最多 8 个 origin）；当前地址只使用同 origin 凭据；修改 origin 后旧凭据对新地址立即失效（提示重新输入），但保留在原 origin 下；恢复旧 origin 后重新生效 | 避免把旧代理密码发送给新主机；URL 保存撤销不丢凭据（包括地址栏内嵌新凭据后再撤销：本次保存同时保护新旧 origin 条目不被 LRU 淘汰）；「清除凭据」清空全部代理凭据（立即生效、不可撤销），UI 明确提示；仅修改平台勾选/更新开关不清凭据 |
| **代理故障策略** | **Fail-Closed + 自动恢复 + 配置错误等待用户修复** | 已勾选平台绝不改走直连（包括数据库代理地址损坏时进入配置错误）；连接故障与代理策略/节点拒绝（CONNECT 4xx）按 15/30/60 秒探测自动恢复；**CONNECT 5xx/畸形/EOF/超时不再一律按普通网络错误，而是经过平台控制面验证区分端点级与目标级**：端点级（平台 `probe_url` 同一代理也无法建隧道）归 `proxy_tunnel_failed`，进入可重试 `down` 与录制等待；仅失败目标自身不可达时按普通网络错误；407/TLS 证书等配置错误只通知一次并停止周期探测，等用户修改设置/凭据或手动重新检测；手动重检失败不重复通知；同一端点故障恢复后重新武装通知需要稳定健康窗口（滞回），避免部分域名阻断导致反复通知；`ReportHealth` 路径的成功 HTTP 响应会清除同平台/同失败域的代理健康故障（Silent 图片/更新器/测试不改变健康） |
| **通知口径** | **全局合并通知，恢复不另发通知** | 同一代理故障周期内，多个平台/房间/探测失败最多发 1 条全局「代理不可用」通知；恢复时只更新界面健康徽章/事件，不另发通知；不按平台或房间刷屏 |
| **会话恢复策略** | 监控与录制自动恢复；观看与弹幕默认自动重试，达上限后显示明确错误和手动重试入口；配置错误立即停止自动重试 | 录制在可重试代理故障期间无限等待（不 finalize、不消耗续录预算），恢复后同一会话续录；观看/弹幕对可重试连接故障自动重试，对 407/TLS 等配置错误立即显示明确错误和重试入口；详见 §7.4 |
| **附加范围** | 纳入 **WebView 图片代理通道** 与 **应用更新独立开关** | 开启代理功能时所有平台图片经本地回环通道加载，按平台路由；检查更新是否走代理由独立开关决定，与平台勾选列表无关（前提总开关开启） |
| **图片路由范围** | **开启代理功能后，所有平台图片统一走本地图片通道** | 已勾选平台在通道内走代理，未勾选平台在通道内直连；代理功能关闭时保持现状，由 WebView 直接加载 |

### 1.3 非目标

- **只支持 HTTP/HTTPS 代理与 HTTP Basic 认证**；不支持 SOCKS5 / Shadowsocks 原生协议、PAC 脚本、系统代理自动导入/探测、Digest / NTLM / Negotiate 认证、按平台绑定不同代理服务器（架构保留 `ProxyEndpoint` 枚举与按平台解析函数，后续扩展不改调用方）；
- 不支持自签证书的 `https://` 代理，也不提供「忽略证书错误」开关（避免中间人风险）；
- 不代理本机回环流量（`127.0.0.1` / `localhost` / `::1`）；
- 不代理用户在外部浏览器中打开的链接（如更新安装包下载页）；
- 不提供代理规则/分流规则编辑、节点订阅、延迟测速、代理工具自动切换等客户端能力。

---

## 2. 协议模型与核心机制

### 2.1 两种代理形态的统一

| 代理类型 | 客户端到代理 | `reqwest` | 弹幕 WebSocket | FFmpeg 拉流 |
| --- | --- | --- | --- | --- |
| `http://127.0.0.1:7890`（无密码） | 明文 TCP | `Proxy::all` | TCP + `CONNECT` + 目标 TLS | **经本地中转 `LocalConnectBridge`**（统一错误快照/407 握手/连接 close/IPv6 兼容） |
| `http://user:pass@host:port`（有密码） | 明文 TCP + `Proxy-Authorization` | `Proxy::all` + `basic_auth` | TCP + `CONNECT`（带鉴权头）+ 目标 TLS | **经本地中转 `LocalConnectBridge`**（密码不进命令行） |
| `https://[user:pass@]host:port` | 外层 `rustls` TLS | `Proxy::all` 原生支持（reqwest 0.13.5 已内置 TLS 代理） | TCP + 外层 `rustls` + `CONNECT` + 内层目标 TLS | **经本地中转 `LocalConnectBridge`**（FFmpeg 只接受 `http://` 代理） |

> 所有走代理的录制/观看会话统一经本地中转；只有未走代理（直连）的 FFmpeg 不注入任何代理参数。这样录制/观看可以从 `guard.last_error()` 得到结构化上游错误，不依赖 FFmpeg 退出码或 stderr 猜测，也避免无密码 HTTP 代理直连路径无法区分代理故障与目标故障。

### 2.2 远程 DNS 解析

- `reqwest` 与自研 WebSocket 隧道均发送**目标域名**（`CONNECT example.com:443`），不在本地预解析；
- 本地中转收到 FFmpeg 的请求后原样把域名交给上游代理，由上游解析；
- 支持 IPv6 代理地址（如 `http://[::1]:7890`），authority 按 RFC 3986 保留方括号；WebSocket 外层 TLS 的 SNI 必须去掉方括号使用 IP/主机名。

### 2.3 FFmpeg 代理行为约束

以下为 FFmpeg 网络层（`http` / `tls` / `hls` 协议实现）的已知行为，**须以真实 FFmpeg 集成测试确认**（见 262 §4.1）：

1. FFmpeg 在 Unix 上只读取小写环境变量 `http_proxy` 与 `no_proxy`，不读取 `HTTP_PROXY`；**Windows 环境变量名大小写不敏感，大写变量可能被 `getenv("http_proxy")` 读到**，测试断言必须按平台区分。生产环境同时设置大小写变量并传 `-http_proxy`；
2. `-http_proxy` 只接受 `http://` 代理，不支持 `https://` 代理，因此远端 TLS 代理必须经本地中转；
3. 访问 `https://` 目标时，FFmpeg 通过 `CONNECT` 建隧道；访问 `http://` 目标时，发送绝对地址形式的 `GET http://host/path`；
4. HLS 解复用器会把 `http_proxy` 选项传给后续分片请求；设置环境变量只作兜底；
5. FFmpeg 首次请求**不会主动携带**代理凭据，只有收到 `407` 且响应头含 `Proxy-Authenticate: Basic realm="..."` 后才会带凭据重连；
6. HLS 默认启用持久连接，同一 TCP 连接上会连续发送多个 `http://` 请求；
7. FFmpeg 的 stderr 缺少结构化的代理错误码，无法仅凭退出码区分上游 407/TLS/目标失败，因此走中转的会话必须通过中转记录的上游错误快照把错误反馈给 Rust（见 §7.1）。

### 2.4 本地中转 `LocalConnectBridge`

当代理为 `https://`、配置了用户名密码，或 FFmpeg 无法直接表示该代理地址（如 IPv6 字面量）时，Rust 侧按需启动一个极简本地 HTTP 代理，仅供 FFmpeg 使用。

1. **实例粒度与访问控制**：
   - 按「代理 origin + 凭据指纹」缓存一个中转实例，同一路由下的所有录制/观看会话共享；修改代理配置后创建新实例，旧实例由旧会话的 guard 持有直到最后一个释放；
   - 只绑定 `127.0.0.1:0`（随机端口）；
   - 每个中转实例生成 32 字节随机令牌；每个录制/观看 guard 再生成独立随机会话 nonce，本地 Basic 用户名为 `omnirec-<nonce>`、密码为 `<hex>`，桥常量时间校验密码与用户名格式，并按 nonce 分开记录最近上游错误，避免多会话互相覆盖或读到陈旧错误；
   - 未携带或携带错误凭据时，返回 `407 Proxy Authentication Required` 并附 `Proxy-Authenticate: Basic realm="omnirec"`，然后关闭连接（满足 §2.3 第 5 条的握手流程）；
   - 真实上游密码只保存在 Rust 内存中；本地令牌/会话 nonce 在日志、`ffmpeg.log`、任务中心中统一脱敏。
   - **威胁模型说明**：本地令牌会出现在 FFmpeg 的命令行参数与环境变量中，本机同用户进程/崩溃转储可能看到；本设计保证的是上游真实密码不进入正文/日志/命令行，并拒绝回环、链路本地、未指定/组播地址、常见私有网段及非规范本机字面量（如 `localhost.`、IPv4-mapped IPv6、十进制/缩写 IP）。但这不是目标白名单：同用户进程拿到令牌后仍可经用户代理访问任意公网 host:port（消耗额度/复用出口），属于已接受的残余风险；如需更强隔离，应把 guard/bridge 令牌绑定到本会话允许的目标 authority 集合，并在文档/UI 中不得宣称令牌已被限制为仅可访问平台域名。
2. **请求处理**：
   - `CONNECT host:port`：校验目标（拒绝回环、链路本地、未指定/组播地址、网络地址及常见私有网段字面量与 `localhost`/`localhost.` 等变体）后连接上游代理（必要时先完成外层 TLS，SNI 用代理主机名，IPv6 去括号），转发 `CONNECT` 并附真实上游凭据；上游返回 `200` 后回复本地 `200 Connection Established`，然后双向转发；
   - 上游 `CONNECT` 返回 `407` 时记录 `proxy_auth_failed` 并向 FFmpeg 返回本地 `502`（不返回会让 FFmpeg 反复携带本地令牌重试的 407）；4xx（非 407）记录 `proxy_rejected`；5xx/畸形响应/EOF/响应读取超时记录 `proxy_tunnel_failed`（**是否端点级故障由统一映射层的平台控制面验证决定**，见 §7.1），均返回本地 `502`；
   - 读取上游响应头必须使用**不吞掉后续隧道字节**的读法（逐字节/保留缓冲区），上限 16 KiB；上游连接、TLS 握手与 CONNECT 响应均有明确超时（10 秒）；
   - **HTTP 目标默认也先走 CONNECT**：对绝对地址形式 `GET http://host/...`，本地桥先向上游代理发送 `CONNECT host:port`；上游返回 `200` 后，在隧道内发送 origin-form 请求（`GET /path HTTP/1.1` + `Host`）。这样上游控制面状态（407/4xx/5xx）与目标源站 HTTP 状态天然分离，CONNECT 200 后的任意 HTTP 响应都只属于目标。只有上游对 CONNECT 明确返回 `405`/`501`（不支持该目标/端口的 CONNECT）时，才回退为单请求绝对地址转发：每连接只处理一个请求，只允许 GET/HEAD/OPTIONS，拒绝请求体/chunked，剥离本地 `Proxy-Authorization` 等 Proxy-* 头、注入真实上游凭据并校验目标，强制请求/响应 `Connection: close`，流式转发并保留 body framing；
   - **绝对地址回退分支的代理错误边界**：上游 `407` 必须拦截为 `proxy_auth_failed` 并返回本地 `502`（绝不把上游 407 透传给 FFmpeg）；其余 4xx/5xx 与源站响应不可区分，只作为目标 HTTP 响应透传，**不得**记为 `proxy_rejected`/`proxy_tunnel_failed`，也不得作为代理健康恢复或清除旧错误快照的依据；仅收到 2xx/3xx 时可视为目标可达并按并发序号清理旧错误。代理是否可用由 CONNECT 分支与健康探测负责；
   - 请求头读取限时 5 秒、上限 16 KiB；并发上限为全局单实例 256、单会话 32（常量可调）；超出直接关闭本地连接并记录诊断日志，**不写入上游错误快照、不触发健康中心故障**（避免高并发录制/HLS 分片被误判成代理不可用）；
   - 任何上游失败（TCP/外层 TLS/CONNECT/绝对地址回退中的 407 与传输失败）都写入对应会话 nonce 的「最近上游错误」快照（`ProxyErrorKind` + 单调序号/时间），guard 只读取本次启动后产生的错误；**并发连接安全清理规则**：每次上游尝试启动时记录起始序号，明确成功（CONNECT 200，或 CONNECT 隧道内收到目标 HTTP 响应，或回退分支收到 2xx/3xx/传输成功的非歧义响应）时只清除序号早于本次尝试启动的旧错误，若期间已有更新的失败则保留；避免 HLS 多连接中一个较早开始的成功请求把另一连接的较新失败清掉，也避免一次恢复后很久的无关退出被旧错误误判；guard 释放或会话结束后清理该 nonce 记录（保底 TTL 清理）。
3. **生命周期与关闭**：
   - 每个录制或观看会话启动时持有 `FfmpegProxyGuard`（内含 `Arc<LocalConnectBridge>` 与独立会话 nonce）；guard 暴露 `last_error()`（只返回本 nonce 在本次会话期间记录的上游错误）；
   - 修改代理设置后，新会话使用新中转；旧中转在最后一个使用它的会话结束时自动释放，**改代理不会中断正在进行的录制**；
   - 退出顺序：应用退出时先停止全部录制和观看会话（FFmpeg 正常收尾），再调用 `shutdown_all_bridges()`；关闭时停止 accept 循环、通知并中止所有在途连接任务，避免后台任务持有强引用导致监听无法释放；
   - 内部用 `Weak` 引用或显式关闭句柄避免 accept task 与桥结构互相持有形成引用环。

---

## 3. 全仓出网链路盘点

### 3.1 纳入分平台路由的 8 层链路

| 层级 | 业务场景 | 涉及源码 | 接入方式 |
| --- | --- | --- | --- |
| **L1 链接解析** | 短链跳转（`b23.tv`、`v.douyin.com`）、房间号规范化 | [platform/mod.rs](../src-tauri/src/platform/mod.rs)、[bilibili.rs](../src-tauri/src/platform/bilibili.rs)、[douyin.rs](../src-tauri/src/platform/douyin.rs)、[commands.rs](../src-tauri/src/commands.rs)（`room_add`） | 先按域名在本地识别平台，再用该平台的客户端发请求；短链展开函数改为 `Result<Option<String>, PlatformError>`，代理错误必须透传到 `room_add`，不得用 `.ok()?` 退化为“输入不支持” |
| **L2 账号认证** | 扫码、Cookie 复验、续期 | [account.rs](../src-tauri/src/account.rs)、[douyu_auth.rs](../src-tauri/src/douyu_auth.rs)、[huya_auth.rs](../src-tauri/src/huya_auth.rs)、[douyin_auth.rs](../src-tauri/src/douyin_auth.rs) | 移除各模块自建客户端，改用按平台和画像取客户端（保留原超时与跳转策略） |
| **L3 关注与批量监控** | 导入关注、批量在播、虎牙排重播 | [monitor.rs](../src-tauri/src/monitor.rs)、[douyin_follow.rs](../src-tauri/src/platform/douyin_follow.rs)、[douyu_follow.rs](../src-tauri/src/platform/douyu_follow.rs)、[huya_follow.rs](../src-tauri/src/platform/huya_follow.rs) | 全部改为**显式平台路由**（§5.1） |
| **L4 房间信息与取流** | 房间详情、线路、清晰度、流地址 | [broker.rs](../src-tauri/src/broker.rs)、[platform/douyu.rs](../src-tauri/src/platform/douyu.rs)、[platform/huya.rs](../src-tauri/src/platform/huya.rs) | 适配器内显式路由；切换代理时按平台清缓存 |
| **L5 录制拉流** | 开录、续录、画质升档 | [recorder.rs](../src-tauri/src/recorder.rs) | 先异步取得代理参数，再交给同步命令构造函数（§5.3） |
| **L6 观看拉流** | 多屏观看起播、重连、切线路 | [view.rs](../src-tauri/src/view.rs) | 在加锁启动 FFmpeg 之前取得代理参数 |
| **L7 实时弹幕** | 四平台弹幕建连与前置接口 | [danmaku.rs](../src-tauri/src/danmaku.rs)、[douyin_ws.rs](../src-tauri/src/douyin_ws.rs) | 统一 `proxy::ws_connect`，直连与代理共用同一连接类型（§5.4） |
| **L8 图片资源** | 动图表情帧、封面、头像、静态表情 | [emote_frames.rs](../src-tauri/src/emote_frames.rs)、[stream/server.rs](../src-tauri/src/stream/server.rs) 及前端图片入口（§5.5 列出的 8 个文件） | 动图表情固定走 B 站路由；开启代理功能后前端图片统一走本地图片通道（§5.5） |

此外，[updater.rs](../src-tauri/src/updater.rs) 的更新检查由 `network.proxy_updater` 独立控制，不按平台路由；安装包下载仍交给外部浏览器。

### 3.2 必须排除代理的流量

| 类别 | 具体范围 | 隔离方式 |
| --- | --- | --- |
| **未勾选的平台 / 总开关关闭** | 未出现在 `network.proxy_platforms` 中的平台（总开关关闭时即全部平台） | 直连客户端 `.no_proxy()`（**无条件，即使总开关关闭**）；FFmpeg 子进程清空代理环境变量；WebSocket 直接建 TCP 连接 |
| **本地回环服务** | [stream/server.rs](../src-tauri/src/stream/server.rs)、hls.js 拉本地分片、Tauri IPC、媒体库本地缩略图 URL | 代理环境变量固定带 `no_proxy=127.0.0.1,localhost,::1`；前端不改写回环地址；中转拒绝回环目标 |
| **所有子进程的默认环境** | 共用启动函数 [process.rs](../src-tauri/src/process.rs) 拉起的全部进程：录制合并 [segment.rs](../src-tauri/src/segment.rs)、演示流 [stream/demo.rs](../src-tauri/src/stream/demo.rs)、残留进程处理 [orphan.rs](../src-tauri/src/orphan.rs)、本地回放、后处理、缩略图、ffprobe 探测、设置页 FFmpeg 检测 | **在 `process::background` 内统一清除 8 个代理环境变量**（`http_proxy` / `https_proxy` / `all_proxy` / `no_proxy` 及大写）；只有走代理的录制和观看在此基础上重新注入 |
| **应用更新检查** | [updater.rs](../src-tauri/src/updater.rs) | 由 `network.proxy_updater` 独立控制，默认直连；无论开关如何都显式忽略进程环境变量代理 |

### 3.3 「强制直连」的能力边界（需在界面说明）

| 场景 | 应用能否保证直连 | 说明 |
| --- | --- | --- |
| 进程环境变量 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | 能 | 客户端 `.no_proxy()`，子进程清空环境变量；**无论代理总开关是否开启都生效** |
| 操作系统「系统代理」设置 | 能（应用内通道） | 当前 reqwest 未启用读取操作系统系统代理的功能（`system-proxy` feature 关闭），FFmpeg 也不读取系统代理；WebView 图片在开启代理功能后改走本地通道 |
| 代理功能**关闭**时的 WebView 图片 | 不处理 | 维持现状，由 WebView 跟随系统设置 |
| TUN 模式 / 全局 VPN / 透明代理 | **不能** | 属于系统路由层，任何应用都无法绕过；界面提示用户改用代理工具的「规则模式」 |
| 外部浏览器打开的链接 | 不处理 | 由系统浏览器自行决定 |

> [!NOTE]
> `reqwest 0.13.5` 的 `default-features = false` 只关闭了操作系统系统代理读取；其 `Matcher::from_system()` 仍会读取进程代理环境变量。因此直连客户端必须依赖 `.no_proxy()` 显式屏蔽，不能因为未启用 `system-proxy` 就假定 reqwest 不读环境变量。所有直连画像（认证、更新器、emote、图片通道）都必须走同一套 `.no_proxy()` 构造逻辑。

---

## 4. 面向未来新增平台的扩展底座

在 `platform` 模块内新增 `registry.rs`，作为平台元数据的单一来源：

```rust
pub enum PlatformRegion {
    Domestic,
    Global,
}

pub struct PlatformMeta {
    pub id: &'static str,
    pub name_zh: &'static str,
    pub name_en: &'static str,
    pub region: PlatformRegion,
    pub proxy_recommended: bool,
    /// 「测试连接」与代理健康探测使用的轻量地址
    pub probe_url: &'static str,
    /// 平台接口域名后缀；只用于诊断和调试断言，不参与路由决策
    pub api_domains: &'static [&'static str],
    /// 图片通道白名单（`*.` 前缀表示子域名，按点分边界匹配）
    pub image_cdn_hosts: &'static [&'static str],
    /// 图片通道回源时附带的 Referer；None 表示不带（须按真实 CDN 验证后填写）
    pub image_referer: Option<&'static str>,
}
```

### 4.1 现行四平台默认元数据

| `id` | 区域 | 探测地址 | `api_domains` | `image_cdn_hosts` |
| --- | --- | --- | --- | --- |
| `bilibili` | `Domestic` | `https://api.live.bilibili.com/room/v1/Room/get_info?room_id=1` | `bilibili.com`, `b23.tv`, `biliapi.net` | `hdslb.com`, `*.hdslb.com`, `*.bilibili.com` |
| `douyin` | `Domestic` | `https://live.douyin.com/favicon.ico` | `douyin.com`, `amemv.com`, `iesdouyin.com`, `snssdk.com`, `bytedance.com` | `*.douyinpic.com`, `*.byteimg.com`, `*.snssdk.com`, `*.ibytedtos.com` |
| `douyu` | `Domestic` | `https://www.douyu.com/favicon.ico` | `douyu.com`, `douyucdn.cn` | `*.douyucdn.cn`, `*.douyucdn2.cn`, `*.douyu.com` |
| `huya` | `Domestic` | `https://www.huya.com/favicon.ico` | `huya.com` | `*.msstatic.com`, `*.huya.com`, `*.huyaimg.com` |

四平台的 `proxy_recommended` 均为 `false`，`image_referer` 初始均为 `None`；只有在真实头像、封面、静态/动图表情全部验证通过后才允许按平台配置 Referer 或 UA，避免把原本 `no-referrer` 可加载的图片改成 403。

> [!NOTE]
> 路由只看调用方**显式传入的平台 ID**，不根据网址推断。`api_domains` 只用于调试断言：开发构建里，如果某个请求的域名不属于传入平台，就记一条 `WARN`，帮助发现调用方传错平台。`api_domains` 必须覆盖生产代码全部出网域名（包括抖音匿名 ttwid 注册使用的 `ttwid.bytedance.com`），并用单测从平台适配器常量/列表核对。

### 4.2 新增海外平台的接入成本

1. 在 `PLATFORMS` 追加一条 `PlatformMeta`（`region: Global`、`proxy_recommended: true`），填写轻量 `probe_url`、完整 `api_domains`、经真实数据核对的 `image_cdn_hosts`；
2. 适配器内 HTTP 请求统一使用 `http::for_platform("twitch")`，弹幕使用 `proxy::ws_connect("twitch", ...)`，FFmpeg 使用 `proxy::ffmpeg_route("twitch")`；
3. 设置页的平台列表、区域标签、测试连接目标、图片通道白名单自动生效；同时需把新平台加入监控批处理/认证/数据库约束等 Rust 现有平台枚举逻辑。

> [!NOTE]
> 前端仍有若干处硬编码平台（如平台徽标与颜色），本期只要求设置页从 `platforms_list` 动态生成，其余位置在新增平台时按需补齐。监控循环等 Rust 模块也不只依赖注册表，新增平台仍需按现有平台接入清单接入。

---

## 5. 核心模块设计

### 5.1 显式平台路由（取代按网址推断）

现有共享函数 [http.rs](../src-tauri/src/platform/http.rs#L16-L27) 的 `client()` 不接收网址参数，调用方先拿客户端再填网址，因此**无法按网址推断平台**；且全仓有十余处直接调用它。改造为：

- 删除无参数的 `client()`，新增 `http::for_platform(platform) -> PlatformHttp`；
- `PlatformHttp` **完整保留**现有全部请求能力及参数/返回值语义（见 262 §2.4 完整清单）：`get_json` / `get_json_with_date` / `get_json_anon` / `get_json_with_headers` / `get_json_with_headers_anon` / `get_text` / `get_text_preserving_precondition` / `post_json` / `post_octets` / `post_form_json` / `post_form_json_with_headers` 及原始 `request(method, url)`；
- `PlatformHttp` 不得被长期保存；每次请求通过当前 `ProxyManager` **原子解析**该平台生效客户端与路由上下文，或只保存平台 ID 在发送时解析，确保热更新立即生效且客户端与上下文来自同一快照；
- 对直接调用 `.send()` 的自定义调用点（`douyin.rs` 页面/ttwid、`douyin_follow.rs`、`douyin_ws.rs`），统一通过 `ProxyManager::resolve_http(platform, profile) -> Result<(Client, RouteContext), ProxyError>` 一次取得客户端与完整上下文（含 `runtime_generation`、`health_epoch`、`proxied`），再通过共享错误映射函数把 `reqwest::Error`/非 2xx 状态映射为带代理错误码的 `PlatformError`，并保留各自 Cookie、体积上限和 401/403/412/429 分类；禁止分两次调用 `route_context()` 与 `http_client()`；
- 短链展开等返回 `Option`/`String` 的平台辅助函数必须能透传 `PlatformError`：`bilibili::expand_short_link` 改为 `Result<Option<String>, PlatformError>`，`room_add` 在代理失败时返回 `proxy_*` 错误并上报健康，而不是把短链当作无法识别输入；`douyin::ensure_ttwid_cookie` 等 `.ok()?` 调用点一并审计（可选探测可显式标注为 Silent，主链路必须透传）；
- 全仓约 50 处调用点迁移；删除旧函数后，**漏改的调用点会编译失败**，从机制上杜绝「忘记接入代理而静默直连」。

### 5.2 HTTP 客户端画像与连接池

| `HttpProfile` | 连接超时 | 总超时 | 跳转策略 | `gzip` | 使用方 |
| --- | --- | --- | --- | --- | --- |
| `PlatformApi` | 5s | 10s | 默认 | 开 | `PlatformHttp`（平台接口、关注、弹幕前置接口） |
| `AuthDefault` | 5s | 15s | `limited(5)` | 开 | [douyin_auth.rs](../src-tauri/src/douyin_auth.rs)、[huya_auth.rs](../src-tauri/src/huya_auth.rs) |
| `AuthNoRedirect` | 5s | 15s | `Policy::none()` | 开 | [douyu_auth.rs](../src-tauri/src/douyu_auth.rs) |
| `AssetNoRedirect` | 5s | 8s | `Policy::none()` | 关 | [emote_frames.rs](../src-tauri/src/emote_frames.rs)、图片通道 |
| `Updater` | 5s | 12s | 默认 | 开 | [updater.rs](../src-tauri/src/updater.rs)，请求时附带 `OmniRec/{version}` UA |

- **直连客户端**：5 种画像全部 `.no_proxy()`；这是无条件行为（包括总开关关闭），有意屏蔽环境变量代理；
- **代理客户端**：`Proxy::all(url)`，有凭据时 `.basic_auth()`；**不附加 loopback `NoProxy`**（否则目标或重定向落到 `127.0.0.1`/`localhost`/`::1` 会绕过代理直连本机服务，破坏已验证平台的严格分流与 Fail-Closed）。代理服务本身位于回环（如 Clash）不受影响——`NoProxy` 只匹配目标地址，不匹配代理服务器地址；
- **重定向策略**：走代理的 `PlatformApi`/`AuthDefault` 等画像在自定义 redirect policy 中对每一跳校验：仅允许 `http`/`https`、拒绝回环/链路本地/未指定及常见私有网段字面量变体、拒绝 userinfo；非法目标返回错误并按目标侧/业务错误处理，绝不直连。直连客户端继续保留现有跳转策略；
- 代理客户端池按「代理 origin + 凭据指纹」缓存：只改勾选列表时不重建客户端、不重建中转；客户端在构建期若失败（异常 URL/TLS 根加载等）不得 panic，记录为配置错误并按 Fail-Closed 报错；**同一时刻只保留当前配置对应的池（或做有界淘汰）**，反复修改地址/凭据不能让旧连接池无限累积；
- 热更新后新请求使用新客户端，旧客户端上的在途请求自然完成；`PlatformHttp` 不缓存旧客户端；每次请求必须通过 `resolve_http`/`resolve_updater` 原子取得 `(Client, RouteContext)`，避免客户端与上下文错配；
- `updater.rs` 的 `OmniRec/{version}` UA 必须按每次检查的 `current_version` 在请求上设置，不能固定在共享客户端里；每次检查同样原子取得 `(Client, RouteContext)`。

### 5.3 FFmpeg 代理注入

```rust
pub struct FfmpegRoute {
    /// 取得路由时原子捕获的路由上下文（proxied / runtime_generation / health_epoch）
    pub context: RouteContext,
    /// 需插在 `-i` 之前的输入选项，如 ["-http_proxy", "http://..."]
    pub input_args: Vec<String>,
    /// 需设置的环境变量（已排除回环地址）
    pub env: Vec<(&'static str, String)>,
    /// 会话持有，保证中转存活；可读取最近上游错误
    pub guard: FfmpegProxyGuard,
}

pub async fn ffmpeg_route(platform: &str) -> Result<FfmpegRoute, PlatformError>;
```

- [recorder.rs](../src-tauri/src/recorder.rs#L4500-L4507) 的 `build_command` 是同步函数，[view.rs](../src-tauri/src/view.rs#L836-L846) 在锁内启动 FFmpeg。因此调用方必须**先异步取得 `FfmpegRoute`**，再把参数传给同步构造函数，并在加锁前准备好；
- 走代理时：**无论代理是否 `https://`、是否有用户名密码，统一经本地中转**；`effective = http://omnirec-<nonce>:<token>@127.0.0.1:<端口>`；设置 `http_proxy`/`HTTP_PROXY` = `effective`，`no_proxy`/`NO_PROXY` = `127.0.0.1,localhost,::1`，并注入 `-http_proxy`；录制和观看两条路径都必须注入 `input_args` 与 `env`；
- 直连时：不注入任何内容。共用启动函数已默认清空代理环境变量；
- 录制启动时记录 `context` 并在线路解析完成、取得路由后复核 `runtime_generation`/代理路由；代理变化时重新解析线路与路由（最多有限次重试，复用现有凭据变更循环）；
- 录制/观看的槽位持有 `guard` 与启动时的 `context`；归还/替换 guard 时确保旧 FFmpeg 已停止；退出时先停会话再关所有中转；
- 当 FFmpeg 进程退出后，会话读取 `guard` 对应本会话 nonce 的 `last_error()`（不会读到其他/更旧会话的错误），再按启动时 `context` 经统一映射入口上报；`proxy_tunnel_failed` 需经 §7.1 的端点控制面验证后决定是 `PlatformError::Proxy(proxy_tunnel_failed)`（端点级，进入健康 down/等待）还是普通网络错误（目标级）；旧 generation 或旧 `health_epoch` 的结果不写当前健康。

### 5.4 统一弹幕建连 `proxy::ws_connect`

现有类型别名固定为基于 TCP 连接的流类型（[danmaku.rs#L58](../src-tauri/src/danmaku.rs#L58)、[douyin_ws.rs#L40-L41](../src-tauri/src/douyin_ws.rs#L40-L41)），走代理时的底层流类型不同，所以**直连也要改为手动建立 TCP 连接后再完成握手**，两条路径统一为：

```rust
pub enum ProxyTransport {
    Plain(tokio::net::TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>),
}
pub type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<ProxyTransport>,
>;
```

流程：

1. **直连**：`TcpStream::connect(host:port)` 包装为 `ProxyTransport::Plain`；
2. **代理**：连接代理服务器；`https://` 代理先完成外层 `rustls` 握手（生产使用 `rustls-platform-verifier`，与 reqwest 共享平台系统信任设置；测试使用注入的测试根证书；不再使用与 reqwest 不同的 `rustls-native-certs` 根集合）；然后发送 `CONNECT host:port` 并附可选凭据，只接受 `200`；
3. 两种情况都调用 `client_async_tls_with_config(request, transport, None, Some(connector))` 完成内层 TLS 和 WebSocket 握手；
4. **内层 TLS 模式必须以现状为准**：当前 `tokio-tungstenite` 同时启用 `native-tls` 与 `rustls-tls-native-roots`，`connect_async` 默认走 `native-tls`；[danmaku.rs](../src-tauri/src/danmaku.rs#L3036-L3048) 仅斗鱼显式指定 `NativeTls`。v3 规定四平台默认保留 `WsTlsMode::NativeTls`（不无声切换 TLS 栈）；如未来要把某平台切到 `Rustls`，必须逐一通过真实平台握手与证书链验证后再改；
5. 读取 CONNECT 响应头上限 16 KiB，使用不吞掉后续隧道字节的读取方式；`407` 映射为 `proxy_auth_failed`，其余 `4xx` 映射为 `proxy_rejected`，`5xx`/畸形/EOF/响应超时先记为 `proxy_tunnel_failed`；后者必须经过 §7.1 的平台控制面验证：端点级才映射为 `PlatformError::Proxy(proxy_tunnel_failed)`（可重试 down），仅目标级不可达时映射为普通网络错误；
6. 全流程沿用现有 10 秒建连超时。错误区分为「代理连不上」「代理 TLS 失败」「代理认证失败（407）」「代理拒绝（4xx）」「代理隧道失败（端点级）」「目标握手失败（普通错误）」；`ws_connect` 入口原子捕获当前 `RouteContext`（`generation` + `health_epoch`），代理错误经统一映射入口只上报一次当前代际/健康 epoch 的健康（旧上下文降级普通错误/no-op），目标握手错误保留普通错误；
7. 测试注入：`TlsRoots::Custom { rustls_der, native_der }` 保存测试根证书 DER 列表；`rustls_der` 用于构造 rustls RootCertStore、以及为 reqwest 构造 `reqwest::Certificate` / 自定义 ClientConfig（不依赖 `RootCertStore` 转 DER），`native_der` 用于构造 native-tls 测试连接器，避免斗鱼等 NativeTls 测试无法使用自签 Mock。

### 5.5 WebView 图片通道 `/p/{token}/{platform}`

挂在现有回环服务 [stream/server.rs](../src-tauri/src/stream/server.rs) 上，复用随机端口、启动令牌和 Host/Origin 校验。现有界面安全策略已允许从 `http://127.0.0.1:*` 加载图片（`tauri.conf.json` 的 `img-src`），无需改动。

- **前端运行时快照与启动顺序**：
  - `src/lib/proxyImage.ts` 管理运行时快照并提供 `useProxyRuntime()`；[App.tsx](../src/App.tsx) 启动时**先注册事件监听再拉取 `proxy_runtime_get`**（或用 generation 比较防止乱序覆盖）；
  - **在运行时快照到达前，不渲染任何远端平台图片**（或直接使用启动时已同步拿到的快照），避免代理开启时首屏图片以原始 URL 由 WebView 直接发起请求、绕过本地通道；
  - 快照拉取失败/超时：保留占位与一次性可重试错误提示并调用 `proxy_runtime_get` 重试，**不得在未知代理状态下回退为原始远端 URL**（Fail-Closed）；只有确认代理关闭后才直接渲染原始 URL；
  - `proxy_runtime_get` 返回完整 `ProxyRuntimeInfo`（含 `enabled`、`platforms`、`proxyUpdater`、`generation`、**`healthRevision`（健康/快照单调修订号，健康变化也递增）**、`imageProxyBase`、`health`、顶层 `config_error: Option<String>`）；`network://proxy-changed` 事件载荷为 `ProxyRuntimeUpdate { enabled, platforms, proxyUpdater, generation, healthRevision, health, config_error }`（**不含 imageProxyBase token**，也无需监控持有 StreamServer）；前端保留首次获取的 `imageProxyBase` 并与事件合并，若事件早于首次快照到达或携带更高 `(generation, healthRevision)` 则触发完整 `proxy_runtime_get` 重拉；丢弃 `(generation, healthRevision)` 落后的回包，避免同 generation 的旧健康快照覆盖新事件；
- **前端改写规则**：`resolvePlatformImageUrl(platform, url)`：
  - 代理功能关闭：原样返回；
  - 地址不是绝对 `http(s)://` 远端地址，或 host 是回环（`127.0.0.1`、`localhost`、`::1`，含端口）：原样返回。**本地回环缩略图（`/s/...`）不得改写**；
  - 代理功能开启：**无论该平台是否勾选**，都改写为 `${imageProxyBase}/${platform}?u=<编码地址>&g=<generation>`；后端按平台路由决定走代理还是直连，从而让「未勾选即直连」对图片同样成立；
  - 地址规范化：协议相对地址（如 `//i0.hdslb.com/...`）先补全为 `https:`；已知平台 CDN 的 `http://` 图片地址统一升级为 `https://` 再校验/请求（若平台确认有不支持 HTTPS 的例外需单独列入白名单并测试）；非法 scheme/回环/本地缩略图原样返回；
  - 接入所有图片加载入口（不只 `<img src>`）：`MonitorPage.tsx`（含 `StableImage` 预加载）、`ImportFollowsDialog.tsx`、`DouyinPoolDialog.tsx`、`WatchPage.tsx`、`RoomRecordingsPage.tsx`、`TasksPage.tsx`、`DanmakuCanvas.tsx`（静态表情预加载与动图 `<img>`）、`replayEmote.ts`（后端命令，确认走 B 站路由）；组件需订阅运行时快照以保证开关/代际变化时重新计算 URL。图片入口统一收敛为共享 `PlatformImage` 组件/hook，禁止各页面自行拼接或遗漏门禁；本地资源/本地回环缩略图不进入该组件。
- **后端校验**：
  1. 常量时间比对令牌，校验回环 Host；`Origin` 可以为空或必须命中现有允许来源白名单（与 `/s` 一致）；
  2. 平台必须已注册；
  3. 解析 `u`：只允许 `http` / `https` 绝对 URL，不允许带账号密码或非标准端口，限制 URL 长度；`/p` 查询串中的 `u` 必须且只能出现一次（重复 `u`/非法控制参数拒绝），`g` 仅作失效参数；目标 URL 自身的查询参数原样保留，不在解码前手工拆分；host 必须命中该平台 `image_cdn_hosts`（点分边界匹配）；对已知需要 HTTPS 升级的 CDN 可按平台规则升级后请求；
  4. 使用该平台的 `AssetNoRedirect` 客户端（关闭 reqwest 自动跳转），按 `image_referer` 附带 Referer（初始为 None，经真实 CDN 验证后再配置；如不同 CDN host 需要不同头则扩展为 host 级规则），**不附带账号 Cookie**；
  5. **手动跟随重定向**：最多 3 跳；每一跳将相对 `Location` 基于当前 URL 解析后重新执行与本步相同的完整校验（仅 http/https、无 userinfo、默认端口、长度限制、`image_cdn_hosts` 白名单、http→https 规范化），保持字节总上限 8 MiB；循环、缺失 Location、超过跳数、跳向未登记 host 一律拒绝。自动跳转被禁止，避免绕过白名单；真实 CDN 的 301/302 在逐跳白名单通过时正常加载；
  6. 最终响应只接受 `200`，`Content-Type` 必须是 `image/*` 且不能是 `image/svg+xml`（大小写/参数安全解析），流式读取上限 8 MiB；
  7. 返回 `Cache-Control: private, max-age=600` 与 `X-Content-Type-Options: nosniff`；
  8. `g` 只用于 WebView 缓存失效；后端缓存键使用服务端当前运行时 generation + 平台 + 初始请求地址，不信任客户端传入的任意 `g`，避免旧 URL 穿透新路由或缓存被任意键撑爆。
- **性能护栏**：
  - 全局并发上限 16，单平台并发上限 8；等待队列上限 256（非阻塞计数，超限返回 503），排队请求设置等待超时，避免无限占用；
  - 相同的「当前代际 + 平台 + 地址」在途请求合并为一次回源；
  - 有界内存缓存：256 项、32 MiB、10 分钟过期；
  - 回源失败返回 `502`；**若该平台当前路由为代理但配置损坏/客户端构建失败，`/p` 同样返回 `502`（Fail-Closed，不降级直连）**；只缓存最终 200 成功图片，502/503/校验失败不写入缓存；前端沿用现有图片 `onError` 占位逻辑，不重试风暴；代理恢复后已有占位可在下次页面刷新/重新加载图片时恢复；图片通道的代理错误**不上报健康中心、不触发通知**（避免头像/CDN 失败误报整个代理不可用，平台业务 API/认证/弹幕/录制观看负责健康上报）；因开启代理后所有平台图片都受同一静态白名单约束，`image_cdn_hosts` 漏配或错误重定向会导致未勾选平台的图片也加载失败：必须用真实平台 API 样本 + 图片 URL 回放测试覆盖四平台头像/封面/静态与动图表情并在 CI 中作为新增平台的阻断门禁，日志区分“host 未登记”（403）与“上游失败”（502）；
- **服务生命周期**：
  - `AppState` 在 release 构建中也常驻保存 `Arc<StreamServer>`（当前仅 debug 字段），供命令提供 `image_proxy_base()` 与图片路由访问；图片通道通过全局 `ProxyManager`/健康快照获取路由；
  - 代理运行时快照在启动阶段、账号复验/监控开始前应用；图片通道可用时 `image_proxy_base()` 已就绪。

### 5.6 凭据存储、绑定与脱敏

- 代理用户名和密码按 **origin 分条保存**，整体是一个有界 map（默认最多 8 条，LRU 淘汰最久未用**且非当前 origin** 的条目；在地址切换并写入新 origin 的同一事务里，同时保护**旧当前 origin**与**新当前 origin**不被淘汰，保证本次保存可撤销；超过上限被淘汰的其他旧 origin 撤销后需重新输入，作为已知限制写入 UI/文档）`{ origin: { username, password } }`，通过数据库对象已持有的密钥（[db.rs#L310](../src-tauri/src/db.rs#L310)）加密为 `enc:v1:...`，存入 `app_setting` 的 `network.proxy_auth`；保存设置（含地址内嵌凭据）和凭据命令与设置键写入在同一个数据库事务中原子提交；
- 凭据**不进入 `Settings` 对象**，通过独立命令立即生效（§6.2），不参与设置页的延迟保存和撤销；`proxyHasAuth` / `proxyUsername` 只读回显且只反映**当前 `proxy_url` origin 对应的条目是否存在**；
- **origin 绑定与撤销兼容**：key 使用规范化 `scheme://host[:port]`（默认端口省略，与地址校验共用同一函数）。保存设置后若当前 `proxy_url` 的 origin 没有对应凭据，运行时**不使用其他 origin 的凭据**、返回 `proxyHasAuth=false` / `proxyUsername=""` 并提示用户为新地址重新输入；其他 origin 条目保留且绝不会发送给新主机。设置页撤销恢复旧 `proxy_url` 后，旧 origin 条目仍在、凭据自动重新生效；地址栏内嵌新 `user:pass@` 保存时写入新 origin 条目并保留旧 origin 条目，撤销仍可恢复旧凭据；仅「清除凭据」清空全部 origin 条目（明确标记为不可撤销操作，UI 提示），或某 origin 新输入覆盖该 origin 旧条目；
- **草稿一致性**：身份验证卡片仅在当前「代理地址」草稿已保存且有效时可保存凭据（或前端先保存地址再保存凭据），避免把凭据绑定到数据库里的旧地址后又被新地址保存导致的误解；URL 保存与凭据命令由后端同一写锁串行化；
- 地址里内嵌 `user:pass@` 时按 URL userinfo 拆分并做 percent-decode，校验后写入新 origin 条目（保留其他 origin 条目，覆盖新 origin 已有条目）；
- 用户名/密码限制：用户名非空、不能包含 `:` 与控制字符，长度上限 255 字节；密码非空、不能包含控制字符，长度上限 1024 字节；空用户名/密码由独立清除命令处理；校验错误文案不得回显原始密码；
- 密钥损坏/解密失败/JSON 损坏时，启动不崩溃，按空 map 处理并记 `WARN`；**在用户显式保存/清除凭据前不得改写损坏密文**（普通设置保存不触碰 `network.proxy_auth`），用户为某 origin 重新保存凭据时用新的单 origin map 覆盖修复损坏数据；数据库中的 `proxy_url` 若损坏/非法，读取时标记配置损坏并记 `WARN`，运行时不 panic；`Settings.proxy_url` 回显保存的原始字符串（规范化保存路径下本就不含凭据）以便用户修改，绝不静默清空成“关闭/直连”；
- 脱敏范围覆盖：`user:pass@`、`Proxy-Authorization`、本地中转令牌。适用于应用日志、`ffmpeg.log` 尾行、任务中心消息和错误文案；本地中转令牌出现在 FFmpeg argv/env 的威胁模型见 §2.4。

---

## 6. 配置模型、校验与热更新

### 6.1 配置字段与优先级矩阵

| `app_setting` 键 | `Settings` 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- | --- |
| `network.proxy_enabled` | `proxyEnabled` | `bool` | `false` | 代理总开关 |
| `network.proxy_url` | `proxyUrl` | `String` | `""` | 规范化后的代理地址，不含凭据 |
| `network.proxy_platforms` | `proxyPlatforms` | `Vec<String>` | `[]` | 走代理的平台 ID，升序去重 |
| `network.proxy_updater` | `proxyUpdater` | `bool` | `false` | 检查更新是否走代理 |
| `network.proxy_auth`（加密） | `proxyHasAuth`、`proxyUsername`（只读） | 密文（origin → 用户名/密码，最多 8 条 LRU） | 空 | 只回显当前 origin 的用户名和「已保存密码」状态，从不返回密码 |

优先级矩阵（`effective` 表示运行时实际生效）：

| 配置状态 | 平台 HTTP/WS/FFmpeg | 图片 | 更新检查 | 健康探测/通知 |
| --- | --- | --- | --- | --- |
| 总开关关闭 | 全部严格直连（`.no_proxy()` + 子进程清环境） | WebView 原地址，保持现状 | 严格直连 | 无 |
| 总开关开启，平台列表为空 | 全部严格直连 | 走本地 `/p` 通道，后端全部直连，用于屏蔽 WebView 系统代理 | `proxyUpdater=true` 且地址有效时走代理，否则直连 | 无（没有走代理的平台） |
| 总开关开启，勾选部分平台 | 勾选平台走代理，其余严格直连 | 全部 `/p`，勾选平台走代理、其余直连 | 同上，独立于平台列表 | 仅维护/探测勾选平台 |

> [!IMPORTANT]
> 应用无条件忽略进程代理环境变量：**即使总开关关闭、代理地址为空，也不会再使用 `HTTPS_PROXY` 等环境变量**。旧数据库没有 `network.*` 键时读取回落默认值（总开关关闭）；原本依赖终端环境变量代理的用户升级后需在「网络与代理」中配置代理并勾选平台（仅影响平台请求，更新器按独立开关）。此项为已确认的产品取舍，需写入更新说明。

### 6.2 凭据命令（立即生效）

| 命令 | 入参 | 行为 |
| --- | --- | --- |
| `proxy_credentials_set` | `{ username, password }` | 校验并加密保存到**数据库当前已保存** `proxy_url` 对应 origin 的条目；如果代理功能已开启，立即热更新路由；草稿地址未保存或非法时前端禁用该操作，后端也拒绝 |
| `proxy_credentials_clear` | 无 | **清空全部 origin 的代理凭据**（不可撤销、立即热更新）；前端需二次确认并提示旧地址凭据也将失效 |
| `proxy_recheck` | 无 | 在 `proxy_write_lock` 下读取数据库当前配置：存储地址仍非法（`proxy_config_invalid`）时直接返回配置错误、不探测/不发新通知；地址合法但当前为顶层构建型 `config_error`（客户端/TLS/中转构建失败）时，**先以同一配置指纹重建运行时客户端/中转**，成功则清除顶层 `config_error` 并继续探测，失败保持配置错误（不重置通知周期）；否则保持原状态，仅立即安排一次探测/检查（`down`/`config_error` 都探测），**探测结果出来前保持当前健康状态，不先把 `config_error`/`down` 改为 `ok`**；**不重置当前故障通知周期**（同一配置下重检失败不重复发 `proxy_unavailable`，只有代理端点指纹变化或全部受影响平台恢复后再次故障才开新周期）；探测成功由健康中心 `mark_ok` 触发等待录制唤醒/监控检查；不自动重启已进入 error 的观看槽位或已停止的弹幕 |

如果用户在地址栏输入了带 `user:pass@` 的地址，后端在保存设置时拆出凭据并保存到新 origin 条目（保留旧 origin 条目，并在同一事务内保护新旧 origin 不被 LRU 淘汰），`proxyUrl` 只保留规范化地址（不含凭据）；设置键与凭据 map 在同一事务提交，写锁覆盖数据库写入到运行时应用完成。保存新地址后若新 origin 没有凭据，按 §5.6 使凭据对新地址失效并提示重输；撤销恢复旧地址后旧 origin 条目重新生效；清除凭据则清空全部条目。`proxy_test` 凭据优先级固定为：地址内嵌凭据 > 显式非空 `password` > `use_saved_password` 按**表单草稿解析出的规范化 origin**在 map 中查找（用户名取显式非空值，否则取已保存条目用户名；不回传密码、不修改 map/健康）；草稿地址非法或 origin 无已保存条目时按未提供密码处理并提示重新输入，最终是否通过由测试请求结果（如 407）决定。

### 6.3 校验规则（前后端一致）

- 总开关关闭时允许地址为空；合法地址仍按规则规范化并剥离内嵌凭据；非法输入仅在“与数据库当前历史损坏原值完全一致”时允许原样保存（以便数据库地址损坏时先关闭总开关或保存其他设置），新输入的非法地址拒绝并提示；开启总开关保存时强制完整校验；UI 仍实时提示格式问题；
- 总开关开启时：
  - 地址去掉首尾空白和末尾单斜杠后不能为空；
  - 协议只能是 `http` 或 `https`；没写协议、`socks5://`/`socks4://` 等给出明确提示，不自动猜；
  - 必须有合法 host 和**显式端口** `1..=65535`；端口校验必须基于规范化前的原始 authority 检查是否出现 `:<digits>`，不能直接用 `url::Url::port()`（url 2.5 会把 `:80`/`:443` 默认端口规范化为 `None`，导致合法地址被拒）；规范化时保留 url crate 的默认端口省略形式，origin 统一用 `scheme://host[:port]`（默认端口省略）比较；不允许带路径、查询参数、片段或控制字符；IPv6 保留方括号；
  - 勾选列表为空时允许保存，界面提示「当前没有平台走代理，平台流量将全部直连；检查更新仍按下方开关」；
  - 保存时对 `proxyPlatforms` 严格校验：含未知平台 ID 时拒绝保存并返回用户错误（不静默丢弃）；合法 ID 升序去重；`load` 读取旧数据时未知 ID 记 WARN 并过滤，保证旧库可启动；
  - 凭据校验按 §5.6；地址内嵌凭据解析失败不得回显原始密码；
- 仅支持 HTTP Basic 认证、仅支持 HTTP/HTTPS 代理的说明需在输入框提示与错误文案中体现。

> [!IMPORTANT]
> 数据库中的 `proxy_url` 若损坏/非法但 `proxy_enabled=true`，`load` 不能把它降级为“空地址直连”：运行时必须进入 **Fail-Closed 配置错误**（`ProxyRuntimeInfo.config_error=proxy_config_invalid`；受影响平台标记 `config_error`，请求直接返回配置错误、不发起任何直连/代理网络请求，直到用户修正设置或清除）；即使平台列表为空、仅 updater 开启或无受影响流量，顶层 `config_error` 仍返回并显示在设置页/状态徽章，避免“启用了但看起来正常”。`ProxyApplyOutcome.config_error` 同时返回该状态；只有 `proxy_enabled=false` 才按直连处理。`proxy_test` 使用草稿独立客户端不受存储损坏地址影响；`proxy_recheck` 对仍损坏配置直接返回 `proxy_config_invalid`，不探测、不发新通知。

### 6.4 热更新流程

1. **后端自行计算差异**：保存设置或修改凭据后，后端把新的运行时配置与旧配置比较，得出 `changed_platforms`：
   - 勾选状态变化的平台；
   - 如果地址、生效凭据（只有 origin 匹配当前地址的凭据才计入生效）或总开关变化，再加上变更前后所有走代理的平台；
   - 设置 URL 与保存凭据命令由同一 backend 写锁串行执行，写入完成后再统一应用运行时快照，避免并发把旧凭据/旧地址组合应用出去；
   - 不依赖前端上报的改动字段；
2. **客户池预构建**：在提交运行时快照前构建新客户端/中转；构建失败不得 panic，通过 `ProxyApplyOutcome`/健康中心记录配置错误（Fail-Closed）并保留错误供 UI 显示，`proxy_runtime_get` 返回对应健康状态；
3. 原子替换运行时配置；若生效地址损坏/客户端构建失败，设置 `config_error` 并按 Fail-Closed 阻断受影响平台流量（不降级直连）；仅当平台路由/地址/凭据/总开关变化时递增 `generation`；仅更新器开关变化时发送事件更新 `proxy_updater` 但不递增 `generation`；**任何健康状态/配置错误状态变化（含恢复、重检、健康 epoch 推进）不递增 `generation`，但必须递增 `healthRevision` 并发送 `network://proxy-changed` 更新健康徽章/配置错误（初始快照与事件都携带 `(generation, healthRevision)`）**；`runtime_changed` 或 `proxyUpdater` 变化时也发送事件（载荷 `ProxyRuntimeUpdate`，不含 `imageProxyBase` token）；
4. 对每个 `changed_platforms`：
   - `broker.reset_platform_route(platform)`：清除该平台的流缓存、房间信息缓存、**失败冷却**、平台级限速闸门时间，并递增平台 epoch（保留在途锁对象；在途结果因 epoch 变化被丢弃）；
   - `monitor.on_proxy_route_changed(platform)`：通过 Monitor 句柄投递命令，清理平台冷却、单房退避、缺失计数、手动探测状态、健康状态，并让该平台下次检查在 0 到 2 秒内错峰执行；
   - 健康状态按 `changed_platforms` 重置为 `ok` 候选并递增对应平台 `health_epoch`（仅重新初始化展示状态，不等同于“成功恢复”，不把故障通知周期计为恢复）；**只有代理端点配置指纹（总开关、规范化 `proxy_url` origin、当前 origin 生效凭据指纹）变化时才重置通知故障周期**，仅 `proxyPlatforms` 勾选变化或 `proxyUpdater` 变化不重置通知周期；
   - 所有请求/WS 尝试、FFmpeg guard、观看槽位和弹幕连接都原子记录发起时的 `RouteContext`（路由 `generation` + 平台 `health_epoch`）；配置切换或健康 epoch 推进后**旧上下文的迟到失败/成功不写入当前健康/通知，也不把新配置误判为 `config_error`/`waiting_proxy`**（映射层降级为普通网络错误或由上层按新路由重试；健康中心 `mark_failure_at`/`mark_ok_at` 同时校验 generation 与 health_epoch，订阅者比较当前 `ProxyRuntimeSnapshot`）；
   - 录制器等订阅者收到路由变化后：清除该平台失败冷却/等待状态；**任何处于 `waiting_proxy` 的录制会话**（无论可重试故障还是配置错误）都被唤醒并按新路由重试一次（未勾选变直连也按新路由直连重试），不打断正在运行的会话；观看/弹幕只重置仍在重试中的计数/退避并尽快尝试，已进入终止 `error`/已停止的连接不自动重启；
5. **进行中的会话不打断**：
   - 录制、观看和弹幕连接沿用启动时的路由，在下一次续录或重连时切换到新路由；
   - 录制启动时记录代际，线路解析完成、取得路由后复核；如果代理发生变化，丢弃候选重新解析（最多有限次重试，复用现有凭据变更循环，不能误报“登录状态正在变更”）。

> [!NOTE]
> 取消勾选某平台后，该平台已建立的长连接（录制、弹幕）仍会经旧代理运行，直到自然重连。这是「不中断录制」的代价，需要在界面说明文案中写明。

---

## 7. 故障分类、Fail-Closed 与自动恢复

### 7.1 错误分类与错误码传递

错误分类只在**确实经代理发送的请求**上进行；直连请求的连接失败、代理建立隧道后的目标 TLS 失败/目标超时/目标 HTTP 5xx 都按普通网络错误处理，不触发代理健康状态变化。**核心区分是“端点级/控制面失败”与“目标级失败”**：同一个代理端点对平台已知可用的 `probe_url` 也无法建立隧道时属于端点级；只有失败目标单独不可达、平台控制面正常时属于目标级。

| 错误 | 判定 | 归类 | 自动恢复策略 |
| --- | --- | --- | --- |
| 代理连不上 | 连接代理 TCP 被拒绝/超时/握手前 IO 重置 | `proxy_connect_failed` | 可重试 `down`：15/30/60s 探测 |
| 代理认证失败 | `CONNECT` 返回 407；或 **HTTP 目标**（隧道未建立/HTTP 目标经代理）返回 407；**HTTPS 目标隧道建立后的 407 是源站响应，不属于代理认证失败** | `proxy_auth_failed` | 配置错误：通知一次，停止周期探测，等改设置/凭据或 `proxy_recheck` |
| 代理 TLS 证书失败 | 外层 TLS 证书校验/主机名校验失败 | `proxy_tls_failed` | 配置错误：同上 |
| 代理拒绝 | `CONNECT` 返回 4xx（非 407） | `proxy_rejected` | **可重试 `down`**：代理工具切换节点/规则可能自动恢复，按 15/30/60 秒探测；等恢复或 `proxy_recheck` |
| 代理隧道失败（**端点级**） | `CONNECT`/WS/桥返回 5xx（如 502/503/504）、畸形响应、EOF、响应读取超时，且对平台 `probe_url` 同一代理的控制面验证也失败（或探测请求自身遇到） | `proxy_tunnel_failed`（`PlatformError::Proxy`，稳定码公开） | **可重试 `down`**：按 15/30/60 秒探测；录制/观看按代理恢复策略进入等待/重试；等恢复或 `proxy_recheck` |
| 目标不可达（**目标级**） | `CONNECT` 5xx/超时但同一代理对平台 `probe_url` 可达（CONNECT 200/收到 HTTP 响应）；或 CONNECT 200/隧道内目标 TLS 失败/目标超时/目标 HTTP 5xx | 普通网络错误（日志记录目标级诊断，不写代理 Down） | 不判代理 Down；由正常退避/重解析处理 |
| 配置损坏/客户端构建失败 | DB 中地址非法、启用但无法构建代理客户端/TLS/中转 | `proxy_config_invalid`（或 `config_error` 状态） | 配置错误：Fail-Closed，受影响平台不发起任何网络请求，等修正设置或 `proxy_recheck` 重建/重新校验 |
| 目标接口业务错误 | 平台返回的 HTTP 4xx/5xx/业务码（HTTPS 目标 407 也归此列） | 平台错误/网络错误，沿用现有分类 | 现有逻辑 |

**端点级/目标级复判规则（统一 `proxy::verify_endpoint_control`）：**

- 对 `proxy_connect_failed` / `proxy_tls_failed` / `proxy_auth_failed` / `proxy_rejected` 无需额外验证，直接按上表分类（407/4xx 是代理控制面明确响应）。
- 对 `proxy_tunnel_failed`（CONNECT 5xx/畸形/EOF/超时，或桥/WS 同类失败）：用同一代理端点、生效凭据、外层 TLS/验证器，对平台 `probe_url` 的 HTTPS authority 做一次短超时（5 秒）控制面验证（仅 CONNECT/最小探测，不发送账号 Cookie、不递归上报健康，按「端点指纹 + 平台」1–2 秒单飞聚合）。验证也返回 `proxy_connect_failed`/`proxy_tls_failed`/`proxy_auth_failed`/`proxy_rejected`/`proxy_tunnel_failed` → 确认端点级，返回 `PlatformError::Proxy(proxy_tunnel_failed)` 并进入 `down`；验证成功（CONNECT 200 或收到 HTTP 响应）→ 仅目标级不可达，返回普通 `PlatformError::Network`，不写代理 Down。
- 健康探测 worker 自身请求的 `probe_url` 就是已知目标：探测中遇到 CONNECT 5xx/畸形/EOF/超时直接视为端点级 `proxy_tunnel_failed`（无需二次验证），按失败处理；探测收到任意初始 HTTP 响应（含 3xx/4xx/5xx，使用不自动跟随重定向的请求）视为控制面可达，按 `mark_ok`。
- 入口代码不得把 `proxy_tunnel_failed` 直接降级为普通网络错误；只有经上述验证确认目标级，或明确处于 CONNECT 200 后的隧道内目标错误时，才映射为普通网络。

- **`PlatformError` 结构**：新增 `Proxy { kind: ProxyErrorKind, message: String }`（或等价携带错误码的变体），`code()` 返回 `proxy_connect_failed` / `proxy_auth_failed` / `proxy_tls_failed` / `proxy_rejected` / `proxy_tunnel_failed` / `proxy_config_invalid` 等稳定错误码；`is_throttle()` 为真（可退避），但 `is_rate_limited()`、`is_auth_expired()`、`is_risk_blocked()` 必须为假；`AppError::Platform` 保留该 code，前端/日志/i18n 均可区分。其余普通网络错误仍返回 `network`。`proxy_tunnel_failed` 仅在经过 §7.1 端点级验证确认后进入 `PlatformError::Proxy`，不能由调用方绕过验证直接构造。
- **reqwest 分类实现（原始 CONNECT 诊断）**：锁定版本 `reqwest 0.13.5` 内部使用私有类型 `hyper_util::...::TunnelError`，该类型未公开且只保留 `ProxyAuthRequired`/`TunnelUnsuccessful`，**不携带 HTTP 状态码**；因此不能通过 `source()` 下类型或区分 CONNECT 4xx/5xx，也不能区分 HTTPS 代理外层 TLS 失败与隧道建立后的目标 TLS 失败。设计改为：
  1. **响应侧按目标 scheme 区分 407**：经代理请求收到 HTTP 407 时，若目标 scheme 是 `http`（未经 CONNECT 隧道）则可能是代理认证失败，映射 `proxy_auth_failed`；若目标 scheme 是 `https`，CONNECT 已经成功、407 只能来自源站，按目标业务错误处理并调用 `mark_ok_at`；直连请求不分类代理错误；
  2. 经代理请求发生连接/发送错误时，由 `proxy::diagnose` 使用与桥相同的原始底层握手（同一代理端点、凭据、外层 TLS/平台验证器，5 秒超时、不发送业务数据、不递归上报健康）复判失败阶段。**诊断目标必须优先使用 `err.url()`（reqwest 随错误携带的实际失败 URL，重定向后即最终目标）**，仅当其缺失时才回退调用方传入的原始 URL；按实际 URL 的 scheme/host:port 诊断，而不是原始入参：
     - **HTTPS 目标**做完整 CONNECT 到目标 host:port：代理 TCP/超时 → `proxy_connect_failed`；HTTPS 代理外层 TLS 证书/握手失败 → `proxy_tls_failed`；CONNECT 407 → `proxy_auth_failed`；CONNECT 4xx（非 407）→ `proxy_rejected`；CONNECT 5xx/畸形/EOF/响应超时 → 先记 `proxy_tunnel_failed`，再走 `verify_endpoint_control` 区分端点级/目标级；CONNECT 200 说明代理隧道可达，原错误按目标 TLS/超时/网络等普通错误处理；
     - **HTTP 目标**只做代理 TCP 连接（必要时外层 TLS）和端点控制面验证，不把 HTTP 4xx/5xx 直接当代理拒绝（避免误判只允许 CONNECT 443 的代理或目标源站错误）；连接/TLS 失败按前者分类，连接/TLS 成功按目标级错误处理；
  2b. 已知限制：经 reqwest 的 HTTP 目标响应与代理自身返回的非 407 HTTP 4xx/5xx 无法区分，按目标/平台响应处理，不判代理 Down；因此**所有平台 API/认证/更新器/图片回源必须使用 HTTPS**，注册表和测试断言生产平台接口无明文 HTTP；HTTP 拉流（如抖音 FLV/HLS）由本地桥的 CONNECT-first/回退规则单独处理（§2.4）；
  3. 诊断结果按「端点指纹 + 目标 scheme/host:port」做 1–2 秒短 TTL 单飞聚合，避免故障风暴时重复 CONNECT；端点验证按「端点指纹 + 平台」单飞；诊断/验证对象只用于分类，不写健康中心，最终由统一映射入口按 `ErrorReporting` 与请求发起时的 `RouteContext`（`generation` + `health_epoch`）上报一次（旧上下文降级为普通错误/no-op）；
  4. 不引入 `hyper-util` 直接依赖，不为私有错误做字符串匹配。
- **统一错误映射与唯一上报入口**：所有生产 HTTP 请求出口（`PlatformHttp`、认证模块、`updater.rs`、`emote_frames.rs` 及直接 `.send()` 的 `douyin_ws`/`douyin_follow` 等）都必须先 `resolve_http`/`resolve_updater` 原子取得 `(Client, RouteContext)`，再经过 `proxy::map_reqwest_error(platform, ctx, err, reporting)`（`async fn`，因为可能执行原始 CONNECT 诊断与端点验证；诊断目标取 `err.url()`）或桥/WS/路由错误的统一入口 `proxy::map_proxy_error(platform, kind, failed_authority, ctx, reporting) -> PlatformError`；遇到 `proxy_tunnel_failed` 必须走异步 `proxy::verify_and_map_tunnel(platform, failed_authority, ctx, reporting)` 完成端点级确认后才能返回 `PlatformError::Proxy` 或普通 `Network`；`ErrorReporting::{ReportHealth, Silent}` 决定是否调用一次 `ProxyHealthHub::mark_failure_at`，该调用必须同时传入 `ctx.generation` 与 `ctx.health_epoch`（以及 `failed_authority`）。`PlatformHttp` 与认证默认 `ReportHealth`；健康探测、`proxy_test`、图片/emote、更新器显式 `Silent`；`mark_failure` 幂等。**成功响应也走统一辅助**：`ReportHealth` 且确实 proxied 的当前上下文请求收到可判定隧道已建立的 HTTP 响应（HTTP 目标为非 407；HTTPS 目标为任意状态，含 3xx/4xx/5xx 业务响应和源站 407）即调用 `mark_ok_at`（传入完整上下文；若健康记录有 `failed_authority`，仅实际响应 authority 与之匹配、或恢复探针已确认全部目标域可达时才清除对应故障），证明代理隧道可用；`Silent` 路径不上报成功/失败；**旧 generation 或旧 `health_epoch` 的迟到错误/成功不写健康、不触发通知，并降级为普通错误/业务错误**。监控分支不再重复手工上报；认证模块中代理错误不得转换为 `AppError::User` 或标记失效；`huya.rs` 等外层 `tokio::time::timeout` 包裹 `.send()` 的位置要改用统一发送辅助或其可分类超时包装，避免 `Elapsed` 吞掉代理错误。
- **FFmpeg/本地中转错误**：所有走代理会话都经中转；中转按会话 nonce 记录上游错误，录制/观看在进程退出或路由失败时读取 `guard.last_error()`（保留启动时 `RouteContext`），经统一映射入口转为与平台请求一致的错误并只上报一次当前代际/health_epoch 健康（旧上下文降级/no-op）。`proxy_tunnel_failed` 经 `verify_and_map_tunnel` 确认为端点级后进入 `PlatformError::Proxy`、健康 down 和 `waiting_proxy`；仅目标级时按普通网络/断流处理。录制收尾、观看槽位错误、通知文案都要带明确错误类型和可操作提示；不再存在“无中转直连代理”导致无法识别代理错误的路径。
- **健康上报矩阵**：
  - 会上报 `ProxyHealthHub` 并可能触发全局通知的来源：`PlatformHttp` 的平台业务请求（监控/关注/取流解析/弹幕前置接口/认证）、`proxy::ws_connect` 弹幕连接、录制/观看的 `ffmpeg_route`/`guard.last_error()` 与桥错误；
  - **不上报健康中心、不触发代理通知**的来源：图片通道 `/p`、动图表情帧、`proxy_test` 草稿测试（测试只返回结果；`proxy_recheck` 是显式重置入口）、更新器检查（只给出自身错误/离线结果，不把平台代理标成 Down）；避免 CDN/更新源失败误报整个平台代理不可用；
  - 探测请求本身以 `Silent` 分类得到结果后，由 health worker 显式更新健康中心（携带探测启动时捕获的 `generation`/`health_epoch`）；`mark_failure`/`mark_ok` 幂等且受 epoch 保护，同一状态重复上报不重复发事件/通知；桥同一 nonce 后续明确上游成功时按 §2.4 规则清除旧错误快照；
- **账号状态**：所有代理类错误不标记账号失效、不触发登录失效通知；各平台认证复验遇到代理错误只视为暂时无法验证，认证状态/错误消息可显示具体代理错误。

### 7.2 Fail-Closed

已勾选平台遇到代理故障时，**绝不改走直连**，避免暴露真实 IP 或违背用户的分流预期。界面显示中英文明确错误，例如：

- `代理服务器无法连接，请检查代理地址与本地代理工具是否已启动`
- `代理身份验证失败（407），请核对用户名和密码`
- `代理 TLS 握手失败，请检查 HTTPS 代理地址与证书`
- `代理服务器拒绝或无法建立目标连接（规则/节点限制），请检查代理规则、切换节点或稍后重试`
- `当前代理配置无法使用，请修改设置后点击重新检测`

### 7.3 代理健康状态与自动恢复

为避免「用户重启 Clash 而没改设置，房间却卡在最长 30 分钟退避里」，同时避免通知刷屏：

1. **健康状态承载**：`proxy/health.rs` 提供可共享的健康状态中心（`ProxyHealthHub`）：
   - 每个走代理平台一条 `ProxyPlatformHealth`：状态 `ok` / `down`（可重试）/ `config_error`（需用户修复）、`error_code`、`since`；初始走代理平台为 `ok`；内部同时维护每平台单调递增的 `health_epoch`（每次状态/错误码/失败目标变化或路由重置都递增）和 `failed_authority: Option<String>`（导致当前 `down` 的目标 authority；端点级全局失败/连接失败可为 `None` 或失败目标，供恢复探针复核）；`down` 的 kind 为 `proxy_connect_failed` / `proxy_rejected` / **端点级 `proxy_tunnel_failed`**；`config_error` 仅 `proxy_auth_failed` / `proxy_tls_failed` / `proxy_config_invalid`；
   - 提供 `mark_failure(platform, kind, failed_authority)`、`mark_ok(platform, authority)`、`mark_failure_at(platform, kind, failed_authority, route_ctx)`、`mark_ok_at(platform, authority, route_ctx)`、`sync_runtime(platforms, generation)`、`begin_endpoint_config(fingerprint, generation)`、`mark_config_error(generation)`、`reset_platform(platform)`、`reset_all()`、`snapshot()`、`subscribe()`、`mark_ui_ready()`、`pending_unavailable_notice()`、`mark_notice_delivered()`、`request_recheck()`；`mark_*_at` 的 `route_ctx` 同时包含 `runtime_generation` 与发起时的 `health_epoch`，任一不匹配即 no-op（**仅校验 runtime generation 不够：健康变化不递增 generation**）；状态变化递增 `health_epoch` 与全局 `health_revision`，`health_revision` 随 `ProxyRuntimeInfo`/`ProxyRuntimeUpdate`/健康事件下发，前端用它丢弃同 generation 的旧健康快照；
   - 监控、`PlatformHttp`、认证、弹幕、录制/观看桥错误都按 §7.1 矩阵上报同一状态中心；`mark_failure`/`mark_ok` 幂等且对当前不在走代理集合、旧 generation 或旧 `health_epoch` 的上报 no-op；`sync_runtime`/`reset_platform`/`begin_endpoint_config` 推进相关平台 `health_epoch` 以作废在途结果，但 `sync_runtime`/`reset_platform` 不当作恢复、不重置通知周期；
   - 状态变化（含路由变化导致的清理）触发同一 `network://proxy-changed` 事件，`generation` 不因健康变化递增，但 `health_revision` 递增；事件转发任务把健康快照与当前运行时配置合并成 `ProxyRuntimeUpdate` 广播；
2. **进入故障**：
   - 可重试代理错误（`proxy_connect_failed`、`proxy_rejected`、经 §7.1 验证确认的端点级 `proxy_tunnel_failed`）：把平台（共享代理端点故障时通常影响所有正在走代理的平台，按实际上报的平台更新）置为 `down`，记录 `failed_authority`（如有）；暂停该平台的批量检查和单房检查，**不累加各房间的失败退避**，清除/不写入 broker 失败冷却；只记录一次健康状态变化；
   - 配置错误（`proxy_auth_failed` / `proxy_tls_failed` / 配置损坏/构建失败）：置为 `config_error`，**不启动周期探测**，等待用户修改设置/凭据、地址，或手动点击「重新检测」触发 `proxy_recheck`；配置损坏时按 Fail-Closed 不发起任何直连/代理网络请求；
3. **探测**：
   - 代理健康探测/通知消费必须独立于监控间隔运行：由独立后台任务（由 `monitor::spawn` 启动的 proxy health worker 或独立 worker）按秒驱动，不受 `monitor.interval_sec = 0`、房间数量、平台监控暂停影响，只要存在走代理的平台就能消费任何来源上报的代理错误、按周期探测并发送通知；
   - 仅对 `down` 平台按 15 秒、30 秒、60 秒（封顶 60 秒）间隔探测，同一平台同时只允许一个 probe 在途；探测任务启动时捕获当前 `RouteContext`（`runtime_generation` + `health_epoch`），结果返回时若 epoch 已变化（期间真实请求已恢复/再次故障）直接丢弃，不覆盖更新的健康状态；**monitor 调度在发起平台请求前检查健康快照：`down`/`config_error` 平台直接跳过（启动时已配置错误也不先发一轮请求），`mark_ok` 清除退避并唤醒检查**；
   - 探测必须覆盖两类目标：平台固定 `probe_url` 的 authority 与当前 `failed_authority`（若有且不同）。通过当前 `PlatformApi` 代理客户端发起**匿名、轻量**请求（不注入账号 Cookie、不带请求体/丢弃响应体、单请求总超时 5 秒，**关闭自动重定向**，收到初始任意 HTTP 响应含 3xx/4xx/5xx 即说明该 authority 隧道可达；`failed_authority` 可用最小 CONNECT/HEAD 检查确认 200 或收到 HTTP 响应即可）；`probe_url` 使用 favicon/轻量接口，不使用重型首页或容易被风控的接口；`ErrorReporting::Silent` 得到结构化结果后由 worker 携带捕获的 `RouteContext` 显式 `mark_failure_at`/`mark_ok_at`。**探测自身遇到 CONNECT 5xx/畸形/EOF/超时（`proxy_tunnel_failed`）或 `PlatformError::Proxy` 直接视为端点级故障**，不降级为普通网络、不判定为可达；非代理的普通网络/业务错误仅在该目标连通性已确认（或 `failed_authority` 为空且固定 probe 已可达）时按可达处理；探测自身失败不递归产生新的健康事件；
   - 固定 `probe_url` 成功但 `failed_authority` 仍不可达时不得 `mark_ok`（保持 `down`，避免按域名/规则部分阻断时健康反复抖动）；只有两类目标都可达才恢复；网络请求成功但平台业务报错不影响代理健康；
4. **恢复**：
   - 恢复探针确认固定 `probe_url` 与 `failed_authority` 均可达后，`mark_ok`（传入当前上下文与 authority，由健康中心推进新 epoch）置为 `ok` 并清空 `failed_authority`：清除该平台所有监控房间退避、补齐清理 `broker` 失败冷却（`reset_platform_route`）、清除录制器该平台失败/冷却状态并唤醒等待中的录制、让下一次检查在 0 到 2 秒内按房间错峰执行；若平台实际已下播，由恢复后的平台查询走正常下播收尾；
   - 普通 `ReportHealth` 成功响应只有在请求 authority 与 `failed_authority` 匹配（或 `failed_authority` 为空且 health 为 `down` 来自控制面/连接失败）时才可直接 `mark_ok` 清除故障；API 成功但故障域是流媒体 CDN 时只证明 API 域可达，不能清除 CDN 故障；
   - 配置/凭据变更（端点指纹变化）时先重置受影响平台健康为 `ok` 候选并推进 `health_epoch`、立即检查/唤醒等待录制；`proxy_recheck` 不直接清状态或重置指纹，只立即安排探测/检查，探测成功才 `mark_ok`，失败保持原 `down`/`config_error`，且不重复通知；
5. **账号状态**：代理类错误**不会**把账号标为失效，也不会触发登录失效通知；
6. **通知合并（全局、仅不可用）**：
   - 维护一个全局故障周期状态机：以**代理端点配置指纹**（总开关、规范化 `proxy_url` origin、当前 origin 生效凭据指纹）为键，记录 `failing_platforms` 集合、通知阶段（Idle=已武装 / Pending / Consumed）与 `rearm_at`；本轮首次进入失败的平台加入集合，进入 Pending；同一周期内其他平台/房间/重试/探测失败只并入集合，不再产生第二条通知；`proxy_recheck` 不改变指纹也不重置周期；仅平台勾选变化、updater 开关变化不重置周期，也不把“路由重置”当作恢复；**通知防抖动滞回**：集合内所有受影响平台经 `mark_ok` 恢复后不立刻重新武装，而是回到 Consumed 并设置 `rearm_at = now + NOTICE_STABLE_HEALTHY_WINDOW`（默认 300 秒）；稳定窗口内若再次故障，只更新健康/加入集合并重置该窗口，不进入 Pending；窗口连续无失败到期才进入 Idle（已武装），之后的新故障才允许再次通知；只有端点配置指纹变化才能立即清空周期并回到 Idle；幂等 `mark_failure` 不重复广播；**恢复时不另发通知**，只更新健康徽章/事件；
   - 通知内容在**实际发送时刻**按当前仍失败的已勾选平台生成 `ProxyNoticePayload`（`platforms` 升序去重；`error_code` 取代表错误：有 `config_error` 时优先 `proxy_auth_failed`/`proxy_tls_failed`/`proxy_config_invalid`，否则按固定顺序取首个 down 错误 `proxy_connect_failed` > `proxy_rejected` > `proxy_tunnel_failed`；`detail` 可选）；**顶层配置损坏/构建失败即使平台列表为空或仅开启更新器也通过 `mark_config_error(generation)` 进入 Pending，发送 `platforms=[]`、`error_code=proxy_config_invalid` 的一条通知**（UI 显示通用配置损坏指引，不依赖平台健康数组）；若发送前所有故障已恢复/配置已修复，则丢弃 Pending 并静默进入 Consumed/稳定窗口；若某故障平台仅因取消勾选不再走代理且无其他故障且无顶层配置错误，通知按当前无故障可发对象丢弃，但周期保持 Consumed（同一指纹下重新勾选再失败也不重复通知，直至其恢复并经过稳定窗口或指纹变化）；已 Consumed 后新平台故障不重发；
   - **前端就绪握手**：后端提供幂等 `app_ui_ready() -> Result<(), AppError>` 与 `mark_ui_ready()`；前端 `connectNoticeBridge` 在 `onAppNotice` 的 `listen()` Promise resolve 且组件未卸载后通过 `onSubscribed` 回调调用 `appUiReady`（订阅失败不调用，页面仍渲染，由 runtime health/config_error 展示状态），健康 worker 在 ui_ready 前只保留 Pending、不 emit；ready 后且仍有可发故障才发送这唯一一条；`app_ui_ready` 的 IPC 失败记 WARN 并可在下次窗口聚焦/运行时刷新时重试（幂等）；重复调用/页面重载幂等；前端始终未就绪时健康徽章/设置页仍可观测，通知不阻塞核心流程；
   - 默认遵守现有 `notify_error` 开关：worker 消费 Pending 时读取最新 `ui.notify_error`，若为 false 则标记 Consumed 不发送（即使稍后重新开启也不补发），健康徽章/周期仍正确维护；不再按平台/房间单独发代理通知；观看/录制等调用方遇到代理类错误不得再额外发 `view_failed`/`failed` 等逐房间代理通知；
   - 前端 `AppNotice` 新增 `proxy_unavailable` kind（结构化字段 `platforms: Vec<String>`、`errorCode: Option<String>`，`room_id` 为空、`host_name` 为空、`detail` 为可选补充）及中英文 `notice.proxyUnavailable.*` 映射，并纳入 `appNoticeFormat.ts` 的白名单与 `notifyError` 判断；删除恢复通知 kind；
7. **监控集成要求**：
   - 监控循环需抽出可共享的 `Monitor` 句柄（持有 schedule/batches/健康中心并支持命令唤醒/channel）；`on_proxy_route_changed`、健康恢复清理、探测调度都通过句柄在循环内执行；
   - 所有错误分支（抖音关注流、各平台批量检查、单房检查、`check_room_error`、手动房探测降级）必须先拦截代理类错误并交给健康中心，不走风控/登录失效/普通退避分支；
   - 批量/检查在途结果携带平台 epoch/健康代际，切换代理或健康状态重置后丢弃旧路由结果。

### 7.4 会话重试与恢复策略

| 场景 | 代理可重试故障（down） | 配置错误（config_error） | 其它错误/达到上限 |
| --- | --- | --- | --- |
| **监控** | 暂停该平台检查，按 §7.3 探测恢复；不累加退避 | 暂停并只通知一次；等设置变更/重新检测 | 沿用现有退避与错误展示 |
| **录制** | 进入 `waiting_proxy` 等待状态并**一直等待到代理恢复、用户停止、房间删除或应用退出**：保留同一会话（不 finalize、不新建会话、不消耗 `MAX_RESTARTS`/stalled/EOF 预算、不计入失败冷却），FFmpeg 退出后经 `wait_notify`/健康 `mark_ok`/运行时 generation 等唤醒；恢复后重新解析线路并从现有分片编号续录；进入等待时移除 `.ffmpeg.pid`，恢复启动前重新写入；崩溃恢复按无子进程会话收尾并保留已录分片；期间 `RecordingInfo` 用 `waiting_proxy=true`/`waiting_reason` 稳定错误码对外暴露等待状态，界面、任务中心、退出拦截都能显示并可停止 | 同样进入等待并显示具体配置错误，不自动周期重试；用户修改设置/凭据（runtime generation）或取消勾选改直连唤醒重试一次；手动 `proxy_recheck` 在探测成功 `mark_ok` 后唤醒 | 非代理错误沿用现有 `MAX_RESTARTS=3`、延迟与收尾逻辑 |
| **观看** | 自动重连（现有退避 1–8 秒，默认上限 10 次）；未达上限时代理恢复事件仅提前唤醒/缩短当前退避，不重置失败次数；达到上限进入终止 `error` | **立即停止自动重试**（仅 407/TLS/配置损坏），`ViewSlotInfo.error_code` 带稳定代理错误码并显示明确错误与「重试」按钮；修改代理设置/凭据（端点 generation 变化）只重置仍在重试中的槽位计数并唤醒退避，不自动重启已进入终止 `error` 的槽位；`proxy_recheck` 不自动重启已进入 error 的槽位 | 达到上限后槽位显示明确代理/网络/目标错误与「重试」按钮；用户点击 `viewRetry` 重置计数并重启；健康恢复事件不自动重启终止槽位 |
| **弹幕** | 针对代理可重试 `down` 的连接循环新增默认上限 10 次**连续代理失败**（退避 1→30 秒封顶；成功连接一次即清零）；未达上限时健康恢复/路由变化缩短退避并尽快重连；非代理普通断线沿用既有自动重连策略；达到上限进入 `exhausted` 并保存稳定错误码 | **立即停止自动重试**（仅 407/TLS/配置损坏），进入 `config_error` 状态；通过 `DanmakuStatus`/`danmaku://state` 向 UI 提供错误码与状态，提供「重试弹幕」入口；等待修改设置/凭据或重新检测 | 达到上限/配置错误后连接 runner 驻留等待（不退出任务、不 finish writer、不标记 closed），前端持久获取状态并提供 `danmaku_retry`；修改代理设置只重置仍在重试中的计数/退避，不自动唤醒已 stopped/exhausted；录制恢复续录时重置计数并唤醒同一 runner 重建连接；复用原 writer 不产生重复写入 |

**录制等待恢复的时间轴与资源规则**：

- 引入统一的**媒体时间轴** `MediaClock`（模块 `recorder/timeline.rs`）：以第一段 FFmpeg 成功 spawn 的墙钟时刻为媒体 0 点；**实时写入阶段**可用单调墙钟推进临时时间（provisional），但**权威媒体时间以实际落盘的媒体时长为基准**。每次 spawn 形成独立 `interval`（interval_id、wall_start、provisional_media_start、confirmed_media_start）；**watcher 一旦观测到 child 退出（`poll_exit` 返回 Some）或决定主动结束旧 child（stalled 看门狗、画质升级替换）、或代理等待前**，立即停止该 interval 的临时推进，确认旧 child 已退出后测量该 interval 新落盘分片的实际容器/媒体时长，按 `confirmed_media_end = confirmed_media_start + measured_duration` 结束该 interval 并持久化；恢复/续录的下一段从 `confirmed_media_end` 开始，而不是从墙钟累计值开始。`stalled` 看门狗判定无文件增长时应先把临时推进停在最后一次确认增长的时刻（若之后恢复增长则重新起一个临时区间/在退出时按实测校正）。这样：
  - 长等待、stall、建连握手、无媒体输出的失败尝试（即使 FFmpeg 进程仍存活到 `rw_timeout` 30 秒）都不会被计入确认媒体时间；
  - 误差只存在于单个 interval 内的建连/GOP/尾帧缓冲（沿用 R-01 实测 2–5 秒容差），且**每次 spawn 用实测时长重新锚定，不随 respawn 次数累计**；
  - 界面不展示“精确到毫秒”承诺；
- **运行期持久化、sidecar 生命周期与崩溃恢复**：
  - 每场录制在第一次 spawn 前创建 `<录像stem>.timeline.json`（原子写入 + `sync_all`/rename；记录 anchor wall epoch、版本、`intervals[]`：interval id、wall 起止、provisional 起止、confirmed media 起止、实测时长、结束原因、是否已完成测量），进入暂停/恢复/退出检测/实测校正时更新；同时把 `timeline.json` 加入 `filename::recording_stem_in_use` 的受管旁挂扩展列表并计入路径长度预算，避免新录制复用同一 stem；
  - 启动恢复 `reap_orphans`/`recover_parts`/`recover_terminal_session` 在切分/弹幕窗口计算前读取该 sidecar 还原 `MediaTimeline`；最后一个未闭合 interval 若存在分片，按其实际可读时长补齐 `confirmed_media_end`，无法测量则记 WARN 并只对未闭合尾部保持旧行为；缺失/损坏时记 WARN 并退回旧行为（不 panic、不删除已有分片）；`SplitManifest` 增加 `#[serde(default)] media_timeline: Option<MediaTimeline>`（旧 manifest 缺失走旧切片逻辑）；收尾时把时间轴写入 manifest 后，或恢复/空录制清理完成后，删除 sidecar；finalize 失败保留 manifest 时同时保留 sidecar；启动恢复完成/终态清理也清扫遗留 sidecar，绝不影响其他同 stem 正在录制的会话（以会话终态/manifest 归属判断）；
  - `recover_terminal_session` 的单片段恢复与新 `media_timeline` 分支共用媒体窗口语义；`timeline.json` 不进入媒体库列表/合并输入/缩略图扫描，不对外暴露为录像文件；补“等待中崩溃后重启恢复 + 长等待/长 stall 后分段切分/弹幕/ASS/回放索引对齐”测试；
- `RecordWriter` 持有共享 `Arc<MediaClock>`，写入 `t = clock.provisional_media_ms()`（第一段 spawn 为 0，暂停/等待期间 `push` 丢弃消息），并记录当前 interval 边界；**时间轴归一化（finalize 前、崩溃恢复后强制）**：按 sidecar 中 `intervals[]` 的 confirmed 范围重写 JSONL 的 `t`——同一 interval 内保持相对偏移，超出 `confirmed_media_end` 的 stall 尾部消息丢弃，下一 interval 的记录整体平移到其 `confirmed_media_start`；归一化是 ASS 烧录、回放索引、弹幕切片的唯一输入前提，不能把未归一化的 provisional `t` 直接交给后处理；不再以 writer 打开时刻作为 t=0；旧测试/无 clock 的构造路径保留兼容时钟（必要时在测试显式注入固定时钟）；
- **同步更新分割清单/切片/弹幕窗口**：`MediaClock` 的 `wall_to_media_ms` 与反向 `media_to_wall_ms` 基于 confirmed intervals（等待/未确认尾部钳到最近 interval 端点）；`clip_plans` 在规划前把分片 mtime、标题变化时间、now 都经 `wall_to_media_ms` 映射到确认媒体时间（标题变化若落在等待区间则钳到暂停边界并去重，避免产生 0 长度片段），规划得到的边界再通过 `media_to_wall_ms` 生成 `ClipPlan.started_at/ended_at` 墙钟值供历史/UI 使用（禁止把媒体毫秒直接写进数据库时间字段）；`slice_recording_tracks` 对带 `media_timeline` 的 manifest 使用归一化后的 JSONL `t` 与实测容器时长累加出的 `danmaku_windows` 切片，不再把 `clip.started_at*1000 - writer_started_ms` 当切片偏移；若新分支 `danmaku_windows` 缺失/长度不匹配不得回退墙钟切片，应保留主 JSONL/manifest 返回错误以便恢复重试；旧 manifest 保持旧算法；`postprocess`/ASS/回放索引消费归一化后的 JSONL `t`，必须列入回归验证范围（若实现发现边界 bug 才在 2B 适配）；
- **弹幕 writer/RoomConn 状态机**：`Connecting/Connected/Retrying/Exhausted/ConfigError/Closed`；每个房间**只保留一个 runner task**：达到重试上限或配置错误时 runner 不退出、不调用 `RecordWriter::finish()`、不置 `closed`，而是挂起等待 `retry_notify`/路由事件/关闭信号，writer 与 refs 原样保留；这样 `retry_room` 只重置计数/状态并 `notify` 同一 runner，天然单飞，不存在旧任务未退出又 spawn 新任务的双连接；仅 refs 归零的 `Closed`/录制 detach/会话收尾才 finish writer；录制等待时 writer 保留且因 `MediaClock` 暂停不写入，录制恢复续录时重置计数、唤醒同一 runner 重建连接写原 writer，无重复行；runner 意外退出（panic）时通过 `JoinHandle` 状态检测并在下次 `retry_room` 单飞重启，测试覆盖；
- **弹幕状态 IPC**：`DanmakuHub` 在状态/错误码变化时发 `danmaku://state` 事件并支持 `danmaku_status(room_id)` 查询 `DanmakuStatus { roomId, state, errorCode }`，前端据此展示错误与「重试弹幕」入口，不依赖解析本地化错误字符串；详细类型见 262 §2.2；
- **`waiting_proxy` 会话语义、唤醒与计数**：
  - `is_recording()==true`（含等待），防止监控重复开录；
  - `active()` 返回 `RecordingInfo.waiting_proxy=true`、`waiting_reason=Some(<稳定错误码>)`、`waiting_since=Some(<epoch 秒>)`（如 `proxy_connect_failed`/`proxy_tunnel_failed`/`proxy_auth_failed`；只有经 §7.1 端点级确认的 `proxy_tunnel_failed` 进入 waiting，目标级不可达不进入；界面按当前语言本地化，不传本地化文本）；等待期间前端不得把等待时长累计为“已录时长”（按 `waiting_since`/已确认媒体时长冻结或标注“等待代理”）；托盘在 `waiting_count()>0` 时显示“等待代理”状态（仍不阻止休眠），等待状态可见但休眠行为不变；
  - `Active` 记录启动/续录 child 时原子捕获的 `RouteContext`（`runtime_generation` + `health_epoch`）；**进入 waiting 前按当前 `ProxyRuntimeSnapshot`/健康快照判定**：若平台已不代理（总开关关闭/取消勾选/改直连），旧代理错误不再进入 waiting 也不上报健康，转入普通断流续录/失败逻辑（按当前直连路由走原有预算）；若仍走代理但 generation 或 health_epoch 已变（用户已改代理配置或健康状态已推进），**旧 guard 错误不写入当前健康周期**，直接用新路由尝试恢复，新路由失败才按新错误上报/记录新上下文进入等待；同上下文直接进入等待；`ProxyHealthHub` 对当前不在走代理集合或旧上下文的上报 no-op，避免旧 guard 错误为直连平台新建故障/通知；
  - `Active.child: Option<Child>`，等待态为 `None`；`poll_exit`/`stalled`/`kill_and_wait`/`request_stop`/`signal_shutdown_stops`/`shutdown_all` 全部显式处理 None，禁止 unwrap；`Active` 持有 `wait_notify`（或 watch 版本计数）与健康订阅唤醒：`stop`/删除房间/`begin_shutdown`/路由变化/健康 `mark_ok` 都唤醒，检查 stop_reason、room_removed、shutdown 后决定收尾/重试；wait 循环用 `tokio::select!` 在检查前先注册 `notified()` 避免丢唤醒；进入循环前也先检查当前健康是否已 `ok`；
  - `active_count()` 语义固定为**只统计有活动 FFmpeg 子进程的运行中会话**（等待不计入），现有防休眠轮询调用点自动排除等待，等待不阻止系统睡眠；新增 `waiting_count()`；`active_sessions_count() == active_count() + waiting_count()`（等于 active map 总数），`begin_shutdown_if_idle`、任务完成自动退出、关闭弹窗/退出拦截必须使用 `active_sessions_count()`，避免等待会话被当成 0 活跃静默退出；`shutdown_all` 对等待会话不轮询 child，直接以 `app_exit` 收尾；等待会话列入任务中心/关闭弹窗并允许用户停止；应用退出时按 `app_exit` 收尾；
  - 现有 watcher `stalled`/`EOF`/`platform_state`/`respawn` 分支改为返回可区分 `ProxyError` 的结果（不再用 bool 丢错误），在 finalize 前判断代理错误并转 `waiting_proxy`；恢复时若平台明确下播则正常收尾、仍直播则同 session 续录、仍代理失败则继续等待且不消耗预算；无 child 等待态的 stop/删除房间/崩溃恢复/退出路径逐一测试；
  - **恢复预算事务化**：`restarts`/`eof_retries`/`stalls` 等预算不能在任何“spawn 成功但随即代理失败”的恢复尝试中先加后进入 waiting。每次 respawn/恢复尝试前快照预算，只有新 child 实际产出媒体（或持续健康达到阈值）后才提交；进入 `waiting_proxy`、取消/退出、或 spawn 后未产出媒体即因代理失败退出时回滚本次及本次间隔内的临时计数（包括 `replace_respawn_child` 安装时预增的 `restarts` 与 clean-EOF 分支的 `bump_eof_retry`）。从 waiting 唤醒的恢复尝试在产出有效媒体前同样不计预算；补“连续多次恢复均 spawn 成功但代理立即失败 → 仍保持同一 waiting 会话、预算不耗尽”测试；
- 桥错误快照：同一 nonce 后续上游明确成功（CONNECT 200 隧道建立、CONNECT 隧道内收到目标 HTTP 响应、或回退分支收到 2xx/3xx）时按并发序号清除旧错误；绝对地址回退的 4xx/5xx 与任何歧义响应不清除旧错误也不据此上报代理健康；guard 读取发生在退出后、释放 guard 前，避免旧失败误判；guard 释放清理 nonce；
- 不因等待触发失败通知（全局代理不可用通知由健康层负责）；观看代理失败也不得再额外发 `view_failed` 通知，避免与全局通知叠加。

**其他会话与测试口径**：

- 配置错误仅指 `proxy_auth_failed` / `proxy_tls_failed` / 配置损坏；可重试 `down` 包含 `proxy_connect_failed` / `proxy_rejected` / 经端点级确认的 `proxy_tunnel_failed`，观看/弹幕也应自动重试而非立即终止；目标级不可达按普通网络处理；
- `proxy_test` 结果：通用目标（`target_platform=None`）请求 `https://www.gstatic.com/generate_204`，仅 `204` 为 `ok=true`，其他 HTTP 状态返回 `ok=false` + 明确 `error_code`/`status_code`；平台目标（`target_platform=Some`）以该平台匿名轻量 `probe_url` 测试，使用不自动跟随重定向的临时客户端，收到初始任意目标 HTTP 响应（含 3xx/4xx/5xx）即 `ok=true` 并记录 `status_code`/耗时；代理连接失败/TLS/407/拒绝/经端点级确认的 `proxy_tunnel_failed` 返回对应 `proxy_*` 错误码，代理隧道可达但目标无响应/超时返回 `test_timeout`，均 `ok=false`；`message` 不包含任何凭据。凭据优先级与草稿 origin 查询按 §6.2。

> **代理中断期间的直播内容无法拉取，这段内容必然缺失；录制等待恢复后继续同一场会话并保留已有分片。**

---

## 8. 设置界面设计

遵循 [254-设计Token与防回退规范](254-设计Token与防回退规范.md) 与 [SettingsView.tsx](../src/features/settings/SettingsView.tsx) 的现有交互（延迟保存、撤销、搜索定位）。

1. **侧栏入口**：「应用」分组下新增 **`网络与代理`**（`page: "network"`），位于「外观与语言」与「系统」之间；`SEARCH_INDEX` 登记 `set-proxy-enabled`、`set-proxy-url`、`set-proxy-auth`、`set-proxy-platforms`、`set-proxy-updater`。
2. **卡片一 · 代理服务器**（延迟保存）：
   - 「启用代理」开关；
   - 「代理地址」输入框，实时格式提示；占位示例 `http://127.0.0.1:7890` 或 `https://host:port`；
   - 明确说明：仅支持 HTTP/HTTPS 代理与 Basic 用户名密码认证；不支持 SOCKS5/PAC/系统代理导入/Digest/NTLM；应用始终忽略系统环境变量代理；
   - 「测试连接」：选择目标（通用 HTTPS 或任一平台），直接测试表单草稿，不要求先保存；测试请求匿名、不携带平台 Cookie、不上报健康中心；结果显示耗时、status_code 或具体失败原因（407/TLS/拒绝/超时）；通用目标仅 204 算成功，平台目标任意目标 HTTP 响应算代理链路可达（详见 §7.4）；使用已保存密码时按草稿 origin 查 map，不回显/不落盘密码；
   - 当前代理状态徽章：展示顶层 `config_error`（若配置损坏/构建失败）与各走代理平台状态（正常 / 代理不可用 / 需修复配置），并提供「重新检测」按钮触发 `proxy_recheck`（存储地址损坏下直接提示修正设置，不发新通知；地址合法但为构建型 `config_error` 时重检会重建客户端/中转；探测结果返回前保持原状态不闪成正常）；`proxy_rejected` 显示为代理规则/节点拒绝的专门文案并提示检查规则或更换节点/稍后重试；`proxy_tunnel_failed` 显示为代理节点/规则无法建立隧道的专门文案（不提示“目标源站不可用”）；全局通知不随平台数量重复；修改/清除凭据只影响新请求和下次重连，已建立的长连接/FFmpeg 会话沿用旧桥直到会话结束（不中断录制）；
   - **配置损坏恢复**：数据库地址损坏且启用时显示顶层配置错误；总开关关闭时允许将数据库中的历史损坏原值原样保存（用于先关闭代理/保存其他设置），新输入的非法地址仍会提示并拒绝；合法地址即使关闭也规范化并剥离内嵌凭据；重新开启时强制完整校验；
3. **卡片二 · 身份验证**（立即生效，不参与撤销）：
   - 用户名、密码输入框和「保存凭据」按钮；代理地址草稿未保存/非法时禁用「保存凭据」并提示先保存地址，或保存前自动提交地址，避免绑定到旧 origin；
   - 已保存且 origin 匹配当前地址时，密码占位显示「已加密保存」，并提供「清除凭据」按钮；
   - **代理地址 origin 变化并保存后**：运行时旧凭据对新地址失效，显示「代理地址已变更，原凭据不适用于新地址，请重新输入」；保存结果中 `proxyHasAuth=false`、`proxyUsername=""`，不得继续使用旧密码；设置页撤销恢复旧地址后旧 origin 条目仍存在、自动重新生效；地址栏内嵌新凭据保存后撤销同样可恢复旧 origin 条目；「清除凭据」清空全部 origin 条目且需二次确认并提示不可撤销；
   - 密码字段空白时点击保存的语义需固定（禁止空密码保存，只允许显式「清除凭据」）；保存成功后清空密码输入框并刷新只读状态；凭据不进入设置页延迟保存改动计数/撤销。
4. **卡片三 · 平台分流**（延迟保存）：
   - 「全选」「全部直连」和计数（如 `1 / 4 走代理`）；
   - 从 `platforms_list` 动态生成平台列表：平台名、区域标签（海外平台显示「建议代理」）、当前生效状态和开关；
   - 空列表提示：当前没有平台走代理，平台流量将全部直连；开启代理时平台图片仍经本地通道直连（不跟随 WebView 系统代理），检查更新仍按独立开关生效；
   - 说明文案：
     - 未勾选平台始终直连，不受系统/环境变量代理影响；
     - 开着 TUN 或全局 VPN 时，应用无法绕过，请改用规则模式；
     - 修改不中断正在进行的录制；
   - 风险提示：国内平台走海外代理可能降画质、触发账号异地登录提醒；代理工具自动切换节点可能导致部分平台的流地址失效。
5. **卡片四 · 应用更新**：「检查更新也使用此代理」开关（默认关，仅在总开关开启且地址有效时生效；与平台勾选无关），并说明安装包仍由外部浏览器下载。
6. **全局通知映射**：前端 `appNoticeFormat.ts` 增加 `proxy_unavailable` 展示与 `notify_error` 判定；通过 `AppNotice` 的结构化 `platforms`/`errorCode` 参数化显示受影响平台/错误类型；恢复不另发通知，只更新健康徽章/事件；系统通知同样每个故障周期最多一条。

---

## 9. 已知风险与限制

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| 流地址签名绑定出口 IP | 代理工具在解析和拉流之间切换节点，导致拉流 403 | 续录会重新解析；界面提示固定节点 |
| 账号异地风控 | 国内平台经海外 IP 登录或复验，触发安全提醒 | 界面风险提示；默认四平台不推荐代理 |
| TUN / 全局 VPN | 无法保证未勾选平台直连 | 界面说明，建议改用规则模式 |
| 自签证书 HTTPS 代理 | 无法连接 | 本期不支持，错误提示明确指出是证书问题 |
| 取消勾选后的长连接 | 已建立的连接在重连前仍走旧代理 | 界面说明；用户可手动重开观看或弹幕 |
| 代理地址 origin 变化凭据失效 | 用户改地址后需重新输入密码；撤销可恢复旧地址与凭据 | 密文绑定 origin 保留但新地址不使用；保存结果明确提示；避免旧密码发往新主机 |
| 本地中转令牌出现在 FFmpeg argv/env | 本机同用户进程可读取并借用户代理访问任意公网目标（残余风险，非目标白名单） | 上游真实密码不落命令行/日志；桥拒绝回环/链路本地/私有/组播目标及非规范本机字面量；日志脱敏；文档不夸大令牌隔离能力，必要时按会话绑定目标 authority |
| 环境变量代理被永久忽略 | 依赖终端 `HTTPS_PROXY` 启动的用户升级后需手动配置 | 更新说明与服务重启说明中明示（已确认的口径） |
| 代理认证失败误判为平台故障 | 登录态或账号被错误处理 | 代理错误保留独立错误码，不归入风控/登录失效；账号状态保持不变 |
| 凭据 map LRU 淘汰 | 保存超过 8 个 origin 后最久未用条目被淘汰，撤销回该旧地址仍需重输密码 | 不淘汰当前 origin；地址切换带入新 origin 的同一事务保护新旧 origin 供本次撤销；UI/文档说明上限行为，测试 LRU 与撤销边界 |
| 通知周期被平台勾选变化重置/部分域名阻断导致反复通知 | 同一代理故障期间反复改勾选，或 API 放行但 CDN 阻断导致健康反复 ok/down，重复通知 | 通知周期只按端点配置指纹变化或稳定健康窗口到期重新武装（默认 300 秒，窗口内再故障不重复通知）；平台/updater 变化不重置、路由重置不等同恢复；恢复探测必须同时验证固定 probe 与 failed_authority |
| 成功响应未清除故障/诊断副作用 | 探针恢复但真实请求成功仍显示 down；诊断请求刷屏；旧请求成功/失败污染新健康 | `ReportHealth` 路径仅对可判定隧道已建立的 HTTP 响应调用幂等 `mark_ok_at`（校验 generation+health_epoch+failed_authority）；`Silent` 不报；原始 CONNECT 诊断/端点验证 1–2 秒单飞聚合、不递归上报；旧 epoch 结果 no-op；`proxy_recheck` 探测成功前保持原状态 |
| CONNECT 5xx/死节点被当普通网络错误 | 代理节点返回 502/503/504，探测判可达，录制耗尽重启预算并收尾，无通知 | `proxy_tunnel_failed` 经平台控制面验证区分端点级/目标级；端点级进入 down、探测和 `waiting_proxy`；目标级才按普通网络 |
| HTTP 拉流经桥的上游 407/4xx/5xx 与源站响应混淆 | 抖音 HTTP FLV/HLS 经绝对地址转发时，代理错误被当源站错误或源站 403/404 被误判代理 Down，407 透传给 FFmpeg 造成本地重试循环 | 桥对 HTTP 目标默认 CONNECT-first，仅 405/501 回退绝对地址；排除/回退分支拦截 407→502+auth_failed，其余 4xx/5xx 不判代理 Down；CONNECT 5xx 走统一端点验证 |
| MediaClock 把无媒体 stall/失败尝试计入媒体时间 | 代理中断后 FFmpeg 存活到 rw_timeout 30 秒，恢复后弹幕/切片整体偏移且随 respawn 累计 | 以实测分片媒体时长锚定 confirmed timeline，suspend 时按实测结束 interval 并重写 JSONL；长 stall/失败尝试/等待均不计入，仅保留单 interval 2–5s 校准误差 |
| 图片代理白名单/重定向遗漏 | 开启代理后所有平台图片走 `/p`，任一 CDN host 漏配或 302 导致未勾选平台图片也失效 | 逐跳白名单的手动重定向（最多 3 跳）；真实四平台图片样本回放测试作为门禁；区分 host 未登记与上游失败日志 |
| 配置损坏后无法通过界面关闭代理 | 启用+非法地址被校验拒绝，用户无法保存关闭开关 | 总开关关闭时跳过地址格式强制校验（保留原值），开启时才强制校验 |

---

## 10. 全面自查清单

| # | 盲区 | 闭环方式 |
| --- | --- | --- |
| 1 | 未勾选平台/总开关关闭被环境变量劫持 | 直连客户端无条件 `.no_proxy()`；子进程清空 8 个代理环境变量 |
| 2 | 回环 HLS/本地缩略图被转发或改写进代理 | `no_proxy` 排除回环；前端只改写绝对远端 http(s) 且显式排除回环；中转拒绝回环目标 |
| 3 | FFmpeg 不支持 `https://` 代理及 IPv6 代理 | 经本地中转完成外层 TLS；不支持直接的地址形式统一走中转 |
| 4 | 代理密码出现在命令行、日志或新主机 | 带凭据强制经中转；落盘加密；按 origin 分条保存并与当前地址匹配；清除凭据二次确认；统一脱敏 |
| 5 | FFmpeg 不主动携带代理凭据 | 中转返回带 `Proxy-Authenticate: Basic` 的 407 挑战；真实 FFmpeg 集成测试覆盖 |
| 6 | HLS 持久连接把后续明文请求原样转发 | 中转逐个请求解析，强制请求/响应 `Connection: close` |
| 7 | 改代理时中断进行中的录制 | 会话持有中转引用，旧中转随最后一个会话释放；配置变化不影响在跑会话 |
| 8 | 退出时中转先关，导致 FFmpeg 被误判异常 | 先停会话，再关所有中转并关闭在途连接 |
| 9 | 弹幕 WebSocket 不认代理 | 统一 `ws_connect`，直连和代理共用同一连接类型 |
| 10 | 无声切换弹幕 TLS 栈导致握手回归 | 四平台默认保留现状 `NativeTls`；用测试根证书覆盖 NativeTls/ Rustls |
| 11 | 认证模块自建客户端绕过代理 | 统一迁入按平台和画像取客户端；全部 `.no_proxy()` |
| 12 | 按网址推断平台失效导致静默直连 | 改为显式平台路由，删除旧函数，漏改即编译失败 |
| 13 | 直连调用点绕过代理错误分类/体积限制 | `PlatformHttp` 保留完整 API；自定义 `.send()` 统一错误映射与参数 |
| 14 | 热更新后复用旧客户端或旧缓存 | `PlatformHttp` 每次解析当前客户端；broker epoch 丢弃旧结果；录制复核代际 |
| 15 | 图片跟随系统代理，违背「不勾即直连」 | 开启代理功能后所有平台图片走本地通道，按平台路由；启动快照到齐前不渲染远端图片 |
| 16 | 图片通道被大量头像压垮 | 并发上限、等待队列上限/超时、在途合并、有界缓存、失败不重试 |
| 17 | 图片白名单/Referer 配置遗漏导致 403 | 用真实四平台头像/封面/动图表情核对白名单与请求头；本地缩略图不改写 |
| 18 | 切代理后复用旧 CDN 地址或卡在旧退避 | 按平台清缓存、broker 失败冷却、监控退避和录制冷却；录制等待状态唤醒 |
| 19 | 代理恢复后监控仍卡在长退避 | 平台健康探测，恢复即清 broker/monitor/recorder 退避并错峰检查 |
| 20 | 代理故障误标账号失效 | 代理错误保留独立错误码与网络语义，不触发登录失效通知 |
| 21 | 代理错误只能显示泛化 FFmpeg 退出码 | 中转记录上游错误快照，会话映射结构化代理错误并显示可操作提示 |
| 22 | 407/TLS 配置错误持续请求探测、刷通知 | 配置错误只通知一次、停止周期探测，等改设置/凭据或手动重新检测 |
| 23 | 多平台故障造成通知刷屏 | 全局故障周期合并，每周期最多 1 条不可用通知；恢复不另发通知只更新界面 |
| 24 | 录制代理中断直接 finalize 并耗尽重启预算 | `waiting_proxy` 等待状态，不 finalize/不消耗预算，恢复后同会话续录；等待期间移除 pid、暂停弹幕时间轴，IPC 暴露等待状态 |
| 25 | 观看/弹幕达到重试上限后无明确错误与重试入口 | 可重试故障自动重试达上限后显示具体代理错误和手动重试入口；配置错误立即停止并提示重试 |
| 26 | 密码进入设置撤销流程导致撤销失效 | 凭据独立命令立即生效，不进入 `Settings`；按 origin 分条保存、内置新凭据也保留旧 origin 条目供撤销恢复；清除凭据清空全部并二次确认；草稿地址未保存时禁用保存凭据 |
| 27 | 前端把数组字段误判为已修改，导致无谓热更新 | 前端按内容比较；后端自行计算差异；只读字段不参与脏计数 |
| 28 | 损坏的数据库代理配置导致启动崩溃 | load 校验并 WARN；启用状态非法配置进入 Fail-Closed `config_error` 不 panic、不直连；客户端构建失败同上 |
| 29 | 监控句柄/健康状态无法跨模块访问 | 抽出 Monitor 句柄与共享健康中心/事件订阅，命令与录制可访问 |
| 30 | 代理总开关/空平台/更新器优先级不清 | 明确优先级矩阵并在 UI、测试和 runtime info 中体现 |
| 31 | 测试修改全局状态互相干扰/无法注入自签根 | 代理管理器独立实例；NativeTls/Rustls 都能注入测试根证书；环境变量子进程隔离 |
| 32 | 平台注册表域名遗漏导致诊断错误 | 注册表覆盖 ttwid.bytedance.com 等全部生产域名并有单测 |
| 33 | 默认端口 `:80`/`:443` 被 `Url::port()` 误判为缺端口 | 基于原始 authority 判断显式端口；统一 origin 规范化（默认端口省略）；测试默认端口/IPv6 |
| 34 | 无密码 HTTP 代理直连 FFmpeg 无法识别代理错误 | 所有走代理的录制/观看统一经本地中转，结构化错误快照 + waiting_proxy |
| 35 | 共享中转错误快照跨会话/过期污染 | 每 guard 独立会话 nonce，桥按 nonce 记录错误；guard 只读本次错误，释放清理/TTL |
| 36 | 监控关闭/无房间/故障首现于认证或观看时漏通知/漏探测 | 独立 proxy health worker + 统一上报矩阵（平台 API/认证/弹幕/录制观看上报；图片/更新器/测试不上报） |
| 37 | 认证/更新器/自定义 `.send()` 绕过代理错误分类 | 所有 HTTP 出口统一 `map_reqwest_error`/`classify`，认证错误不转 `User`；补各模块 407/TLS 测试 |
| 38 | 中转外层 TLS 与 reqwest 信任根不一致 | 统一生产使用 `rustls-platform-verifier`；`TlsRoots::Custom` 用 DER 列表同时构造 reqwest/rustls/native-tls 测试根 |
| 39 | 长等待恢复后弹幕时间轴错位/等待状态缺少 IPC | 媒体时间按 confirmed interval 归一化；`RecordingInfo.waiting_proxy`/`waiting_reason`/`waiting_since`；等待 UI 冻结时长、托盘显示“等待代理”；补对齐与崩溃恢复测试 |
| 40 | 图片 http/协议相对地址重定向失败或快照获取失败回退直连 | 请求前规范化升级为 https；快照失败占位重试不回退原始远端 URL；图片失败不触发代理通知 |
| 41 | 配置错误在观看/弹幕仍重复重试 | `config_error` 立即停止自动重试，仅显示明确错误与手动重试；`down` 才按上限自动重试 |
| 42 | `Cargo.lock`/通知/AppNotice 契约边界不清 | 明确新增直接依赖不改变包版本但更新根包依赖边；仅 `proxy_unavailable` 全局单通知（结构化 platforms/errorCode）；移除恢复通知 kind |
| 43 | 损坏/非法地址被降级成直连泄露 IP | `proxy_enabled=true` 且受影响平台/更新器存在时进入 Fail-Closed `config_error`，不发起网络请求，直到修正设置 |
| 44 | 时间轴只扣 waiting 段，仍含 stall/建连/失败尝试/respawn 空窗 | `MediaClock` 以实测落盘媒体时长锚定 confirmed interval；stall 停止临时推进、suspend 时实测校正；JSONL 归一化后再供切片/ASS/回放，测试长 stall 与多次 respawn 不累计漂移 |
| 45 | 弹幕重试上限关闭 writer，导致录制恢复无法复用 | 单 runner 驻留 Exhausted/ConfigError，不 finish writer/不 closed；RoomConn 保持可重试，retry_room/录制恢复 notify 同一 runner 写原 writer |
| 46 | 代理策略拒绝/节点切换无法自动恢复 | `proxy_rejected` 归为可重试 `down` 走 15/30/60s 探测；`config_error` 仅 407/TLS/配置损坏 |
| 47 | 启动即故障时唯一通知在 WebView 监听器挂载前丢失 | 新增 `app_ui_ready` 握手，health worker 暂存待发通知，`connectNoticeBridge` 订阅 resolve 后标准调用；恢复/无对象丢弃 |
| 48 | 手动重检失败重复发不可用通知；构建型配置错误重检无法恢复 | `proxy_recheck` 保持状态直到探测成功且不重置通知周期；同配置重复失败静默；地址合法但构建失败时重检先以同指纹重建客户端/中转，成功清除顶层错误；通知重新武装需稳定健康窗口（默认 300 秒） |
| 49 | 统一错误映射仍分“自动上报/手动上报”两套 | 单一 `map_reqwest_error(..., ErrorReporting)` 入口；PlatformHttp/认证 ReportHealth，探测/测试/图片/emote/updater Silent；幂等去重 |
| 50 | 运行时事件载荷携带 token/依赖监控持有 StreamServer；`proxy_test` ok 标准模糊；同 generation 旧健康快照乱序 | `proxy_runtime_get` 返回完整 info（含 healthRevision），事件只发不含 token 的 `ProxyRuntimeUpdate`（含 healthRevision）；前端按 `(generation, healthRevision)` 合并/重拉/丢弃旧回包；`proxy_test` 通用目标要求 204、平台目标不跟随重定向收到任意初始响应（含 3xx）即可 |
| 51 | 1A 给 `AppNotice`/`RecordingInfo` 加字段导致 2A/2B 文件结构体字面量无法编译 | 1A 机械补全所有构造点或提供构造器/默认字段；262 所有权明确 1A 对相关文件仅做字段适配，后续阶段再增量修改 |
| 52 | 等待中崩溃后只有内存时间轴，重启恢复仍错位 | 录制期 sidecar `<stem>.timeline.json` 持久化暂停区间并加入 filename 受管旁挂/长度预算；恢复流程读取还原；SplitManifest 增加可选 media_timeline 兼容旧数据；按终态/manifest 生命周期清理 sidecar |
| 53 | `active_count` 语义改变导致等待会话被当 0 活跃自动退出或阻止休眠 | `active_count()` 只统计运行中 FFmpeg（防休眠/托盘自动排除等待）；`waiting_count()`/`active_sessions_count()` 用于退出拦截/自动退出/`begin_shutdown_if_idle`；等待任务允许停止并按 app_exit 收尾 |
| 54 | 弹幕达上限停止后无法安全重建或重复写入 | 单 runner task 在 Exhausted/ConfigError 驻留不退出、不 finish writer/不 closed；retry_room 重置并 notify 同一 runner，天然单飞；仅 Closed/detach 才 finish；恢复续录写原 writer 无重复行 |
| 55 | 中转先失败后成功，旧错误快照让后续无关退出误判代理故障 | 同一 nonce 明确上游成功（CONNECT 200、CONNECT 隧道内目标响应、回退分支 2xx/3xx）时按并发序号清空旧错误；绝对地址回退的歧义 4xx/5xx 不清除也不上报代理健康；guard 退出后读取错误再释放 |
| 56 | 启动通知握手幂等/前端未 ready；通知周期被平台勾选/updater 变化重置；部分域名阻断导致反复通知 | connectNoticeBridge 订阅 resolve 后 onSubscribed 调幂等 app_ui_ready；ready 前 Pending，恢复/无对象丢弃并 Consumed；周期只按端点指纹变化或稳定健康窗口（默认 300 秒连续健康）重新武装；平台/updater 变化不重置、路由重置/单次恢复不立即武装 |
| 57 | 损坏配置只在平台健康数组显示，空平台/仅 updater 无法观测 | `ProxyRuntimeInfo`/`ProxyRuntimeUpdate` 增加顶层 `config_error`；启用即校验，非法返回 proxy_config_invalid 并阻断受影响流量；`proxy_recheck` 不探测重复通知 |
| 58 | 凭据 map 草稿查询/LRU/损坏修复边界不清 | proxy_test 按草稿 origin 查 map 不泄露；LRU 保护当前 origin 及本次切换前旧 origin；普通保存不改损坏密文，显式 set/clear 修复/清空；clear 全部二次确认 |
| 59 | 跨阶段文件/模块所有权遗漏（MediaClock、recovery 测试、postprocess/replay_index 验证、app_ui_ready） | 262 明确新增 `recorder/timeline.rs`、`proxy/diagnose.rs`、构造点适配（含 ViewSlotInfo/AppNotice/RecordingInfo）、测试/验证文件与命令契约 |
| 60 | proxy_rejected 单平台隔离/通知文案 | 按平台健康状态隔离；其他平台继续正常；错误文案区分为代理规则/节点拒绝；节点切换后 probe 恢复 |
| 61 | reqwest 分类无法通过 hyper-util 获取 CONNECT 状态码/阶段；重定向后诊断错目标；HTTPS 源站 407 误判；CONNECT 5xx 被一律降级普通网络 | 移除 hyper-util；`proxy::diagnose` 使用 `err.url()` 实际失败 URL 复判；按 scheme 区分 407；CONNECT 5xx/畸形/EOF/超时先记 `proxy_tunnel_failed`，经 `verify_endpoint_control` 验证端点级/目标级后分类；桥/WS 同规则；`map_reqwest_error`/`map_proxy_error`/`verify_and_map_tunnel` async；测试覆盖重定向、HTTPS 源站 407、死节点 502、目标级 502 |
| 62 | 设置与凭据写入非原子、损坏配置启用后无法关闭修复、LRU 切 origin 丢旧凭据 | settings+auth 单事务写入并在写锁内 apply；代理关闭时保存跳过地址强制校验；损坏密文在显式凭据写入前保持原样；LRU 同时保护当前与本次原 origin |
| 63 | 成功请求不恢复健康/恢复后迟到旧结果污染；桥/WS 错误绕过统一映射 | `ReportHealth` 可判定隧道已建立的响应按完整 `RouteContext`（generation+health_epoch）幂等 `mark_ok_at`，且受 `failed_authority` 约束；`map_reqwest_error`/`map_proxy_error`/`verify_and_map_tunnel` 统一分类上报；桥成功按并发序号清旧错误；Silent 不上报；外层 timeout 改可诊断包装 |
| 64 | MediaClock sidecar 命名占位/清理/切片算法与观测误差未闭环；stall/失败尝试被计入媒体时间 | `.timeline.json` 保存 confirmed/provisional interval 映射并加入 filename 受管旁挂/长度预算；每次 suspend 实测分片媒体时长并校正，JSONL 归一化后才用于切片/ASS/回放；新切片实测媒体窗口缺失不回退墙钟；按 R-01 校准单 interval 容差（上限 5s），覆盖长 stall/长等待/多次 respawn 扣除且不累计 |
| 65 | waiting 无 child 时 stop/remove/shutdown/shutdown_all 无法唤醒或会 panic | `Active.child: Option<Child>` + wait_notify；stop/删房/shutdown/路由/健康 ok 唤醒 select；dispatch_* 全处理 None；shutdown_all 等待会话直接 finalize；typed respawn/platform_state 保留代理错误 |
| 66 | 弹幕重试没有前端状态通道且任务重启竞态 | 单 runner 驻留 Exhausted/ConfigError；新增 `DanmakuStatus` IPC 与 `danmaku://state` 事件及 `danmaku_status` 查询；retry_room 唤醒同一 runner；RecordWriter 共享 MediaClock 暂停时丢弃消息 |
| 67 | 观看代理失败仍发逐房间通知、错误无稳定码、guard 读取时机不清 | 代理类 view 失败抑制 `view_failed`；`ViewSlotInfo.error_code` 暴露稳定码；FFmpeg 退出/超时先读 guard.last_error 再 teardown 并 ReportHealth；配置变化仅重置重试中槽位 |
| 68 | 通知周期/健康状态机对平台开关、重检、早到恢复、notify_error 组合不严密 | fingerprint+failing_platforms 状态机；通知内容发送时按当前失败平台生成；路由 reset 不算恢复；recheck 探测成功前保持状态；notify_error=false 消费不补发；app_ui_ready 在订阅 resolve 且未卸载后触发 |
| 69 | 启动时账号循环早于代理应用；Mock 回环目标与 NoProxy/桥拒绝规则冲突 | 设置/凭据加载后、任何账号维护循环前应用 ProxyManager；测试使用非回环合成域名由 127.0.0.1 Mock 代理应答，不绕过生产 NoProxy/桥目标校验 |
| 70 | proxy_test 凭据来源/错误码与健康探测结果应用边界不清 | 内嵌 > 显式 password > use_saved_password(草稿 origin map) 优先级；通用/平台判定与 test_unexpected_status/test_timeout；探测用 Silent 分类后 worker 显式 mark_failure/mark_ok，不递归 |
| 71 | HLS 多连接并发时较早成功的请求误清同 nonce 较新失败快照 | 每次上游尝试记录 start_seq，成功只清 `seq < start_seq` 的旧错误；并发失败保存在 guard.last_error；仍按 guard 释放清理/TTL |
| 72 | 进入 waiting 瞬间配置已变直连或健康事件已错过，导致永久等待；旧 guard 为直连平台重建故障；已消耗预算未回滚 | Active 记录完整 RouteContext（generation+health_epoch）；进入等待前若平台已直连则不进入等待走普通断流，若上下文已变则旧错误不写当前健康并按新路由尝试/上报后再等待；非走代理平台/旧上下文 mark_* no-op；端点级确认的 `proxy_tunnel_failed` 进入等待、目标级不进入；restarts/eof_retries/stalls 事务化，未产出媒体就因代理失败退出时回滚 |
| 73 | MediaClock 仅覆盖 waiting 段；stall/画质升级/失败尝试偏移；媒体边界写错数据库时间/缺失窗口错切 | confirmed interval 以实测分片时长锚定；stall 停止临时推进、每次 suspend 实测校正；wall↔media 双向映射基于 confirmed intervals，ClipPlan 存墙钟；新 manifest 窗口缺失保留主轨与清单重试，不回退旧切片；测试多次 respawn 不累计偏移 |
| 74 | 启动期健康未暂停监控/开录代理错误耗冷却；图片配置损坏降级直连；未知平台保存策略不一致；探针目标不全/普通错误判失败 | monitor 跳过 down/config_error 平台；代理开录错误 count 0；图片 `/p` Fail-Closed、逐跳白名单重定向、只缓存最终 200、u 单参数；保存拒绝未知 ID/load 过滤；探测覆盖固定 probe 与 failed_authority、关闭自动重定向；探测遇到 `proxy_tunnel_failed` 视为端点级失败，普通错误仅按明确规则恢复；凭据变更不追溯已建长连接已在 UI/文档说明 |
| 75 | 配置切换后在途旧请求/旧 WS/旧 FFmpeg guard 的迟到错误污染新配置健康或通知周期 | 所有请求/WS/FFmpeg/观看/弹幕原子捕获 `RouteContext`（generation+health_epoch）；统一映射与健康中心同时校验二者，旧上下文 no-op；旧配置错误降级普通错误/由上层按新路由重试，不写健康、不重置新周期、不触发 `config_error`/`waiting_proxy` |
| 76 | 代理节点返回 CONNECT 502/503/504 被判普通网络错误，探测反而 mark_ok | `proxy_tunnel_failed` 经平台控制面验证区分端点级/目标级；端点级进入 down/探测/waiting；探测自身 CONNECT 5xx 直接失败；目标级才普通网络 |
| 77 | HTTP 拉流经本地桥绝对地址转发时代理错误与源站响应混淆、407 透传给 FFmpeg | HTTP 目标默认 CONNECT-first；仅上游 405/501 回退绝对地址；407 拦截为本地 502+auth_failed；回退分支 4xx/5xx 不判代理 Down、不清错误快照、不作为健康恢复依据 |
| 78 | 健康状态无独立 epoch，恢复后旧请求/旧探测迟到失败重新标 Down 或新失败被旧成功清除 | 每平台 `health_epoch` + 全局 `health_revision`；请求/WS/guard/探测捕获完整 RouteContext；mark_*_at 同时校验 generation+health_epoch；事件/快照携带 revision，前端丢弃旧回包 |
| 79 | `MediaClock` 以进程存活墙钟为基准，stall/建连/失败尝试计入媒体时间并累计 | confirmed interval 以实测分片媒体时长锚定；stall 停止临时推进；suspend 时实测校正并写 sidecar；JSONL 在切片/ASS/回放前强制按 confirmed 区间归一化（丢弃超出 confirmed 尾部的消息、下一段平移） |
| 80 | `route_context` 与 `http_client` 分开解析，热更新时请求与分类上下文错配 | `resolve_http`/`resolve_updater` 在同一快照原子返回 `(Client, RouteContext)`，所有发送出口只使用该结果 |
| 81 | 重定向后诊断仍打原 URL 导致漏判；HTTPS 源站 407 被误判为代理认证失败 | 诊断用 `err.url()` 实际失败 URL；`map_proxy_response` 按 scheme：HTTP 目标 407 才可能是代理认证，HTTPS 目标 407 按源站响应并 mark_ok |
| 82 | 录制恢复尝试在进入 waiting 前已消耗 restarts/eof 预算，反复唤醒后耗尽 | 恢复预算事务化：spawn 后产出有效媒体/持续健康才提交，进入 waiting/代理立即失败时回滚 replaced child 预增计数与 clean-EOF 预增计数；测试多轮 spawn 后立即失败不耗尽预算 |
| 83 | 单一 probe_url 无法发现按域名/规则部分阻断，健康抖动、通知反复 | 记录 `failed_authority`；恢复探测同时验证固定 probe 与 failed_authority；普通成功仅匹配失败域时清除；通知恢复后需稳定健康窗口（默认 300 秒）才重新武装 |
| 84 | 图片通道白名单/禁止重定向过脆，漏配 host 或 CDN 302 导致全平台图片失效 | 关闭自动跳转但手动逐跳校验跟随最多 3 跳（同一白名单/长度/字节上限）；真实四平台图片样本回放测试作为门禁；统一 PlatformImage 入口 |
| 85 | 走代理 reqwest 客户端附 loopback NoProxy，目标/重定向到本机时绕过代理直连 | 走代理客户端移除 NoProxy；自定义 redirect policy 拒绝回环/私网/非规范字面量/userinfo；直连客户端保留 .no_proxy；测试重定向到 127.0.0.1 不命中本地服务 |
| 86 | L1 短链用 `.ok()?` 吞掉代理错误，room_add 退化为“无法识别输入”且无健康上报 | `expand_short_link` 改 `Result<Option<String>, PlatformError>`，`room_add` 透传；审计 `ensure_ttwid` 等 `.ok()` 调用点；补代理失败添加房间测试 |
| 87 | 顶层构建型 `config_error` 无法通过 `proxy_recheck` 重建清除（空平台/仅 updater 更无探测目标） | 地址合法时重检在写锁下以同指纹重建客户端/中转，成功清除顶层错误后再探测；失败保持错误且不重置通知周期 |
| 88 | 总开关关闭时图片“全部直连”与“WebView 保持现状”口径矛盾；`filename.rs` 所有权遗漏；等待状态展示失真 | 统一口径：总开关关闭仅保证应用自建通道直连，WebView 图片可跟随系统代理；262 将 `filename.rs` 纳入 2B；`waiting_since`/托盘等待状态/healthRevision 纳入 UI 契约 |

## 11. 修订记录

| 版本 | 日期 | 内容 |
| --- | --- | --- |
| v1 | 2026-12-17 | 初版设计 |
| v2 | 2026-12-17 | 按代码审计修订：改为显式平台路由；子进程代理环境统一清理；FFmpeg 代理参数先异步取得；弹幕连接类型统一；中转支持 407 挑战并逐请求解析；凭据改为独立命令；开启代理功能后图片全部走本地通道；新增平台级代理健康探测、通知合并与续录策略；补充能力边界与已知风险 |
| v3 | 2026-12-17 | 按第二轮代码审计与产品确认修订：明确仅 HTTP/HTTPS + Basic 认证及非目标；总开关/空平台/更新器优先级矩阵；环境变量代理永久忽略；凭据绑定 origin、改地址清凭据；407/TLS 配置错误停止周期探测只通知一次；全局合并通知每故障周期最多不可用/恢复各一条；录制 `waiting_proxy` 同会话续录并清理 broker/监控/录制状态；观看/弹幕自动重试上限与明确错误/手动重试；修复 Monitor 句柄、健康状态共享、错误码传递与中转上游错误快照；修正 reqwest 环境代理、弹幕 TLS 现状、平台探测地址与 ttwid 域名；图片通道补充启动门禁、回环判定、白名单与缓存代际、release 常驻服务；补充大规模自我检查与测试要求 |
| v4 | 2026-12-17 | 按第三轮审查补充：修正默认端口校验（原始 authority 判端口、默认端口规范化）；凭据 origin 失效但保留密文以兼容撤销，草稿地址未保存禁用保存凭据；所有走代理 FFmpeg 统一经中转并补每会话 nonce 错误快照；录制等待时间轴暂停/恢复、pid/崩溃恢复、`RecordingInfo` 等待字段；健康上报矩阵与独立 proxy health worker；配置错误观看/弹幕立即停止重试；统一 HTTP 出口错误映射；生产 TLS 统一 `rustls-platform-verifier` 与双 TLS 测试根；图片地址规范化/快照失败 Fail-Closed/不上报健康；全局仅保留 1 条 `proxy_unavailable` 通知（结构化 platforms/errorCode），恢复不另发通知；补全相关自查与测试要求 |
| v5 | 2026-12-17 | 按第四轮审查补充：损坏代理配置启用时 Fail-Closed；凭据改为按 origin 分条加密保存、清除全部并二次确认，内嵌新凭据也不丢旧 origin 供撤销；统一 `MediaClock` 覆盖所有 FFmpeg 空窗并更新切分清单/ASS/回放索引；明确 waiting 会话 `is_recording`/`active_count`/`waiting_count`/防休眠/退出语义与 stalled/EOF 分支；弹幕达上限不关闭 RecordWriter；`proxy_rejected` 改可重试 down，config_error 仅 407/TLS/配置损坏；`app_ui_ready` 握手保证启动通知不丢；`proxy_recheck` 不重置通知周期；单一 `map_reqwest_error(reporting)` 入口；事件载荷改为不含 token 的 `ProxyRuntimeUpdate`；`proxy_test` ok 语义；桥并发上限/溢出不误报健康；`proxyPlatforms` 保存校验等 |
| v6 | 2026-12-17 | 按第五轮审查补充：明确 1A 新 IPC 字段对全部结构体构造点的机械适配；新增录制期 `.timeline.json` sidecar 持久化、启动恢复读取、`SplitManifest` 兼容与清理，并把 `MediaClock` 归属 `recorder/timeline.rs`；区分 `running_count`/`waiting_count`/`active_sessions_count`，等待计入退出拦截/自动退出但不阻止休眠；RoomConn 显式状态机/Exhausted 不 finish/single-flight retry；桥成功清除 per-nonce 旧错误；通知周期仅按端点配置指纹重置、`app_ui_ready` 幂等/未就绪可观测；顶层 `config_error` 可观测与损坏配置行为；凭据 LRU/草稿 origin 查询/损坏覆盖/clear 口径明确；`proxy_rejected` 单平台隔离文案；补充 51–60 项自查与对应测试 |
| v7 | 2026-12-17 | 按第六轮代码级审查补充：确认 `hyper-util::TunnelError` 私有且无状态码，移除该直接依赖，改用 `proxy::diagnose` 原始 CONNECT 复判 reqwest 失败阶段（async 映射）并把桥/WS 统一为 4xx→`proxy_rejected`、5xx→普通网络（HTTP 目标只探测代理连通/外层 TLS）；新增 `map_proxy_error`/成功响应 `mark_ok` 与 generation 防陈旧错误污染；设置与凭据单事务、关闭代理可保存损坏地址、损坏 map 保留、LRU 保护新旧 origin；细化 `MediaClock` 首次退出即暂停/覆盖画质升级/sidecar 生命周期/双向映射/切片窗口算法/实测容差；`waiting_proxy` 的 `Option<Child>`、route_generation 竞态处理、唤醒信号、typed respawn/platform_state、`active_count` 语义与 `shutdown_all`；弹幕单 runner 驻留 + `DanmakuStatus`/事件 IPC；观看抑制逐房通知与 `error_code`；通知周期状态机与发送时聚合、`connectNoticeBridge` 订阅回调；设置前配置应用、监控跳过故障平台、图片通道 Fail-Closed/只缓存成功、并发错误快照清理、Mock 测试非回环合成域名；补充 61–75 项自查 |
| v8 | 2026-12-17 | 按第七轮架构/代码审查补充：`proxy_tunnel_failed` 改为经平台控制面验证区分端点级/目标级，端点级进入可重试 `down`、探测与 `waiting_proxy`，探测自身 CONNECT 5xx 直接失败；HTTP 拉流桥默认 CONNECT-first、仅 405/501 回退绝对地址，回退分支拦截 407 且其余 4xx/5xx 不判代理 Down；健康中心新增 `health_epoch`/`failed_authority`/`healthRevision`，标记接口同时校验 runtime generation 与 health epoch，恢复探测验证固定 probe 与失败目标，通知恢复后加入 300 秒稳定健康窗口滞回；`resolve_http`/`resolve_updater` 原子返回客户端与完整 `RouteContext`；重定向诊断改用 `err.url()`、407 按 scheme 区分；`MediaClock` 改为以实测分片媒体时长锚定 confirmed interval，stall/失败尝试不计入，JSONL 归一化后供切片/ASS/回放；录制恢复预算事务化并回滚进入 waiting 前的预增计数；图片通道改为逐跳白名单的手动重定向并加真实样本门禁；走代理客户端移除 loopback NoProxy 并加 redirect policy；L1 短链透传 `PlatformError`；`proxy_recheck` 支持同指纹重建修复构建型配置错误；统一总开关关闭时图片口径、等待展示 `waiting_since`/托盘等待态；补充 76–88 项自查 |