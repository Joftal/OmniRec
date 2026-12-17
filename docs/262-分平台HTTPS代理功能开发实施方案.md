# 分平台 HTTPS 代理功能开发实施方案

> **状态**：待确认 v8（已按第七轮架构审查补充） · **适用基线**：`8432c74` · **架构设计文档**：[261-分平台HTTPS代理架构设计文档](261-分平台HTTPS代理架构设计文档.md)

---

## 1. 分批规划与文件所有权

### 1.1 阶段依赖

```mermaid
flowchart LR
  P1A["Phase 1A: 契约、代理核心、健康中心、子进程环境"] --> P1B["Phase 1B: 显式路由迁移、Monitor 句柄、broker 接口"]
  P1B --> P2A["Phase 2A: 认证、更新、监控探测与全局通知"]
  P1B --> P2B["Phase 2B: 录制等待恢复、观看/弹幕重试、统一建连"]
  P1B --> P2C["Phase 2C: 图片通道、命令、启动退出、运行时事件"]
  P2A --> P3["Phase 3: 前端设置页、图片接入、通知/重试 UI"]
  P2B --> P3
  P2C --> P3
  P3 --> P4["Phase 4: 双端门禁与真机验收"]
```

**分批原则**：

- 1A、1B 串行，负责所有跨模块接口：完整 `PlatformHttp` 契约、`Monitor` 句柄、`StreamBroker` 路由重置、共享代理健康中心/订阅、代理核心 API、错误类型与 i18n；
- 1B 完成后，2A、2B、2C 的独占文件集合不重叠，且只依赖 1A/1B 已存在的接口，可以并行开发；跨模块协作通过 `ProxyHealthHub` 广播/订阅与 `ProxyManager` 完成，不互相调用未定义接口；
- `state.rs`、`lib.rs`、`monitor.rs` 等跨阶段串行文件在表中注明，后置阶段只做增量修改。

### 1.2 文件所有权

| 阶段 | 目标 | 独占文件 |
| --- | --- | --- |
| **1A** | IPC 契约、平台注册表、代理核心（客户端池、本地中转、原始 CONNECT 诊断、弹幕建连、FFmpeg 路由）、健康中心/订阅、子进程环境清理、设置/凭据绑定与校验、全部代理后端文案 | [Cargo.toml](../src-tauri/Cargo.toml)、[Cargo.lock](../src-tauri/Cargo.lock)（包版本不变，根包依赖边会更新）、[ipc-types/src/lib.rs](../src-tauri/ipc-types/src/lib.rs)、`src/lib/bindings/*.ts`（生成）、[platform/mod.rs](../src-tauri/src/platform/mod.rs)、`platform/registry.rs`（新增）、`proxy/mod.rs`、`proxy/bridge.rs`、`proxy/ws.rs`、`proxy/diagnose.rs`（新增，reqwest 错误原始 CONNECT 复判）、`proxy/http.rs`（分类/客户端画像，可拆）、`proxy/health.rs`（新增，含共享 `ProxyHealthHub`）、[process.rs](../src-tauri/src/process.rs)、[settings.rs](../src-tauri/src/settings.rs)、[db.rs](../src-tauri/src/db.rs)（仅新增加密辅助方法）、[i18n.rs](../src-tauri/src/i18n.rs)、[lib.rs](../src-tauri/src/lib.rs)（仅新增 `mod proxy;`） |
| **1B** | 删除无参数 `client()`，完整保留现有请求 API 并迁移约 50 处调用点与自定义 `.send()` 错误映射（原子取得 Client+RouteContext）；短链错误透传；抽出 `Monitor` 句柄与命令通道；`broker` 路由重置；`state.rs` 先持有 Monitor 句柄与常驻 `StreamServer`；`danmaku` 增加结构化的状态/重试接口桩 | [platform/http.rs](../src-tauri/src/platform/http.rs)、[bilibili.rs](../src-tauri/src/platform/bilibili.rs)、[douyin.rs](../src-tauri/src/platform/douyin.rs)、[douyu.rs](../src-tauri/src/platform/douyu.rs)、[huya.rs](../src-tauri/src/platform/huya.rs)、[douyin_follow.rs](../src-tauri/src/platform/douyin_follow.rs)、[douyu_follow.rs](../src-tauri/src/platform/douyu_follow.rs)、[huya_follow.rs](../src-tauri/src/platform/huya_follow.rs)、[account.rs](../src-tauri/src/account.rs)、[credential.rs](../src-tauri/src/credential.rs)（仅错误分类辅助/无业务改动）、[danmaku.rs](../src-tauri/src/danmaku.rs)（仅 HTTP 调用 + `retry_room`/状态/事件接口桩）、[douyin_ws.rs](../src-tauri/src/douyin_ws.rs)（仅 HTTP 调用/错误映射）、[broker.rs](../src-tauri/src/broker.rs)、[monitor.rs](../src-tauri/src/monitor.rs)（Monitor 句柄抽取、路由/健康空实现）、[state.rs](../src-tauri/src/state.rs)（保存 `monitor` 句柄与 `server` 字段；2C 再增量修改）、[commands.rs](../src-tauri/src/commands.rs)（仅 `room_add` 短链 `Result` 透传的窄改动；2C 再增量修改） |
| **2A** | 三个认证模块与 B 站扫码改用统一客户端并统一错误映射/健康上报；更新器独立开关与 UA；动图表情走 B 站路由；监控代理健康探测（双目标/无重定向/端点验证）、健康 epoch 上报、清理、全局合并通知（含启动前端就绪握手与稳定健康窗口）；代理错误不标记账号失效 | [douyu_auth.rs](../src-tauri/src/douyu_auth.rs)、[huya_auth.rs](../src-tauri/src/huya_auth.rs)、[douyin_auth.rs](../src-tauri/src/douyin_auth.rs)、[account.rs](../src-tauri/src/account.rs)、[updater.rs](../src-tauri/src/updater.rs)、[emote_frames.rs](../src-tauri/src/emote_frames.rs)、[monitor.rs](../src-tauri/src/monitor.rs)（2A 增量） |
| **2B** | 录制 FFmpeg 路由/中转 guard/`MediaClock` 确认媒体时间轴（以实测分片时长锚定、运行期 sidecar、JSONL 归一化与崩溃恢复）/`waiting_proxy` 等待恢复与唤醒/恢复预算事务化/计数器分离；观看路由、稳定错误码、重试与通知抑制；四平台弹幕统一建连、单 runner 驻留/Exhausted 不关闭 writer/状态事件；结构化错误与脱敏 | `recorder/timeline.rs`（新增）、[recorder.rs](../src-tauri/src/recorder.rs)、[recorder/recovery_tests.rs](../src-tauri/src/recorder/recovery_tests.rs)、[view.rs](../src-tauri/src/view.rs)、[danmaku.rs](../src-tauri/src/danmaku.rs)、[douyin_ws.rs](../src-tauri/src/douyin_ws.rs)、[filename.rs](../src-tauri/src/filename.rs)（`.timeline.json` 受管旁挂/长度预算）（`postprocess.rs`/`replay_index.rs` 仅按回归验证结果做适配，不改变输出语义） |
| **2C** | 图片通道、release 常驻 StreamServer 访问、命令（含 `app_ui_ready`/`proxy_recheck`/`danmaku_retry`/`danmaku_status` 接入）、设置保存/凭据命令后的热更新（事务+写锁）、启动初始化、退出顺序、健康事件转发、不含 token 的运行时事件载荷 | [stream/server.rs](../src-tauri/src/stream/server.rs)、[commands.rs](../src-tauri/src/commands.rs)、[state.rs](../src-tauri/src/state.rs)、[lib.rs](../src-tauri/src/lib.rs)、[lifecycle.rs](../src-tauri/src/lifecycle.rs)（如需退出顺序接入） |
| **3** | 设置页「网络与代理」、凭据卡片（origin 变化提示）、健康徽章/重新检测、全局通知映射、图片地址改写与启动门禁接入全部图片入口、观看/弹幕重试 UI、设置改动比较、中英文案与回归测试 | [ipc.ts](../src/lib/ipc.ts)、`src/lib/proxyImage.ts`（新增）、[App.tsx](../src/App.tsx)、[appNotices.ts](../src/lib/appNotices.ts)（`connectNoticeBridge.onSubscribed`）、[SettingsView.tsx](../src/features/settings/SettingsView.tsx)、`src/features/settings/NetworkSection.tsx`（新增）、[settingsDiff.ts](../src/features/settings/settingsDiff.ts)、[appNoticeFormat.ts](../src/lib/appNoticeFormat.ts)、[MonitorPage.tsx](../src/features/monitor/MonitorPage.tsx)、[ImportFollowsDialog.tsx](../src/features/monitor/ImportFollowsDialog.tsx)、[DouyinPoolDialog.tsx](../src/features/monitor/DouyinPoolDialog.tsx)、[WatchPage.tsx](../src/features/watch/WatchPage.tsx)、[DanmakuCanvas.tsx](../src/features/watch/DanmakuCanvas.tsx)、[replayEmote.ts](../src/features/watch/replayEmote.ts)、[RoomRecordingsPage.tsx](../src/features/media/RoomRecordingsPage.tsx)、[TasksPage.tsx](../src/features/tasks/TasksPage.tsx)、[zh-CN.json](../src/i18n/zh-CN.json)、[en-US.json](../src/i18n/en-US.json)、[ui-regression.test.mjs](../scripts/ui-regression.test.mjs) |
| **4** | macOS arm64 与 Windows 11 x64 构建、Clippy、全量单测、真实 FFmpeg 集成测试、双端真机验收 | 无源码改动 |

> [!IMPORTANT]
> `account.rs`、`commands.rs`、`danmaku.rs`、`douyin_ws.rs`、`monitor.rs`、`state.rs` 在多个阶段出现，但相邻阶段均为串行（1A/1B 必先于 2A/2B/2C）；同一并行批次内一个文件只属于一个阶段。`commands.rs` 在 1B 只做 `room_add` 短链错误透传的窄改动，其余代理命令统一由 2C 增量修改。`i18n.rs` 的后端代理相关文案全部在 1A 准备，避免 2A/2C 并行冲突；前端 `appNoticeFormat.ts`/i18n JSON 归 Phase 3。
>
> **Phase 1A 结构体字段适配特例**：给 `AppNotice`/`RecordingInfo`/`ViewSlotInfo` 新增字段会使所有结构体字面量立即编译失败，而这些构造点分布在 [recorder.rs](../src-tauri/src/recorder.rs)、[view.rs](../src-tauri/src/view.rs)、[account.rs](../src-tauri/src/account.rs)、[douyu_auth.rs](../src-tauri/src/douyu_auth.rs)、[huya_auth.rs](../src-tauri/src/huya_auth.rs)、[douyin_auth.rs](../src-tauri/src/douyin_auth.rs) 等后续阶段文件（以及各文件测试）。1A 必须对这些文件只做机械补字段/改用构造器（或为结构体提供 `Default`/构造函数并保持字段默认值）以保证 1A 独立编译；不做业务改动。后续 2A/2B 各自阶段再增量修改。`active_count()` 保持“有活动 FFmpeg 的会话数”语义即可让现有防休眠/托盘调用点自动排除等待；2B 提供 `waiting_count()`/`active_sessions_count()` 并修改 `begin_shutdown_if_idle`/`shutdown_all`，2C 只在需要处增加命令与注释。`recorder/timeline.rs` 归 2B 新增；`postprocess.rs`/`replay_index.rs` 若验证发现必须适配则归 2B。

---

## 2. 依赖与接口契约

### 2.1 Cargo 依赖（不新增外部包）

[Cargo.lock](../src-tauri/Cargo.lock) 已锁定以下传递依赖，1A 只需在 [Cargo.toml](../src-tauri/Cargo.toml) 显式声明，版本与锁文件一致：

- `tokio-rustls = "=0.26.6"`
- `rustls = { version = "=0.23.46", default-features = false, features = ["aws-lc-rs", "std", "tls12"] }`：锁文件中 `rustls` 的加密后端是 `aws-lc-rs`；构造配置时用 `ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())`，不依赖进程全局默认值
- `rustls-platform-verifier = "=0.7.1"`：生产用于 WS 外层代理 TLS/WS rustls 验证，与 reqwest 的 `rustls` feature 保持同一平台系统信任验证器
- `rustls-pki-types = "=1.15.1"`
- **不再增加 `hyper-util` 直接依赖**：核查锁定版本源码确认 `hyper_util::client::legacy::connect::proxy::TunnelError` 未公开且只区分 `ProxyAuthRequired`/`TunnelUnsuccessful`，不含 HTTP 状态码，无法可靠区分 CONNECT 4xx/5xx 或代理/目标 TLS 阶段；reqwest 错误复判改由 `proxy/diagnose.rs` 原始 CONNECT 完成（§3.1）。
- 以上新增直接依赖包均已存在于 `Cargo.lock`；不新增/变更包版本，但根包 `omnirec` 的依赖边会更新（`Cargo.lock` 文本会有变化，不是“无改动”）。`rustls-native-certs` 继续作为传递依赖存在，不再作为生产直接依赖使用。

`axum` 维持现有特性；图片通道查询参数用 `OriginalUri` + `url::form_urlencoded::parse` 解析。`tokio-tungstenite` 现有 feature `["rustls-tls-native-roots", "native-tls"]` 保持不变；**内层 WS 默认继续使用 `NativeTls`**，不无声切换 TLS 栈。

### 2.2 IPC 契约（`ipc-types/src/lib.rs`）

`Settings` 追加字段（凭据**不**进入 `Settings`）：

```rust
#[serde(default)]
pub proxy_enabled: bool,
#[serde(default)]
pub proxy_url: String,
/// 升序去重
#[serde(default)]
pub proxy_platforms: Vec<String>,
#[serde(default)]
pub proxy_updater: bool,
/// 只读：后端保存时忽略前端传入的值
#[serde(default)]
pub proxy_has_auth: bool,
/// 只读：后端保存时忽略前端传入的值
#[serde(default)]
pub proxy_username: String,
```

新增/调整导出类型（改动后运行 `bash scripts/gen-bindings.sh`）：

```rust
pub struct PlatformDescriptor {
    pub id: String,
    pub name_zh: String,
    pub name_en: String,
    /// domestic 或 global
    pub region: String,
    pub proxy_recommended: bool,
}

pub struct ProxyCredentialsInput {
    pub username: String,
    pub password: String,
}

pub struct ProxyTestInput {
    pub proxy_url: String,
    #[serde(default)]
    pub username: String,
    /// 凭据优先级：内嵌 URL > 显式非空 password > use_saved_password 按草稿规范 origin 查 map
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub use_saved_password: bool,
    /// None 表示通用 HTTPS 探测
    #[serde(default)]
    pub target_platform: Option<String>,
}

pub struct ProxyTestResult {
    pub ok: bool,
    #[ts(type = "number")]
    pub latency_ms: u64,
    pub status_code: Option<u16>,
    pub target: String,
    pub error_code: Option<String>,
    pub message: String,
}

pub struct ProxyPlatformHealth {
    pub platform: String,
    /// ok、down 或 config_error
    pub state: String,
    pub error_code: Option<String>,
    #[ts(type = "number | null")]
    pub since: Option<i64>,
}

pub struct ProxyRuntimeInfo {
    pub enabled: bool,
    pub platforms: Vec<String>,
    /// 更新器检查是否走代理（独立于平台勾选）
    pub proxy_updater: bool,
    #[ts(type = "number")]
    pub generation: u64,
    /// 健康/快照单调修订号：健康、配置错误、平台健康 epoch 变化也递增；用于前端丢弃同 generation 的旧回包
    #[ts(type = "number")]
    pub health_revision: u64,
    /// 例如 http://127.0.0.1:54321/p/<token>（仅命令返回，事件不携带）
    pub image_proxy_base: String,
    pub health: Vec<ProxyPlatformHealth>,
    /// 顶层配置错误稳定错误码（存储地址损坏/客户端构建失败固定为 proxy_config_invalid；无错误为 None）
    pub config_error: Option<String>,
}

/// network://proxy-changed 事件载荷（不含 token / imageProxyBase）
pub struct ProxyRuntimeUpdate {
    pub enabled: bool,
    pub platforms: Vec<String>,
    pub proxy_updater: bool,
    #[ts(type = "number")]
    pub generation: u64,
    #[ts(type = "number")]
    pub health_revision: u64,
    pub health: Vec<ProxyPlatformHealth>,
    /// 稳定错误码，与 ProxyRuntimeInfo.config_error 一致
    pub config_error: Option<String>,
}

/// 弹幕连接状态（供观看页/监控详情展示与重试按钮）
pub struct DanmakuStatus {
    pub room_id: String,
    /// idle | connecting | connected | retrying | exhausted | config_error
    pub state: String,
    /// 稳定错误码（如 proxy_auth_failed/proxy_connect_failed）
    pub error_code: Option<String>,
}
```

`ViewSlotInfo` 追加只读稳定错误码字段（其他字段不变）：

```rust
/// 槽位错误为代理错误时的稳定错误码（proxy_*）；普通错误为 None
#[serde(default)]
pub error_code: Option<String>,
```

`RecordingInfo`（在 [ipc-types/src/lib.rs](../src-tauri/ipc-types/src/lib.rs) 现有类型上追加，带 `#[serde(default)]`）：

```rust
/// 录制是否处于代理故障等待恢复状态（无 FFmpeg 子进程但保留同一会话）
#[serde(default)]
pub waiting_proxy: bool,
/// 等待原因稳定错误码（如 proxy_connect_failed/proxy_tunnel_failed/proxy_auth_failed），前端按语言本地化；非等待时为 None
#[serde(default)]
pub waiting_reason: Option<String>,
/// 进入等待的 epoch 秒（用于冻结/标注“已录时长”，避免把等待时间计入）；非等待时为 None
#[serde(default)]
#[ts(type = "number | null")]
pub waiting_since: Option<i64>,
```

`AppNotice`（追加结构化全局代理通知字段，其他 kind 用默认值）：

```rust
#[serde(default)]
pub platforms: Vec<String>,
#[serde(default)]
pub error_code: Option<String>,
```

全局代理通知只使用新的 kind **`proxy_unavailable`**（`room_id=""`、`host_name=""`、`detail` 可选补充说明），不再设计 `proxy_recovered` kind；恢复只通过 `network://proxy-changed` 健康事件更新 UI 状态。

- 以上结构体均带 `#[derive(Debug, Clone, Serialize, Deserialize, TS)]`、`#[serde(rename_all = "camelCase")]` 及 `#[ts(export, export_to = "../../../src/lib/bindings/")]`；
- 凭据 origin 不匹配当前地址时 `Settings` 返回 `proxy_has_auth=false` / `proxy_username=""`，前端必须显示「原凭据不适用于新地址，请重新输入」提示（不声称已删除旧密文，撤销恢复旧地址后凭据重新生效）；
- 健康状态只有 `ok` / `down` / `config_error`（删除含糊的 `recovering`）；`config_error` 不周期探测，等配置/凭据变化或 `proxy_recheck`；
- `Settings.proxy_has_auth`/`proxy_username` 仅反映**当前 `proxy_url` origin 对应条目**的凭据；数据库按 origin 分条保存（最多 8 条 LRU；淘汰时保护**当前 origin**，地址切换带入新 origin 的同一事务还保护**旧当前 origin**供本次撤销，其他被淘汰旧 origin 撤销后需重输；UI/文档说明上限），origin 变更后旧 origin 条目保留但不生效，撤销恢复旧 origin 后重新生效；地址栏内嵌新凭据写入新 origin 条目、不覆盖旧 origin；`proxy_credentials_clear` 清空全部条目；`ProxyTestInput.use_saved_password` 按**草稿解析出的规范化 origin**在该 origin map 中查找对应条目（内嵌凭据/显式非空 password 优先；用户名取显式非空值否则已保存值；不回传密码/不改状态）；`proxy_test` 保持匿名、不注入 Cookie、不改全局状态/健康中心；
- `ProxyPlatformHealth.state`：`ok` / `down`（可重试：`proxy_connect_failed`、`proxy_rejected`、**经端点控制面验证确认的 `proxy_tunnel_failed`**）/ `config_error`（仅 `proxy_auth_failed`、`proxy_tls_failed`、配置损坏/构建失败）；初始走代理平台为 `ok`；健康中心内部按平台维护 `health_epoch`（IPC 不必单独暴露）与 `failed_authority`，并通过顶层 `health_revision` 暴露最新修订号；
- `ProxyTestResult`：`target_platform=None` 时固定测试 `https://www.gstatic.com/generate_204`，仅 `status_code == 204` 为 `ok=true`，其他 HTTP 状态 `ok=false` 并返回 `test_unexpected_status`；`target_platform=Some` 使用平台 `probe_url` 的**不自动重定向**临时客户端，收到初始任意 HTTP 响应（含 3xx/4xx/5xx）即 `ok=true` 并记录 `status_code`，代理连接/TLS/407/拒绝/经端点级确认的 `proxy_tunnel_failed`/超时返回 `ok=false` 与对应 `proxy_*`/`test_timeout` 错误码；

> [!NOTE]
> 测试命令只接受注册表内的平台 ID，不接受任意网址；`proxy_test` 必须匿名请求、不注入平台 Cookie、不把草稿/密码写入全局状态/健康中心/日志。平台探测地址见 261 §4.1（轻量 favicon/接口），健康探测同样以不自动重定向的请求收到任意初始 HTTP 响应视为控制面可达；探测自身 CONNECT 5xx/畸形/EOF/超时则按端点级 `proxy_tunnel_failed` 失败处理。

### 2.3 代理核心 API（`proxy` 模块）

