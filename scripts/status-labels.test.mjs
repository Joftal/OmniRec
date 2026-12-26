import assert from "node:assert/strict";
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
    server: { middlewareMode: true, hmr: false, watch: null },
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

test("各色只读标签只给状态点着底色", async () => {
  const { StatusBadge, Chip } = await server.ssrLoadModule("/src/components/ui/Controls.tsx");
  for (const tone of ["neutral", "accent", "live", "rec", "warn", "ok"]) {
    assertPlainLabel(render(h(Chip, { tone, size: "sm" }, "Text")));
    const dotted = render(h(StatusBadge, { tone, dot: true }, "Text"));
    assertPlainLabel(dotted.split(">")[0]);
    assert.match(dotted, /aria-hidden="true"[^>]*bg-current/);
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
