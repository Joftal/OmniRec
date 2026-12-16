# OmniRec `0ac919f` macOS arm64 真机全功能验收单

> **用途说明**：本验收单配套主审查报告 [255-0ac919f上线前独立全量审查报告](255-0ac919f上线前独立全量审查报告.md) 与 [13-0ac919f独立审查执行台账](上线前全功能审查/13-0ac919f独立审查执行台账.md)。由于本轮约定不在审查本机启动 `OmniRec.app` 进行桌面 GUI 操作，本单供你在 macOS arm64 真机上按顺序完成安装、四平台真实数据监控/观看/录制/回放/后处理/清理/退出与升级全流程验收，并逐项回填实测结果与脱敏证据。

---

## 1. 候选基线与测试前准备

### 1.1 候选包核对（测试前必校验）

请确认待测 DMG 来自同一候选提交，且 SHA-256 与下表完全一致：

| 项目 | 期望基线值 |
| --- | --- |
| 候选提交 SHA | `0ac919f88574c1c2c751028cf52059578388abb5` |
| 应用版本 | `0.1.0` |
| 候选 DMG 路径 | `src-tauri/target/release/bundle/dmg/OmniRec_0.1.0_arm64.dmg`（`17,927,980` 字节） |
| DMG SHA-256 | `def3d0a18522db8c769668c2c4605ed110da5135a06d6933d3227711f5702cd8` |
| 主程序二进制 SHA-256 | `OmniRec.app/Contents/MacOS/omnirec` → `604d0937abb38d834abbd184c98b42eba3c0ed85a149e482d716f5ebbf101878` |
| 所需系统工具 | `ffmpeg`（含 `libass`）、`ffprobe`、`sqlite3`、`shasum`、`codesign`、`lipo`、`pmset` |

快速核对命令（在仓库根目录执行）：

```bash
git rev-parse HEAD
shasum -a 256 src-tauri/target/release/bundle/dmg/OmniRec_0.1.0_arm64.dmg
hdiutil verify src-tauri/target/release/bundle/dmg/OmniRec_0.1.0_arm64.dmg
ffmpeg -version | head -n 3
ffmpeg -filters 2>/dev/null | grep -E " ass | subtitles "
```

### 1.2 安全备份与隔离档案准备（强烈推荐）

> **安全守则**：
> 1. 任何测试前必须先备份线上数据目录 `~/Library/Application Support/com.omnirec.desktop/`。
> 2. 禁止在验收中执行“退出四平台真实账号”或“删除已有真实生产录像”等破坏性操作。
> 3. **推荐采用“隔离档案 + 真实登录态只读副本”方式**：复制加密 `secret.bin` 并仅抽取账号表到隔离库，既可使用当前已登录的四平台真实账号、关注列表与在播主播，又保证测试产生的房间、录像、删源、强杀恢复零污染原环境。

```bash
# 1) 备份现有真实档案（若存在），确保原始数据可随时还原
TS=$(date +%Y%m%d-%H%M%S)
BACKUP_DIR="$HOME/Desktop/omnirec-mac-backup-$TS"
SRC_DIR="$HOME/Library/Application Support/com.omnirec.desktop"
mkdir -p "$BACKUP_DIR"
chmod 700 "$BACKUP_DIR"
if [ -f "$SRC_DIR/omnirec.db" ]; then
  sqlite3 "$SRC_DIR/omnirec.db" ".backup '$BACKUP_DIR/omnirec.db'"
fi
if [ -f "$SRC_DIR/secret.bin" ]; then
  cp -p "$SRC_DIR/secret.bin" "$BACKUP_DIR/secret.bin"
  chmod 600 "$BACKUP_DIR/secret.bin"
fi
ls -la "$BACKUP_DIR"

# 2) 创建隔离测试根与“仅含真实四平台凭据”的隔离档案
TEST_ROOT="/tmp/omnirec-mac-e2e-$TS"
mkdir -p "$TEST_ROOT"/{data,cache,logs,media}
cp -p "$BACKUP_DIR/secret.bin" "$TEST_ROOT/data/secret.bin"
chmod 600 "$TEST_ROOT/data/secret.bin"
# 用首次启动自动建表后导入凭据，或直接拷贝备份库并清空房间/会话：
cp -p "$BACKUP_DIR/omnirec.db" "$TEST_ROOT/data/omnirec.db"
sqlite3 "$TEST_ROOT/data/omnirec.db" "DELETE FROM recording_sessions; DELETE FROM media_files; DELETE FROM rooms; DELETE FROM task_events; DELETE FROM watch_layout; VACUUM;"
```