```rust
pub enum HttpProfile { PlatformApi, AuthDefault, AuthNoRedirect, AssetNoRedirect, Updater }
/// 内层 WS TLS：保持现状默认 NativeTls；Rustls 仅在未来逐平台验证后启用
pub enum WsTlsMode { NativeTls, Rustls }

/// 可实例化的管理器；全局单例只是它的薄封装，测试使用独立实例或在受控测试夹具中注入。
pub struct ProxyManager { /* 运行时配置、客户端池、中转、桥注册表、健康中心引用 */ }

impl ProxyManager {
    pub fn new(tls: TlsRoots) -> Self;
    pub fn apply(&self, cfg: ProxyRuntimeConfig) -> ProxyApplyOutcome;
    pub fn generation(&self) -> u64;
    pub fn subscribe_runtime(&self) -> tokio::sync::watch::Receiver<ProxyRuntimeSnapshot>;
    pub fn is_proxied(&self, platform: &str) -> bool;
    /// 原子解析平台当前生效客户端与完整路由上下文（proxied / generation / health_epoch）；
    /// 所有自定义请求/认证/emote/探测都只能通过本方法取得客户端，禁止分开调用客户端与上下文
    pub fn resolve_http(&self, platform: &str, profile: HttpProfile)
        -> Result<(reqwest::Client, RouteContext), ProxyError>;
    /// 更新器独立开关下原子解析 (Client, RouteContext)
    pub fn resolve_updater(&self) -> Result<(reqwest::Client, RouteContext), ProxyError>;
    /// 内部经 map_proxy_error/verify_and_map_tunnel(..., ReportHealth) 返回结构化 PlatformError
    pub async fn ffmpeg_route(&self, platform: &str) -> Result<FfmpegRoute, PlatformError>;
    /// 内部经 map_proxy_error/verify_and_map_tunnel(..., ReportHealth) 返回结构化 PlatformError
    pub async fn ws_connect(
        &self,
        platform: &str,
        request: tokio_tungstenite::tungstenite::http::Request<()>,
        tls: WsTlsMode,
    ) -> Result<WsStream, PlatformError>;
    /// 原始底层诊断（同端点/凭据/外层 TLS，5s、不发送业务数据、不递归上报/写健康）：
    /// HTTPS 目标执行 CONNECT；HTTP 目标只验证代理 TCP/外层 TLS 与端点控制面
    pub async fn diagnose_connect(
        &self,
        target_host: &str,
        target_port: u16,
        target_scheme: &str,
    ) -> ProxyDiagnosis;
    /// 端点控制面验证（5s 单飞，按端点指纹 + 平台聚合）：用平台 probe_url 的 HTTPS authority 做
    /// CONNECT/最小探测；失败返回端点级 ProxyErrorKind，成功返回 None（目标级错误）
    pub async fn verify_endpoint_control(&self, platform: &str) -> Option<ProxyErrorKind>;
    pub async fn test(&self, input: &ResolvedProxyTest) -> ProxyTestResult;
    pub fn shutdown_bridges(&self);
}

pub struct ProxyDiagnosis {
    /// None 表示代理控制面可达（HTTPS CONNECT 200 / HTTP 代理连接与外层 TLS/HTTP 响应可达，原错误在目标侧）；
    /// Some(proxy_connect_failed / proxy_tls_failed / proxy_auth_failed / proxy_rejected / proxy_tunnel_failed)
    /// 注意 proxy_tunnel_failed 需再经 verify_endpoint_control 确认端点级后才进入 PlatformError::Proxy
    pub kind: Option<ProxyErrorKind>,
    pub connect_status: Option<u16>,
}

/// apply 原子替换后广播给录制/观看/弹幕；路由/凭据/开关/平台列表变化时 generation 递增；
/// 健康/配置错误变化不递增 generation，但递增 health_revision；订阅者按 generation 判断配置变化、
/// 按 health watch/epoch 处理恢复，避免同 generation 的旧健康结果覆盖新状态。
pub struct ProxyRuntimeSnapshot {
    pub enabled: bool,
    pub platforms: Vec<String>,
    pub generation: u64,
    pub health_revision: u64,
}

/// 生产固定使用系统平台验证器（rustls-platform-verifier）；测试提供 DER 根证书列表，
/// 同时用于构造 rustls RootCertStore、reqwest add_root_certificate/预配置 ClientConfig 与 native-tls 证书
pub enum TlsRoots {
    Native,
    #[cfg(test)]
    Custom {
        rustls_der: Vec<Vec<u8>>,
        native_der: Vec<Vec<u8>>,
    },
}

pub struct FfmpegRoute {
    /// 取得路由时原子捕获的 RouteContext（proxied / generation / health_epoch）
    pub context: RouteContext,
    pub input_args: Vec<String>,
    pub env: Vec<(&'static str, String)>,
    pub guard: FfmpegProxyGuard,
}

impl FfmpegProxyGuard {
    /// 只返回本 guard 会话 nonce 在本次启动后记录的最近上游代理错误
    pub fn last_error(&self) -> Option<ProxyErrorKind>;
}

pub struct ProxyApplyOutcome {
    pub changed_platforms: Vec<String>,
    /// 生效配置是否变化（不含仅健康状态变化）；仅 updater 变化不递增 image generation
    pub runtime_changed: bool,
    pub generation: u64,
    pub health_revision: u64,
    /// 客户端/TLS/中转构建失败时进入 config_error，不 panic
    pub config_error: Option<ProxyErrorKind>,
}

pub fn validate_and_normalize_url(raw: &str, required: bool)
    -> Result<ValidatedProxyInput, ProxyError>;

pub enum ErrorReporting { ReportHealth, Silent }

/// 请求/会话发起时原子捕获的代理路由上下文；generation 丢弃配置切换后的陈旧结果，
/// health_epoch 丢弃健康恢复/状态推进后的陈旧失败或成功（健康变化不递增 generation）。
pub struct RouteContext { pub proxied: bool, pub generation: u64, pub health_epoch: u64 }

/// 统一错误映射入口（async：proxied 时可能执行原始 CONNECT 诊断）。
/// 1. 直连错误按普通网络错误；
/// 2. 诊断使用 err.url() 实际失败 URL（重定向后为最终目标），按 scheme/host:port 分类；
/// 3. 407/连接/TLS/4xx 等明确控制面结果按 PlatformError::Proxy 返回；
/// 4. CONNECT 5xx/畸形/EOF/超时返回内部 proxy_tunnel_failed，再调用 verify_endpoint_control：
///    端点级 -> PlatformError::Proxy(proxy_tunnel_failed)；目标级 -> PlatformError::Network；
/// 只有 ReportHealth、确实 proxied 且 ctx 的 generation+health_epoch 均匹配当前健康中心状态时，
/// 才调用一次 health.mark_failure_at(..., failed_authority)；旧上下文 no-op 并降级为普通 Network/业务错误。
pub async fn map_reqwest_error(
    platform: &str,
    ctx: RouteContext,
    err: reqwest::Error,
    reporting: ErrorReporting,
) -> PlatformError;

/// 桥 / WS / FFmpeg 路由等非 reqwest 错误的统一入口（仅用于明确分类，不得传 proxy_tunnel_failed）；
/// Silent 只分类不上报；ctx.generation/health_epoch 落后时同降级。
pub fn map_proxy_error(
    platform: &str,
    kind: ProxyErrorKind,
    failed_authority: Option<&str>,
    ctx: RouteContext,
    reporting: ErrorReporting,
) -> PlatformError;

/// proxy_tunnel_failed 的异步验证入口：先执行/复用 verify_endpoint_control（按端点指纹+平台单飞），
/// 端点级才返回 PlatformError::Proxy(proxy_tunnel_failed) 并按 (generation, health_epoch) 上报 down；
/// 目标级返回普通 Network 且不写代理健康。桥/WS/FFmpeg guard 的 tunnel_failed 必须走本入口。
pub async fn verify_and_map_tunnel(
    platform: &str,
    failed_authority: Option<&str>,
    ctx: RouteContext,
    reporting: ErrorReporting,
) -> PlatformError;

/// HTTP 响应统一辅助（url 为本次响应实际请求 URL，用于 scheme/authority）：
/// - HTTP 目标：当前上下文 proxied 的 407 返回 Some(PlatformError::Proxy(proxy_auth_failed)) 并上报；
/// - HTTPS 目标：隧道已建立，407 也属于源站响应，按普通业务错误返回 None 并 mark_ok_at；
/// - 其他任意可判定隧道已建立的响应（HTTP 目标非 407；HTTPS 目标任意状态含 3xx/4xx/5xx）
///   按完整 ctx 调用幂等 health.mark_ok_at(platform, authority, ctx) 并返回 None；
///   failed_authority 与本次 authority 不匹配时不误清 CDN 故障；
/// - Silent 不写健康，仅当前上下文 HTTP 目标 407 返回 Proxy(auth)；旧上下文不写健康。
pub fn map_proxy_response(
    platform: &str,
    url: &str,
    ctx: RouteContext,
    status: reqwest::StatusCode,
    reporting: ErrorReporting,
) -> Option<PlatformError>;
```

- `map_reqwest_error`/`map_proxy_error`/`verify_and_map_tunnel`/`map_proxy_response` 是**唯一**公共分类/上报入口，不再暴露“只分类、调用方自行记得上报”的第二套函数；`PlatformHttp` 发送辅助与认证模块默认 `ReportHealth`，监控分支不再重复手工 `mark_failure`（`mark_failure`/`mark_ok` 本身仍幂等）；健康探测、`proxy_test`、图片通道、emote_frames、updater 显式传 `Silent`。
- 非 2xx HTTP 响应映射同样集中在 `PlatformHttp`/发送辅助：先调用 `map_proxy_response`（HTTP 目标 407 → auth；HTTPS 目标 407 → 源站业务错误 + mark_ok；非 407 → 按上下文幂等 `mark_ok_at`），再保留原有平台状态码分类；探测/测试的 `Silent` 路径不上报健康。
- `proxy/diagnose.rs` 契约：`diagnose_connect` 与 `proxy/bridge.rs`/`proxy/ws.rs` 共用原始 CONNECT 读写/状态映射函数，生产使用 `TlsRoots::Native` 平台验证器；仅在 reqwest 经代理发送错误路径调用（HTTP 407 响应不诊断）；**诊断目标以 `err.url()` 为准**并按端点指纹 + 目标 authority 做 1–2 秒单飞/短 TTL 缓存；另实现 `verify_endpoint_control(platform)` 对平台 `probe_url` authority 做 5 秒控制面验证（按端点指纹 + 平台单飞），供 `proxy_tunnel_failed` 复判；诊断/验证请求不写入健康中心、不触发通知、不携带任何平台 Cookie。

`PlatformError` 新增携带错误码的代理变体（261 §7.1）：

```rust
pub enum PlatformError {
    // ...现有变体...
    Proxy { kind: ProxyErrorKind, message: String },
}
// code(): proxy_connect_failed / proxy_auth_failed / proxy_tls_failed / proxy_rejected / proxy_tunnel_failed / proxy_config_invalid
// 注：proxy_tunnel_failed 仅在 verify_endpoint_control 确认端点级后经 PlatformError::Proxy 返回；目标级映射为普通 Network 错误
// down 可重试：proxy_connect_failed / proxy_rejected / proxy_tunnel_failed（端点级）
// config_error 仅 proxy_auth_failed / proxy_tls_failed / proxy_config_invalid
// is_throttle() = true；is_rate_limited()/is_auth_expired()/is_risk_blocked() = false
// broker.note_failure 对 PlatformError::Proxy 不写入失败冷却（由健康中心/会话等待逻辑处理）
```

`ProxyHealthHub`（`proxy/health.rs`，1A 实现）：

```rust
pub struct ProxyNoticePayload {
    pub platforms: Vec<String>,
    pub error_code: Option<String>,
    pub detail: Option<String>,
}

pub struct ProxyHealthEvent {
    pub platform: String,
    pub state: String,
    pub error_code: Option<String>,
    pub since: Option<i64>,
    pub runtime_generation: u64,
    /// 本次健康状态/失败目标的单调 epoch；每次状态变化、reset、sync_runtime 均推进
    pub health_epoch: u64,
    /// 全局健康/配置错误修订号（健康变化也递增，用于事件与前端快照排序）
    pub health_revision: u64,
    pub failed_authority: Option<String>,
}

impl ProxyHealthHub {
    /// 以当前状态记一次失败/成功（内部/测试便捷入口）；failed_authority 传入触发失败的 authority
    pub fn mark_failure(&self, platform: &str, kind: ProxyErrorKind, failed_authority: Option<&str>);
    pub fn mark_ok(&self, platform: &str, authority: Option<&str>);
    /// 同时校验 generation 与 health_epoch：二者均匹配当前状态且平台在当前走代理集合时才生效；
    /// 旧 generation/旧 epoch 的迟到失败或成功直接 no-op（不写健康、不触发通知、不改周期）
    pub fn mark_failure_at(
        &self, platform: &str, kind: ProxyErrorKind, failed_authority: Option<&str>,
        generation: u64, health_epoch: u64,
    );
    pub fn mark_ok_at(&self, platform: &str, authority: Option<&str>, generation: u64, health_epoch: u64);
    /// 同步当前走代理平台集合与运行时代际：新增平台初始化为 ok/epoch=0；取消勾选只从健康快照移除，
    /// 相关平台 epoch 推进（作废在途结果），不当作恢复、不重置通知周期
    pub fn sync_runtime(&self, platforms: &[String], generation: u64);
    /// 端点配置指纹（总开关/规范化 origin/生效凭据指纹）变化时调用：更新 fingerprint/generation，
    /// 推进 epoch/health_revision，清空 failing_platforms/待发通知并回到 Idle（已武装）
    pub fn begin_endpoint_config(&self, fingerprint: u64, generation: u64);
    /// 顶层配置损坏/构建失败（即使没有走代理平台/仅 updater）：记录顶层错误并进入当前 fingerprint 的 Pending 周期，
    /// payload 可为 platforms=[] + proxy_config_invalid；仅当前 generation 生效；恢复/指纹变化走 begin_endpoint_config
    pub fn mark_config_error(&self, generation: u64);
    /// 清除顶层构建型 config_error（proxy_recheck 同指纹重建成功后），不改变 fingerprint/通知周期；
    /// 若 Pending 中已无任何失败则丢弃待发
    pub fn clear_config_error(&self, generation: u64);
    /// 仅重置指定平台健康显示（例如配置重建后的候选 ok），推进该平台 epoch，不改变 failing_platforms/通知周期
    pub fn reset_platform(&self, platform: &str);
    pub fn reset_all(&self);
    pub fn health_revision(&self) -> u64;
    pub fn snapshot(&self) -> Vec<ProxyPlatformHealth>;
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<ProxyHealthEvent>;
    pub fn mark_ui_ready(&self);
    /// Pending 时按“当前仍失败的走代理平台”动态构造 payload；若仅顶层配置错误则返回 platforms=[]/
    /// error_code=proxy_config_invalid；已无任何故障则静默进入 Consumed/稳定窗口并返回 None
    pub fn pending_unavailable_notice(&self) -> Option<ProxyNoticePayload>;
    /// 已发送或因 notify_error=false 被抑制：转 Consumed，不会补发
    pub fn mark_notice_delivered(&self);
    /// proxy_recheck 使用：不改 fingerprint、不清 failing_platforms，只唤醒 worker 立即探测
    pub fn request_recheck(&self);
}

/// 通知重新武装所需连续健康窗口（默认 300 秒）；期间再次失败只重置窗口，不进入 Pending。
pub const NOTICE_STABLE_HEALTHY_WINDOW: Duration = Duration::from_secs(300);
```

- `mark_failure`/`mark_failure_at`/`mark_ok`/`mark_ok_at` 幂等：状态/错误码/失败目标或 failing 集合变化时才递增 health_revision 并广播；状态/错误码已相同仍确保 platform 加入 failing_platforms 但不重复广播；`mark_ok` 即使健康状态已经是 `ok`（例如路由 reset 后的候选 ok）也必须从 failing_platforms 移除并在集合清空时结束周期；**对当前不在走代理集合（`sync_runtime` 未包含该平台）、generation 落后或 health_epoch 不匹配的迟到旧 guard/在途结果/探测结果直接 no-op**，不为直连/新配置平台新建健康/通知；`proxy_connect_failed`/`proxy_rejected`/`proxy_tunnel_failed` 进入 `down`（记录 failed_authority）；`proxy_auth_failed`/`proxy_tls_failed`/`proxy_config_invalid` 进入 `config_error`；
- 恢复清除规则：`mark_ok_at` 带 authority；若当前 `failed_authority` 非空，只有 authority 与之匹配（或恢复探针确认固定 probe 与 failed_authority 均可达时由 worker 传特殊确认）才清故障，API 域名成功不能清掉流媒体 CDN 故障；`mark_ok_at` 清除后推进该平台 health_epoch 与全局 health_revision，使恢复前发起的尝试全部失效；
- 通知周期状态机：`begin_endpoint_config` 是唯一“指纹变化立即回到 Idle（已武装）”入口；`mark_ok` 从 failing_platforms 移除该平台，集合清空时不立即武装，而是进入 Consumed 并设 `rearm_at = now + NOTICE_STABLE_HEALTHY_WINDOW`（默认 300 秒）；稳定窗口内有新失败只加入集合并重置窗口，不进入 Pending；窗口连续无失败到期才回 Idle（已武装）；`sync_runtime`/`reset_platform`/`reset_all` 只动健康显示与 epoch，不当作恢复、不结束周期；顶层 `mark_config_error(generation)` 在无平台失败时也建立 Pending（发送时 `platforms=[]`、`error_code=proxy_config_invalid`），有平台失败时与其他失败合并发送；`proxy_recheck` 不改变周期，只请求 worker 立即探测；`notify_error=false` 由 worker 调 `mark_notice_delivered` 消费（进入 Consumed/稳定窗口，不补发）；
- `ProxyManager::apply` 如果客户端/TLS/中转构建失败，或 `load` 发现 `proxy_enabled=true` 但存储地址非法/空，设置顶层 `config_error=proxy_config_invalid` 并调用健康中心标记所有当前走代理平台为 `config_error`（无走代理平台时仍保留顶层错误并调用 `mark_config_error(generation)` 建立一次全局配置错误通知），不 panic、不降级直连；`begin_endpoint_config` 仅指纹变化时调用（重置健康与周期），平台列表变化走 `sync_runtime` 并 reset 变更平台健康（推进其 health_epoch）；`resolve_http`/`resolve_updater` 同样返回配置错误；**apply 在单一内部写锁内完成运行时快照切换、`sync_runtime(platforms, generation)`/`begin_endpoint_config(fingerprint, generation)` 更新健康中心代际与集合、reset 变更平台健康并标记 config_error，完成后再释放锁并广播 runtime/health watch/事件；并发到达的旧上下文上报要么在代际/epoch 更新前被随后 reset 清除，要么在更新后 no-op，订阅者读取到的始终是完整的当前 generation/health_epoch/健康**；同指纹重建（proxy_recheck 修复构建失败）成功后调用 `clear_config_error`，不清空 fingerprint/周期；
- 全局 `proxy::health()` 提供给监控健康 worker、录制/观看/弹幕订阅、命令与事件构建器。

全局便捷函数（`proxy::global()`、`resolve_http(...)`、`resolve_updater()`、`proxy::health()` 等）只转发到全局单例与健康中心。**测试接缝**：`ProxyManager` 可独立实例化；涉及生产 `PlatformHttp`/监控/录制集成测试通过 `proxy::test_override`（`#[cfg(test)]` mutex）或在子进程中使用独立全局配置，禁止并行测试写真实全局状态导致串扰。

### 2.4 共享请求模块的新写法（1B，完整保留现有 API）

```rust
pub struct PlatformHttp { platform: String } // 每次发送时解析当前客户端，不缓存旧 reqwest::Client；支持动态 room.platform

pub fn for_platform(platform: &str) -> PlatformHttp;

impl PlatformHttp {
    /// 唯一客户端/上下文入口：在一次运行时快照内原子解析当前客户端与完整 RouteContext（proxied/generation/health_epoch）
    pub fn resolve(&self) -> Result<(reqwest::Client, RouteContext), PlatformError>;
    /// 用 resolve() 返回的同一个 client 构造请求，禁止另行获取 client 或 route_context
    pub fn request(&self, client: &reqwest::Client, method: reqwest::Method, url: &str) -> Result<reqwest::RequestBuilder, PlatformError>;
    pub async fn map_error(&self, err: reqwest::Error, ctx: RouteContext) -> PlatformError; // 内部 await map_reqwest_error(..., ReportHealth)，使用 err.url()
    pub fn map_response(&self, url: &str, status: reqwest::StatusCode, ctx: RouteContext) -> Option<PlatformError>; // 内部 map_proxy_response(..., ReportHealth)，按 scheme 处理 407

    pub async fn get_json<T: DeserializeOwned>(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<T, PlatformError>;
    pub async fn get_json_with_date<T: DeserializeOwned>(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<Fetched<T>, PlatformError>;
    pub async fn get_json_anon<T: DeserializeOwned>(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<T, PlatformError>;
    pub async fn get_json_with_headers<T: DeserializeOwned>(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<FetchedWithHeaders<T>, PlatformError>;
    pub async fn get_json_with_headers_anon<T: DeserializeOwned>(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<FetchedWithHeaders<T>, PlatformError>;
    pub async fn get_text(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<(String, Option<i64>), PlatformError>;
    pub async fn get_text_preserving_precondition(
        &self, url: &str, referer: &str, extra_headers: &[(&str, &str)]
    ) -> Result<(String, Option<i64>), PlatformError>;
    pub async fn post_form_json<T: DeserializeOwned>(
        &self, url: &str, referer: &str, origin: Option<&str>,
        form: &[(&str, String)], extra_headers: &[(&str, &str)]
    ) -> Result<Fetched<T>, PlatformError>;
    pub async fn post_json<T: DeserializeOwned>(
        &self, url: &str, referer: &str, origin: &str,
        body: &impl serde::Serialize, extra_headers: &[(&str, &str)]
    ) -> Result<Fetched<T>, PlatformError>;
    pub async fn post_octets(
        &self, url: &str, body: Vec<u8>, headers: &[(&str, &str)]
    ) -> Result<Vec<u8>, PlatformError>;
    pub async fn post_form_json_with_headers<T: DeserializeOwned>(
        &self, url: &str, referer: &str, origin: &str, cookie: &str,
        form: &[(&str, String)]
    ) -> Result<FetchedWithHeaders<T>, PlatformError>;
}
```

