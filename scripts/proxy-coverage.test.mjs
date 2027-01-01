// P7S 防回退联检：只读生产业务源码，跳过测试夹具与列明例外；不依赖行号、顺序或文件大小。
import assert from "node:assert/strict";
import test from "node:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("../", import.meta.url));
const read = (path) => readFileSync(join(ROOT, path), "utf8");
const flat = (text) => text.replace(/\s+/g, "");

function walk(dir, exts, out = []) {
  for (const name of readdirSync(join(ROOT, dir))) {
    const path = `${dir}/${name}`;
    if (statSync(join(ROOT, path)).isDirectory()) walk(path, exts, out);
    else if (exts.some((ext) => name.endsWith(ext))) out.push(path);
  }
  return out;
}

// 按行跳过顶层 #[cfg(test)] 项及其模块体（rustfmt 顶层模块以列 0 的 } 结束），不解析 Rust。
function rustProduction(path) {
  const out = [];
  let skip = false;
  let body = false;
  for (const line of read(path).split("\n")) {
    if (!skip && line.startsWith("#[cfg(test)]")) { skip = true; body = false; continue; }
    if (skip) {
      if (body) { if (line.startsWith("}")) { skip = false; body = false; } continue; }
      if (line.startsWith("#[") || !line.trim()) continue;
      if (line.includes("{")) { body = true; continue; }
      if (line.trimEnd().endsWith(";")) { skip = false; continue; }
      continue;
    }
    out.push(line);
  }
  return out.join("\n");
}