启动隔离实例（安装到 `/Applications/OmniRec.app` 后使用该命令，或在 M01–M02 用默认档案验证首次启动后再切隔离模式）：

```bash
OMNIREC_DATA_DIR="$TEST_ROOT/data" \
OMNIREC_CACHE_DIR="$TEST_ROOT/cache" \
OMNIREC_LOG_DIR="$TEST_ROOT/logs" \
OMNIREC_MEDIA_DIR="$TEST_ROOT/media" \
/Applications/OmniRec.app/Contents/MacOS/omnirec
```

*(提示：如需同时核验通过 Finder / Launchpad / `open -a OmniRec` 启动时的默认系统路径 `~/Library/Application Support/com.omnirec.desktop`，可在完成 M01–M02 后再切换至上方隔离目录继续执行 M05–M13。)*

---

## 2. 全功能真机验收用例（M01–M14）

### M01 · DMG 安装、架构、签名与视觉检查

1. 双击挂载 `OmniRec_0.1.0_arm64.dmg`（或 `hdiutil attach src-tauri/target/release/bundle/dmg/OmniRec_0.1.0_arm64.dmg`）。
2. 检查挂载卷 `OmniRec` 的 Finder 窗口：
   - 确认背景品牌图显示完整，左侧 `OmniRec.app`、右侧 `Applications` 快捷方式图标无遮挡、无错位。
   - 在 Retina 显示屏下重点观察背景文字/Logo 清晰度（记录是否因 `dmg-bg.tiff` 为 1x 出现轻微模糊，对应报告 **F-67**）。
3. 将 `OmniRec.app` 拖拽到 `Applications` 完成安装，推出 DMG 镜像。
4. 在终端校验安装后的 `.app`：

```bash
lipo -archs /Applications/OmniRec.app/Contents/MacOS/omnirec
codesign --verify --deep --strict --verbose=2 /Applications/OmniRec.app
shasum -a 256 /Applications/OmniRec.app/Contents/MacOS/omnirec
defaults read /Applications/OmniRec.app/Contents/Info.plist CFBundleShortVersionString
```

- **通过标准**：架构为 `arm64`，`codesign --verify` 返回退出码 `0`，二进制 SHA-256 与 §1.1 一致，版本号为 `0.1.0`；若通过浏览器下载触发隔离属性，确认右键打开或 `xattr -dr com.apple.quarantine /Applications/OmniRec.app` 可正常放行（无公证时属预期行为）。

---

### M02 · 首次启动、窗口自适应与单实例锁

1. 用隔离空目录（不拷贝旧 DB，验证纯新户首次启动）拉起 `/Applications/OmniRec.app/Contents/MacOS/omnirec`。
2. 观察首屏窗口尺寸与位置：窗口应居中且完整落在屏幕可见工作区内（含刘海屏/外接副屏无顶栏被菜单栏遮挡）。
3. 确认自动创建隔离目录结构：`data/omnirec.db`、`data/secret.bin`（权限 `0600`）、`logs/omnirec-*.log`。
4. 在应用运行状态下，从终端再次拉起同一二进制（或再次 `open -a OmniRec`）：
   - 确认不会出现第二个 `OmniRec` 进程或第二个主窗口；
   - 确认原主窗口自动前置激活，二次启动进程快速退出。
5. 退出干净首启实例，切换至 §1.2 含四平台真实凭据的 `$TEST_ROOT` 档案继续后续用例。

- **通过标准**：纯首次启动无报错弹窗、无白屏；`secret.bin` 权限为 `-rw-------`；单实例锁生效无双开。

---

### M03 · macOS 原生外观、四态菜单栏、Dock Reopen 与多语言主题

1. **Overlay 标题栏红绿灯留白**：
   - 检查顶栏左上角 macOS 红/黄/绿交通灯与品牌区/导航按钮无重叠（默认左留白 `78px`）；
   - 切换到 Media Theater（可在 M09 顺带复核）检查返回按钮与红绿灯同样无重叠。
2. **四态菜单栏（Tray）图标与深浅系统外观**：
   - 依次在系统外观 **浅色模式** 与 **深色模式**（或切换壁纸使顶部菜单栏明暗反色）下，确认菜单栏图标清晰可见且分别反映 4 种状态：
     - `idle`（空闲无监控/未录）
     - `monitoring`（开启监控巡检）
     - `paused`（暂停全部监控）
     - `recording`（至少 1 路录制中）
   - 左键/右键点击菜单栏图标，验证菜单项可正常触发“显示主窗口”、“暂停/恢复监控”等操作。