- 以上签名和返回类型与当前 [platform/http.rs](../src-tauri/src/platform/http.rs) 保持一致（包括 `Fetched`/`FetchedWithHeaders`/Date 头/`extra_headers`/请求体上限/Cookie 注入/状态码映射）；每次发送内部只调用一次 `resolve()`，确保实际使用的 client 与 `RouteContext` 来自同一快照；
- 非 2xx 状态映射中，按目标 scheme 处理 `407`：**HTTP 目标**经代理收到 407 映射为 `PlatformError::Proxy(proxy_auth_failed)` 并上报；**HTTPS 目标**收到 407 是源站响应（隧道已建立），按业务错误映射并调用 `mark_ok_at`；其他业务状态保留原映射；直连请求不分类代理错误；
- `request()` 返回的构建器供自定义 `.send()` 调用点使用：调用方必须先 `let (client, ctx) = for_platform(p).resolve()?`，用同一个 `client` 构造请求，发送失败 `await map_error(err, ctx)`、响应调用 `map_response(actual_url, status, ctx)`，并保留自定义 Cookie、体积上限和 401/403/412/429 分类；不得绕过代理错误分类与健康上报；request build/body/decode 错误不进入代理诊断；`huya.rs` 等外层 `tokio::time::timeout` 包裹 `.send()` 的地方改为 `RequestBuilder::timeout(...)` 等让 reqwest 返回可分类 timeout error 的写法（再进入 `map_reqwest_error` 诊断），禁止外层 `Elapsed` 吞掉代理错误；响应体读取超时归普通网络/Parse，不判代理故障；`map_reqwest_error` 内部从 `err.url()` 取实际失败 URL（重定向后的目标）做诊断；
- **短链与返回 Option 的辅助函数**：`bilibili::expand_short_link` 改 `Result<Option<String>, PlatformError>`，`commands::room_add` 透传代理错误（不得 `.ok()?` 退化为“无法识别输入”）；`douyin::ensure_ttwid_cookie` 等审计 `.ok()?`，主链路必须透传，只有显式声明的可选探测才允许 Silent 吞错；
- `map_reqwest_error`/`map_proxy_error`/`verify_and_map_tunnel`/`map_proxy_response` 在 `PlatformHttp` 错误处理、认证模块、`douyin_ws` 自定义请求等所有生产出口调用并传 `ReportHealth`；`updater`/`emote_frames`/图片通道/`proxy_test`/健康探测传 `Silent`；不再提供两个不同的公共映射函数；`proxy_tunnel_failed` 必须走 `verify_and_map_tunnel`，不能在桥/WS/FFmpeg 分支直接当普通网络错误吞掉；
- 开发构建中，如果请求域名不属于该平台的 `api_domains`，就记一条 `WARN`（只用于诊断，不改变路由）；注册表单测额外断言所有平台 API/认证/更新器 URL 为 HTTPS（HTTP 拉流由桥处理）；
- 删除无参数的 `client()` 与旧的同名全局函数，保证漏改的调用点编译失败；
- 现有测试中的 `client().get(...)` 改为 `let (client, ctx) = for_platform("<platform>").resolve()?; client.get(...)` 并通过相同发送辅助处理。

### 2.5 `broker` / `monitor` / `danmaku` 对外接口（1B 定义）

```rust
impl StreamBroker {
    /// 清除该平台的流缓存、房间信息缓存、失败冷却、平台级限速闸门时间，并递增平台 epoch；
    /// 保留在途锁对象，但在途结果因 epoch 变化被丢弃（1B 完整实现）
    pub fn reset_platform_route(&self, platform: &str);
}

pub struct MonitorHandle { /* 命令通道 + 健康中心 + 状态快照 */ }

impl MonitorHandle {
    /// 代理路由变化：清平台冷却、单房退避、缺失计数、手动探测状态与健康状态，并错峰立即检查
    pub fn on_proxy_route_changed(&self, platform: &str);
    /// 代理配置错误重置/手动重新检测后触发立即检查
    pub fn on_proxy_recheck(&self, platform: Option<&str>);
    /// 当前各平台代理健康状态
    pub fn proxy_health(&self) -> Vec<ProxyPlatformHealth>;
}

// 1B 在 monitor.rs 抽取 MonitorHandle 并让 monitor::spawn 返回 Arc<MonitorHandle>；
// 1B 先返回空实现/默认状态，2A 实现探测、清理与通知；state.rs 1B 保存句柄，2C 提供命令访问。

impl DanmakuHub {
    /// 手动重试：重置计数/状态并 notify 同一 runner；已停止但 refs>0 返回 true；无连接/已关闭返回 false
    pub fn retry_room(&self, room_id: &str) -> bool;
    /// 录制等待恢复/续录时调用：即使处于 Exhausted/ConfigError 也重置计数并唤醒同一 runner 重连，复用 writer
    pub fn wake_for_recording(&self, room_id: &str);
    /// 查询当前弹幕连接状态；无连接返回 None
    pub fn status(&self, room_id: &str) -> Option<DanmakuStatus>;
    // 状态变化发 danmaku://state(DanmakuStatus)；订阅由 DanmakuHub 内部维护
}

pub const EVENT_DANMAKU_STATE: &str = "danmaku://state";
```

---

## 3. 分阶段实施细节

### 3.1 Phase 1A：契约、代理核心、健康中心与子进程环境

1. **平台注册表 `platform/registry.rs`**：
   - 按 261 §4.1 填写四平台元数据：轻量 `probe_url`（B 站 `room/v1/Room/get_info`、抖音/斗鱼/虎牙 favicon）、`api_domains`（含抖音 `bytedance.com` 覆盖 `ttwid.bytedance.com`）、`image_cdn_hosts`、`image_referer`（初始 `None`）；
   - 提供 `all()`、`find(id)`、`is_valid(id)`、`domain_belongs(platform, host)`、`is_allowed_image_host(platform, host)`；
   - 通配符按点分边界匹配：`*.hdslb.com` 匹配 `i0.hdslb.com`，不匹配 `evilhdslb.com`；host 归一化小写、拒绝尾点/IP/非默认端口；
   - 单测核对所有生产 API 域名常量（含 `ttwid.bytedance.com`）均在对应 `api_domains` 中。
2. **子进程环境统一清理（[process.rs](../src-tauri/src/process.rs)）**：
   - 在 `background()` 中对 `http_proxy`、`https_proxy`、`all_proxy`、`no_proxy` 及大写同名共 8 个变量调用 `env_remove`，`background_async` 自动继承；
   - 盘点并迁移仍直接调用 `std::process::Command::new` 拉起 FFmpeg/探测器的生产代码（测试代码不要求）；外部浏览器打开链接不走该清理（由系统浏览器决定）；
   - 该清理无条件生效（即使代理总开关关闭）。
3. **代理地址、凭据与 origin 绑定（[settings.rs](../src-tauri/src/settings.rs)、[db.rs](../src-tauri/src/db.rs)）**：
   - **显式端口校验**：先用原始 authority（去 scheme、切掉 `/?#`、去 userinfo、处理 `[ipv6]:port`）检查是否出现 `:<digits>`，再用 `url::Url::parse` 解析；不能直接要求 `Url::port().is_some()`（url 2.5 会把 `:80`/`:443` 规范化为 `None`）；协议只允许 `http`/`https`，`socks5://` 等明确报错；路径只允许空或 `/`；不允许查询参数、片段、控制字符；IPv6 保留方括号；去掉首尾空白和末尾单斜杠；
   - 规范化后的 URL 按 `url` 序列化（默认端口省略），统一 `origin()` 为 `scheme://host[:port]`（默认端口省略）；凭据绑定、撤销比较、运行时匹配全部使用同一个函数；
   - 内嵌 `user:pass@` 从 URL 拆出并 percent-decode；用户名非空、不含 `:`/控制字符、<=255 字节；密码非空、不含控制字符、<=1024 字节；校验错误不包含密码原文；
   - 凭据结构为 origin 分条的有界 map（最多 8 条 LRU）`{ origin: { username, password } }`，整体加密为 `enc:v1:` 保存于 `network.proxy_auth`；条目带 `last_used_ms`；`validate_and_normalize_url` 返回 `embedded_auth` 与 `origin`；
   - 校验模式：`proxy_enabled=true` 时强制地址非空且格式合法（`required=true`）；`proxy_enabled=false` 时允许地址为空并**跳过代理格式强制校验**（保留/清理原值并只限制长度/无控制字符），确保数据库地址损坏时用户能先关闭总开关保存设置；`proxy_test` 始终校验草稿；
   - `load`：读取并解密 map；**仅当当前 `proxy_url` origin 在 map 中**才回显 `proxy_has_auth=true`/`proxy_username`；其他 origin 条目保留但绝不用于当前地址；解密失败/JSON 损坏记 `WARN` 按空 map 处理且**保留损坏密文不覆盖**（普通设置保存不写 `network.proxy_auth`），显式 `proxy_credentials_set`/`clear` 才修复/清空；过滤未注册平台并记 WARN、排序去重；`proxy_url` 非法/空但 `proxy_enabled=true` 时不静默变直连：在 `ProxyRuntimeConfig` 标记 `config_invalid`（顶层 `config_error=proxy_config_invalid`），受影响平台进入 Fail-Closed `config_error` 并记 `WARN`，不 panic；`Settings.proxy_url` 回显保存的原始字符串（正常保存必为规范化无凭据地址）供用户修正，不把它改成空或关闭；
   - `save`：忽略前端只读字段；**即使总开关关闭也先尝试按正常规则解析 URL 并剥离内嵌凭据**（合法则规范化保存并写凭据条目）；仅当关闭状态下 URL 为空，或提交的非法字符串与数据库当前已存的损坏原值完全一致时允许原样保存（用于关闭损坏配置/保存其他设置），**新输入的非法地址仍拒绝并提示**；地址 origin 变化只改变当前生效 origin，**不删除任何已有 origin 条目**；地址栏内嵌新 `user:pass@` 时只写入/覆盖新 origin 条目，保留旧 origin 供撤销；LRU 淘汰在写回时执行，排除当前 origin、以及“本次 origin 切换”前的旧当前 origin（保证撤销）；仅改平台/更新器/大小写但 origin 不变保留生效；保存时 `proxy_platforms` 含未知注册表 ID 时拒绝并返回用户校验错误，合法 ID 排序去重（`load` 则过滤旧库未知 ID 并 WARN）；
   - **原子持久化与写锁**：`settings::save` 把 `network.proxy_*` 设置键与（仅当有地址内嵌凭据变化时的）加密凭据 map 放进同一个 `db.set_settings` 事务；`proxy_credentials_set/clear` 也写 map 并构造返回 `Settings`；应用层引入 `proxy_write_lock: tokio::sync::Mutex<()>`，覆盖“spawn_blocking 读改写数据库 + `ProxyManager::apply` + 健康/事件更新”的整段，`settings_update`/`proxy_credentials_set`/`proxy_credentials_clear` 共用该锁，确保运行时应用顺序与数据库提交顺序一致；DB/TLS/客户端构建在 spawn_blocking 中完成，快速路径不阻塞 UI 线程；
   - `proxy_credentials_set` 写入数据库当前已保存且有效的 `proxy_url` 对应 origin 条目；`proxy_credentials_clear` 清空整个 map（物理删除密文，不可撤销，前端二次确认）；`set_proxy_credentials` 要求数据库当前保存的 `proxy_url` 有效，前端在地址草稿未保存/非法或与已保存地址 origin/URL 不一致时禁用保存凭据；
   - 新增 `clear_proxy_credentials(db)`、`load_proxy_runtime(db) -> ProxyRuntimeConfig`（含 origin、当前 origin 生效凭据、平台、updater、config_invalid、端点配置指纹：`enabled` + 规范化 origin + 生效凭据哈希；指纹不暴露密码）；
   - `defaults()` 补齐新字段；旧库缺键回落默认值。
4. **客户端池与画像（`proxy/http.rs` / `proxy/mod.rs`）**：
   - 直连客户端：5 种画像全部 `.no_proxy()`（认证/更新器/emote/图片通道也一样）；
   - 代理客户端：`Proxy::all(url)`，有凭据时 `.basic_auth()`；**不附 loopback `NoProxy`**（防止目标/重定向落入 `127.0.0.1`/`localhost`/`::1` 时绕过代理直连本机）；为带自动跳转的画像配置自定义 redirect policy，拒绝回环/链路本地/未指定/私有网段字面量变体与 userinfo（非法跳转按目标/业务错误处理，不直连）；按「代理 origin + 凭据指纹」缓存；只改勾选列表不重建；同一时刻只保留当前配置对应池或做有界淘汰，防止反复编辑地址/凭据累积旧连接池；
   - 客户端构建失败返回 `ProxyError`，由 `apply` 记录为配置错误，不 panic；同指纹 `apply` 可作为 `proxy_recheck` 的重建入口（重建客户端/中转、成功后 `clear_config_error`，不重置 fingerprint/通知周期）；
   - 更新器 UA 由调用方按 `OmniRec/{version}` 在请求上设置，不固化在客户端；`resolve_http(platform, profile)` 与 `resolve_updater()` 在一次快照读取内原子返回 `(Client, RouteContext)`；禁止再暴露分开的 `route_context`/`http_client` 组合；
   - `ProxyManager::apply` 只对平台路由/地址/凭据/总开关/平台列表变化递增 image generation；仅 updater 开关变化时输出 `runtime_changed=true` 但 generation 不变/事件仍发以更新 `ProxyRuntimeInfo.proxy_updater`；**任何健康/配置错误/epoch 变化不递增 generation，而是递增 `health_revision` 并广播事件**；apply 在同一原子快照内计算 `endpoint_fingerprint`，先更新运行时快照/当前 generation 与健康中心 epoch/health_revision，再调用 `begin_endpoint_config(fingerprint, generation)`（仅指纹变化）或 `sync_runtime(platforms, generation)`，不得误重置通知周期；释放内部写锁后再广播 watch/事件；
   - 应用新配置失败（地址非法或客户端/中转构建失败）时，**不能保留旧可用配置继续发请求**：运行时快照替换为 `config_invalid` 并记录顶层 `config_error=proxy_config_invalid`；受影响平台 `resolve_http`/`resolve_updater` 直接返回 `ProxyError`/`proxy_config_invalid`（不发起任何网络），并在健康中心把当前走代理平台标为 `config_error`；未选入走代理的平台直连客户端仍可用，总开关关闭/更新器开关关闭等未使用代理的路径仍直连（仅 `.no_proxy()` 直连客户端自身构建失败属全局内部错误时也返回配置错误）；进行中的旧会话按“不打断录制”沿用旧桥/旧路由直到重连或收尾。
4b. **原始 CONNECT 诊断与端点控制面验证 `proxy/diagnose.rs`**：
   - 抽出与 `proxy/bridge.rs`、`proxy/ws.rs` 共用的 CONNECT 握手/状态分类函数（读取响应头上限 16 KiB、不吞隧道后续字节、只接受 200；407→auth；4xx 非 407→rejected；5xx/EOF/畸形/响应读取超时→tunnel_failed；连接/超时→connect_failed；HTTPS 代理外层 TLS 证书/握手失败→tls_failed）；
   - `ProxyManager::diagnose_connect(target_host, target_port, target_scheme)` 使用当前代理端点/生效凭据/`TlsRoots`，5 秒总超时，不发业务数据、不带 Cookie、不写健康中心/日志明文密码：**HTTPS 目标**发完整 CONNECT 并按响应状态判定（200 返回 `kind=None` 表示代理控制面可达、原错误按目标侧处理；5xx/畸形/EOF/超时返回 `Some(proxy_tunnel_failed)` 待进一步验证）；**HTTP 目标**只建立代理 TCP 连接（必要时外层 TLS），连接/TLS 失败按前者分类，成功返回 `kind=None`（原错误按普通网络/目标错误处理）；需要区分端点级时由上层 `map_reqwest_error` 用平台调用 `verify_endpoint_control(platform)`；HTTP 目标经 reqwest 收到非 407 HTTP 响应不进入诊断，按平台/业务响应处理（已知限制写入文档，平台 API 必须 HTTPS）；
   - **`verify_endpoint_control(platform)`**：使用同一代理端点/凭据/`TlsRoots`，对平台 `probe_url` 的 HTTPS authority 做 5 秒最小 CONNECT（或 HTTP 探针）验证，按「端点指纹 + 平台」1–2 秒单飞聚合；失败（连接/TLS/407/4xx/5xx/畸形/EOF/超时）返回端点级 `ProxyErrorKind`（5xx/EOF/畸形/超时归一为 `proxy_tunnel_failed`；4xx→rejected；407→auth 等），成功（CONNECT 200 或收到任何 HTTP 响应）返回 `None`（目标级错误）；HTTP 目标/桥/WS/FFmpeg guard 的 `proxy_tunnel_failed` 统一经此验证；
   - `map_reqwest_error` 仅在 proxied 且**发送/接收请求错误**（非 request build/body/decode 错误，非 HTTP 407 响应）时 await 诊断；**诊断目标优先取 `err.url()`（reqwest 实际失败 URL，重定向后为最终目标），仅缺失时才回退原入参 URL**；按「端点指纹 + 目标 scheme/host:port」短 TTL（1–2 秒）单飞合并；诊断得到 `tunnel_failed` 时调用 `verify_endpoint_control`（或复用单飞结果）再分类为 `PlatformError::Proxy(proxy_tunnel_failed)` 或普通 `Network`；诊断失败/竞态配置切换导致无法确定时回落普通 `Network`（不误报 auth；连接失败可判 `proxy_connect_failed`）；**所有映射先比较 `ctx.generation` 与 `ctx.health_epoch`：不匹配时只返回降级的普通 Network/业务错误，不写健康/通知**；
   - `map_reqwest_error`/`verify_and_map_tunnel` 为 `async fn`；`map_proxy_error` 同步供明确类型（connect/TLS/auth/rejected）复用，调用方传入发起 attempt 时捕获的完整 `RouteContext`；`map_proxy_response` 按目标 scheme 处理 407（仅 HTTP 目标可能是代理 auth；HTTPS 目标 407 为源站响应并 mark_ok）与成功 `mark_ok_at`；测试覆盖 `ReportHealth`/`Silent` 只上报一次/零上报、旧 generation/health_epoch no-op、重定向后诊断目标、HTTPS 源站 407、CONNECT 502 端点级/目标级；
5. **本地中转 `proxy/bridge.rs`**：
   - 每个「代理 origin + 凭据指纹」共享一个实例；监听 `127.0.0.1:0`，32 字节随机令牌；每个 guard 生成独立会话 nonce，本地 Basic 用户名为 `omnirec-<nonce>`、密码为令牌，常量时间校验用户名格式/密码；未鉴权返回 407 + `Proxy-Authenticate: Basic realm="omnirec"` + `Connection: close`；
   - 请求头读取超时 5 秒、上限 16 KiB；上游连接/外层 TLS/CONNECT 响应头超时 10 秒、响应头上限 16 KiB；读取 CONNECT 响应不吞掉隧道后续字节；
   - 目标校验拒绝回环、链路本地、未指定/组播及常见私有网段字面量与非规范本机变体（`localhost.`、IPv4-mapped IPv6、十进制/缩写 IP 等；不解析域名，域名交上游）；IPv6 方括号解析正确；代理服务器本身在回环允许（Clash 场景）；威胁模型文档中明确令牌并非目标白名单，同用户进程拿到令牌仍可经代理访问任意公网 host:port；
   - 上游连接失败/外层 TLS 证书失败/连接超时分别记录 `proxy_connect_failed`/`proxy_tls_failed`/`proxy_connect_failed`；CONNECT 407 记录 `proxy_auth_failed` 并回本地 502；4xx（非 407）记录 `proxy_rejected`；5xx/畸形/EOF/响应读取超时记录 `proxy_tunnel_failed`（是否端点级由 `verify_and_map_tunnel` 验证，见 §2.3），均回本地 502；上游错误写入**按会话 nonce 分开的**错误快照（`ProxyErrorKind` + 单调序号/时间），guard 只读取本人 nonce 且序号晚于 guard 创建的错误；**并发安全的成功清理**：每次上游尝试启动记录 `start_seq`，只有明确成功（CONNECT 200、CONNECT 隧道内收到目标 HTTP 响应、或回退分支收到 2xx/3xx/非歧义成功响应）才清空 `seq < start_seq` 的旧错误，若期间已有更新失败则保留；绝对地址回退的 4xx/5xx 等歧义响应不清除旧错误；guard 释放清理该 nonce，带 TTL 兜底；
   - **HTTP 目标默认 CONNECT-first**：收到 `GET http://host/...` 后先向上游发送 `CONNECT host:port`；上游 200 → 在隧道内发送 origin-form 请求（`GET /path HTTP/1.1` + `Host`），之后响应状态全部属于目标；上游 CONNECT 的控制面状态按上一条规则分类；
   - **绝对地址回退分支**（仅当上游对 CONNECT 返回 `405`/`501` 时启用）：每连接单请求，仅 GET/HEAD/OPTIONS，拒绝带请求体/chunked；剥离客户端 Proxy-* 头、注入上游 Basic、校验并转发目标，强制请求与响应 `Connection: close` 并保留 body framing；流式转发响应；同一连接第二个请求不会被透传；**上游 407 必须拦截为 `proxy_auth_failed` 并返回本地 502，不得透传给 FFmpeg**；其余 4xx/5xx 与源站响应不可区分，只作为目标 HTTP 响应透传，不记录为 `proxy_rejected`/`proxy_tunnel_failed`，不据此写健康或恢复；仅 2xx/3xx 按并发序号清旧错误；
   - 并发限制：全局单实例 256、单会话 32（常量可调）；超限仅关闭本地连接并记录诊断日志，不写入代理错误快照、不触发健康中心/通知（避免多路 HLS 高并发误判代理故障）；accept 循环用 `Weak` 或显式关闭句柄避免与桥结构形成引用环；关闭时广播 watch 信号并中止在途连接任务；
   - `FfmpegProxyGuard(Option<Arc<LocalConnectBridge>>, session_nonce)` 暴露 `last_error()`；`ProxyManager::shutdown_bridges()` 关闭所有已注册桥（含旧配置 guard 仍持有的桥）。
