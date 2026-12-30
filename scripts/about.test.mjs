import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { after, before, test } from "node:test";
import { createInstance } from "i18next";
import { createElement as h } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { I18nextProvider } from "react-i18next";
import { createServer } from "vite";

let server, AboutSection, AboutVersionRow, UpgradeDialog, ToastStackProvider;
const current = { currentVersion: "0.1.0", latestVersion: "0.1.0", hasUpdate: false, source: "gh-pages", releases: [] };
const update = { ...current, latestVersion: "0.2.0", hasUpdate: true };
const offline = { ...current, latestVersion: null, source: "offline" };
const empty = { ...current, latestVersion: null };
const info = { version: current.currentVersion, platform: "macos", arch: "aarch64" };

before(async () => {
  server = await createServer({
    configFile: false,
    appType: "custom",
    server: { middlewareMode: true, ws: false, hmr: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    oxc: { jsx: { runtime: "automatic" } },
    // Node 没有 Portal 挂载点，仅将弹窗容器替换为原地渲染。
    plugins: [{
      name: "inline-test-dialog",
      load(id) {
        if (id.endsWith("/arc/dialog/dialog.tsx")) return `
          import { createElement } from "react";
          export const Dialog = ({ open, children }) => open ? children : null;
          export const DialogContent = ({ title, children }) => createElement("section", {}, title, children);
        `;
      },
    }],
  });
  ({ AboutSection, AboutVersionRow } = await server.ssrLoadModule("/src/features/settings/AboutSection.tsx"));
  ({ default: UpgradeDialog } = await server.ssrLoadModule("/src/features/settings/UpgradeDialog.tsx"));
  ({ ToastStackProvider } = await server.ssrLoadModule("/src/components/arc/toast-stack/toast-stack.tsx"));
});
after(async () => server?.close());

for (const lng of ["zh-CN", "en-US"]) {
  const translation = JSON.parse(readFileSync(new URL(`../src/i18n/${lng}.json`, import.meta.url)));
  const i18n = createInstance();
  await i18n.init({ lng, resources: { [lng]: { translation } } });
  const t = (key, values) => renderToStaticMarkup(i18n.t("settings." + key, values));
  const render = (component, props) => renderToStaticMarkup(
    h(I18nextProvider, { i18n }, h(ToastStackProvider, null, h(component, props))),
  );
  const dialog = (updateResult, platform = "macos") => render(UpgradeDialog, {
    open: true, checking: false, currentVersion: info.version, isMac: platform === "macos", updateResult,
  });

  test(`关于页 ${lng} 保留品牌区，运行环境与项目入口只出现一次`, () => {
    const html = render(AboutSection, { info, ffmpeg: { path: "/test/ffmpeg", version: "ffmpeg version 9.1 build" } });
    for (const key of ["aboutStudioTitle", "aboutFeatMultiPlatform", "aboutFeatPrivacy", "aboutCurrentVersion",
      "aboutRuntime", "aboutCopyInfo", "aboutLinkRepo", "aboutCardIssuesTitle", "aboutLinkCredits"]) {
      assert.equal(html.split(`>${t(key)}<`).length - 1, 1, key);
    }
    assert.ok(html.includes("macOS arm64") && html.includes("FFmpeg 9.1"));
    assert.ok(html.includes(t("aboutFolders")) && !html.includes(t("uninstallEntryButton")));
    assert.ok(render(AboutSection, { info, ffmpeg: { source: "missing" } }).includes(t("aboutFfmpegMissing")));
  });

  test(`关于页 ${lng} 区分检查中、断网、无发布、已最新和有更新`, () => {
    for (const [result, checking, status, action] of [
      [null, true, "aboutCheckingUpdate", "aboutCheckingBtn"],
      [offline, false, "aboutOffline", "aboutRetryCheck"],
      [empty, false, "upgradeBadgeNoRelease", "aboutCheckUpdate"],
      [current, false, "aboutUpToDate", "aboutCheckUpdate"],
      [update, false, "aboutNewVersion", "aboutOpenUpgrade"],
    ]) {
      const html = render(AboutVersionRow, { version: info.version, result, checking });
      assert.ok(html.includes(t(status, { version: result?.latestVersion })), status);
      assert.ok(html.includes(t(action)), action);
      assert.equal(html.includes(t("aboutChangelogLink")), result !== update);
      assert.equal(html.match(/<button\b/g)?.length, result === update ? 1 : 2);
      assert.equal(html.match(/<button\b[^>]* disabled/g)?.length ?? 0, checking ? 2 : 0);
    }
  });

  test(`更新日志 ${lng} 优先显示目标版本，保留完整条目和预发布历史`, () => {
    const beta = { version: "0.3.0-beta", prerelease: true, notes: [{ kind: "feat", text: "Beta note" }] };
    const stable = { version: update.latestVersion, notes: Array.from({ length: 14 }, (_, i) => ({ kind: "fix", text: "Fix #" + i })) };
    const html = dialog({ ...update, releases: [beta, stable] });
    assert.ok(html.includes(t("upgradeNotesHeading", { version: stable.version })));
    assert.ok(html.includes("Fix #13") && html.indexOf("Fix #13") < html.indexOf("<details"));
    assert.ok(html.includes(t("aboutTagPrerelease")) && html.indexOf("Beta note") > html.indexOf("<details"));
    for (const releases of [[beta], [{ ...stable, notes: [] }]]) {
      const fallback = dialog({ ...update, releases });
      assert.ok(fallback.includes(t("aboutChangelogEmpty")));
      assert.ok(!fallback.includes(t("upgradeNotesHeading", { version: beta.version })));
    }
    assert.ok(dialog(empty).includes(t("upgradeDialogDescNoRelease")));
    assert.ok(dialog(offline).includes(t("aboutChangelogOffline")));
  });

  test(`版本更新 ${lng} 区分直接下载、发布页兜底及仅查看记录`, () => {
    const installerAsset = { name: "OmniRec.dmg", size: 1572864 };
    const ready = dialog({ ...update, installerAsset });
    assert.ok(ready.includes(t("upgradeDownloadAssetSize", { size: "1.5 MB" })));
    assert.ok(ready.includes(t("upgradeWaitForTasks")) && ready.includes(t("upgradeThirdParty")));
    assert.ok(ready.includes(t("upgradeSkip")) && ready.includes(t("upgradeLater")));
    assert.ok(ready.includes("macOS · arm64") && ready.includes("GH-Proxy"));
    assert.ok(!ready.includes(t("upgradeInstall")) && !ready.includes(t("upgradeDialogDescMac")));
    const fallback = dialog(update, "windows");
    assert.ok(fallback.includes(t("aboutDownloadUpdate")) && fallback.includes(t("upgradeDialogDescWin")));
    assert.ok(!fallback.includes(t("upgradeDownloadAsset")));
    const log = dialog({ ...current, installerAsset });
    assert.ok(log.includes(t("aboutFullChangelog")) && log.includes(t("aboutAllInstallers")));
    assert.ok(!log.includes("OmniRec.dmg") && !log.includes(t("upgradeDataPreserved")));
  });
}