const fixture = (path) => /(?:^|\/)(?:tests?|[^/]+_(?:tests?|fixtures?))\.rs$/.test(path);
const rust = new Map(walk("src-tauri/src", [".rs"]).filter((p) => !fixture(p)).map((p) => [p, rustProduction(p)]));
const PRIVATE_HTTP = /\breqwest::(?:Client|get|blocking)\b|\bClient::(?:builder|new)\s*\(|\.send\s*\(\s*\)/;

test("平台 HTTP 与四平台认证：统一入口显式选路，业务模块不得自建客户端", () => {
  const exceptions = new Set(["src-tauri/src/platform/http.rs", "src-tauri/src/proxy/media/egress.rs", "src-tauri/src/stream/images.rs", "src-tauri/src/updater.rs"]);
  const bypasses = [...rust].filter(([path, src]) => !exceptions.has(path) && PRIVATE_HTTP.test(src)).map(([path]) => path);
  assert.deepEqual(bypasses, [], `发现绕过统一选路的 HTTP 客户端/直接发送：${bypasses.join(", ")}`);
  const http = rust.get("src-tauri/src/platform/http.rs");
  assert.match(http, /route\.direct/, "HTTP 统一入口需按 route.direct 区分直连");
  assert.match(http, /reqwest::Proxy::all\s*\(/, "HTTP 统一入口需保留代理分支");
  assert.match(http, /\.no_proxy\s*\(\s*\)/, "HTTP 统一入口需显式忽略直连环境代理");
  assert.match(http, /\.route\s*\(\s*platform\b/, "HTTP 统一入口需按平台与用途选路");
  const auth = { "account.rs": "bilibili", "douyu_auth.rs": "douyu", "huya_auth.rs": "huya", "douyin_auth.rs": "douyin" };
  for (const [file, platform] of Object.entries(auth)) {
    const src = rust.get(`src-tauri/src/${file}`);
    assert.ok(src, `缺少认证模块 ${file}`);
    assert.doesNotMatch(src, PRIVATE_HTTP, `${file} 不得自建 HTTP 客户端或直接 .send()`);
    assert.match(flat(src), new RegExp(`http::[a-z_]+\\("${platform}",Purpose::Account`), `${file} 必须以 ${platform}/Purpose::Account 经统一入口选路`);
  }
});

test("弹幕：WSS 只经统一 websocket::open，前置请求全部使用 Danmaku 路线", () => {
  const rawWss = /\b(?:connect_async\w*|client_async\w*|tungstenite::connect\w*)\s*\(/;
  const bypasses = [...rust].filter(([path, src]) => path !== "src-tauri/src/proxy/websocket.rs" && rawWss.test(src)).map(([path]) => path);
  assert.deepEqual(bypasses, [], `发现绕过统一 WSS 工厂的直连：${bypasses.join(", ")}`);
  const ws = rust.get("src-tauri/src/proxy/websocket.rs");
  assert.match(ws, /route\.direct/, "WSS 建连需按 route.direct 选择直连");
  assert.match(ws, /route\s*\.\s*endpoint/, "WSS 建连需按 route.endpoint 选择代理");
  assert.match(ws, /super::tunnel\s*\(/, "WSS 建连需复用统一隧道");
  for (const file of ["danmaku.rs", "douyin_ws.rs"]) {
    const src = rust.get(`src-tauri/src/${file}`);
    assert.match(src, /proxy::websocket::open\s*\(/, `${file} 必须调用统一 WSS 建连`);
    assert.doesNotMatch(src, /TcpStream::connect/, `${file} 不得自行建立目标 TCP`);
    assert.doesNotMatch(src, /Purpose::(?!Danmaku\b)\w+/, `${file} 的前置请求只能使用 Purpose::Danmaku`);
    assert.match(flat(src), /Purpose::Danmaku/, `${file} 必须显式使用 Danmaku 路线`);
  }
});

test("观看/录制 FFmpeg：统一 MediaInput 参数并显式区分普通直连、受控代理与隧道", () => {
  const [media, egress, view, recordingCore] = ["proxy/media.rs", "proxy/media/egress.rs", "view.rs", "recorder.rs"].map((p) => rust.get(`src-tauri/src/${p}`));
  const acquisition = rust.get("src-tauri/src/recorder/acquisition.rs");
  const handoff = rust.get("src-tauri/src/recorder/handoff.rs");
  assert.ok(recordingCore && acquisition && handoff);
  const recorder = [recordingCore, acquisition, handoff].join("\n");
  assert.ok(media && egress && view && recorder, "缺少媒体统一路径源码");
  assert.match(media, /fn\s+prepare\s*\(\s*route\s*:\s*&Route\s*,\s*candidate\s*:\s*&StreamCandidate/, "统一媒体入口签名变化需复核");
  const m = flat(media);
  for (const needle of ["route.endpoint.is_none()", "InputInner::OrdinaryDirect", "InputInner::Controlled", "local_url(", "build_egress(", "Purpose::Media", '"-protocol_whitelist"']) {
    assert.ok(m.includes(needle), `media.rs 缺少媒体选路/输入约束：${needle}`);
  }
  assert.match(egress, /route\.direct/, "媒体出口需按 route.direct 分流");
  assert.match(egress, /\.no_proxy\s*\(\s*\)/, "媒体直连需显式忽略环境代理");
  assert.match(egress, /Egress::Direct/, "媒体直连分支缺失");
  assert.match(egress, /route\s*\.\s*endpoint/, "媒体代理需读取 route.endpoint");
  assert.match(egress, /Egress::Proxy/, "媒体代理分支缺失");
  assert.doesNotMatch([media, view, recorder].join("\n"), /"-http_proxy"/, "媒体子进程不得注入 -http_proxy");
  for (const [name, src, args] of [["view.rs", view, /input_args\s*\(/], ["recorder.rs", recorder, /input_args\s*\(/]]) {
    const code = flat(src);
    for (const needle of ["media_plan(", "proxy::media::prepare_with_rejection(", "proxy::media::clean_env("]) assert.ok(code.includes(needle), `${name} 缺少统一媒体入口：${needle}`);
    assert.match(src, args, `${name} 需传入 input_args`);
    assert.match(src, /\.arg\s*\(\s*"-i"\s*\)/, `${name} FFmpeg 输入参数缺失`);
    assert.equal((code.match(/background_async\(/g) ?? []).length, 1, `${name} 只能保留一个统一 FFmpeg 启动点`);
    if (name === "recorder.rs") {
      assert.ok(code.includes("background_async(binary)"));
      assert.ok(code.includes("letbinary=ffmpeg::recording_binary().await;"));
      assert.doesNotMatch(code, /ffmpeg::(?:resolve|binary)\(/, "录制启动不得重新同步探测 FFmpeg");
    } else {
      assert.ok(code.includes("background_async(ffmpeg::binary())"));
    }
  }
  assert.doesNotMatch(recorder, /media_input\s*:\s*None\b/, "会话/续录不得缺省 MediaInput");
  assert.ok((recorder.match(/media_input\s*:\s*Some\s*\(/g) ?? []).length >= 3, "会话与续录必须持有 MediaInput 租约");
  // 虎牙续录仅可在本地原片及临时文件上拼接、探测和解码，不能接收网络输入。
  const splicePath = "src-tauri/src/segment/splice.rs";
  const splice = rust.get(splicePath);
  assert.ok(splice);
  assert.doesNotMatch(splice, /https?:\/\/|StreamCandidate|MediaInput|"-http_proxy"/);
  const localTools = splice.split(/crate::process::background_async\(/).slice(1);
  assert.ok(localTools.length >= 3);
  for (const tool of localTools) {
    assert.match(tool.split(/\.arg\("-i"\)|\.arg\(path\)/)[0], /"-protocol_whitelist",\s*"file"/, "重封装、探测和解码仅允许本地文件");
  }
  const localExceptions = new Set([splicePath, "src-tauri/src/local.rs", "src-tauri/src/post.rs", "src-tauri/src/postprocess.rs", "src-tauri/src/segment.rs", "src-tauri/src/thumbs.rs", "src-tauri/src/stream/demo.rs"]);
  // 277 的检测、规格探测、临时输出和接缝校验都只读取已登记的本地文件。
  for (const [subpath, count] of [
    ["cross_clip/detect.rs", 0], // 只分派，全部子进程由 sample.rs 创建
    ["cross_clip/sample.rs", 4],
    ["recorder/source_compat.rs", 1],
    ["recorder/live_alignment.rs", 1],
    ["cross_clip/profile.rs", 1],
    ["postprocess/render_clips.rs", 3],
  ]) {
    const path = "src-tauri/src/" + subpath;
    const src = rust.get(path);
    assert.ok(src);
    assert.doesNotMatch(src, /https?:\/\/|StreamCandidate|MediaInput|"-http_proxy"/);
    assert.equal((src.match(/"-protocol_whitelist",\s*"file"/g) ?? []).length, count, path);
    if (count === 0) assert.doesNotMatch(src, /background_async\s*\(|Command::new/, path);
    localExceptions.add(path);
  }
  const unified = new Set(["src-tauri/src/view.rs", "src-tauri/src/recorder.rs"]);
  const ffmpegSpawn = /background_async\s*\([^)]*ffmpeg|Command::new\s*\([^)]*ffmpeg|ffmpeg::(?:recording_)?binary\s*\(\s*\)/;
  const stray = [...rust].filter(([path, src]) => !localExceptions.has(path) && !unified.has(path) && ffmpegSpawn.test(src)).map(([path]) => path);
  assert.deepEqual(stray, [], `发现未走统一媒体路径的 FFmpeg 启动：${stray.join(", ")}`);
});

test("远端图片后端：按平台统一选路，直连固定公网解析、代理走统一 HTTP", () => {
  const images = rust.get("src-tauri/src/stream/images.rs");
  const server = rust.get("src-tauri/src/stream/server.rs");
  const emote = rust.get("src-tauri/src/emote_frames.rs");
  assert.ok(images && server && emote, "缺少图片统一通道源码");
  const img = flat(images);
  for (const needle of ["Purpose::Image", ".route(", "route.direct", "attempt_via_pinned_direct(", "attempt_via_proxy(", "is_public_ip(", ".no_proxy()", ".dns_resolver(", "http::pinned(", "http::execute(", "http://127.0.0.1:"]) {
    assert.ok(img.includes(needle), `images.rs 缺少图片入口安全约束：${needle}`);
  }
  assert.match(server, /issue_image/, "缺少按平台签发图片入口");
  assert.match(server, /"\/i\/\{token\}\/\{id\}"/, "图片回环地址必须只按已签发资源 ID 访问");
  assert.match(server, /serve_image/, "缺少图片资源服务处理");
  assert.match(read("src-tauri/src/lib.rs"), /proxy_images/, "缺少受信图片签发 IPC 注册");
  const em = flat(emote);
  assert.ok(em.includes('"bilibili"') && em.includes("fetch_platform_image(") && em.includes("NO_REDIRECTS"), "表情拆帧必须固定 B 站图片路线且禁止跳转");
});

test("WebView 远端图片：按平台向本机签发，未知/失败/过期只回空串", () => {
  const pi = read("src/lib/platformImage.ts");
  const code = flat(pi);
  assert.ok(code.includes("chunk.map((item)=>[item.platform,item.url])"), "批量签发必须逐项携带平台与原始地址");
  assert.match(pi, /invoke\s*<[^()]*>\s*\(\s*"proxy_images"/, "必须调用受信 proxy_images 命令");
  assert.ok(code.includes('startsWith("http://127.0.0.1:")'), "只接受本机回环签发地址");
  assert.ok(code.includes("runtime.enabled===true||(runtime.error??null)!==null"), "配置读取异常不得按代理关闭放行原地址");
  assert.ok(code.includes('if(!known)return""'), "快照未知/超时必须返回占位");
  for (const needle of ['?entry.url:""', "platformImage(entry.platform,entry.target)"]) assert.ok(code.includes(needle), `图片入口缺少失败关闭/重签：${needle}`);
  const targetReturns = [...pi.matchAll(/return\s+target\b/g)];
  assert.equal(targetReturns.length, 2, "仅平台入口与选图在明确代理关闭时允许返回原地址");
  for (const m of targetReturns) assert.match(pi.slice(Math.max(0, m.index - 60), m.index), /proxied\s*\)/, "返回原地址必须受 !proxied 明确保护");
  assert.doesNotMatch(pi, /\.src\s*=\s*[^;\n]*(?:entry\.target|\.target\b)/, "失败时不得把原地址写回图片 src");
});

test("WebView 图片消费者与预加载：按来源平台解析，不直接绑定或回退远端地址", () => {
  const localAssets = new Set(["src/features/settings/AboutSection.tsx", "src/components/ui/PlatformBadge.tsx"]);
  const resolverOnly = "src/features/watch/replayEmote.ts";
  const imageSink = /<img\b|\bnew\s+Image\s*\(|createElement\(\s*["']img["']\s*\)/;
  const entry = /\b(?:usePlatformImage|platformImage)\s*\(/;
  const platformArg = /\b(?:usePlatformImage|platformImage)\(\s*(?:"(?:bilibili|douyu|huya|douyin)"|[^,)]*platform[^,)]*)\s*,/i;
  const remoteRef = /(?:^|[^A-Za-z0-9_$])(?:avatarUrl|coverUrl|avatar_url|cover_url|url|target)(?![A-Za-z0-9_$])/;
  const files = walk("src", [".ts", ".tsx"]).filter((p) => !p.includes("/bindings/") && !/\.(?:test|spec)\.[cm]?[jt]sx?$/.test(p));
  for (const path of files) {
    const src = read(path);
    if (!imageSink.test(src) || localAssets.has(path)) continue;
    if (path === "src/features/media/RoomRecordingsPage.tsx") {
      assert.deepEqual([...src.matchAll(/\bsrc=\{([^}]+)\}/g)].map(m => m[1]), ["cover"], "录像页只直接显示本地封面");
      assert.doesNotMatch(src, /new\s+Image\s*\(/);
      continue;
    }
    if (path === resolverOnly) {
      assert.ok(flat(src).includes('resolveRemote?awaitresolveRemote('), `${path} 远端来源必须经注入解析器`);
      assert.doesNotMatch(src, /resolveRemote\([^)]*\)\s*(?:\|\||\?\?)/, `${path} 解析失败不得回退原地址`);
      assert.match(src, /throw\s+new\s+Error/, `${path} 解析失败必须抛错关闭`);
      continue;
    }
    assert.match(src, entry, `${path} 的图片显示/预加载必须调用 platformImage 统一入口`);
    assert.match(src, platformArg, `${path} 必须按来源平台调用图片入口`);
    for (const m of src.matchAll(/\bsrc=\{\s*([^}]+?)\s*\}/g)) assert.doesNotMatch(flat(m[1]), remoteRef, `${path} 不得把远端原地址直接写入 img src`);
    for (const m of src.matchAll(/\.src\s*=\s*([^;\n]+)/g)) assert.doesNotMatch(flat(m[1]), remoteRef, `${path} 不得把远端原地址直接写入 Image.src`);
  }
  for (const path of ["src/features/monitor/MonitorPage.tsx", "src/features/monitor/ImportFollowsDialog.tsx", "src/features/monitor/DouyinPoolDialog.tsx", "src/features/watch/WatchPage.tsx", "src/features/tasks/TaskPresentation.tsx", "src/features/media/RoomRecordingsPage.tsx"]) {
    assert.match(read(path), /<PlatformPreview\s+platform=(?:\{[^}]*platform[^}]*\}|"douyin")[^>]*kind="avatar"/i, path);
  }
  const preview = read("src/components/ui/PlatformPreview.tsx");
  assert.match(preview, /usePlatformImage\(platform, url, kind\)/);
  assert.match(preview, /visible && props.url \? <VisiblePreview/);
  assert.doesNotMatch(preview, /new\s+Image\s*\(/);
  assert.match(read("src/features/watch/DanmakuCanvas.tsx"), /createReplayImageDecoder\((?:[^;]|\n)*?platformImage\s*\(\s*"bilibili"/, "回放表情解码必须注入 platformImage 解析器");
});