3. **关窗藏托盘与 Dock Reopen**：
   - 在默认 `close_action = tray`（最小化到托盘）下，点击窗口左上角红色关闭按钮（或 `Cmd+W`）；
   - 确认主窗口隐藏，但菜单栏图标与后台进程保持存活；
   - 点击 **Dock 栏 OmniRec 图标**，确认主窗口立即重新呼出并置前（验证 `RunEvent::Reopen`）。
4. **桌面壳守卫、深浅主题与中英切换**：
   - 在非输入框区域右键确认不弹出 WebView 浏览器右键菜单；在搜索框/输入框右键或选中文本右键确认保留复制/粘贴菜单；
   - 按 `Cmd+=` / `Cmd+-` / `Cmd+0` 确认页面不会被 WebView 意外缩放；
   - 顶栏快速切换浅色/深色主题与 `中 ↔ EN` 语言，确认文案即时更新、重开后保持持久化（留意连点语言是否短暂回滚，对应 **F-51**）。

- **通过标准**：红绿灯无遮挡、四态菜单栏明暗均可辨识、Dock Reopen 可靠呼出窗口、桌面守卫生效、主题/语言持久化。

---

### M04 · FFmpeg 探测、基础设置、通知权限与文件名预览

1. 打开 **设置 → 存储与录制**：
   - 确认自动探测到本机 `ffmpeg`（`brew install ffmpeg` 或 PATH 路径），且 `libass` 字幕烧录能力显示可用；
   - 尝试手动指定 `ffmpeg` 绝对路径并保存，确认切换为手动模式；清空恢复自动探测。
2. 测试 **延迟保存与 UndoToast**：
   - 修改一项设置（如监控间隔或主题），确认出现撤销提示并能点击“撤销”或 `Cmd+Z` 恢复。
3. 测试 **文件名模板实时预览** 与 **媒体目录边界**：
   - 修改文件名模板确认右侧实时预览更新且过滤非法字符；
   - 尝试输入相对路径（如 `Recordings`）保存，记录是否被拒绝或被意外接受（核查报告 **F-26**）。
4. **系统通知权限与顶部 Toast（重点核查 F-15）**：
   - 若 macOS 首次弹出“OmniRec 想要发送通知”系统授权框，故意暂不点击或点“不允许”，随后在应用内触发一条业务动作（如刷新检查/无效链接添加），观察应用内顶部 Toast 是否仍正常弹出（若完全无 Toast 则确认复现 **F-15**）。

- **通过标准**：FFmpeg 探测与 `libass` 正常、模板预览正确；记录 F-15 / F-26 在 macOS 上的实际表现。

---

### M05 · 四平台真实账号复验、续期与零日志泄漏

1. 打开 **设置 → 平台账号**，确认从备份隔离库加载的 **哔哩哔哩、斗鱼、虎牙、抖音** 4 个平台账号均显示“已登录 / 正常”（`ok`），不执行退出登录。
2. 逐个点击 **立即检查**（对应 `*_refresh_now`）：
   - 确认 4 平台均不报错且保持有效状态；
   - 观察抖音账号面板显示的最近检查时间与续期状态（核查 **F-10** 是否在持续运行中从未自动轮换）。
3. 在终端执行脱敏扫描，核实本地日志绝对不包含敏感凭据明文：

```bash
grep -En "SESSDATA=|bili_jct=|sessionid=|LTP0=|acf_ltkid=|udb_cred=|ttwid=" "$TEST_ROOT"/logs/*.log || echo "PASS: 0 credential leaks"
stat -f "%Sp %N" "$TEST_ROOT/data/secret.bin"
```

- **通过标准**：4 个平台真实账号均在线可用；日志敏感字扫描输出 `PASS: 0 credential leaks`；`secret.bin` 权限为 `-rw-------`。

---

### M06 · 四平台真实关注导入、房间管理与单房规则

1. 点击监控页 **导入关注**，依次切换 **B 站 / 斗鱼 / 虎牙 / 抖音** 四个标签页：
   - 确认 4 平台均拉取到你的真实关注主播及准确在播状态；
   - 从每个平台各勾选 **1–2 位当前真正在播的主播**（共 4 个平台至少各 1 位在播主播）完成导入；
   - 顺带确认导入执行中是否允许切换平台标签（核查 **F-50**）。
2. **手动添加与错误处理**：
   - 粘贴一个非法链接（如 `https://example.com/123`）确认弹出清晰错误提示；
   - 重复添加已存在的房间链接，确认幂等提示不产生重复行；
   - （可选）粘贴 B 站移动端 `m.live.bilibili.com/<id>` 或斗鱼专题页链接验证解析情况（核查 **F-44**）。
