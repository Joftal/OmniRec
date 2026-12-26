import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  COMPACT_VOLUME_MAX_HEIGHT,
  PLAYER_FLOATING_MARGIN,
  PLAYER_SETTINGS_COMFORT_HEIGHT,
  PLAYER_SETTINGS_EDGE_INSET,
  PLAYER_SETTINGS_PREFERRED_WIDTH,
  placePlayerSettingsPanel,
  resolvePlayerVolumeEscape,
  resolveVolumePopoverDensity,
  selectOpenVolumeLayerOwner,
} from "../src/features/watch/playerChatInteraction.ts";

const player = readFileSync(new URL("../src/features/watch/Player.tsx", import.meta.url), "utf8");
const css = readFileSync(new URL("../src/features/watch/player-controls.css", import.meta.url), "utf8");

test("弹幕设置打开时高亮图标，保留按压状态且不叠加圆点", () => {
  const settings = player.slice(player.indexOf("buttonRef={settingsButtonRef}")).split("</PlayerButton>")[0];
  assert.match(settings, /active=\{prefsOpen\}/);
  assert.match(settings, /prefsOpen && "is-selected"/);
  assert.match(settings, /<DanmakuToggleIcon enabled \/>/);
  assert.match(player, /aria-pressed=\{active\}/);
  assert.match(css, /\.player-controls__button\.is-selected\s*\{[^}]*color: var\(--player-yellow\)/);
  assert.doesNotMatch(css, /player-danmaku-settings-glyph|shadow-player-dot/);
});

test("直播音量层优先消耗一次 Escape，之后才退出阅读与全屏", () => {
  const live = { key: "Escape", liveWorkspace: true, volumeOpen: true };
  assert.equal(resolvePlayerVolumeEscape(live), "close-volume");
  assert.equal(resolvePlayerVolumeEscape({ ...live, higherLayer: true }), "yield");
  assert.equal(resolvePlayerVolumeEscape({ ...live, liveWorkspace: false }), "pass");
  assert.equal(resolvePlayerVolumeEscape({ ...live, volumeOpen: false }), "pass");
  assert.equal(resolvePlayerVolumeEscape({ ...live, composing: true }), "ignore");
  assert.equal(resolvePlayerVolumeEscape({ ...live, editable: true }), "ignore");
  assert.equal(resolvePlayerVolumeEscape({ ...live, metaKey: true }), "ignore");
  assert.equal(resolvePlayerVolumeEscape({ ...live, ctrlKey: true }), "ignore");
  assert.equal(resolvePlayerVolumeEscape({ ...live, altKey: true }), "ignore");
  assert.equal(resolvePlayerVolumeEscape({ ...live, defaultPrevented: true }), "yield");
  assert.equal(resolvePlayerVolumeEscape({ ...live, key: "Enter" }), "ignore");

  // 模拟同一轮状态：音量 → 阅读 → 全屏，各层只消费一次，不跳过。
  const state = { volumeOpen: true, reading: true, fullscreen: true };
  const press = () => {
    const action = resolvePlayerVolumeEscape({
      key: "Escape",
      liveWorkspace: true,
      volumeOpen: state.volumeOpen,
    });
    if (action === "close-volume") {
      state.volumeOpen = false;
      return "close-volume";
    }
    if (action === "pass") {
      if (state.reading) {
        state.reading = false;
        return "exit-reading";
      }
      if (state.fullscreen) {
        state.fullscreen = false;
        return "exit-fullscreen";
      }
    }
    return "none";
  };
  assert.deepEqual(
    [press(), press(), press(), press()],
    ["close-volume", "exit-reading", "exit-fullscreen", "none"],
  );
});

test("多路音量层只由焦点或悬停所在的一路消费", () => {
  assert.equal(selectOpenVolumeLayerOwner([], () => true, () => true), null);
  assert.equal(
    selectOpenVolumeLayerOwner(["A", "B"], (layer) => layer === "B", (layer) => layer === "A"),
    "B",
  );
  assert.equal(
    selectOpenVolumeLayerOwner(["A", "B"], () => false, (layer) => layer === "B"),
    "B",
  );
  assert.equal(selectOpenVolumeLayerOwner(["A", "B"], () => false, () => false), "A");
  assert.equal(selectOpenVolumeLayerOwner(["A"], () => false, () => false), "A");
});