6. **统一弹幕建连 `proxy/ws.rs`**：
   - `ProxyTransport` 实现 `AsyncRead + AsyncWrite + Unpin + Send`；直连/代理都调用 `client_async_tls_with_config` 返回同一 `WsStream` 类型；
   - 代理路径：TCP 连代理；`https://` 代理先做外层 rustls 握手（SNI 为代理主机名/IP，去方括号；生产使用 `rustls-platform-verifier` 构建配置，与 reqwest 同一平台信任验证）；发送 CONNECT 并附 Basic 凭据；响应头上限 16 KiB 且不吞后续字节；只接受 200，407 映射 `proxy_auth_failed`，其他状态映射 `proxy_rejected`/`proxy_tunnel_failed`（tunnel_failed 经 `verify_and_map_tunnel` 确认）；
   - 内层 TLS 使用调用方指定 `WsTlsMode`；四平台默认 `NativeTls`（保持当前行为）；`TlsRoots::Custom { rustls_der, native_der }` 为 NativeTls/Rustls 测试提供自签根证书；
   - 整流程外层 10 秒超时；错误明确区分代理连接/代理 TLS/代理认证/代理拒绝/端点级隧道失败/目标握手；`ws_connect` 在入口原子捕获当前 `RouteContext`（generation+health_epoch），明确错误经 `map_proxy_error`、隧道失败经 `verify_and_map_tunnel` 转成 `PlatformError` 返回并只上报一次（旧上下文降级普通错误/不写健康），目标侧握手错误保留普通错误（不误报代理）；HTTP 前置接口错误由调用方通过 `PlatformHttp` 统一入口得到结构化 `PlatformError`；
7. **FFmpeg 路由 `ffmpeg_route`**：
   - 直连：返回空参数、空环境、空 guard、当前 `RouteContext`；
   - 走代理：**所有代理形态统一** `effective = http://omnirec-<nonce>:<令牌>@127.0.0.1:<端口>` 并返回共享中转 guard，不再有直接传上游 HTTP 代理的路径；
   - 环境变量：`http_proxy`、`HTTP_PROXY` 设为 `effective`；`no_proxy`、`NO_PROXY` 设为 `127.0.0.1,localhost,::1`；输入选项 `["-http_proxy", effective]`；
   - 取得路由原子返回 `RouteContext`（`proxied`/`generation`/`health_epoch`），调用方启动前复核并把完整上下文存入 `Active`/`SlotState`/`FfmpegProxyGuard`；路由/桥获取失败按该上下文经统一映射返回 `PlatformError`（`proxy_tunnel_failed` 走 `verify_and_map_tunnel`）；旧 generation 或旧 health_epoch 的结果不写当前健康。
8. **共享健康中心 `proxy/health.rs`**：
   - `ProxyHealthHub` 保存当前走代理平台的 `ProxyPlatformHealth`（`ok` / `down` / `config_error`，`error_code`、`since`）与内部 `health_epoch`、`failed_authority`、当前 generation、全局 `health_revision`，实现 §2.3 的完整 API；`sync_runtime`/`begin_endpoint_config`/`reset_platform` 在健康中心锁内更新 generation/平台集合并推进相关 platform `health_epoch` 与 `health_revision`（begin 还清空周期与旧失败，令通知回到 Idle 已武装）；`mark_failure`/`mark_failure_at` 幂等更新健康并加入本轮 `failing_platforms`（仅当平台在当前走代理集合且 generation+health_epoch 均匹配才生效）；`proxy_connect_failed`/`proxy_rejected`/`proxy_tunnel_failed`（仅端点级）进入 `down`；`proxy_auth_failed`/`proxy_tls_failed`/`proxy_config_invalid` 进入 `config_error`；`mark_ok`/`mark_ok_at` 幂等恢复健康并从 `failing_platforms` 移除（同一上下文校验；若 `failed_authority` 非空，仅 authority 匹配或恢复探针确认全部目标可达时才清除）；
   - 纯状态机计算探测间隔 15/30/60 秒封顶、`due_probe(now)`、配置错误不探测（`proxy_rejected`/`proxy_tunnel_failed` 可探测）；`config_error` 由配置/凭据变更或探测/请求成功清除；`proxy_recheck` 只设立即探测标志，不先改状态；monitor 调度前读健康快照，`down`/`config_error` 平台跳过请求（启动期已损坏配置也不先发首轮请求），恢复清理后错峰唤醒；
   - 通知状态机按 §2.3：`Idle/Pending/Consumed + failing_platforms + endpoint_fingerprint + rearm_at(health_revision)`；`pending_unavailable_notice` 在发送时按当前仍失败的走代理平台动态生成 payload（`platforms` 升序；`error_code` 优先级：config 错误优先于 down 错误，down 顺序 `proxy_connect_failed` > `proxy_rejected` > `proxy_tunnel_failed`；`detail` 可选）；平台取消勾选无其他失败时丢弃但不重置周期；`begin_endpoint_config` 才立即重置；集合清空后进入 Consumed 并设 `rearm_at = now + NOTICE_STABLE_HEALTHY_WINDOW`（默认 300 秒），窗口内新失败不发新通知并重置窗口，连续健康到期才回 Idle（已武装）；`notify_error=false` 标记 Consumed 不补发；
   - 前端就绪握手：`mark_ui_ready()` 由幂等 `app_ui_ready()` 调用；worker 仅在 `ui_ready` 后调用 `pending_unavailable_notice()`；`mark_notice_delivered()` 统一处理已发送或 notify 关闭的消费；若 worker 尚未启动，`ui_ready`/pending 状态保留到 worker 启动后处理；
   - 订阅事件携带平台、状态、错误码、generation、health_epoch、health_revision、failed_authority，供录制/观看/弹幕/命令与 `network://proxy-changed` 事件转发任务使用；`sync_runtime` 增删健康展示不改周期但推进相关 epoch；`request_recheck` 唤醒 worker；`clear_config_error(generation)` 供 `proxy_recheck` 同指纹重建成功后清除构建型顶层错误，不重置周期。
9. **后端文案（[i18n.rs](../src-tauri/src/i18n.rs)）**：
   - 一次性补齐全部代理错误与 `proxy_config_invalid`/`proxy_rejected`/`proxy_tunnel_failed`/`test_unexpected_status`/`test_timeout`、地址校验错误、凭据 origin 不匹配与清除确认提示、健康通知（仅 `proxy_unavailable` 及平台/错误类型参数）、中转上游错误、会话重试/等待/配置错误/媒体时间轴状态文案、代理测试结果的中英文；**稳定错误码到展示文案的映射集中管理**（`ProxyErrorKind::code()`/i18n），`RecordingInfo.waiting_reason`、`ProxyRuntimeInfo.config_error`、`DanmakuStatus.error_code`、`ViewSlotInfo.error_code`、`AppNotice.error_code` 只传稳定错误码；不添加恢复通知文案。

### 3.2 Phase 1B：显式路由迁移、Monitor 句柄与接口桩

1. 在 [platform/http.rs](../src-tauri/src/platform/http.rs) 实现 §2.4 完整 `PlatformHttp`。保留每个现有方法的参数、Cookie 注入、体积上限、状态码映射与返回类型；删除 `client()` 与旧全局函数。每次发送通过 `resolve()` 原子取得 `(Client, RouteContext)`；所有发送失败统一 `await map_error(err, ctx)`（内部 `map_reqwest_error(..., ReportHealth)`，使用 `err.url()` 诊断），收到响应先调用 `map_response(url, status, ctx)` 按 scheme 处理 407/成功恢复再走原非 2xx 分类；`read_body_capped` 等响应体读取错误不判代理故障。同步迁移 `PlatformHttp` 外仍保留的 `.send()`/client 直接调用入口（含 `huya.rs` 探测的外层 4s timeout 改为统一请求超时包装）；不得分开调用 `resolve_http` 与构造请求。短链 `bilibili::expand_short_link` 改 `Result<Option<String>, PlatformError>`，同步适配 `commands::room_add` 透传代理错误；审计 `.ok()?`/`if let Ok` 网络调用（如 `ensure_ttwid_cookie`）。
2. 迁移以下文件的全部调用点（按当前基线统计，包含直接 `.send()` 的自定义请求）：

| 文件 | 平台 | 调用点数（约） | 备注 |
| --- | --- | --- | --- |
| [account.rs](../src-tauri/src/account.rs) | `bilibili` | 11 | 扫码/续期显式 Cookie/Set-Cookie 保持 |
| [bilibili.rs](../src-tauri/src/platform/bilibili.rs) | `bilibili` | 10 | 短链跳转改 `Result<Option<String>, PlatformError>`，保持最终域名校验并透传代理错误；`commands.rs::room_add` 同步适配 |
| [huya.rs](../src-tauri/src/platform/huya.rs) | `huya` | 7 | 房间页/取流反码保持体积上限；4s 探测超时改统一发送辅助，禁止吞掉代理错误 |
| [douyu.rs](../src-tauri/src/platform/douyu.rs) | `douyu` | 6 | Date 头签名保持 |
| [douyin_follow.rs](../src-tauri/src/platform/douyin_follow.rs) | `douyin` | 5 | 自定义 Cookie/401/403/412/429 分类与 body 上限保持 |
| [douyin.rs](../src-tauri/src/platform/douyin.rs) | `douyin` | 4 | 含 ttwid 注册、页面/enter 自定义请求，统一错误映射 |
| [danmaku.rs](../src-tauri/src/danmaku.rs) | 对应房间平台 | 4 | 仅 HTTP 调用；新增 `retry_room`/`status`/`EVENT_DANMAKU_STATE` 接口桩与错误结构化封装类型 |
| [douyin_ws.rs](../src-tauri/src/douyin_ws.rs) | `douyin` | 3 | 页面/短链请求错误映射 |
| [douyu_follow.rs](../src-tauri/src/platform/douyu_follow.rs) | `douyu` | 2 | |
| [huya_follow.rs](../src-tauri/src/platform/huya_follow.rs) | `huya` | 2 | WUP 二进制 POST 保留 headers |

3. 测试中的 `client().get(...)` 改为 `let (client, ctx) = for_platform("<platform>").resolve()?; client.request(...)`，并使用同样错误映射；补并发 apply 测试证明同一请求的 client 与 RouteContext 来自同一快照、以及热更新交错时不会出现旧上下文配新客户端。
4. [broker.rs](../src-tauri/src/broker.rs) 完整实现 `reset_platform_route`：清 `groups`、`infos`、`failures`、`gates` 时间戳并递增 `platform_epochs`，保留在途共享锁；`note_failure` 对 `PlatformError::Proxy` 不写入平台失败冷却；补跨平台隔离、在途 epoch 丢弃与代理错误不冷却单测。
5. [monitor.rs](../src-tauri/src/monitor.rs) 抽取 `Monitor`/`MonitorHandle` 与命令通道/唤醒 `Notify`：`monitor::spawn` 返回句柄；1B 提供 `on_proxy_route_changed`、`on_proxy_recheck`、`proxy_health` 的空/基础实现并接入 [state.rs](../src-tauri/src/state.rs)（`AppState` 保存 `monitor` 句柄与常驻 `server: Arc<StreamServer>`；后者当前仅 debug 字段）；2A 实现真实代理逻辑并在 `monitor::spawn` 内启动**独立于房间监控循环与间隔的 proxy health worker**（即使 `monitor.interval_sec=0`、无房间、平台监控暂停也运行，消费健康中心、按 15/30/60s 探测、发唯一一条不可用通知）以及 `proxy-changed` 事件转发任务（订阅健康中心，合并 `ProxyRuntimeUpdate` 并 `emit`；不依赖 monitor 循环持有 StreamServer token）；监控循环改为可被命令/健康探测唤醒，不能只靠 `sleep(TICK)`。
6. 本阶段结束时代理默认关闭；在未设置代理环境变量时全量 `cargo test --locked --lib` 通过。**注意**：直连客户端增加 `.no_proxy()` 且子进程清空代理环境变量，按产品口径是有意行为变化；走代理客户端不再有 loopback `NoProxy`（由桥/redirect policy 显式拒绝回环目标）；基线测试若在设置 `HTTPS_PROXY` 的环境运行，需要按新契约断言直连。**`Cargo.lock` 会因根包新增直接依赖边而变化（包版本不变），不能要求 diff 为空，只要求无新版本/锁文件可 `--locked` 构建。** 测试使用非回环合成域名（如 `platform.test`）经 127.0.0.1 Mock 代理应答/隧道，避免命中直连 NoProxy 或被桥/调试目标校验拒绝；直连断言访问 127.0.0.1 本地目标，代理计数为零；另补“走代理请求重定向到 127.0.0.1 不得直连本地服务”测试。

### 3.3 Phase 2A：认证、更新、监控探测与全局通知

1. **认证模块与统一错误映射**：
   - [douyu_auth.rs](../src-tauri/src/douyu_auth.rs)：删除私有客户端，改用 `proxy::resolve_http("douyu", AuthNoRedirect)`（保留 15s 超时、无跳转、gzip、UA、响应体上限与现有 Probe/Transient 分类）；
   - [huya_auth.rs](../src-tauri/src/huya_auth.rs)：改用 `resolve_http("huya", AuthDefault)`；
   - [douyin_auth.rs](../src-tauri/src/douyin_auth.rs)：改用 `resolve_http("douyin", AuthDefault)`；
   - [account.rs](../src-tauri/src/account.rs)：确认扫码/刷新/复验全部走 `bilibili` 路由；
   - 认证模块中所有 `.send()`/响应分支在发送前用 `let (client, ctx) = resolve_http(...)` 原子取得客户端与 RouteContext，改用 `await proxy::map_reqwest_error(..., ctx, ..., ErrorReporting::ReportHealth)` 与 `map_proxy_response(..., ctx, ...)`（`err.url()` 诊断；`proxy_tunnel_failed` 走 `verify_and_map_tunnel`）：代理错误转为带 `proxy_*` 错误码的 `AppError::Platform`/刷新状态消息（不转为 `AppError::User`、不误标登录失效，代理错误时**不得 emit `credential_expired`**），由统一入口一次上报健康中心；成功收到可判定隧道已建立的响应会按完整上下文 `mark_ok_at`（HTTPS 源站 407 不判代理错误）；各平台补 HTTP 目标 407、HTTPS 源站 407、连接拒绝、代理 TLS 失败、CONNECT 5xx 端点级/目标级单测与“只上报一次”断言。保持原有 Probe/Transient 语义：代理错误可显示为暂时无法验证但状态保留具体 `proxy_*` 消息/状态，不写成账号过期。
2. **账号不误判**：在各平台复验/续期分支确认 `PlatformError::Proxy` 只视为「暂时无法验证」：不标记失效、不发登录失效通知；认证状态/错误消息显示具体代理错误；代理错误不得把账号标记为 expired。
3. **更新器**：[updater.rs](../src-tauri/src/updater.rs) 生产路径每次检查用 `let (client, ctx) = proxy::resolve_updater()` 原子取得客户端与上下文，每次请求携带 `OmniRec/{version}` UA；总开关关闭或 updater 开关关闭时直连 `.no_proxy()`。代理错误通过 `map_reqwest_error(..., ctx, ..., ErrorReporting::Silent)`（`err.url()` 诊断，`proxy_tunnel_failed` 走 `verify_and_map_tunnel`）生成具体错误/离线结果（不上报健康中心、不触发平台代理通知；旧 generation/health_epoch 降级普通网络错误）。补 Mock 代理测试验证开关优先级（总开关关闭 + updater=true 仍直连；总开关开启 + 平台列表为空 + updater=true 走代理）。
4. **动图表情**：[emote_frames.rs](../src-tauri/src/emote_frames.rs) 固定使用 `resolve_http("bilibili", AssetNoRedirect)`（保持禁跳转、8 秒、4 MiB 上限、不注入账号 Cookie；对共享 UA 变化做真实 CDN 验证）；用同一次 resolve 的 `(client, ctx)` 发请求，代理错误通过 `Silent` 映射返回可用错误文案，不上报健康中心/不触发通知、旧上下文降级普通错误。
5. **监控健康探测与恢复（[monitor.rs](../src-tauri/src/monitor.rs)）**：
   - 实现 `on_proxy_route_changed`/`on_proxy_recheck`：`on_proxy_route_changed` 清平台 `not_before`、单房 schedule 退避/错误、`missing`/`unfollow_misses`、`manual_probe` 状态、follow snapshot 中受影响项；调用 `broker.reset_platform_route(platform)`；把该平台房间下次检查设为 `now + 0..2s` 错峰；通过 `Notify` 立即唤醒循环；`on_proxy_recheck` 只清 schedule 退避并错峰立即检查，**不调用 `reset_platform` 把健康直接改成 ok**（健康由探测成功后的 `mark_ok` 更新）；
   - 所有请求错误分支（`run_douyin_follow_cycle`、各平台 `run_batch_check`、`check_room_with_live`、`check_room_error`、手动房探测降级/fallback）先识别 `PlatformError::Proxy`：
     - `PlatformHttp` 的统一错误映射已按 `ReportHealth` 调用一次 `mark_failure`（幂等），监控分支不再重复手工上报；读健康状态决定是否暂停；
     - 可重试 `proxy_connect_failed`/`proxy_rejected`/端点级 `proxy_tunnel_failed`：暂停该平台批量/单房检查，不累加房间退避，不触发批量冷却；
     - 配置错误 `proxy_auth_failed`/`proxy_tls_failed`/`proxy_config_invalid`：进入 `config_error`，暂停检查但不安排周期探测；
     - 注意 `PlatformError::Proxy(proxy_rejected/proxy_tunnel_failed)` 不再被误归为 `config_error`；目标级不可达是普通 Network；成功收到可判定隧道已建立的平台响应由统一响应辅助 `mark_ok`（校验 generation+health_epoch+failed_authority）清除健康故障；
   - **独立 proxy health worker**（`monitor::spawn` 内额外 spawn，与房间调度循环/间隔无关）：
     - 监控调度（1B 后循环）在把房间放入批量/单房检查前查询健康快照：平台 `down`/`config_error` 直接跳过且不写房间退避/冷却（启动期已是配置错误也不先发首轮请求）；健康恢复清理后重新排期并 `Notify` 唤醒；
     - 每秒消费健康中心状态；**等 `app_ui_ready` 握手后**才调用 `pending_unavailable_notice()` 取当前 payload；若为 `notify_error=false` 或按 §2.3 无可发故障则直接 `mark_notice_delivered()` 消费（不发送、不补发）；否则构造唯一 `AppNotice { kind: "proxy_unavailable", platforms, error_code, detail, ... }` emit 后 `mark_notice_delivered()`（`platforms` 可为空表示仅顶层配置错误）；前端 ready 前只保留 Pending；恢复/全部 `mark_ok`/配置修复丢弃待发；**恢复后进入 Consumed 稳定窗口（默认 300 秒，`rearm_at`），窗口内再次失败不重新 Pending、不发新通知**；周期内其他失败/其他平台/房间/探测失败全部静默；**不发恢复通知**；
     - 对 `down`（含 `proxy_rejected`/端点级 `proxy_tunnel_failed`）平台且无在途 probe，按 15/30/60 秒封顶探测；每次 probe 启动时用 `resolve_http(platform, PlatformApi)` 原子捕获 `(client, ctx)`（含 generation+health_epoch），使用**不自动跟随重定向**的客户端匿名请求 `probe_url`（单请求 `.timeout(5s)`、不注入 Cookie、丢弃响应体，收到任意初始 HTTP 响应含 3xx/4xx/5xx 即该目标隧道可达）；若当前 `failed_authority` 非空且与 probe authority 不同，另行用最小 CONNECT/HEAD 请求验证该 authority 可达；探针自身遇到 CONNECT 5xx/畸形/EOF/超时（`proxy_tunnel_failed`）或 `PlatformError::Proxy` 直接视为端点级故障（不降级普通网络）；仅当固定 probe 与 failed_authority 均可达才 `mark_ok_at`，否则 `mark_failure_at`；所有结果携带 probe 启动时 ctx，若 generation/health_epoch 已变则 no-op；普通网络/业务错误仅在明确判定目标可达时恢复，探测自身失败不递归触发；
     - `config_error` 不周期探测；`proxy_recheck` 通过 `request_recheck` 唤醒立即探测（存储地址非法不改状态；构建型错误由命令层同指纹重建成功后再探测）；探测成功统一走恢复清理（清 schedule/退避、错峰唤醒、健康广播）；
     - 处理来自 `PlatformHttp`、认证、弹幕、录制/观看桥上报的 `mark_failure`/`mark_ok`；即使 `monitor.interval_sec=0`、无房间、平台监控暂停也持续工作；
   - 恢复时调用统一清理（清 schedule/退避、`broker.reset_platform_route`、健康中心 `mark_ok`（带 authority 与完整 ctx）广播；录制器通过订阅自行清失败冷却/唤醒等待会话；观看/弹幕订阅更新；事件转发任务推送 `network://proxy-changed` 并带新 healthRevision；**不发恢复通知**）；
   - 所有批量任务结果携带平台路由 epoch/健康 epoch，回传时若 epoch/健康代际已变则丢弃，避免旧路由失败结果污染恢复后的状态；
   - 配置/凭据变更（`ProxyManager::apply` 指纹变化）时健康中心重置候选项并推进 epoch、monitor 立即检查；`proxy_recheck` 保持原 `config_error`/`down` 直到探测结果成功才 `mark_ok`；**`proxy_recheck` 不清除当前通知周期**（同一配置下重检失败不重复发不可用通知；只有端点指纹变化或恢复后经过稳定健康窗口再次故障才开新周期）；平台勾选变化走 `sync_runtime`/`on_proxy_route_changed`，不重置通知周期；
   - 实现 `proxy_health()` 从健康中心返回快照（含 healthRevision 由事件/运行时合并）。