3. **软删恢复与内联编辑**：
   - 移除 1 个非测试用的测试房，切到“已移除”视图确认可一键恢复；
   - 对任意房间做内联备注编辑与标签编辑：在标签编辑态按 `Escape`，记录是取消编辑还是反向保存（核查 **F-49**）。
4. **单房规则与详情抽屉**：
   - 打开单房规则抽屉，尝试填入小于 60 秒的分段时长（如 `10`），记录前端/后端是否拦截（核查 **F-21**）；
   - 打开监控详情抽屉按 `Tab` 键，观察焦点是否留在抽屉内（核查 **F-48**）。

- **通过标准**：4 平台真实关注全部拉取并成功导入监控列表，基础增删改恢复正常；准确记录 F-21 / F-48 / F-49 复现情况。

---

### M07 · WKWebView 四宫格分屏实时观看、HEVC、弹幕与交互

1. 在监控页多选 **4 个不同平台的真实在播主播**（B 站 + 斗鱼 + 虎牙 + 抖音），点击进入 **观看** 田字分屏。
2. 观察 4 路画面在 WKWebView 中的播放表现：
   - 确认 4 路全部起播、音画同步、无黑屏/无限加载；
   - 确认 4 路直播间均渲染实时 Canvas 弹幕（滚动弹幕/礼物/SC/表情正常显示且不卡顿）；
   - 分别点开某路画质与线路菜单，测试切换一次画质与线路，确认切换后画面恢复流畅；
   - 若当前在播的虎牙直播间本身支持 **4K / 4K HDR**，展开画质菜单核查 4K 选项是否被置灰禁用（核查 **F-11**）；若在播房无 4K 档，在回填表记为 `条件未出现`。
3. **拖拽换位与分割线缩放**：
   - 抓住一格的拖拽手柄，用触控板**匀速慢拖**到另一格高亮后松手，确认是否换位（核查 **F-17**）；再快速拖拽一次对照；
   - 切换为 4 列竖屏布局并向左侧极限拖动分割线，观察右侧格子是否被压得过窄导致控件重叠（核查 **F-55**）。
4. **全屏与 Esc 交互**：
   - 在观看页进入窗口全屏，再打开布局浮层菜单后按 `Escape`，观察是先关菜单还是直接退全屏（核查 **F-52**）；
   - 窗口全屏下再点单格视频全屏，按一次 `Escape` 观察是否两层全屏同时退出（核查 **F-54**）。
5. **离开挂起停流**：
   - 从顶部导航切回 **监控** 页，等待 3 秒后在终端检查观看子进程：

```bash
pgrep -fl ffmpeg || echo "PASS: 0 ffmpeg running"
```

- **通过标准**：四平台四宫格同时解码播放流畅且实时弹幕正常，离开观看页 3 秒内 `ffmpeg` 进程数归零；记录 F-11 / F-17 / F-52 / F-54 / F-55 现场现象。

---

### M08 · 四平台并发真录、断流重连、崩溃恢复与媒体解码核验

1. **四平台并发真实录制**：
   - 在监控页同时开启 **B 站、斗鱼、虎牙、抖音** 4 位真实在播主播的手动录制，持续录制 **25–30 秒**；
   - 期间观察卡片均显示 `REC` 红点、时长与实时码率增长，菜单栏图标切为录制态；
   - 逐一点击停止录制，等待全部状态变为已完成。
2. **断流与自动重连（故障注入）**：
   - 对 1 个活跃在播房（如虎牙或斗鱼）开录约 12 秒；
   - 在终端找到该路录制的 `ffmpeg` 进程并强杀模拟断流：

```bash
pgrep -fl "ffmpeg.*omnirec-ts"
# 将 <PID> 替换为上述查到的录制 ffmpeg PID：
kill -9 <PID>
```

   - 观察约 3–8 秒后，同一房间应**自动拉起新 `ffmpeg` 进程**继续写入 `.part0001.omnirec-ts`，再录约 15 秒后正常点击停录，确认自动合并为一个完整可播录像文件。
3. **异常退出与重启崩溃恢复（故障注入）**：
   - 开启 1 路录制（约 15 秒后），直接在终端强杀主进程模拟掉电/崩溃：

```bash
pkill -9 -x omnirec
sleep 2
pgrep -fl ffmpeg || echo "No orphan ffmpeg (or check if pending recovery)"
```

   - 用 §1.2 同一隔离命令重启 OmniRec，等待 5–10 秒，确认软件自动回收/恢复刚才中断的录像为可播成品（状态为中断/已恢复），目录内无残留 `.part*.omnirec-ts`（断尾修复时保留 `.recovery-source.ts` 属正常设计）。