test("矮播放器切换紧凑音量浮层，最小格内仍完整落在控件上方", () => {
  assert.equal(COMPACT_VOLUME_MAX_HEIGHT, 158);
  for (const height of [1, 122, 124, 145, 151, 158]) {
    assert.equal(resolveVolumePopoverDensity(height), "compact", `height ${height}`);
  }
  for (const height of [0, -1, 159, 160, 162, 660, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.equal(resolveVolumePopoverDensity(height), "regular", `height ${height}`);
  }
  // 紧凑档总高（上下内边距 5 + 数值 13 + 间距 3 + 滑块 52）= 78px；
  // 124px 最小格扣掉 36px 控件与 2px 间隙仍有 86px，浮层顶边留 8px。
  const compactPopoverHeight = 5 * 2 + 13 + 3 + 52;
  assert.ok(compactPopoverHeight <= 124 - 36 - 2 - 8);
  assert.match(
    css,
    /\.player-shell\[data-volume-density="compact"\] \.player-volume-popover\s*\{[^}]*height:\s*auto;[^}]*padding:\s*5px 6px/,
  );
  assert.match(
    css,
    /\.player-shell\[data-volume-density="compact"\] \.player-volume-popover__value\s*\{[^}]*line-height:\s*13px/,
  );
  assert.match(
    css,
    /\.player-shell\[data-volume-density="compact"\] \.player-volume-popover \.hv-volume\s*\{[^}]*height:\s*52px;[^}]*margin-top:\s*3px/,
  );
});

test("直播设置浮层以受控固定定位进入可见视口，窄列保持宽度不裁剪", () => {
  assert.equal(PLAYER_SETTINGS_PREFERRED_WIDTH, 298);
  assert.equal(PLAYER_SETTINGS_EDGE_INSET, 18);
  assert.equal(PLAYER_FLOATING_MARGIN, 8);
  assert.equal(PLAYER_SETTINGS_COMFORT_HEIGHT, 420);

  // 270px 竖列：沿用 calc(100% - 36px)=234px 宽，在控件上方展开，不再被 151px 播放器裁成 105px。
  const tall = placePlayerSettingsPanel({
    shell: { left: 100, top: 48, width: 270, height: 600 },
    viewport: { width: 1180, height: 800 },
  });
  assert.deepEqual(tall, {
    side: "above",
    left: 118,
    width: 234,
    bottom: 190,
    maxHeight: 602,
  });

  // 宽格限制 298px；右侧内缩 18px 对齐控件。
  const wide = placePlayerSettingsPanel({
    shell: { left: 20, top: 100, width: 600, height: 400 },
    viewport: { width: 1280, height: 720 },
  });
  assert.deepEqual(wide, {
    side: "above",
    left: 304,
    width: 298,
    bottom: 258,
    maxHeight: 454,
  });

  // 上方空间不足的横向矮格改到下方展开，可视高度从原来的 105px 提升到 405px。
  const shortTop = placePlayerSettingsPanel({
    shell: { left: 40, top: 150, width: 500, height: 151 },
    viewport: { width: 1280, height: 720 },
  });
  assert.deepEqual(shortTop, {
    side: "below",
    left: 224,
    width: 298,
    top: 307,
    maxHeight: 405,
  });
  assert.ok(shortTop.maxHeight > 151 - 46);

  // 靠视口底部的矮格向上展开，占满上方可用高度并保留 8px 边距。
  const shortBottom = placePlayerSettingsPanel({
    shell: { left: 40, top: 540, width: 500, height: 151 },
    viewport: { width: 1280, height: 720 },
  });
  assert.equal(shortBottom.side, "above");
  assert.equal(shortBottom.bottom, 67);
  assert.equal(shortBottom.maxHeight, 645);
  assert.equal(720 - shortBottom.bottom - shortBottom.maxHeight, PLAYER_FLOATING_MARGIN);

  // 顶栏占用：顶部至少从应用顶栏下方 margin 开始（顶栏隐藏时退回纯视口边距）。
  const topped = placePlayerSettingsPanel({
    shell: { left: 100, top: 48, width: 270, height: 600 },
    viewport: { width: 1180, height: 800 },
    topInset: 48,
  });
  assert.ok(topped);
  assert.equal(topped.bottom, 190);
  assert.equal(topped.maxHeight, 602 - 48);
  assert.equal(800 - topped.bottom - topped.maxHeight, 48 + PLAYER_FLOATING_MARGIN);

  // 右边缘超出视口时水平夹回，面板始终完整可见且不小于最小格预算。
  const clamped = placePlayerSettingsPanel({
    shell: { left: 1080, top: 100, width: 270, height: 600 },
    viewport: { width: 1180, height: 800 },
  });
  assert.equal(clamped.left, 1180 - PLAYER_FLOATING_MARGIN - 234);
  assert.ok(clamped.left + clamped.width <= 1180 - PLAYER_FLOATING_MARGIN);

  // 尺寸/视口非法或窄到放不下面板时不产出 NaN/负数定位。
  assert.equal(
    placePlayerSettingsPanel({
      shell: { left: 0, top: 0, width: 0, height: 600 },
      viewport: { width: 1180, height: 800 },
    }),
    null,
  );
  assert.equal(
    placePlayerSettingsPanel({
      shell: { left: 0, top: 0, width: 270, height: 600 },
      viewport: { width: 0, height: 800 },
    }),
    null,
  );
  assert.equal(
    placePlayerSettingsPanel({
      shell: { left: Number.NaN, top: 0, width: 270, height: 600 },
      viewport: { width: 1180, height: 800 },
    }),
    null,
  );
  assert.equal(
    placePlayerSettingsPanel({
      shell: { left: 0, top: 0, width: 30, height: 600 },
      viewport: { width: 1180, height: 800 },
    }),
    null,
  );
});