### 3.4 Phase 2B：录制、观看、弹幕

1. **录制（[recorder.rs](../src-tauri/src/recorder.rs)、新增 `recorder/timeline.rs`）**：
   - `start_inner` 循环记录当前 `RouteContext`（`proxied`/`generation`/`health_epoch`）；线路解析完成、取得 `FfmpegRoute` 后复核路由上下文与凭据代次，不一致则丢弃候选重新解析（复用现有最多 3 次循环并改为准确提示，不误报“登录状态正在变更”）；开录阶段遇到 `PlatformError::Proxy`（含 `ffmpeg_route` config_invalid）不记入 `start_failures`/录制失败冷却（`start_failure_is_counted` 对代理错误返回 false），由健康中心/监控暂停与等待设置修复接管；
   - 调用同步 `build_command` 前 `ffmpeg_route(platform).await`；走代理时统一使用中转路线（无密码 HTTP 代理也走桥），把 `input_args` 插在 `-i` 之前、`env` 设置到异步 Command；`FfmpegProxyGuard` 与 `FfmpegRoute.context` 一并存入 `Active`；`respawn_inner` 重新取得路由并替换 guard/context；
   - **`MediaClock` 与 sidecar（`recorder/timeline.rs`）**：
     - `MediaTimeline { version, anchor_wall_ms: i64, intervals: Vec<ClockInterval { id, active_start_wall_ms, active_end_wall_ms: Option<i64>, provisional_media_start_ms, provisional_media_end_ms: Option<i64>, confirmed_media_start_ms, confirmed_media_end_ms: Option<i64>, measured_media_ms: Option<i64>, end_reason, measured: bool }> }`；`MediaClock` 同时提供实时 provisional 时间（`provisional_media_ms(now)`，供录制中写 JSONL）与权威 confirmed 媒体时间（由已完成 interval 的实测分片媒体时长累计）。**watcher 一旦观测到 child 退出（`poll_exit` Some）、决定主动结束旧 child（stalled kill、画质升级替换）或进入等待，立即停止该 interval 的临时推进；旧 child 确认退出后测量本 interval 新落盘分片的实际容器/媒体时长，写入 `measured_media_ms` 与 `confirmed_media_end_ms = confirmed_media_start_ms + measured_media_ms`，原子写 sidecar（`NamedTempFile` + `sync_all` + persist）；下一段 spawn 时从其 `confirmed_media_end_ms` 开始，而不是从墙钟累计值开始**；无媒体输出/空分片/实测为 0 的 interval 不推进 confirmed 时间；stalled 看门狗判定无文件增长时先把 provisional 停在最后一次确认增长时刻（之后若恢复增长可另起临时区间/退出时按实测校正）；`wall_to_media_ms(wall)` 与 `media_to_wall_ms(media)` 基于 confirmed intervals 互逆映射（等待/未闭合尾部钳到最近 interval 端点）；首次 spawn 前创建 sidecar；内容损坏/缺失按旧行为并 WARN；暂停/恢复/退出检测/实测校正时写 `<录像stem>.timeline.json`（目录与录像同目录）；
     - 第一次 spawn 前创建 sidecar 并把 `.timeline.json` 加入 [filename.rs](../src-tauri/src/filename.rs) `recording_stem_in_use` 的受管旁挂扩展列表（与 `split.json`/`ffmpeg.pid` 同列），确保同名去重/路径预算正确；`start_inner` 启动 FFmpeg/建会话失败清理占位文件与空弹幕时同步删除 sidecar；`cleanup_empty_recording_files` 一并删除空录制的 sidecar；sidecar 在 manifest 写入 `media_timeline` 成功或会话恢复/终态清理完成后删除；finalize 失败保留 manifest 时保留 sidecar；启动恢复为终态/清单缺失但会话已终结的遗留 sidecar 做安全清扫（只按同 stem 且无活跃同 stem 会话判断）；
     - 启动恢复 `recover_parts`：`recover_split_manifest`/`recover_terminal_session` 读取 sidecar 得到 `MediaTimeline`，旧 manifest 无 `media_timeline` 时按旧算法；最后一个未闭合 interval 若存在分片，按其实际可读时长补齐 `confirmed_media_end_ms`，无法测量则记 WARN 并只对未闭合尾部保持旧行为；新 manifest 写 `media_timeline: Some(...)`；恢复生成 `SplitManifest` 时也写入 timeline 字段，避免二次崩溃丢失；`timeline.json` 不进入媒体库/缩略图/合并输入；
     - **时间基准与 JSONL 归一化**：第一段 spawn 成功为媒体 0；`RecordWriter` 改造为持有 `Arc<MediaClock>`（`new(path, rules, clock)`），`push` 使用 `clock.provisional_media_ms(now)` 写 `t` 并受时钟暂停期间丢弃消息约束，同时记录当前 interval 边界；在 finalize 前与崩溃恢复后强制执行 `normalize_danmaku_timeline`：按 sidecar `intervals[]` 把 JSONL 的 provisional `t` 映射到 confirmed 区间（同 interval 内保留相对偏移，超出 `confirmed_media_end_ms` 的 stall 尾部消息丢弃，下一 interval 的记录整体平移到其 `confirmed_media_start_ms`）；ASS 烧录/回放索引/弹幕切片只能消费归一化后的 JSONL；旧测试用固定时钟适配；`RecordWriter` 继续提供 `started_epoch_ms()`，新 manifest 同时写 `writer_started_ms`（writer 打开墙钟）与 `media_timeline` 以兼容已有 `writer_started_ms.is_some()` 判断；所有“是否有弹幕轨”判断用 `writer_started_ms.is_some() || media_timeline.is_some()`，切片时优先 `media_timeline`；仅旧 manifest 无 `media_timeline` 时走旧墙钟算法；
     - **切片对齐算法**：`clip_plans` 规划前将 `part_epoch`（分片 mtime）、`title_changes`、`now` 通过基于 confirmed intervals 的 `wall_to_media_ms` 映射到确认媒体时间（标题变化落在暂停区间时钳到暂停边界、排序去重，过滤边界不落在分片间隙导致 0 长度片段）；规划出的媒体边界经 `media_to_wall_ms` 还原为 `ClipPlan.started_at/ended_at` 墙钟值用于历史展示（禁止把媒体毫秒写入数据库绝对时间字段）；`slice_recording_tracks` 若 `manifest.media_timeline.is_some()`，使用归一化后的 JSONL `t` 与 `clip_windows`（各成品实际容器时长累计）得到的媒体偏移做 `slice_danmaku(offset, end_offset)`，不再减 `writer_started_ms`/`clip.started_at`；**新分支若 `danmaku_windows` 为空/数量不匹配，返回错误并保留主 JSONL 与 manifest 供重试，禁止回退旧墙钟切片**；旧 manifest 走原分支；`postprocess`/ASS/回放索引消费归一化后的 JSONL `t`，保留回归测试；测试断言以固定假 FFmpeg/同步源实测校准，单 interval 容差上限 5 秒（覆盖 R-01 的建连/GOP/尾帧 2–5 秒差），并验证 30 秒 stall 才退出、多次失败 spawn、多次 respawn 后偏移不累计、长等待完全扣除；画质升级/主动 stopped 重启旧 child 同样暂停/校正时钟；
   - **代理故障进入 waiting（同 watcher 内状态机）**：
     - `Active` 改为 `child: Option<Child>`、`guard: Option<FfmpegProxyGuard>`、`context: Option<RouteContext>`（本次 child 的 proxied/generation/health_epoch）、`waiting_proxy: bool`、`waiting_reason: Option<String>`（稳定错误码）、`waiting_since: Option<i64>`、`wait_notify: Arc<tokio::sync::Notify>`、`clock: Arc<MediaClock>`、`timeline_path: PathBuf`；`RecordingInfo` 同步设置 waiting 字段（含 `waiting_since`）；
     - FFmpeg 退出（含 `rw_timeout`/stall/非 0/早退）或 `plan_for_respawn` 失败时，**先读取 `guard.last_error()` 再释放 guard**，结合启动时 `context` 判断代理错误：`proxy_connect_failed`/`proxy_rejected`/`proxy_auth_failed`/`proxy_tls_failed`/`proxy_config_invalid` 以及经 §7.1 端点级验证确认的 `proxy_tunnel_failed` 进入 waiting，目标级不可达/普通网络不进入；明确错误经 `map_proxy_error`、`proxy_tunnel_failed` 经 `verify_and_map_tunnel` 映射/上报（同时校验 generation 与 health_epoch；旧上下文降级/no-op；平台不代理时也 no-op）；进入 waiting 不调用 `finalize`、不 `note_hard_failure`/`record_failure`、不递增 `restarts`/`stalls`/`eof_retries`；确认旧 child 已退出（若 stalled 则 kill_and_wait），设 `child=None`、移除 `.ffmpeg.pid`、调用 `clock.suspend_measured(now, measured_media_ms)` 写入实测时长并校正 sidecar（若退出观测时尚未暂停）、记录 `waiting_since`、广播房间；保留会话、分片、弹幕 writer；
     - **进入 waiting 前的路由判定**：先读当前 `ProxyRuntimeSnapshot`/健康快照；若当前平台已不再走代理（总开关关闭/取消勾选/改直连），旧代理错误不上报、不进入 waiting，转入普通断流续录/失败流程（按当前直连路由走原有预算/最终收尾）；若仍走代理但 `generation` 或 `health_epoch` 与 `active.context` 不同（配置已变或健康已推进），**旧 guard 错误不写入当前健康周期**，直接用新路由尝试恢复，新路由失败才按新错误上报并记录新上下文进入等待；上下文一致且仍走代理直接进入等待；健康 hub 对非走代理平台或旧上下文 no-op；
     - 把 `respawn_inner`/`platform_state`/`platform_confirmed_offline` 改为返回可区分结果（`Live`/`ConfirmedOffline`/`ProxyError(kind)`/`OtherError`），现有 watcher 的 `stalled` 分支（respawn 失败不再直接 `finalize("stalled")`）、`EOF` 分支（`platform_state` 不把代理错误压成 Unknown 后收尾）、异常退出分支都先识别代理错误转 waiting；guard 在分支 teardown 前读取；
     - **等待循环**：同一 watcher 调用 `wait_for_proxy_recovery(app, broker, room_id)`：循环 `tokio::select!` 订阅 `ProxyHealthHub::subscribe`（本平台变为 `ok` 且 epoch 更新）、`ProxyManager::subscribe_runtime()`（generation 变化）、`wait_notify.notified()`（用 `notify_one` 或先注册 notified 再检查，避免丢唤醒）、现有 shutdown 信号；进入 select 前先完成检查（stop_reason/room_removed/shutdown/health 状态/上下文 generation+health_epoch/是否仍代理）避免丢唤醒；收到 stop_reason（stopped/stream_ended/disk_lost/disk_full）→ 直接 finalize 对应 reason；room_removed → stopped；shutdown → 直接 break 让 `shutdown_all` 收尾（不在 watcher 内 finalize）；若运行中路由快照显示平台已改直连/全局关闭，退出等待并按普通断流流程重启直连；否则尝试恢复：获取新路由与 `broker.plan_for_respawn`（允许绕过冷却），若平台明确下播则 finalize stream_ended；若仍直播则同一 session/继续 `start_number` 启动子进程、`clock.spawn_at(now)`（从 confirmed 媒体起点开始新 interval）、写 pid、安装新 guard/context、清 waiting 字段（含 `waiting_since`）并继续正常 watcher 循环；若仍是代理/配置/其他错误保持 waiting 并更新等待错误码，不消耗预算；`proxy_recheck` 只有探测成功触发 `mark_ok` 才经健康订阅进入恢复（不强制唤醒失败配置）；
     - 配置错误（仅 `proxy_auth_failed`/`proxy_tls_failed`/`proxy_config_invalid`；`proxy_rejected`/`proxy_connect_failed`/端点级 `proxy_tunnel_failed` 为可重试 down）同样进入 waiting；配置/凭据变更（runtime generation 变化，包括取消勾选变直连）唤醒一次重试；`proxy_recheck` 成功或健康 `mark_ok` 唤醒；不安排周期重试；从 waiting 恢复的尝试不消耗重启预算，直到产生有效媒体；
     - **恢复预算事务化**：所有可能进入 waiting 的 respawn/恢复路径（watcher 正常/异常/EOF/stalled 分支、wait 循环恢复）在尝试前快照 `restarts`/`eof_retries`/`stalls`（并记录是否本次为恢复尝试）；仅当新 child 实际产出媒体（分片增长/确认媒体时长 > 0）或持续健康达到阈值后才提交对应计数；进入 waiting、spawn 后未产出媒体即因代理错误退出、取消/退出时回滚本次尝试预增的计数（包括 `replace_respawn_child` install 时对 `restarts` 的预增与 clean-EOF 分支随后调用的 `bump_eof_retry`）；`replace_respawn_child`/`respawn_inner` 需返回本次尝试是否提交预算，watcher 持有待提交快照；测试连续多轮“spawn 成功但代理立即失败 → waiting → 唤醒”仍保持同一会话且预算不耗尽；
     - 恢复/配置变化时清除该平台录制侧 `hard_failures`/`start_failures`/普通失败冷却；清除错误显示等；脱敏覆盖 `omnirec-<nonce>:<token>@`/上游密码；等待期间不因 waiting 发失败通知；
   - **等待会话与退出/计数**：
     - `is_recording(room_id)` = active map 包含（运行+等待）→ 防重复开录；`active()` 返回 `RecordingInfo` 带 `waiting_proxy`/`waiting_reason`/`waiting_since`（稳定错误码与进入等待时间）；
     - `active_count()` 只统计 `child.is_some()` 的运行中会话（现有 lib 防休眠自动排除等待）；新增 `waiting_count()`；新增 `active_sessions_count()` = active map len；`begin_shutdown_if_idle` 改用 `active_sessions_count()!=0` 拦截退出/自动退出；`starting_count` 不变；关闭弹窗/任务中心/退出拦截把等待任务列入并可停止；托盘状态在 `waiting_count()>0` 时显示“等待代理”（不阻止休眠，monitor::spawn 的托盘快照同时读取 `recorder.waiting_count()`）；
     - `stop()`：设置 stop_reason 后发送 `wait_notify.notify_one()`（存储许可，避免与进入 select 丢唤醒），等待态无 child 不调用 `request_stop`；`begin_shutdown`/`signal_shutdown_stops` 对 `child=None` 只设 `app_exit` 并唤醒，不 unwrap；`shutdown_all` 先 drain watchers（等待 watcher 看到 shutdown 直接退出），再遍历所有 active：`child=Some` 走现有轮询/强杀/`poll_exit`；`child=None` 直接以 placeholder status + `app_exit` 调用 `finalize`；`finalize_active` 全程不要求 child 存在；`poll_exit`/`stalled`/`kill_and_wait`/`elapsed` 等访问 child 的方法统一 `Option` 处理；
     - `room_remove` 流程已有 `is_recording→stop`，等待态经 stop 信号 finalize 后再 purge；崩溃恢复：无 pid → `reap_orphans` 放行，`close_orphan_sessions`/`recover_parts` 读取 sidecar 合并分片并清理；等待中进程退出不写 failed 通知；
   - 错误快照/展示：`guard.last_error()` 经统一映射得到稳定 `ProxyErrorKind`（`proxy_tunnel_failed` 必须走 `verify_and_map_tunnel` 区分端点级/目标级）；错误内容通过 `AppError`/`RecordingInfo.waiting_reason` 返回稳定错误码，前端/任务中心本地化展示；经端点级确认的 `proxy_tunnel_failed` 可作为 `RecordingInfo.waiting_reason` 进入 waiting。
2. **观看（[view.rs](../src-tauri/src/view.rs)）**：
   - `start_once` 加锁前完成 `ffmpeg_route(platform).await`，将 input args/env 传入 `view_ffmpeg_args` 构造逻辑；`FfmpegProxyGuard` 与 `FfmpegRoute.context`（完整 RouteContext）存入 `SlotState`；替换/teardown/关闭时释放；
   - `SlotState` 增加 `error_code: Option<String>`（映射 `ViewSlotInfo.error_code`）、`attempt_context: Option<RouteContext>` 与最近一次失败类型；路由/起播失败与 FFmpeg 退出/`Ready::Timeout`/`Ready::Exited` 时**读取 guard.last_error 之后才 teardown**（增加 `start_once -> AttemptOutcome` 或在 supervise 的 teardown 前读取并转 `PlatformError`），明确代理错误经 `map_reqwest_error`/`map_proxy_error`、`proxy_tunnel_failed` 经 `verify_and_map_tunnel(..., ReportHealth)` 只上报一次；**若当前 generation 或 health_epoch 与 attempt_context 不同，旧尝试的错误不写新健康、不按旧配置判 `config_error`，按新路由重试一次**；普通/目标级错误不误报代理；保存稳定错误码与本地化文案；
   - 可重试 `down`（含 `proxy_rejected`、端点级 `proxy_tunnel_failed`）：自动重连（`MAX_RETRIES=10`、退避 1–8 秒）；未达上限时订阅 `ProxyHealthHub`（本平台 `mark_ok` 且 epoch 更新）与 `ProxyManager::subscribe_runtime`（generation 变化）提前唤醒退避，下一次尝试使用新路由/新桥；健康恢复不重置 attempts；runtime generation 变化且槽位仍在重试中时重置 attempts/唤醒；重试计数在手动 `viewRetry`、线路/画质切换时清零；达到上限进入 `error`；
   - **配置错误（仅 407/TLS/配置损坏；当前上下文有效时）**：立即停止自动重试（不进入 10 次循环），设置终止 `error`、`error_code` 为该 proxy_* 码并保留重试按钮；runtime generation 变化只重置计数，不自动重启终止 error 槽位；用户手动 `viewRetry` 重启/重置；`proxy_recheck` 或健康 `mark_ok` 不自动重启 error 槽位；
   - **代理类失败不得调用 `notify_failure` emit `view_failed`**（非代理错误保持原通知）；前端显示明确错误与重试入口。
3. **弹幕（[danmaku.rs](../src-tauri/src/danmaku.rs)、[douyin_ws.rs](../src-tauri/src/douyin_ws.rs)）**：
   - 类型别名改为 `proxy::WsStream`；四平台 WS 建连统一 `proxy.ws_connect(platform, request, WsTlsMode::NativeTls)`（斗鱼保留原有 native_tls 行为；B 站/虎牙/抖音也走统一入口，现有 `douyin_ws` 直接 `connect_async` 改走统一入口）；保留多端口轮询、匿名回退、平台认证重试与 10 秒超时；
   - **结构化错误传播**：把 `run_room`/`run_douyu_room`/`run_huya_room`/`run_douyin_room` 及平台 once/helper 的 `Result<_, String>` 统一改为 `Result<_, DanmakuFailure>`（包含 `kind: Option<ProxyErrorKind>`/稳定 error_code 与本地化 message，或直接携带 `PlatformError`；非代理错误 `kind=None`）；HTTP 前置请求经 `PlatformHttp` 得 `PlatformError::Proxy`，`ws_connect` 返回 `PlatformError`（`proxy_tunnel_failed` 已在内部经端点验证）；日志仍脱敏；
   - **单 runner 状态机**：`RoomConn` 增加 `state: Connecting|Connected|Retrying|Exhausted|ConfigError`、`error_code: Option<String>`、`failure_streak`、`retry_notify: Arc<Notify>`、`generation/health watch 接收器`、`runner_spawned: AtomicBool`；每次建连尝试原子捕获完整 `RouteContext`（generation+health_epoch），失败后若当前 generation 或 health_epoch 已变则丢弃旧尝试的配置错误分类、直接按新配置重试一次（不写新健康/不进入旧配置的 ConfigError）；`retain` 创建唯一 runner task 后，task 在 Normal/Retrying/Exhausted/ConfigError 间循环：成功连接一次清零代理失败计数；代理可重试 `down`（含端点级 `proxy_tunnel_failed`）连续失败达 10 次或当前上下文配置错误时**不结束 task、不 finish writer、不置 closed**，设置状态并进入 `select!`（`retry_notify`/generation 变化/健康 `mark_ok`/`closed`/shutdown）挂起等待；`retry_notify` 使用 `notify_one` 或进入等待前注册 notified，避免 retry_room 与进入挂起之间的丢唤醒；`retry_room` 重置计数/状态并唤醒同一 runner（天然单飞，不 spawn 第二连接；若 runner panicked 已结束且 refs>0，则用 `runner_spawned` CAS 后单飞重启一次）；仅 `release` 使 refs 归零置 closed、录制 `detach_record`/会话收尾、`shutdown_all` 时 finish writer；`RecordWriter` 持有 `Arc<MediaClock>`，等待/时钟暂停时丢弃消息不写；关闭/移除房间时 runner 退出前不 finish 非本房间 writer；
   - 新上限只针对**代理可重试失败**（`proxy_connect_failed`/`proxy_rejected`/端点级 `proxy_tunnel_failed`）；普通非代理断线保留现有自动重连策略（不因本次功能在无代理时引入 10 次停止）；当前上下文的配置错误（407/TLS/配置损坏）立即进入 `ConfigError` 不自动重试；runtime generation 或 health_epoch 变化只重置仍在 `Retrying` 的退避/计数并尽快尝试一次，不自动唤醒 `Exhausted`/`ConfigError`（除非该房间有录制正在恢复续录）；录制等待恢复/续录时调用 `DanmakuHub::wake_for_recording(room_id)` 重置计数并唤醒同一 runner 重建连接，复用原 `RecordWriter`（不新建 writer、无重复行）；`RecordWriter` 在录制等待期间保留且暂停；
   - **状态事件与查询**：状态/错误码变化时 `app.emit("danmaku://state", DanmakuStatus)`（也覆盖 idle/关闭），`DanmakuHub::status(room_id)` 返回当前；`retry_room` 对 `refs>0` 且 `Exhausted/ConfigError/Retrying`（或 runner 已退出）生效返回 true，对不存在/closed 返回 false；前端据此显示「重试弹幕」；
   - `douyin_ws.rs` 页面/短链请求错误统一 `await map_reqwest_error`/`map_proxy_error` 分类并隐藏 URL；测试中的 `connect_async` 替换为同一入口或独立 `ProxyManager` 实例；`TlsRoots::Custom` 同时支持 NativeTls/Rustls 测试根。