4. **全量媒体解码与弹幕落盘校验（必跑脚本）**：

```bash
# 对本轮所有录制成品执行 ffprobe 元信息 + 全量音视频解码 + 弹幕 JSONL 行数校验
find "$TEST_ROOT/media" -type f \( -name "*.flv" -o -name "*.mp4" \) ! -name ".*" | sort | while read -r f; do
  echo "=== FILE: $(basename "$f") ($(stat -f%z "$f") B) ==="
  ffprobe -v error -show_entries format=duration:stream=codec_type,codec_name,width,height -of compact "$f"
  ffmpeg -v error -i "$f" -f null - && echo "DECODE: OK (rc=0)" || echo "DECODE: FAILED"
done

find "$TEST_ROOT/media" -type f -name "*.jsonl" | sort | while read -r j; do
  echo "DANMAKU: $(basename "$j") -> $(wc -l < "$j") lines"
done
```

- **通过标准**：4 平台并发成品、断流续录成品、崩溃恢复成品全部 `DECODE: OK (rc=0)`，时长与实际录制秒数吻合、音视频流完整；至少 1 个以上有实时发言的房间产出非空 `.jsonl` 与 `.danmaku.profile.json`。

---

### M09 · 媒体库、Media Theater VOD 回放、转封装、ASS/烧录与合并

1. **主播录像页九宫格**：
   - 点击刚录完的主播进入录像列表，确认九宫格缩略图、时长、体积、文件标签显示正常。
2. **Media Theater 本地 VOD 回放与高危交互核验**：
   - 点击任意一条带弹幕的录像进入 **Media Theater**，确认视频顺畅播放、进度条与时间推进正常、同步弹出历史弹幕；
   - **核查 F-14**：剧院打开时触发一条 Toast（或点击页面内产生提示的操作），确认 Toast 关闭/动作按钮是否可点击；
   - **核查 F-18**：在剧院内打开播放器右下角 **弹幕设置面板**，按下 `Escape` 键，确认面板能否关闭（若按 Esc 面板与剧院均无法关闭即复现 F-18）；
   - **核查 F-53**：按住 VOD 进度条滑块并把鼠标垂直拖出进度条轨道外松手，观察预览时间是否卡死不释放；
   - **核查 F-16**（若有 >3 分钟带弹幕录像）：播放至 `02:00` 暂停，直接拖回 `00:00` 再续播，观察前 2 分钟弹幕是否正常出现。
3. **手动转封装与自定义后处理**：
   - 对 1 条 `.flv` 录像点击 **转为 MP4**（保留原文件），待完成后确认新增 `.mp4` 主文件且原 `.flv` 保留为源文件，用 `ffmpeg -v error -i <mp4> -f null -` 验证 `rc=0`；
   - 将设置中后处理模式改为 **自定义（custom）**（例如 `["-i", "{input}", "-c", "copy", "-movflags", "+faststart", "{output}"]` 扩展名 `mp4`），补录 15 秒验证自动产出可播 MP4 且保留原 FLV，完成后切回默认 `source` 模式。
4. **手动 ASS 导出与 libass 弹幕烧录**：
   - 选 1 条有真实 `.jsonl` 弹幕的录像，先执行 **导出 ASS**，检查生成 `.ass` 非空且含 `[Events]` 真实弹幕；
   - 再执行 **烧录弹幕**（720p），待完成后用 `ffprobe` 与全量解码验证生成的 `*.danmaku.mp4` 为 720p、`rc=0`，并在 QuickTime 或 Media Theater 肉眼确认画面嵌有清晰弹幕。
5. **录像合并（同封装 vs 混合封装）**：
   - **同封装合并**：选择同一主播下的 2 段 `.flv` 录像执行合并，验证成品时长约等于两段之和且全量解码 `rc=0`；
   - **混合封装合并（核查 F-20）**：选择同一主播下 1 段已转 `.mp4` + 1 段源 `.flv` 执行合并，记录是否出现 `合并产物时长不足` 报错（确认 F-20 是否在 macOS 同源复现，且确认失败时原文件未被破坏）。

- **通过标准**：缩略图、VOD 播放、手动转封装、custom 模式、ASS 导出、libass 烧录、同封装合并全部通过且成品 `rc=0`；记录 F-14 / F-16 / F-18 / F-20 / F-53 现场结果。

---

### M10 · 清理、`~/.Trash` 移入废纸篓与同目录对照文件保护