test("Player 只对直播工作区接线音量 Esc、设置 portal 与卸载清理", () => {
  assert.match(player, /const liveWorkspace = inWorkspace && !vod;/);
  assert.match(
    player,
    /if \(!liveWorkspace\) return;\s*const onKeyDown = \(event: KeyboardEvent\) => \{/,
  );
  assert.match(
    player,
    /window\.addEventListener\("keydown", onKeyDown, true\);\s*return \(\) => window\.removeEventListener\("keydown", onKeyDown, true\);/,
  );
  assert.match(player, /resolvePlayerVolumeEscape\(/);
  assert.match(player, /layerHandlesKey\(event\)/);
  assert.match(player, /selectOpenVolumeLayerOwner\(/);
  assert.match(player, /isEditableEventTarget\(event\.target\)/);
  assert.match(player, /event\.isComposing \|\| event\.keyCode === 229/);
  assert.match(player, /createPortal\(/);
  assert.match(player, /settingsLayerRef\.current\?\.contains\(target\)/);
  assert.match(player, /settingsButtonRef\.current\?\.contains\(target\)/);
  assert.match(player, /settingsEscapeCloseRef\.current = true/);
  assert.match(player, /if \(!active \|\| active === document\.body\) settingsButtonRef\.current\?\.focus/);
  assert.match(player, /dm-settings-anchor dm-settings-anchor--floating/);
  assert.match(player, /closest<HTMLElement>\("\[data-app-shell\]"\)/);
  assert.match(player, /data-player-volume=""/);
  assert.match(player, /data-volume-open=\{volOpen \? "true" : undefined\}/);
  assert.match(player, /resolveVolumePopoverDensity\(ch\)/);
  assert.match(player, /shell\.dataset\.volumeDensity = resolveVolumePopoverDensity\(ch\)/);
  assert.match(player, /volumeSuppressFocusRef\.current = true/);
  assert.match(player, /topInset/);
  assert.match(player, /columnChat\?\.messages && box && frameConfirmed && !qualityOpen && !prefsOpen && !volOpen/);
  assert.match(player, /columnChat\?: \{[\s\S]{0,120}onAspect\?: \(ratio: number\) => void;/);
  assert.match(player, /const onAspect = columnChat\?\.onAspect;/);
  assert.match(player, /if \(!aspect \|\| !onAspect\) return;/);
  assert.match(
    player,
    /if \(!aspect \|\| !onAspect\) return;\s*const timer = window\.setTimeout\(\(\) => onAspect\(aspect\), 300\);/,
  );
  assert.match(
    css,
    /\.dm-settings-anchor--floating\s*\{[^}]*position:\s*fixed;[^}]*z-index:\s*60/,
  );
  assert.match(
    css,
    /\.dm-settings-anchor--floating \[role="tablist"\]:has\(> \[role="tab"\]:nth-of-type\(3\):last-of-type\) \[role="tab"\]\s*\{[^}]*padding-inline:\s*3px;[^}]*white-space:\s*nowrap/,
  );
});
