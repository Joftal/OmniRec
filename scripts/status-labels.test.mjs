import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { after, before, test } from "node:test";
import { createElement as h } from "react";
import { renderToStaticMarkup as render } from "react-dom/server";
import { I18nextProvider } from "react-i18next";
import { createServer } from "vite";

let server;
const storage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");

before(async () => {
  // 只给应用的语言初始化提供偏好，不读写本机存储。
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { getItem: () => "zh-CN" },
  });
  server = await createServer({
    configFile: false,
    appType: "custom",
    server: { middlewareMode: true, ws: false, hmr: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    oxc: { jsx: { runtime: "automatic" } },
  });
});

after(async () => {
  if (storage) Object.defineProperty(globalThis, "localStorage", storage);
  else delete globalThis.localStorage;
  await server?.close();
});

function assertPlainLabel(markup) {
  assert.doesNotMatch(markup, /\b(?:bg-|border\b|rounded\b|p[xy]?-|ring-)/);
}

test("待处理类型列保留中英文文案、警示色和换行，不带底框", async () => {
  const { PendingIncidentRow } = await server.ssrLoadModule("/src/features/tasks/TaskListRows.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  for (const lang of ["zh-CN", "en-US"]) {
    await i18n.changeLanguage(lang);
    for (const [code, scope, key, tone] of [
      ["task_failed", "task", "incidentTaskFailed", "text-rec"],
      ["record_failed", "record", "incidentRecordFailed", "text-rec"],
      ["monitor_backoff", "monitor", "incidentMonitorBackoffType", "text-warn"],
      ["disk_low", "system", "pendingTypeSystem", "text-warn"],
      ["ffmpeg_missing", "system", "pendingTypeSystem", "text-warn"],
      ["login_expired", "platform", "pendingTypeIncident", "text-warn"],
    ]) {
      const label = i18n.t(`tasks.${key}`);
      const row = h(PendingIncidentRow, {
        incident: { id: code, code, scope, at: 1600000000 },
        incidentTitle: () => "Test",
        incidentDetail: () => null,
      });
      const html = render(h(I18nextProvider, { i18n }, row));
      const typeCell = html.split('<div role="cell"').find((cell) => cell.includes(`>${label}<`));
      assert.ok(typeCell, `${lang} ${code} 缺少类型文字 ${label}`);
      assert.ok(typeCell.includes(`title="${label}"`), typeCell);
      assert.ok(typeCell.includes(tone), typeCell);
      assert.match(typeCell, /wrap-anywhere/);
      assertPlainLabel(typeCell);
    }
  }
});

test("所有只读状态标签只显示文字，保留状态色和完整提示", async () => {
  const { StatusBadge, Chip } = await server.ssrLoadModule("/src/components/ui/Controls.tsx");
  const tones = { neutral: "muted", accent: "accent-text", live: "live", rec: "rec", warn: "warn", ok: "ok" };
  for (const [tone, color] of Object.entries(tones)) {
    for (const Badge of [StatusBadge, Chip]) {
      const label = render(h(Badge, { tone, title: "Full status" }, "Text"));
      assertPlainLabel(label);
      assert.match(label, /^<span [^>]+>Text<\/span>$/);
      assert.ok(label.includes(`text-${color}`));
      assert.ok(label.includes('title="Full status"'));
    }
  }
});

test("录制报告在明暗背景下保留警告和提示，正文不带装饰点", async () => {
  const { RecordingReportNotice } = await server.ssrLoadModule("/src/features/recording/RecordingReportNotice.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  const report = { possibleGap: true, pendingDelivery: true, changes: [] };
  for (const lang of ["zh-CN", "en-US"]) {
    await i18n.changeLanguage(lang);
    for (const variant of ["light", "dark"]) {
      const markup = render(h(I18nextProvider, { i18n }, h(RecordingReportNotice, { variant, report })));
      assert.match(markup, /role="status"/);
      assert.ok(markup.includes(i18n.t("recordingReport.possibleGap")));
      assert.ok(markup.includes(i18n.t("recordingReport.pendingDelivery")));
      assert.ok(markup.includes(variant === "light" ? "text-warn" : "text-player-warning"));
      assert.doesNotMatch(markup, /rounded-full|<span|[•●]/);
    }
  }
});

test("状态说明不保留前导点或占位缩进，安装器状态也使用纯文字", () => {
  const read = path => readFileSync(new URL("../" + path, import.meta.url), "utf8");
  for (const file of [
    "settings/AccountSection", "settings/SettingsView", "settings/ProxySection", "settings/AboutSection",
    "monitor/MonitorPage", "monitor/ImportFollowsDialog", "watch/WatchPage",
    "media/RoomRecordingsPage", "tasks/TaskActions", "tasks/TaskEventSearchDialog",
  ]) {
    const source = read(`src/features/${file}.tsx`);
    assert.doesNotMatch(source, /\blist-disc\b|[•●]|\bdot(?=[\s=>])/, file);
    assert.doesNotMatch(source, /\bh-(?:1\.5|\[[567]px\]) w-(?:1\.5|\[[567]px\])[^"\n]*rounded-full/, file);
    // 可换行的字段独立排版，避免把分隔符带到下一行。剧院标题中的单行分隔符保留。
    assert.doesNotMatch(source, /<span\b[^>]*>\s*·\s*\{/, file);
    assert.doesNotMatch(source, /<span\b[^>]*className="(?:text-line(?:-strong)?|text-white\/35|text-faint)"[^>]*>\s*·\s*<\/span>/, file);
  }
  assert.doesNotMatch(read("src/features/settings/AccountSection.tsx"), /pl-\[11px\]/);
  const installer = read("src-tauri/installer-win/src/ui.html");
  assert.doesNotMatch(installer, /class="dot"|\.dot\s*\{/);
  assert.match(installer, /ff\.textContent = t\(state\.ffmpegFound \? "ffmpegOk" : "ffmpegMissing"\)/);
  assert.match(installer, /up\.textContent = t\("upgradePill"\)/);
});

test("中英文文案不用前导圆点标记状态，保留字段间的标点", () => {
  function check(value, path) {
    if (typeof value === "string") {
      assert.doesNotMatch(value, /^\s*[·•●◉◦○⬤🔴🟠🟡🟢🔵🟣]/mu, path);
      return;
    }
    for (const [key, child] of Object.entries(value ?? {})) check(child, path + "." + key);
  }
  for (const lang of ["zh-CN", "en-US"]) {
    check(JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8")), lang);
  }
});

test("可操作的筛选按钮仍有选中底色和按压语义", async () => {
  const { PageChip, FilterChip } = await server.ssrLoadModule("/src/components/ui/PageShell.tsx");
  for (const Button of [PageChip, FilterChip]) {
    const active = render(h(Button, { active: true }, "Filter"));
    assert.match(active, /^<button [^>]*aria-pressed="true"/);
    assert.match(active, /bg-accent-soft/);
    assert.match(render(h(Button, { active: false }, "Filter")), /aria-pressed="false"/);
  }
});