1. 准备两份同目录无关对照文件并记录哈希（替换 `<ROOM_DIR>` 为真实主播录像子目录）：

```bash
# 示例：定位已转 MP4 的主播目录与有弹幕/烧录的主播目录
ls -la "$TEST_ROOT/media"
echo "control-keep-source" > "<ROOM_DIR_A>/keep-source-control.txt"
echo "control-keep-group"  > "<ROOM_DIR_B>/keep-group-control.txt"
shasum -a 256 "<ROOM_DIR_A>/keep-source-control.txt" "<ROOM_DIR_B>/keep-group-control.txt"
```

2. **删除源文件（移入废纸篓）**：
   - 对 `<ROOM_DIR_A>` 中已转封装为 MP4 的会话执行 **删除原文件**；
   - 确认原 `.flv` 从媒体目录消失并出现在 `~/.Trash` 中，`.mp4` 主文件保留，且 `keep-source-control.txt` 仍在且 SHA-256 零变动。
3. **整组删除录像**：
   - 对 `<ROOM_DIR_B>` 中含视频 + `.jsonl` + `*.danmaku.mp4` 的测试会话执行 **删除整组录像**（勾选同时删除文件）；
   - 确认该会话对应的三类资产全部删除，且 `keep-group-control.txt` 完整存活、SHA-256 零变动。
4. *（可选跨卷保护检查）* 若有外接硬盘，将测试录像放在外接盘且体积 >64 MiB，测试删源确认是否按设计保护不误删。

- **通过标准**：目标资产清理彻底、源 `.flv` 进入 `~/.Trash`、全部同目录无关对照文件 SHA-256 零变动。

---

### M11 · 任务中心、事件检索、CSV 导出、日志与更新检查

1. 打开 **任务** 页：
   - 确认顶部平台态势卡准确反映 4 平台房间数、在播数与登录态；
   - 若 M09 混合封装合并失败，确认异常面板出现对应失败条目（顺带留意错误文案是否含英文 `ffmpeg failed:` 前缀，对应 **F-57**）；
   - 测试关键字搜索/状态筛选，点开某条运行记录的详情抽屉（核查 **F-48** 焦点陷阱）。
2. 点击 **导出 CSV** 保存至 `/tmp/omnirec-tasks.csv`，在终端检查 UTF-8 BOM 与行数：

```bash
head -c 3 /tmp/omnirec-tasks.csv | xxd
wc -l /tmp/omnirec-tasks.csv
head -n 5 /tmp/omnirec-tasks.csv
```

3. 打开 **设置 → 日志与诊断**：点击“打开日志目录”，确认 Finder 正确打开 `$TEST_ROOT/logs`。
4. 打开 **设置 → 关于**：点击 **检查更新**，确认弹出合理提示（当前无新发布时提示暂无更新，无崩溃/白屏）。

- **通过标准**：CSV 文件首 3 字节为 `ef bb bf`（UTF-8 BOM）且数据行完整；日志目录可打开；检查更新链路正常。

---

### M12 · Cmd+Q / Dock 退出拦截、任务完成后自退、防休眠与僵尸进程复核

1. 在 **设置 → 通用** 中将关闭行为切换为 **退出应用**（`close_action = quit`）。
2. 启动任意 1 路真实直播录制（保持录制中）：
   - **入口 1**：按 `Cmd+Q`，确认触发退出拦截弹窗（`CloseDialog`），点“取消”继续录制；
   - **入口 2**：点击顶部 macOS 菜单栏 **OmniRec → 退出 OmniRec**，确认同样被拦截，点“取消”；
   - **入口 3**：右键 Dock 栏 OmniRec 图标 → **退出**，确认被拦截。
3. 在拦截弹窗中勾选/点击 **任务完成后自动退出**（`close_arm_quit`），确认界面提示已预约退出；随后手动点击停止该路录制。
   - 确认应用自动完成分片封口并自行退出，无卡死、无闪退报告；
   - 在终端核验零残留进程：

```bash
pgrep -fl "omnirec|ffmpeg" || echo "PASS: 0 residual processes"
```

4. **防休眠断言核查（`pmset -g assertions`）**：
   - 重启隔离实例，分别在以下 3 种状态下执行 `pmset -g assertions | grep -i -E "omnirec|PreventUserIdleSystemSleep|PreventUserIdleDisplaySleep"`：
     - 状态 A：**录制中**（预期命中防系统休眠断言）；
     - 状态 B：**观看实时直播中**（预期命中防休眠断言）；
     - 状态 C：**停止录制与观看，仅在 Media Theater 回放本地录像**（核查报告 **F-58**：预期应防休眠，当前候选代码预期无断言）。
   - 停止全部活动后再次运行 `pmset -g assertions`，确认防休眠断言完整释放。