### 3.5 Phase 2C：图片通道、命令、启动与退出

1. **图片通道（[stream/server.rs](../src-tauri/src/stream/server.rs)）**：
   - 新增 `image_proxy_base()`，注册 `/p/{token}/{platform}` 路由；`StreamServer` 可访问全局 `ProxyManager` 与运行时 generation；
   - 按 261 §5.5 实现校验链：常量时间令牌、Host/Origin（允许空 Origin 与现有源白名单）、注册平台、`u` 先规范化协议相对地址/http→https（已知 CDN 规则）再只允许 http/https 绝对 URL 无凭据/默认端口的 host 命中白名单、URL 长度校验、`u` 必须且只能出现一次（目标 URL 自身查询参数不拆；重复 `u`/非法控制参数拒绝）、Referer 按平台配置（默认 None；如需按 host 配置则扩展规则）、不注入账号 Cookie、最终只接受 200、Content-Type 非 svg 且为 image/*、8 MiB 流式上限；
   - **手动重定向**：每个在途回源使用关闭自动跳转的 `AssetNoRedirect` 客户端，由 `/p` 手动跟随最多 3 跳；每跳将相对 `Location` 基于当前 URL 解析后重新执行完整校验（http/https、无 userinfo、默认端口、长度、`image_cdn_hosts` 白名单、http→https 规范化），维度含总字节上限 8 MiB；循环/缺 Location/超 3 跳/跳出白名单直接 403，不跟随；仅最终 200 缓存；
   - **代理配置失败时 Fail-Closed**：该平台当前路由为代理但配置损坏/客户端构建失败时 `/p` 返回 502，不降级直连；
   - **图片白名单/目录门禁**：新增真实四平台 API 样本 + 图片 URL 回放测试（头像、封面、静态/动图表情），核对 `image_cdn_hosts` 不遗漏；日志区分“host 未登记”(403) 与“上游失败”(502)；因为开启代理后所有平台图片都走 `/p`，漏配 host 会同时影响未勾选平台，必须作为新增平台/发布前阻断项；
   - 并发：全局 `Semaphore(16)`、单平台 `Semaphore(8)`；非阻塞计数的等待队列上限 256、排队超时；超限返回 503；在途合并（共享回源任务不因首个等待者取消而取消）；LRU 256 项/32 MiB/10 分钟且**只缓存最终 200 成功图片**（502/503/校验失败不缓存）；缓存键使用服务端当前 generation + platform + 初始 url（忽略客户端 `g` 作为键，仅当前端缓存失效参数）；
   - 返回头 `Cache-Control: private, max-age=600`、`X-Content-Type-Options: nosniff`；回源失败 502；校验失败 403/400；补真实来源 Web 请求（不带 Origin）与 CORS 兼容测试；图片请求的代理错误仅返回 502/记录脱敏日志，**不调用健康中心 mark_failure、不触发通知**；
   - 使用只分类不上报的 `AssetNoRedirect` 请求辅助，避免图片失败把平台代理状态标成 Down；每次回源通过 `resolve_http(platform, AssetNoRedirect)` 原子取得 client/ctx，但不做健康上报。
2. **命令（[commands.rs](../src-tauri/src/commands.rs)，并在 [lib.rs](../src-tauri/src/lib.rs) 注册）**：
   - `platforms_list() -> Vec<PlatformDescriptor>`；
   - `app_ui_ready() -> Result<(), AppError>`：调用健康中心幂等 `mark_ui_ready()` 并唤醒 worker 处理 Pending；`App.tsx` 在 `connectNoticeBridge` 的 `listen()` Promise resolve 且未卸载后调用；命令失败只记 WARN/可重试，不影响 UI 状态展示；
   - `proxy_runtime_get() -> ProxyRuntimeInfo`（含 `proxy_updater`、generation、`health_revision`、`image_proxy_base`、健康快照、顶层 `config_error` 稳定码；从 `state.server` 取 base，从 `state.monitor`/健康中心取健康与 revision）；
   - `proxy_test(input) -> Result<ProxyTestResult, AppError>`：用草稿构造**临时独立 ProxyManager/临时客户端与独立诊断上下文**（不读取全局代理配置做诊断、不修改全局状态/健康中心/缓存、不注入 Cookie、不输出密码）；凭据优先级：内嵌 URL > 显式非空 `password` > `use_saved_password` 按**草稿规范化 origin**查 map（用户名取显式非空值否则已保存值）；草稿非法/无条目按未提供密码处理并提示；按 261 §7.4 判定 `ok`（平台目标使用不自动跳转的临时客户端，收到任意初始 HTTP 响应含 3xx 即可达；`proxy_tunnel_failed` 按端点级验证结果返回）；错误码/文案结构化；所有分类/日志使用 `Silent` 映射；
   - `proxy_credentials_set(input) -> Result<Settings, AppError>`、`proxy_credentials_clear() -> Result<Settings, AppError>`：与 `settings_update` 共用 `proxy_write_lock`，覆盖 DB 写 + runtime apply 全程；`set` 要求数据库当前保存的 `proxy_url` 有效并写其 origin 条目；`clear` 清空整个 origin map（物理删除、不可撤销、前端二次确认）；成功后返回含只读凭据状态的最新 `Settings`；
   - `proxy_recheck() -> Result<ProxyRuntimeInfo, AppError>`：在 `proxy_write_lock` 下对当前配置再校验；若存储地址仍非法直接返回 `AppError::Platform { code: "proxy_config_invalid" }`（不探测/不改状态/不发通知）；**若地址合法但当前存在顶层构建型 `config_error`（客户端/TLS/中转构建失败，含空平台/仅 updater），先读取数据库配置以同一端点指纹重新执行 `ProxyManager::apply` 重建客户端/中转**：成功则 `clear_config_error(generation)` 并继续走探测，失败保持配置错误；随后调用健康中心 `request_recheck()` 让 worker 立即探测 `down`/`config_error` 平台并通知 monitor 立即检查；**探测结果出来前健康状态保持原样**；不改变端点指纹/通知周期（失败不重复通知）；不自动重启已进入 error 的观看槽位或已停止弹幕；返回当前 runtime 快照；
   - `danmaku_retry(room_id) -> Result<bool, AppError>`：调用 `state.danmaku.retry_room`；`danmaku_status(room_id) -> Option<DanmakuStatus>`：查询当前状态；
   - `settings_update` 保存时若 URL origin 变化导致凭据对当前地址失效，返回的 Settings 体现 `proxyHasAuth=false` 并触发 UI 提示（旧 origin 条目保留用于撤销，不物理删除；URL 内嵌新凭据也只写新 origin 条目；设置与凭据事务同提交）。
3. **热更新**：抽出公共函数 `apply_proxy_runtime(app, state)`，在 `settings_update`、`proxy_credentials_set`、`proxy_credentials_clear` 成功后（持有 `proxy_write_lock` 的同一临界区内）调用：
   - `load_proxy_runtime(db)` → 在 spawn_blocking 中 `ProxyManager::apply`；读取 `ProxyApplyOutcome.config_error`（含损坏地址/构建失败）设置顶层 `config_error=proxy_config_invalid`、标记所有当前走代理平台为 `config_error` 并保持 Fail-Closed；仅指纹变化时调用 `health.begin_endpoint_config(fingerprint, generation)`（推进 epoch/healthRevision、清周期到 Idle 已武装），平台列表变化调用 `health.sync_runtime(platforms, generation)`（推进相关平台 epoch/healthRevision）；订阅者经 `ProxyRuntimeSnapshot` generation/healthRevision 变化收到唤醒；
   - 对每个 `changed_platforms` 调用 `broker.reset_platform_route(platform)`、`monitor.on_proxy_route_changed(platform)` 并清该平台健康显示（`reset_platform` 推进 epoch）；通过 runtime snapshot/健康事件通知录制/观看/弹幕订阅者：清除该平台冷却、唤醒所有 `waiting_proxy` 录制（包括取消勾选改直连）、重置仍在重试中的观看/弹幕计数与退避（**不自动重启终止 error 的观看槽位/已停止弹幕**）；已建立的长连接/FFmpeg 会话继续旧路由/旧桥直到自然结束，不追溯中断；所有在途上下文因 generation 或 health_epoch 变化失效；
   - `runtime_changed` 或仅 updater 变化时发送 `network://proxy-changed`（`ProxyRuntimeUpdate`，不含 imageProxyBase token；字段含 `config_error`、`generation`、`health_revision`）；仅 health/配置错误变化不递增 generation，但 **每次 healthRevision/健康 epoch 变化也发同一事件**更新健康徽章/配置错误；
   - 健康状态变化（含恢复/配置错误/重新检测/窗口到期重新武装）由健康事件转发任务触发同一事件；载荷统一由共享 helper 构造，不依赖监控持有 StreamServer；前端按 `(generation, health_revision)` 比较，旧回包不得覆盖新事件。
4. **启动（[state.rs](../src-tauri/src/state.rs)）**：
   - 打开数据库→加载设置→加载 `ProxyRuntimeConfig`/解密凭据→**在启动任何账号续期/复验循环、监控或后台网络任务之前先应用代理配置（ProxyManager/健康中心）**；现有 `state.rs` 在 `StreamServer` 创建前就 spawn 了账号维护循环，2C 必须把代理初始化提前到这些 spawn 之前（或把这些 spawn 移到 proxy 应用之后），保证第一轮请求走正确路由且启动期错误能进入健康中心等待 worker；
   - 旧库/损坏或非法配置不 panic；`proxy_enabled=true` 且地址非法/为空时进入 Fail-Closed 顶层 `config_error`（即使无走代理平台/仅 updater 也显示；受影响代理请求不降级直连、不发起网络请求，未勾选平台的直连与 updater=false 的直连更新不受影响）并 WARN；`StreamServer` 在 release 常驻于 `AppState` 供 `image_proxy_base()`；
   - 图片通道服务启动不晚于前端运行时快照可读取时刻（`AppState::init` 返回前 `StreamServer` 已 start）；健康 worker 的 Pending 通知等待 `app_ui_ready`；`monitor::spawn` 同时启动事件转发任务与 health worker，即使监控间隔 0。
5. **退出（[lib.rs](../src-tauri/src/lib.rs)）**：
   - 在现有统一退出流程（`drain_app_tasks` 等）中，先完成 `recorder.shutdown_all` 与 `view.shutdown_all`（停止全部 FFmpeg 并正常收尾，包括等待中无 child 会话），再调用 `shutdown_all_bridges()` 关闭所有中转（含旧配置 guard 持有的实例）；退出超时/强制退出路径尽力调用；确保不再续录；
   - 等待中的录制状态在退出时按 `app_exit` 收尾（无 child 等待态同样释放资源、写入收尾状态、清理 pid/sidecar）；`shutdown_all` 不再对 None child 轮询/kill。
6. **运行时事件**：`network://proxy-changed` 发送 `ProxyRuntimeUpdate`（不含 token，含 `config_error`、`generation`、`health_revision`）；前端监听后按 `(generation, health_revision)` 更新快照/健康徽章，事件早于首次快照到达或携带更高 revision 则重拉 `proxy_runtime_get`；`AppNotice` 全局通知使用结构化 `platforms`/`error_code` 字段且仅由健康 worker 在 ui_ready 后发最多一条（恢复后需稳定健康窗口才重新武装）；不发送恢复通知；`danmaku://state` 由 DanmakuHub 独立发送，`App.tsx` 只转发/订阅所需事件。

### 3.6 Phase 3：前端

1. **[ipc.ts](../src/lib/ipc.ts)**：
   - `settingsChanges` 改为按内容比较：数组/对象用稳定 `JSON.stringify`，避免 `proxyPlatforms` 每次被误判为修改；忽略只读字段（`proxyHasAuth`/`proxyUsername`）在脏计数与差异中的影响；[settingsDiff.ts](../src/features/settings/settingsDiff.ts) 的 `countDeferredSettingChanges` 同样排除只读代理字段；
   - 新增 `platformsList`、`proxyRuntimeGet`、`proxyTest`、`proxyCredentialsSet`、`proxyCredentialsClear`、`proxyRecheck`、`danmakuRetry`、`danmakuStatus`、`appUiReady`、`onProxyChanged`（`ProxyRuntimeUpdate` 载荷）、`onDanmakuState`（`DanmakuStatus` 载荷）；绑定类型重新生成。
2. **`src/lib/proxyImage.ts`**：
   - 模块级保存运行时快照；[App.tsx](../src/App.tsx) **先订阅事件再获取快照**并比较 `(generation, health_revision)`；`network://proxy-changed` 载荷为不含 token 的 `ProxyRuntimeUpdate`（含 healthRevision），与已获取的 `imageProxyBase` 合并；事件早于首次快照到达或 revision 更高时触发一次 `proxy_runtime_get` 重拉；支持健康事件只更新健康/`config_error` 不重刷 URL；并发/乱序重拉用序号与 `(generation, healthRevision)` 丢弃旧响应，**同 generation 下旧 healthRevision 的快照不得覆盖较新事件**；
   - **通知握手**：[appNotices.ts](../src/lib/appNotices.ts) 的 `connectNoticeBridge` 新增 `onSubscribed?: () => void`，仅在 `options.subscribe` 的 Promise resolve 且未 dispose 时调用一次（订阅失败/StrictMode 立即清理不调用）；`App.tsx` 在该回调中调用 `appUiReady()`；即使已无监听器或后端已 ready 也允许幂等重试，失败仅 warn，页面状态不阻塞；
   - 提供 `useProxyRuntime()` 与 `useProxyRuntimeReady()`；运行时快照到达前图片组件暂停渲染远端图片（显示占位或等待），防止首屏绕过本地通道；代理关闭可立即渲染原图；占位/本地资源不等；
   - **快照拉取失败/超时**：保留占位并显示一次性重试提示（重新调用 `proxyRuntimeGet`），不得在未知代理状态回退为原始远端 URL；只有确认代理关闭才直接渲染原图；
   - `resolvePlatformImageUrl(platform, url)`：代理关闭→原样；非绝对 http(s)/远端回环（127.0.0.1/localhost/::1 任意端口，含 `localhost.`）/data/blob/asset/`http://127.0.0.1:*` 缩略图→原样；协议相对地址补 `https:`、已知 CDN `http:` 升级 `https:` 后再校验；仅当运行时快照已加载且开启时改写为 `${imageProxyBase}/${platform}?u=...&g=${generation}`，**无论平台是否勾选**；未加载完成时返回不可渲染标记或调用方等待 ready；
   - 平台上下文随组件传入，组件必须订阅 hook（或在 App 传入版本号触发重渲染），确保开关/代际/平台变化后重新计算 URL。
3. **图片入口接入（8 个文件/入口，统一共享组件）**：新增共享 `PlatformImage` 组件/hook（统一门禁、改写、onError 占位与运行时订阅），接入 `MonitorPage.tsx`（含 `StableImage` 的预加载 `new Image()`）、`ImportFollowsDialog.tsx`、`DouyinPoolDialog.tsx`、`WatchPage.tsx`、`RoomRecordingsPage.tsx`（注意本地缩略图不改写）、`TasksPage.tsx`、`DanmakuCanvas.tsx`（静态表情 `preloadEmote` 与动图 `syncAnimated`）、`replayEmote.ts`/`danmaku_emote_frames` 路由确认；保留现有 `onError` 占位逻辑，不新增重试风暴；禁止页面绕过组件直接输出远端平台图片，防止漏改导致绕过本地通道。
4. **设置页**：
   - 新增 `NetworkSection.tsx`，在 [SettingsView.tsx](../src/features/settings/SettingsView.tsx) 注册 `PageKey` 的 `"network"`、侧栏和 5 条搜索索引；
   - 代理服务器/平台分流/应用更新卡片走现有延迟保存与撤销；身份验证卡片调用独立命令立即生效，不计入 `settingsDiff` 改动数、不参与撤销；保存成功后清空密码并刷新只读状态；
   - **地址草稿与凭据一致性**：当前代理地址草稿规范化后与数据库当前保存地址不一致、未保存或非法时禁用「保存凭据」并提示先保存地址；代理地址 origin 变化保存成功后展示「原凭据不适用于新地址，请重新输入」，并说明撤销恢复旧地址后原凭据仍可用；地址栏内嵌新凭据也写入新 origin 条目、旧 origin 仍可撤销恢复；「清除凭据」需二次确认并提示会清空所有 origin 凭据且不可撤销；保存结果 `proxyHasAuth=false`/`proxyUsername=""`；总开关关闭时允许保存损坏/空地址（提示格式问题但不阻断关闭）；
   - 「测试连接」用 `requestSequence.ts` 防旧结果覆盖新结果，凭据优先级与 §2.2 一致（内嵌 > 显式 password > 草稿 origin 的已保存密码），显示 status_code、error_code、耗时与具体原因（通用目标非 204 显示目标异常，平台目标不跟随重定向收到任意初始 HTTP 响应含 3xx 视为链路可达，代理错误码本地化）；不显示/回显密码；
   - 平台列表为空、总开关关闭、更新器独立开关等场景显示明确提示；能力边界/非目标（Basic only、无 SOCKS5/PAC/系统代理导入）与风险提示；
   - 健康徽章展示顶层 `config_error` 与各平台 `ok/down/config_error` 及错误类型（由稳定错误码翻译，`proxy_rejected` 显示规则/节点拒绝，`proxy_tunnel_failed` 显示代理节点/规则无法建立隧道而非“源站不可用”），`config_error` 时提供「重新检测」按钮调用 `proxyRecheck`（构建型配置错误重建客户端/中转；结果返回前保持原状态+进行中文案；损坏地址直接提示修改设置）；全局通知不随平台重复；
   - 遵循 [254-设计Token与防回退规范](254-设计Token与防回退规范.md)。
5. **观看/弹幕/录制等待 UI**：
   - WatchPage 槽位错误用 `ViewSlotInfo.error_code` 翻译并显示明确代理错误与「重试」（复用 `viewRetry`；config_error 直接显示错误不自动重试）；
   - 观看页/监控房间详情订阅 `onDanmakuState` 并用 `danmakuStatus(roomId)` 初始化，状态 `exhausted`/`config_error` 时显示具体错误与「重试弹幕」调用 `danmakuRetry`；修改设置仅清理重试中状态，终止错误仍等用户点击；
   - 监控行内与任务中心用 `RecordingInfo.waitingProxy`/`waitingReason`/`waitingSince`（稳定码本地化）展示「代理不可用，等待恢复」/具体原因；等待期间冻结或按已确认媒体时长显示已录时长（不得继续按墙钟累加），退出拦截纳入等待任务并允许停止；托盘/监控快照通过 `waiting_count()` 显示等待状态（不阻止休眠）；
   - 设置页/网络页检测到顶层 `config_error` 时显示横幅与可操作指引（关闭总开关或修正地址/凭据）。
6. **通知映射**：[appNoticeFormat.ts](../src/lib/appNoticeFormat.ts) 只新增 `proxy_unavailable`（归属 `notifyError` 开关、结构化 `platforms`/`errorCode` 翻译为平台名与错误类型；`NoticeInput` 兼容旧通知缺省字段；`platforms=[]` 时显示通用「代理配置损坏/不可用」文案而不渲染空平台列表；标题/正文参数化、toast 类型 warning）；恢复不新增通知文案/kind；`zh-CN.json`/`en-US.json` 对称补齐所有新增文案；`notify_error=false` 时后端消费不发送但健康徽章仍更新；启动阶段 `appUiReady` 后由后端保证唯一通知送达。
7. **文案与测试**：
   - 语言文件对称；`ui-regression.test.mjs` 新增：
     - `resolvePlatformImageUrl` 在关闭、未加载、快照失败、回环/本地缩略图、协议相对/http 升级、勾选平台、未勾选平台、跨代际情况下的行为；
     - 运行时快照就绪前图片不渲染远端 URL（门禁逻辑），拉取失败不回退原始 URL；事件 `ProxyRuntimeUpdate` 合并/早到重拉/乱序丢弃；`config_error` 字段透传；
     - `settingsChanges` 对内容相同数组不报改动、只读字段不计脏；总开关关闭时损坏地址可保存；
     - 凭据字段不进入延迟保存改动计数；地址草稿未保存/不一致时保存凭据按钮禁用；origin 变化提示、内嵌凭据旧 origin 撤销恢复、清除凭据二次确认；
     - 搜索索引 5 个锚点存在；`proxy_unavailable` 结构化通知格式化（4 平台合并一条、不生成恢复通知、errorCode 本地化）与开关判定；错误码/重试入口/waitingProxy/waitingReason 展示数据；`connectNoticeBridge` 订阅 resolve 后才调用 `appUiReady`（未 resolve/订阅失败/已 dispose 不调用）；`DanmakuStatus` 事件更新/重试按钮状态。

---

## 4. 测试方案

### 4.1 Rust 自动化测试（离线、可并行）

原则：

- 代理核心/健康中心测试使用**独立 `ProxyManager`/`ProxyHealthHub` 实例**；涉及全局单例的集成测试通过测试 override mutex 或子进程隔离，不能并行修改全局状态；
- Mock 代理/Mock 目标监听 `127.0.0.1:0`，但经代理访问的目标 URL/authority 使用**非回环合成主机名**（如 `api.platform.test`、`media.platform.test`），由 Mock 代理直接应答或隧道到本地 TLS/HTTP 服务；走代理客户端不附 loopback `NoProxy`（loopback 目标由桥/redirect policy 显式拒绝），合成主机名不会命中直连 NoProxy/桥目标校验，也不需要改 `/etc/hosts` 或生产安全策略；直连测试访问 127.0.0.1 本地目标并断言 Mock 代理命中数为 0；需要 TLS 的测试通过 `TlsRoots::Custom` 同时注入 rustls 与 native-tls 根证书（证书 SAN 覆盖合成主机名）；另以独立用例断言**走代理请求/重定向到 127.0.0.1 时不命中本地目标服务且不绕过代理**；
- 修改环境变量的测试由父测试用 `std::env::current_exe()` 拉起子进程执行；
- 真实 FFmpeg/平台测试明确标记 `#[ignore]` 或环境依赖并记录跳过原因。

| 模块 | 用例 | 断言 |
| --- | --- | --- |
| `platform::registry` | `metadata_covers_production_hosts_and_probe_lightweight` | 四平台元数据完整；`ttwid.bytedance.com` 属于 `douyin`；通配符点分边界；bilibili 探测地址非 `getInfoByRoom`；image host 规则拒绝 Spoof 域名；生产平台 API/认证/更新器 URL 全为 HTTPS；真实四平台头像/封面/静态/动图表情 URL 样本全部命中 `image_cdn_hosts`（新增平台/替换 CDN 时阻断） |
| `proxy` | `validate_url_auth_and_credential_origin_matrix` | http/https/IPv6 合法；**`http://host:80`、`https://host:443`、`http://[::1]:80` 显式默认端口合法**；缺协议/缺显式端口、路径、查询、`socks5://` 明确错误；内嵌凭据 percent-decode；用户名/密码非法字符与长度拒绝；错误不含密码；origin 规范化一致；凭据按 origin 最多 8 条 LRU，超过 8 条淘汰最久未用（非当前/非本次旧 origin）；满 8 条时切到新 origin 并内嵌凭据，新旧 origin 都保留、撤销可恢复；origin 变化旧 origin 条目保留但不用于新地址、恢复旧 origin 后生效；仅改平台/updater/大小写保留生效；`clear` 清空全部条目；未知平台 ID 保存拒绝、load 过滤；`proxy_enabled=false` 时合法 URL 仍规范化并剥离内嵌凭据；历史损坏原值保持不变+关闭可保存、新非法输入拒绝；开启时非法拒绝 |
| `proxy` | `invalid_stored_config_fails_closed` | DB 中 `proxy_enabled=true` + 空/非法/`socks5://` 地址（含已勾选平台、仅 updater=true、无走代理平台三种组合）：启动顶层 `config_error=proxy_config_invalid` 并可观测，受影响平台请求直接返回配置错误，无任何直连/代理出网；`ProxyApplyOutcome.config_error` 正确；无平台/仅 updater 也通过 `mark_config_error` 产生一次 `platforms=[]`+`proxy_config_invalid` 通知；`proxy_recheck` 返回 `proxy_config_invalid`、不探测/不发新通知；用户保存 `proxy_enabled=false`（空/非法地址）成功解除；`proxy_enabled=false` 不报错 |
| `proxy` | `proxy_test_ok_semantics` | 通用目标 204→ok；其他 HTTP 状态→ok=false + test_unexpected_status/status_code；平台目标 200/301/403/404/500 初始响应均 ok=true 并记录 status_code（临时客户端不自动跟随重定向）；代理 connect/TLS/407/拒绝/经端点级确认的 proxy_tunnel_failed→ok=false + 对应 proxy_* 码；代理可达但目标超时→test_timeout；HTTP 目标代理 407 响应映射 auth；不携带 Cookie、上报/状态零改动、不改全局状态；凭据优先级内嵌>显式>草稿 origin 已保存 |
| `settings` | `proxy_settings_atomic_credentials_and_disabled_recovery` | settings_update 与内嵌凭据 map 同一事务提交（模拟失败不出现半套状态）；`proxy_write_lock` 并发 settings/credential 写串行且 runtime apply 顺序一致；损坏 auth map 的普通设置保存不覆盖密文，显式 set/clear 才修复/清空；`proxy_credentials_set` 草稿 origin 不匹配/地址非法拒绝；只读字段被忽略且返回当前 origin 生效凭据状态；`settingsDiff`/`settingsChanges` 内容比较与只读字段不计脏 |
| `proxy` | `bridge_capacity_overflow_is_silent` | 超过单会话 32/全局 256 连接只关闭本地连接，不写错误快照/不改变健康/不触发通知；多会话 HLS 压力下正常会话可继续 |
| `proxy` | `routes_checked_platform_via_proxy_and_unchecked_direct` | 勾选平台命中 Mock 代理；未勾选平台直连 Mock 目标，代理零命中；总开关关闭时全部直连；空平台列表全直连 |
| `proxy` | `direct_client_ignores_proxy_env`（子进程） | 子进程设置 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` 指向不可达端口，直连客户端（平台 API/认证/更新器/emote/图片辅助）仍成功；总开关关闭同样成功 |
| `process` | `background_scrubs_proxy_env`（子进程） | `background()` 子进程环境不含 8 个代理变量（含 `no_proxy`/`NO_PROXY`） |
| `proxy` | `classify_http_and_https_proxy_failures_via_raw_diagnostic` | 经代理请求失败后 Mock 代理观察原始 CONNECT/端点验证：TCP 拒绝/超时→proxy_connect_failed；HTTPS 代理自签/过期证书→proxy_tls_failed；CONNECT 407→proxy_auth_failed；403/404→proxy_rejected（down）；CONNECT 502/503/畸形/EOF/超时且 probe 控制面验证也失败→**proxy_tunnel_failed 端点级（down）**；同一 502 但 probe 目标 CONNECT 200/HTTP 可达→**普通 Network（目标级）**；CONNECT 200 后目标 TLS 证书/超时→普通网络错误；HTTP 目标经代理返回 407→auth；直连错误不判代理；401/403 目标业务响应不判代理；诊断不计入健康、不递归、短路聚合；不再依赖 `hyper-util` 私有错误 |
| `proxy` | `redirect_resolution_and_https_origin_407` | 重定向到不同主机后失败，诊断必须按 `err.url()` 的实际最终目标而非原始 URL 执行（A 成功/B CONNECT 403 → rejected）；HTTPS 目标经隧道收到源站 407 不判代理 auth、按源站业务错误并 mark_ok；HTTP 目标 407 映射 auth；无 `err.url()` 才回退原 URL |
| `proxy` | `resolve_http_atomic_under_hot_reload` | 并发 `apply` 与请求解析交错时，每个请求取得的 `(Client, RouteContext)` 来自同一快照；请求实际走新客户端时不会携带旧 generation/旧 health_epoch；旧上下文上报 no-op；全局 generation 变化但健康 epoch 不变时客户端解析仍一致 |
| `proxy` | `health_epoch_and_rearm_hysteresis` | 恢复后旧请求/旧探测（同 runtime generation、旧 health_epoch）迟到失败不重新 Down；旧成功不覆盖较新故障；`health_revision` 随状态变化递增且前端丢弃旧值；集合清空后进入 Consumed + 300 秒稳定窗口，窗口内再故障只重置窗口不发 Pending，窗口到期后才重新武装；`begin_endpoint_config` 立即武装；failed_authority 不匹配的成功响应不清除 CDN 故障 |
| `proxy` | `health_reporting_and_success_matrix` | `map_reqwest_error`/`map_proxy_error`/`verify_and_map_tunnel`/`map_proxy_response` 统一入口：PlatformHttp/认证/WS/桥/路由 ReportHealth 只上报一次；图片/emote/updater/proxy_test/探测 Silent 零上报；可判定隧道已建立的响应（HTTP 目标非 407；HTTPS 目标任意状态含源站 407）按完整 ctx 调幂等 mark_ok；Silent 响应不恢复健康；`proxy_rejected`/端点级 `proxy_tunnel_failed` 进入 down，`proxy_config_invalid`/auth/TLS 进入 config_error；`map_reqwest_error` async 签名与 `huya` 外层超时不再吞错误；旧 generation/health_epoch no-op |
| `proxy::bridge` | `bridge_issues_basic_challenge_then_accepts` | 无凭据收到含 `Proxy-Authenticate: Basic` 的 407；带正确本地凭据后隧道打通 |
| `proxy::bridge` | `bridge_rejects_targets_and_caps_connections` | 回环/链路本地/未指定/组播/私有网段字面量、`localhost.`、IPv4-mapped、十进制/缩写 IP 变体目标被拒；超过 256 并发被拒；代理本身在 127.0.0.1 仍可用；走代理 reqwest 客户端重定向到 127.0.0.1 不直连本地服务 |
| `proxy::bridge` | `http_target_connect_first_and_absolute_fallback` | HTTP 目标默认 CONNECT-first（200 后隧道内 origin-form 请求，目标 4xx/5xx 不判代理）；上游 CONNECT 405/501 才回退绝对地址；回退分支拦截上游 407→本地 502+auth_failed、不透传 407；回退的 403/404/502 只透传为目标响应、不记录 proxy_rejected/tunnel_failed、不清错误快照；强制 `Connection: close`、单请求、拒绝请求体/chunked、CONNECT 响应不吞字节 |
| `proxy::bridge` | `bridge_upstream_errors_surface_to_guard_and_clear_on_success` | CONNECT 407/4xx/5xx/连接失败/外层 TLS 失败写入对应 nonce 错误快照（4xx→rejected、5xx/EOF/超时→tunnel_failed、TCP/超时→connect_failed、代理 TLS→tls_failed），本地返回 502；guard 读取到正确 kind；旧会话/其他会话错误不串入；并发序号清理仅由明确成功（CONNECT 200、隧道内目标响应、回退 2xx/3xx）清除早于 start_seq 的旧错误，较早成功不清掉期间新失败；歧义回退 4xx/5xx 不清旧错误；guard 释放清理、TTL 兜底 |
| `proxy::bridge` | `bridge_upgrades_to_https_upstream_and_timeouts` | 自签 TLS Mock 代理握手/CONNECT 成功（使用与 reqwest 一致的测试根构建）；上游超时/头超限正确失败不挂死 |
| `proxy::bridge` | `old_bridge_survives_reload_until_guard_drops` | 持有旧 guard 时切换配置旧隧道继续；最后一个 guard 释放后旧监听关闭；`shutdown_bridges` 关闭全部（含在途连接）；无引用环泄漏 |
| `proxy::ws` | `ws_direct_and_proxied_share_stream_type_and_map_407` | 直连/代理收发成功；代理 407→`PlatformError::Proxy(auth)` 不回退直连；403→rejected；502/畸形/EOF 经端点验证：端点级→`PlatformError::Proxy(proxy_tunnel_failed)`（down），目标级→普通网络；CONNECT 响应不吞隧道字节；NativeTls/Rustls 自签测试根可握手；生产外层 TLS 使用 platform verifier 配置；ReportHealth 只上报一次且校验 generation/health_epoch |
| `proxy` | `ffmpeg_route_matrix_and_generation` | 直连为空；**任何走代理的形态（无密码 http/https/有凭据/IPv6）都返回本地中转 URL + 每 guard 独立 nonce + guard/last_error/完整 RouteContext**；本地凭据校验通过桥 407 握手；旧 generation 或旧 health_epoch guard 错误经映射降级不写新健康；tunnel_failed 端点级经验证才进入 Proxy |
| `proxy::health` | `health_hub_backoff_state_machine_and_episode` | 15/30/60s 封顶；配置错误不探测、`proxy_rejected`/端点级 `proxy_tunnel_failed` 可探测；`proxy_recheck` 探测成功前保持原状态；monitor 对 down/config_error 平台跳过请求；探针覆盖固定 probe 与 failed_authority，不自动跟随重定向，收到初始任意 HTTP 响应算目标可达，探针自身 CONNECT 5xx 判端点级失败；API 成功不能清 CDN failed_authority 故障；四平台/不同错误类型 payload 在发送时聚合且只发一次；顶层配置损坏形成 `platforms=[]`+`proxy_config_invalid` 一次通知；`app_ui_ready` 幂等，ready 前 Pending、全部恢复则丢弃；`notify_error=false` 消费不补发；恢复后进入 Consumed+300s 稳定窗口，窗口内再故障不 Pending、到期后重新武装；`sync_runtime`/`reset_platform` 不结束周期/不等同恢复但推进 epoch；非走代理平台、旧 generation、旧 health_epoch 的 mark_*_at no-op；`begin_endpoint_config` 指纹变化立即回 Idle；`clear_config_error` 不清指纹/周期；`request_recheck` 不改周期；健康变化不递增 generation 但递增 health_revision |
| `settings` | `proxy_settings_roundtrip_sealed_credentials_and_corrupt_data` | 凭据落盘 `enc:v1:` 为 origin→凭据 map（最多 8 条 LRU，带 last_used，保护当前与切换前旧 origin）；只读字段忽略；origin 变化旧条目保留但 `has_auth=false`、撤销恢复旧 URL 生效；内嵌新凭据保留旧 origin 供撤销；满额切 origin 撤销不丢旧凭据；`clear` 清空全部；密钥/JSON/URL 损坏不 panic，损坏密文保留至显式 set/clear 修复，启用非法 URL 进入 Fail-Closed 且关闭开关后可保存；旧库默认关闭；URL 保存/凭据命令写锁+事务 |
| `settings` | `master_switch_and_empty_platform_precedence` | 总开关关闭/空平台/勾选平台下平台、更新器、图片通道的优先级符合矩阵；`ProxyRuntimeInfo.proxy_updater`/`health_revision` 正确；总开关关闭时文档/测试明确 WebView 图片保持现状可跟随系统代理、不宣称其绕过系统代理 |
| `broker` | `reset_platform_route_only_touches_target_platform` | 只清目标平台 groups/infos/failures/gates 并递增 epoch；在途旧结果被丢弃 |
| `monitor` | `monitor_handle_wakeup_and_proxy_down_recovery` | 句柄可立即唤醒 1 秒循环；ProxyDown 覆盖抖音流/批量/单房/手动探测所有分支不累加退避；探测匿名不带 Cookie、任意 HTTP 响应算通；恢复清 broker/schedule 冷却；在途旧 epoch 结果丢弃；`monitor_interval_sec=0` 或无房间时健康探测/通知仍运行 |
| `monitor` | `proxy_notifications_are_global_and_once` | 4 平台同时/不同错误类型故障只发 1 条结构化 `proxy_unavailable`（发送时聚合；`platforms` 升序，`error_code` 固定优先级含 `proxy_tunnel_failed`）；**启动即故障时等待 `app_ui_ready`，未 ready 不 emit，ready 后且仍有故障才发；ready 前全部恢复则丢弃**；恢复只更新健康/事件、0 条恢复通知；**恢复后 Consumed+300s 稳定健康窗口内反复 ok/down 不重复 Pending/通知，窗口到期才重新武装**；`proxy_recheck` 重复失败不重复通知且状态保持；仅平台勾选/updater 变化不重置/不补发；`notify_error=false` 消费不补发；仅端点指纹变化立即 Idle；部分域名阻断（API probe 可达但 failed_authority 不可达）不误恢复、不刷通知；观看代理失败不产生额外 `view_failed`；AppNotice 结构化翻译测试 |
| `credential` | `proxy_errors_never_mark_credentials_expired` | 各平台代理错误不改变账号状态、不发 `credential_expired`；认证模块通过统一 async `map_reqwest_error`/`map_proxy_response` 返回带稳定 `proxy_*` 错误的可读消息并只上报一次健康；非 407 响应 mark_ok；不转成 `AppError::User` |
| `recorder` | `proxy_outage_enters_waiting_state_and_resumes_same_session` | 代理故障不 finalize、不记 failure/hard_failure、不递增 restarts/stalls/eof（开录前代理错误也不计 start_failure）；stalled/EOF/respawn 分支识别 guard/ProxyError 转等待，**端点级确认的 `proxy_tunnel_failed` 转等待、目标级不转**；同一 session 分片编号连续续录；**MediaClock 以实测分片时长锚定 confirmed interval，首次观测 child 退出/stall/主动停旧 child 或等待前停止临时推进；stalled 30s 后才退出、失败 spawn、多次 respawn 不累计偏移，单 interval 容差≤5s；JSONL 归一化（stall 尾部丢弃/下段平移）后才供切片/ASS/回放；clip_plans 基于 confirmed wall↔media；新分支窗口缺失不回退墙钟；旧 manifest 兼容；质量升级 gap 扣除**；进入等待前判定 RouteContext：平台已直连不进入 waiting（走普通断流/失败流程），仍代理但 generation/health_epoch 已变更旧错误不写新健康并按新路由尝试/上报再等待，非走代理/旧上下文健康上报 no-op；**恢复预算事务化：连续多轮 spawn 成功但代理立即失败 → 唤醒重试不耗尽 restarts/eof，进入 waiting 回滚预增计数**；等待期间移除 `.ffmpeg.pid`、暂停 writer 丢弃消息、IPC `waiting_proxy`/`waiting_reason`/`waiting_since` 正确；`active_count()` 只计运行中、`waiting_count()`/`active_sessions_count()`/`is_recording`/托盘等待态正确；stop/删房/shutdown 唤醒并 finalize，`shutdown_all` 无 child 直接 app_exit 不 panic；配置错误等 generation/ok；等待/崩溃恢复读 sidecar 补齐未闭合 interval、合并、清理 sidecar、不误删；健康恢复清冷却；长等待/长 stall 后单文件/分段与 ASS/回放回归对齐 |
| `recorder::timeline` | `media_clock_sidecar_reservation_recovery_and_cleanup` | `.timeline.json` 与视频同 stem 被 `reserve_unique_path` 视为已占用（不会分配同名新录制）；原子写入可读；intervals 含 provisional/confirmed 边界、实测时长与结束原因；wall_to_media 基于 confirmed 单调；未闭合尾部按实际可读时长补齐、无法测量 WARN 并只退回尾部旧行为；旧/损坏 sidecar 回落旧行为并 WARN；finalize/恢复成功/空清理删除 sidecar，finalize 失败保留 manifest 时保留 sidecar；媒体库/合并/缩略图忽略 sidecar |
| `view` | `proxy_route_retry_limit_clear_error_and_manual_retry` | 可重试故障（含 `proxy_rejected`、端点级 `proxy_tunnel_failed`）自动重试至上限后 error 带 `ViewSlotInfo.error_code` 稳定码与明确文案；`viewRetry` 重置；未到上限 mark_ok/generation/health_epoch 事件提前唤醒但不重置 attempts；generation 或 health_epoch 变化重置重试中计数/唤醒，终止 error 不自动重启；旧上下文 attempt 错误不写新健康/不判新配置 error；**仅当前上下文 407/TLS/配置损坏立即 error 不重试 10 次**；guard.last_error 在 teardown 前读取且只上报一次（tunnel_failed 走 verify_and_map_tunnel）；代理类失败不发 `view_failed`（非代理失败保留） |
| `danmaku` | `proxy_ws_retry_limit_and_retry_room` | 代理可重试失败（含端点级 `proxy_tunnel_failed`）连续 10 次进入 `exhausted`，**runner task 驻留不退出、不 finish writer、不 closed**；`retry_room` 重置并唤醒同一 runner（并发调用单飞、不双连接，写原 writer 无重复行）；**仅当前上下文 407/TLS/配置损坏立即 `config_error` 不自动重试**；普通非代理断线保持原自动重连；结构化错误贯穿平台 once 函数；`DanmakuStatus` 事件/查询状态正确；runtime generation/health_epoch 只唤醒 Retrying，停止态不自动，旧上下文失败不判新配置 ConfigError；录制恢复 `wake_for_recording` 重建连接复用 writer；RecordWriter MediaClock 暂停丢消息；NativeTls 默认模式保持 |
| `stream::server` | `image_channel_validation_concurrency_dedupe_cache` | 令牌/平台/回环白名单/userinfo/SVG/8MiB/非默认端口/超长 URL/重复 `u`/控制参数均拒绝；无自动跳转；手动跟随最多 3 跳且每跳重校验 host/端口/scheme，跳出白名单/循环/超跳数拒绝；协议相对/http→https 规范化；目标 URL 自身查询参数保留；真实四平台图片 URL 样本回放白名单；并发队列上限与超时；同地址回源一次且等待者取消不取消共享任务；只缓存最终 200 成功、失败不缓存；服务端 generation 缓存键命中与失效；代理配置损坏时 `/p` 返回 502 不直连；本地缩略图不改写；Origin 为空可加载；图片代理失败不上报健康中心/不触发通知 |
| `platform::http` | `redact_strips_proxy_credentials_and_bridge_token` | 日志/错误/ffmpeg 尾行不出现 `user:pass`、校验错误不泄露密码、`omnirec-<nonce>:<token>@` 被脱敏；proxy_test 结果/诊断日志不泄露密码 |
| `eviction`/集成 | `http_client_hot_reload_and_no_stale_platform_http` | 已存在 `PlatformHttp`/自定义调用点在配置切换后新请求走新路由且 `(Client, RouteContext)` 原子一致；旧在途请求可完成；不缓存旧客户端；runtime snapshot/generation/healthRevision 订阅者收到变更；旧 generation 或旧 health_epoch 的迟到 407/失败/成功不写新健康、不触发通知、不把新配置判 config_error/ConfigError/waiting；视图/弹幕/录制按新路由/新 epoch 重试一次；`proxy_recheck` 对构建型 config_error 同指纹重建成功并清除错误（含空平台/仅 updater） |
| `audit` | `downstream_proxy_error_codes_and_bindings` | 所有 `is_throttle/is_rate_limited/is_risk_blocked/is_auth_expired` 调用点对 PlatformError::Proxy 行为符合预期；broker 不写失败冷却；`ts-rs` 导出含 Settings/ProxyRuntimeInfo/ProxyRuntimeUpdate/ProxyPlatformHealth/ProxyTestResult/ProxyTestInput/ProxyCredentialsInput/PlatformDescriptor/RecordInfo waiting/waiting_since/ViewSlotInfo.error_code/DanmakuStatus/AppNotice 新字段，生成绑定与 `git diff` 干净；任务事件/前端错误码映射覆盖；`waiting_since`/healthRevision 进入绑定；`b23` 短链代理失败在 `room_add` 返回 proxy_* 而非“无法识别输入” |
| `app` | `proxy_ui_ready_and_danmaku_events` | `connectNoticeBridge` subscribe resolve 且未 dispose 才调 onSubscribed；subscribe reject/StrictMode cleanup 不调用；`app_ui_ready` 幂等触发 worker；`DanmakuStatus` 状态/错误码事件与 `danmaku_status` 查询一致；前端测试订阅后调用顺序 |

**真实 FFmpeg 集成测试**（`#[ignore]`，需要本机 FFmpeg，双端 Phase 4 必跑并记录版本）：

| 用例 | 断言 |
| --- | --- |
| `ffmpeg_https_target_through_bridge_with_challenge` | FFmpeg 目标 URL 使用合成非回环主机名（由 127.0.0.1 Mock 上游代理/隧道提供自签 HTTPS 内容，证书 SAN 覆盖该名），经本地桥完成 407 挑战后成功读取；仅测试目标 TLS 关闭校验或在测试环境注入信任；**不依赖真实 DNS、不访问回环目标绕过桥目标校验** |
| `ffmpeg_http_target_through_bridge_connect_first_and_fallback` | 合成主机名的明文 HTTP FLV/HLS 经中转成功：默认走 CONNECT-first（上游 CONNECT 200 后隧道内 origin-form 请求，多分片连续拉取）；Mock 上游仅支持绝对地址（CONNECT 405/501）时回退绝对地址分支仍成功；回退分支源站 403/404 不被判 proxy_rejected/down；强制 close/单请求/不吞隧道字节覆盖；桥并发/错误快照/新 nonce 隔离覆盖 |
| `ffmpeg_http_proxy_via_bridge_without_auth` | 无凭据 HTTP 代理也经本地中转：完成本地 407 挑战后经上游无认证代理拉取 FLV/HLS；验证 IPv4/IPv6 代理字面量与错误快照路径（不再有直接传上游代理路径） |
| `ffmpeg_proxy_auth_error_surfaces` | Mock 上游 CONNECT 407（或绝对地址回退分支上游 407）时 FFmpeg 失败且 guard/会话读取到 `proxy_auth_failed`，不会把上游 407 透传给 FFmpeg 造成本地令牌反复重试 |
| `ffmpeg_tunnel_failure_endpoint_vs_target` | Mock 上游对目标 CONNECT 返回 502：当同一代理对平台 probe 目标也 502 时，guard 经 `verify_endpoint_control` 得到端点级 `proxy_tunnel_failed` 并进入 down/waiting；仅目标 host 返回 502、probe 目标 CONNECT 200 时按普通目标级网络错误，不判代理 Down |
| `ffmpeg_env_and_no_proxy_behavior` | 按平台断言：Unix 上仅大写 `HTTP_PROXY` 不走代理；Windows 记录实际行为，生产注入同时设置大小写并传 `-http_proxy`；`no_proxy` 排除回环能力验证（验证 261 §2.3 前提） |

### 4.2 双端真机验收

在本机启动一个可记录访问日志的测试代理（支持 HTTP 绝对地址、CONNECT、Basic 认证、HTTPS TLS 代理可选、上游 407/拒绝故障注入与吞吐统计），macOS 与 Windows 11 按下表执行；真实平台测试使用已登录真实账号与在播样本（不参考历史文档）：

| 编号 | 场景 | 通过标准 |
| --- | --- | --- |
| E2E-P1 | 表单校验、草稿测试与凭据 origin | 缺协议/端口、路径/查询、`socks5://` 被明确拦截；`http://host:80`/`https://host:443` 显式默认端口可保存；未保存即可测试表单草稿并显示耗时/status_code/error_code（通用目标非 204→失败、平台目标 4xx→链路可达、407/TLS/拒绝/超时分别显示）；草稿 origin 无已保存条目时使用已保存密码提示重输；测试不携带平台 Cookie、不上报健康、不触发通知；地址草稿未保存/与已保存地址不一致时禁用保存凭据；保存凭据生效；修改 origin 后旧凭据对新地址失效并提示重输，旧密码不会发往新主机；撤销恢复旧地址后旧凭据重新生效；满 8 条 origin 时内嵌新凭据保存后撤销仍可恢复旧凭据；清除凭据二次确认并清空全部 origin 条目且不可撤销；测试/错误日志不泄露密码 |
| E2E-P2 | 总开关/空平台/精确分流/环境变量 | B 站勾选、抖音未勾选：代理日志只出现 B 站域名，抖音正常；终端设置 `HTTPS_PROXY` 启动时全部应用通道直连且无代理命中；总开关关闭时应用自建通道全部直连（WebView 图片保持现状、可跟随系统代理，按文档口径验证）；总开关开启但平台全不选时平台流量全直连、平台图片经 `/p` 直连、更新器按开关生效；无直连旁路（已勾选平台请求/重定向到回环地址不直连本地服务；目标侧日志/代理对照验证） |
| E2E-P3 | 录制、观看、弹幕全链路 | 勾选平台开播房间观看并短录 15 秒：代理日志有 API、拉流 `CONNECT`、弹幕 `CONNECT`；`ffprobe` 校验音视频解码与片尾完整，弹幕正常显示/落盘；覆盖无密码 HTTP 代理、有密码 HTTP 代理、HTTPS 代理均经本地中转且错误可结构化读取 |
| E2E-P4 | 热更新不断录与代际 | 带凭据代理录制中修改代理并保存：录制不中断、文件完整、旧桥存活至该会话结束；之后新开录制使用新代理；保存凭据/清除凭据立即生效；录制启动代际变化能重新解析 |
| E2E-P5 | 代理故障、自动恢复与重试上限 | 停掉测试代理：界面显示代理不可用，**全应用仅 1 条全局不可用通知、无恢复通知**（观看槽位不额外弹 `view_failed` 代理通知），账号状态不变，无任何直连兜底；重新启动代理且不改设置，60 秒（按探测刚错过的容差实测记录）内监控自动恢复、进行中的录制同一会话续录（分片连续、弹幕时间轴/切分/ASS 对齐、弹幕重连）/等待不阻止系统睡眠但退出拦截可见、可手动停止等待录制；观看/弹幕自动重试达上限后分别显示明确错误和重试按钮，弹幕状态经事件/查询一致，修复后手动重试成功且复用原 writer 无重复行；`proxy_rejected` 策略拒绝（CONNECT 403）在代理切换节点后自动探测恢复；**死节点返回 CONNECT 502 且平台 probe 也 502 → proxy_tunnel_failed 端点级、进入 down/录制 waiting、绝不当作 mark_ok**；仅流媒体域名不可达但 API probe 可达 → 目标级普通网络、不判代理 down、不刷通知；恢复后 5 分钟稳定窗口内反复短暂失败不重复通知；**录制中代理故障发生经 rw_timeout 30 秒才退出后，恢复时间轴/弹幕/ASS 不偏移累计；多轮 spawn 后立即代理失败不耗尽 restart/eof 预算** |
| E2E-P6 | 图片路由与真实图片加载 | 代理开启后：勾选平台头像/封面/静态/动图表情出现在代理日志并全部真实渲染成功；未勾选平台图片经本地 `/p` 加载但不出现在代理日志；媒体库本地缩略图不被改写且正常显示；CDN 301/302 在白名单内可逐跳加载、跳出白名单被拒；真实四平台样本无 host 漏配；启动首屏不会在快照前直接加载远端图；快照获取失败不回退原始远端 URL；图片失败不触发代理通知；关闭代理后恢复原地址加载（WebView 可能跟随系统代理的边界符合文档口径） |
| E2E-P7 | 凭据独立保存与撤销 | 保存/清除凭据立即生效，不在设置页撤销范围内、不计入脏改动数；按 origin 分条保存；修改代理地址 origin 后旧凭据对新地址失效并提示重输、旧 origin 条目保留供撤销恢复；地址内嵌新凭据保留旧 origin 供撤销；清除凭据二次确认后清空全部 origin 条目且不可撤销；空平台列表/总开关关闭下凭据保留但不生效 |
| E2E-P8 | 更新器开关 | 总开关关闭时无论 updater 开关均直连；总开关开启 + 空平台列表 + updater=true 时检查更新出现在代理日志；关闭 updater 后不出现在代理日志；更新器失败不触发平台代理通知 |
| E2E-P9 | 退出顺序 | 经中转录制/观看时正常退出：停止会话后关闭中转，录制正常收尾，没有续录或异常退出日志；等待代理恢复中的录制退出按 app_exit 收尾、不因无 child 卡住/panic、无残留 `.ffmpeg.pid`/timeline sidecar；强制退出/超时路径不产生残留进程 |
| E2E-P10 | 配置错误（407/TLS）、启动通知与重新检测 | 配错密码/自签 HTTPS 代理/损坏数据库配置（enabled=true，含无平台勾选仅 updater 场景）：启动后无直连出网，管理可见顶/平台配置错误；前端 `listen` 订阅完成后才调 `app_ui_ready`，监听器就绪后仍能收到唯一 1 条通知（不丢失、无恢复通知）；ready 前已恢复则无通知；**模拟构建型顶层 config_error（地址合法但客户端/TLS/中转构建失败，空平台/仅 updater）后点击「重新检测」：同指纹重建成功则清除错误，不再永久卡死；存储地址非法时仍直接提示修正**；重复点击「重新检测」失败不重复发通知且状态不闪成正常；代理/探测日志不再按 15/30/60 秒重复请求；界面显示明确 config_error 与操作指引；观看/弹幕立即停止自动重试并显示错误/重试入口（不重试 10 次）；损坏配置可先关闭总开关保存解除；修改凭据/设置后恢复探测与检查 |
| E2E-P11 | 隐私与证据脱敏 | 检查应用日志、`ffmpeg.log`、任务中心、代理测试错误：不出现明文代理密码、平台 Cookie 或本地中转令牌（令牌 argv 暴露在威胁模型中单独记录）；证据日志脱敏后归档 |
| E2E-P12 | 升级/迁移兼容与损坏数据恢复 | 用不含 `network.*` 键的真实旧库启动：代理默认关闭、行为正常、直连忽略环境变量；便携版迁移 `data/omnirec.db` 与 `data/secret.bin` 后代理凭据正常解密并绑定 origin；手工置入非法 `proxy_url` + enabled=true：顶层 Fail-Closed 可见、无直连、可关闭总开关保存后修改地址恢复；手工损坏 `proxy_auth` 密文：普通设置保存不覆盖密文、显式保存凭据修复；损坏/遗留 `.timeline.json` 不阻止旧录像恢复；卸载/安装不破坏代理数据（安装器不涉及代理但验证数据连续性） |
| E2E-P13 | HTTP 拉流、重定向与热更新竞态 | 抖音等使用明文 HTTP FLV/HLS 的平台经代理真实录制/观看：桥默认 CONNECT-first，上游仅支持绝对地址时回退，回退分支上游 407 被拦截为代理认证错误、源站 404 不误判代理 Down；经代理 HTTPS API 302 到另一主机且新主机 CONNECT 被拒时诊断命中新主机；录制中快速连续保存地址/凭据/平台勾选，在途请求健康结果不写错新配置、不出现旧客户端配新上下文导致的漏报/误报；前端同 generation 的旧健康快照不覆盖较新 healthRevision 事件 |

---

## 5. 发布门禁与兼容检查

1. **绑定与文档**：
   - `bash scripts/gen-bindings.sh` 后执行 `git diff --exit-code src/lib/bindings`；
   - `pnpm check:i18n`、`pnpm check:design:strict`、`pnpm check:docs` 全部通过。
2. **前端**：
   - `pnpm build`；
   - `node --test scripts/ci/release-regression.test.mjs scripts/watch-layout.test.mjs scripts/ui-regression.test.mjs`。
3. **Rust（macOS 与 Windows 11 都要执行）**：
   - `cargo fmt --check`；
   - `cargo clippy --all-targets --locked -- -D warnings`；
   - `cargo test --locked --lib`；
   - `cargo test --manifest-path ipc-types/Cargo.toml --locked`；
   - `cargo test --manifest-path installer-win/Cargo.toml --locked`；
   - 真实 FFmpeg 集成测试：`cargo test --locked --lib -- --ignored ffmpeg_`（两端必跑并记录 FFmpeg 版本/配置；按平台断言环境变量行为，不允许静默跳过）。
4. **兼容性与发布说明**：
   - 不含 `network.*` 的旧数据库启动，代理默认关闭；**直连始终忽略环境变量代理**需写入版本说明/更新提示；
   - 便携版迁移 `data/omnirec.db` 与 `data/secret.bin` 后凭据绑定 origin 正常解密；
   - 总开关关闭/开启空平台列表/开启并勾选平台的优先级矩阵有自动化覆盖；
   - 只支持 HTTP/HTTPS 代理与 Basic 认证、不支持 SOCKS5/PAC/系统代理导入的说明进入设置页、错误文案与发布说明；
   - 旧限于环境变量的用户升级指引（到「网络与代理」手动配置）写入更新日志；
   - `Cargo.lock` 允许因根包新增直接依赖边而变化（包版本不变，必须 `--locked` 可构建）；不得把“Cargo.lock 无变化”作为门禁；
   - 通知只发 `proxy_unavailable`（每故障周期一条），不包含恢复通知；恢复后需默认 300 秒稳定健康窗口才重新武装；`AppNotice` 新字段、`ProxyRuntimeInfo`/`ProxyRuntimeUpdate`/`ProxyPlatformHealth`/`ProxyTestResult`/`DanmakuStatus`/`RecordingInfo`（含 `waiting_since`）/`ViewSlotInfo` 的绑定生成与前端测试纳入门禁；
   - 发布说明包含：代理诊断/错误分类改为原始 CONNECT 复判（不再依赖 hyper-util）；`proxy_tunnel_failed` 经平台控制面验证区分端点级/目标级，端点级进入 down/waiting；HTTP 拉流桥默认 CONNECT-first 并保留 405/501 回退；健康 epoch/healthRevision 防迟到结果、恢复后稳定健康窗口防抖；`proxy_recheck` 支持同指纹重建修复构建型错误且不假恢复；平台勾选不重置通知周期；关闭代理可保存损坏地址；MediaClock 以实测分片媒体时长锚定 confirmed interval、JSONL 归一化及 sidecar 恢复/清理；恢复预算事务化与 `active_count`/`waiting_count`/退出语义；总开关关闭时 WebView 图片保持现状（可跟随系统代理）的边界口径；
   - 手工/真机验证 `.timeline.json` 不进入媒体库、空录制/终态恢复后清理、Mock/真机代理测试使用非回环合成域名或真实平台域名且走代理客户端不会因 loopback `NoProxy` 绕过代理；真实四平台图片样本回放覆盖所有 CDN host。

---

## 6. 修订记录

| 版本 | 日期 | 内容 |
| --- | --- | --- |
| v1 | 2026-12-17 | 初版方案 |
| v2 | 2026-12-17 | 按代码审计修订：拆分 1A/1B，接口提前定义，2A/2B/2C 文件不重叠；改为显式平台路由并列出迁移清单；子进程环境统一在共用启动函数中清理；FFmpeg 路由先异步取得；弹幕连接类型统一；中转实现 407 挑战并逐请求解析；凭据改为独立命令；图片通道补充并发、合并和全平台路由；新增代理健康探测、通知合并和账号不误判；测试改为独立实例、子进程隔离环境变量，并加入真实 FFmpeg 集成测试 |
| v3 | 2026-12-17 | 按第二轮代码审计与产品确认修订：完整恢复现有 `PlatformHttp` API/自定义 `.send()` 错误映射；Monitor 句柄/命令唤醒与共享健康中心、broker 清失败冷却；新增 `waiting_proxy` 同会话续录、观看/弹幕重试上限与明确错误/手动重试；判定 407/TLS/拒绝为 config_error 停止周期探测、全局每故障周期最多 1 条不可用+1 条恢复通知；凭据绑定 origin 且改 origin 清凭据；总开关/空平台/更新器优先级矩阵与环境变量永久忽略；中转共享粒度、超时、响应 close、上游错误快照、引用环与目标限制；reqwest 分类改用 hyper-util；弹幕 TLS 保持 NativeTls 并提供双 TLS 测试根；平台注册表/探测地址/图片白名单与启动门禁、release StreamServer 常驻、完整文件所有权与大量测试/E2E 补充 |
| v4 | 2026-12-17 | 按第三轮审查补充：显式端口基于原始 authority 校验（支持 `:80`/`:443` 默认端口）与统一 origin；凭据 origin 失效但保留密文兼容撤销、草稿 URL 未保存禁用保存凭据、后端写锁串行；所有走代理 FFmpeg 统一经本地中转并增加每会话 nonce 错误快照；录制等待时间轴暂停/恢复、移除/恢复 `.ffmpeg.pid`、`RecordingInfo.waitingProxy/waitingReason`、等待弹幕重建与崩溃恢复；`mark_failure` 统一出口与健康上报矩阵、独立 proxy health worker；config_error 观看/弹幕立即停止重试；生产 TLS 统一 `rustls-platform-verifier` 与 DER 测试根；图片 URL 规范化/快照失败 Fail-Closed/不上报健康；全局通知仅 1 条结构化 `proxy_unavailable`（`AppNotice.platforms/errorCode`），移除恢复通知；Cargo.lock 依赖边说明与测试/E2E 补充 |
| v5 | 2026-12-17 | 按第四轮审查补充：损坏/非法配置启用时 Fail-Closed；凭据改 per-origin 有界 map（最多 8 条 LRU），地址内嵌新凭据/撤销不丢旧 origin，`proxy_credentials_clear` 清空全部并二次确认；统一 `MediaClock` 覆盖检测/探测/respawn/启动空窗并同步切分清单/切片窗口/ASS/回放索引；明确 waiting 会话 `active_count`/`waiting_count`/防休眠/退出语义、stalled/EOF 分支拦截；弹幕达上限不 finish writer、可重建连接写原 writer；`proxy_rejected` 改可重试 down、config_error 仅 407/TLS/配置损坏；`app_ui_ready` 握手防启动通知丢失；`proxy_recheck` 不重置通知周期；单一 `map_reqwest_error(reporting)` 入口；事件载荷改为不含 token 的 `ProxyRuntimeUpdate`；`proxy_test` ok 语义；桥单会话 32/全局 256 并发且溢出不误报；`proxyPlatforms` 保存校验；对应测试与 E2E 补充 |
| v6 | 2026-12-17 | 按第五轮审查补充：明确 1A 新 IPC 字段对全部结构体构造点的机械适配；新增录制期 `.timeline.json` sidecar 持久化、启动恢复读取、`SplitManifest` 兼容与清理，并把 `MediaClock` 归属 `recorder/timeline.rs`；区分 `running_count`/`waiting_count`/`active_sessions_count`，等待计入退出拦截/自动退出但不阻止休眠；RoomConn 显式状态机/Exhausted 不 finish/single-flight retry；桥成功清除 per-nonce 旧错误；通知周期仅按端点配置指纹重置、`app_ui_ready` 幂等/未就绪可观测；顶层 `config_error` 可观测与损坏配置行为；凭据 LRU/草稿 origin 查询/损坏覆盖/clear 口径明确；`proxy_rejected` 单平台隔离文案；补充 51–60 项自查与对应测试 |
| v7 | 2026-12-17 | 按第六轮代码级审查补充：移除不可用的 hyper-util 分类方案，新增 `proxy/diagnose.rs` 原始 CONNECT 复判（HTTPS 目标 CONNECT、HTTP 目标只验证代理 TCP/外层 TLS）与 async `map_reqwest_error`/`map_proxy_error`/`map_proxy_response`（携带 RouteContext/generation，旧代际错误降级不写健康；成功响应 mark_ok_at）；桥/WS/诊断统一 4xx→down/5xx→普通网络，并发成功按 start_seq 只清旧错误；设置+凭据单事务与写锁、关闭代理可保存历史损坏地址（新非法输入拒绝）、损坏密文保留、LRU 保护切换前旧 origin、未知平台保存拒绝/load 过滤；细化 `.timeline.json` 占位/生命周期、首次 exit 即暂停/覆盖画质升级、wall↔media 双向映射、切片缺失窗口不回退墙钟、实测容差；`Active.child: Option`、route_generation 等待竞态与旧代际错误丢弃、wait_notify/typed respawn、active_count/waiting_count/active_sessions_count 与 shutdown_all 无 child 处理；弹幕单 runner 驻留 + 结构化错误 + 代际检查 + `DanmakuStatus`/事件；观看 `error_code`/guard 读取/generation 防陈旧/抑制 view_failed；通知状态机（发送时聚合、平台开关不重置、recheck 保持状态、notify 消费）与 `connectNoticeBridge.onSubscribed`；启动顺序提前到账号循环前、监控跳过故障平台、开录代理错误不耗冷却、图片 `/p` Fail-Closed/只缓存成功；Mock 测试改非回环合成主机名；更新 IPC/测试/E2E/门禁 |
| v8 | 2026-12-17 | 按第七轮架构审查补充：`proxy_tunnel_failed` 改为经 `verify_endpoint_control` 区分端点级/目标级，端点级进入 `PlatformError::Proxy`/down/探测/`waiting_proxy`，探测自身 CONNECT 5xx 直接失败；桥对 HTTP 目标默认 CONNECT-first、仅 405/501 回退绝对地址，回退拦截 407 且其余 4xx/5xx 不判代理 Down/不清错误快照；`RouteContext` 增 `health_epoch`，`ProxyHealthHub` 增 epoch/failed_authority/healthRevision 与 300 秒稳定健康窗口，`mark_*_at` 双重校验，恢复探针覆盖固定 probe+失败 authority；`resolve_http`/`resolve_updater` 原子返回 `(Client, RouteContext)`，移除分开的 route_context/http_client；诊断改用 `err.url()`、407 按 scheme；`MediaClock` 改用实测分片时长锚定 confirmed interval、stall 停止临时推进、JSONL 先归一化；恢复预算事务化并回滚等待前预增计数；图片通道手动逐跳白名单重定向并加真实样本门禁；走代理客户端移除 loopback NoProxy、加 redirect policy；L1 短链 `expand_short_link` 改 Result 并在 `room_add` 透传；`proxy_recheck` 支持同指纹重建修复构建型错误；IPC 增 `healthRevision`/`waiting_since`；`filename.rs` 纳入 2B 所有权；补充新测试与 E2E-P13 |