5. **回放 `<defunct>` 僵尸进程核查（核查 F-62）**：
   - 在 Media Theater 播放 1 条录像后关闭剧院（保持 OmniRec 不退出），终端执行：

```bash
ps -eo pid,ppid,stat,comm | grep -E "ffmpeg|Z"
```

   - 记录是否存在 `Z` / `<defunct>` 状态的 `ffmpeg` 进程。

- **通过标准**：Cmd+Q / 应用菜单 / Dock 退出 3 入口全部正确拦截，任务完成后自动退出零残留进程；录制与观看防休眠生效且结束后释放；如实记录 F-58 / F-62 观察结果。

---

### M13 · 覆盖升级数据连续性与测试环境清理

1. 正常退出隔离实例，重新挂载 `OmniRec_0.1.0_arm64.dmg`，将 `OmniRec.app` 拖入 `Applications` 选择 **替换（Replace）** 模拟覆盖升级。
2. 用 §1.2 同一隔离 `$TEST_ROOT` 命令重启 OmniRec：
   - 确认四平台真实账号（4 个 `ok`）、已导入的房间、剩余测试录像与自定义设置 100% 保留，无迁移报错。
3. 验收全部结束后：
   - 正常退出 OmniRec；
   - 删除临时测试目录 `rm -rf "$TEST_ROOT" /tmp/omnirec-tasks.csv`；
   - 核对线上真实目录 `~/Library/Application Support/com.omnirec.desktop/` 完好无损（若需还原可用 `$BACKUP_DIR` 覆盖）。

- **通过标准**：覆盖升级后数据连续性 100% 保持，无遗留进程与临时脏文件。

---

### M14 · （推荐补测）ExFAT 虚拟磁盘映像回归测试

本轮自动化测试在双端仅有 1 项 `#[ignore]` 专项因缺少物理 ExFAT 卷而标记为 `环境受阻`（`fsutil::tests::exfat_noclobber_regression`）。在 macOS 上可通过系统自带 `hdiutil` 无损挂载一块 256 MB 虚拟 ExFAT 磁盘映像直接完成补测：

```bash
# 1) 创建并挂载 256 MB 虚拟 ExFAT 映像
hdiutil create -size 256m -fs ExFAT -volname OMNIREC_EXFAT /tmp/omnirec-exfat.dmg
hdiutil attach /tmp/omnirec-exfat.dmg

# 2) 在仓库 src-tauri/ 运行 ExFAT 防覆盖原子落盘专项回归
(cd src-tauri && OMNIREC_EXFAT_DIR=/Volumes/OMNIREC_EXFAT cargo test --locked --lib -- --ignored --nocapture fsutil::tests::exfat_noclobber_regression)

# 3) 测试完毕卸载并删除虚拟映像
hdiutil detach /Volumes/OMNIREC_EXFAT
rm -f /tmp/omnirec-exfat.dmg
```

- **通过标准**：`test fsutil::tests::exfat_noclobber_regression ... ok`，虚拟映像干净卸载无残留。

---

## 3. 候选版 macOS 重点复核缺陷对照表

以下为 [255 主报告](255-0ac919f上线前独立全量审查报告.md) 中已通过代码或 Windows 真机定位、建议在 macOS 实机一并核验状态（候选基线复现 / 修复后回归关闭）的关键条目：

| 缺陷号 | 级别 | 对应本单用例 | macOS 实机重点观察点 | 实测结果（勾选/填写） |
| --- | --- | --- | --- | --- |
| **F-10** | P1 | M05 | 抖音账号面板长期运行或复验后是否从未更新自动轮换时间 | `未测 / 复现 / 已修复` |
| **F-11** | P1 | M07 | 真实虎牙 4K 直播间默认进入观看后 4K 选项是否被置灰不可选 | `未测 / 条件未出现 / 复现 / 已修复` |
| **F-14** | P1 | M09 | Media Theater 打开时顶部 Toast 按钮是否因 `#root.inert=true` 无法点击 | `未测 / 复现 / 已修复` |
| **F-15** | P1 | M04 | 系统通知授权框未响应或拒绝时，应用内 Toast 是否静默丢失 | `未测 / 复现 / 已修复` |
| **F-16** | P1 | M09 | 暂停态从 `02:00` 跨窗拖回 `00:00` 后续播是否丢失前 2 分钟弹幕 | `未测 / 复现 / 已修复` |
| **F-17** | P1 | M07 | 高刷触控板平稳慢拖分屏格子换位是否高亮却松手无反应 | `未测 / 复现 / 已修复` |
| **F-18** | P1 | M09 | Media Theater 打开弹幕设置面板后按 `Escape` 是否无法关闭形成死锁 | `未测 / 复现 / 已修复` |
| **F-20** | P2 | M09 | 合并同房间 1 段 `.mp4` + 1 段 `.flv` 是否报 `合并产物时长不足` | `未测 / 复现 / 已修复` |
| **F-21** | P2 | M06 | 单房规则填入分段时长 `10` 秒是否未拦截直接落库 | `未测 / 复现 / 已修复` |
| **F-48 / F-49** | P2 | M06 / M11 | 监控/任务抽屉 Tab 穿底；标签编辑按 `Escape` 反向提交保存 | `未测 / 复现 / 已修复` |
| **F-52 / F-54** | P2 | M07 | 观看页全屏开布局菜单按 `Escape` 越级退全屏；嵌套全屏一次退出两层 | `未测 / 复现 / 已修复` |
| **F-57** | P3 | M11 | 中文界面下异常卡片是否含英文 `ffmpeg failed:` 等未翻前缀 | `未测 / 复现 / 已修复` |
| **F-58** | P3 | M12 | 仅本地 VOD 回放时 `pmset -g assertions` 是否缺少防休眠断言 | `未测 / 复现 / 已修复` |
| **F-62** | P3 | M12 | 结束本地回放后未退出应用时 `ps` 是否见 `<defunct>` 僵尸 `ffmpeg` | `未测 / 复现 / 已修复` |
| **F-67** | P3 | M01 | Retina 屏幕下 DMG 背景品牌图是否因 1x 资产显得略模糊 | `未测 / 复现 / 已修复` |

---

## 4. macOS 实机验收结果回填表

请在测试完成后将本表回填，并将脱敏截图（注意打码/遮挡敏感账号信息）及关键脱敏日志归档至 `docs/assets/256-0ac919f-mac/`。

- **测试机器型号与芯片**：`（例如 MacBook Pro M3 Pro / 36GB）`
- **macOS 系统版本与构建号**：`（运行 sw_vers 回填）`
- **测试日期与执行人**：`（YYYY-MM-DD / 姓名）`
- **待测 DMG SHA-256 核对**：`一致 / 不一致（实际值：）`

| 用例编号 | 验收模块 | 实际状态（通过 / 失败 / 部分通过 / 环境受阻 / 条件未出现） | 关键实测读数（进程数、时长、解码退出码、`pmset`、SHA-256 等） | 关联缺陷与证据附件 |
| --- | --- | --- | --- | --- |
| **M01** | DMG 安装、签名、架构与视觉 | `待回填` | | |
| **M02** | 首次启动、窗口自适应与单实例 | `待回填` | | |
| **M03** | Overlay、四态菜单栏、Dock Reopen 与主题语言 | `待回填` | | |
| **M04** | FFmpeg、设置、通知权限与模板预览 | `待回填` | | |
| **M05** | 四平台真实账号、续期与零日志泄漏 | `待回填` | | |
| **M06** | 四平台关注导入、房间管理与单房规则 | `待回填` | | |
| **M07** | WKWebView 四宫格观看、HEVC、弹幕与拖拽全屏 | `待回填` | | |
| **M08** | 四平台并发真录、断流重连、崩溃恢复与全量解码 | `待回填` | | |
| **M09** | 媒体库、Media Theater、转封装、ASS/烧录与合并 | `待回填` | | |
| **M10** | `~/.Trash` 删源、整组删除与同目录对照保护 | `待回填` | | |
| **M11** | 任务中心、CSV 导出、日志目录与更新检查 | `待回填` | | |
| **M12** | Cmd+Q / Dock 拦截自退、`pmset` 防休眠与僵尸进程 | `待回填` | | |
| **M13** | 覆盖升级数据连续性与环境清理 | `待回填` | | |
| **M14** | ExFAT 虚拟磁盘映像原子落盘专项（推荐） | `待回填` | | |

### macOS 端验收结论

- **验收结论**：`待回填（通过 / 有条件通过 / 不通过）`
- **新发现的 macOS 专属问题**：`（无，或按“触发条件 / 最短复现 / 实际与预期 / 日志截图”逐条记录）`
- **与主报告合并放行前提**：关闭 [255 主报告 §2.2](255-0ac919f上线前独立全量审查报告.md) 列出的 P1 阻断项并在修复提交上复验本验收单失败/复现项。
