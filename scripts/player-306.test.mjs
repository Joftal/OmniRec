// 306 C1 回归：Player 底栏画质、线路/详情菜单、首帧确认与解码失败反馈，以及窄格布局契约。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  buildLineRows,
  buildQualityMenuRows,
  clearMediaRecoveryCycle,
  createMediaRecoveryState,
  createNativeDecodeAttemptState,
  hasPresentableFirstFrame,
  hlsNetworkErrorAction,
  isHlsDecodeEvidence,
  nativeMediaErrorAction,
  nativeRetryResumeSec,
  observeMediaRecoveryFailure,
  playbackInfoRows,
  prepareNativeDecodeAttempt,
  qualityRelationPresentation,
  scheduleNativeDecodeRetry,
  shouldShowLowerQuality,
} from "../src/features/watch/playerPlayback.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const player = read("../src/features/watch/Player.tsx");
const css = read("../src/features/watch/player-controls.css");
const dropdown = read("../src/components/arc/dropdown-menu/dropdown-menu.tsx");
const lab = read("../src/features/design/PlayerLab.tsx");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));

test("306 quality menu builds only user-selected checks, one auto row, and no duplicate highest", () => {
  const options = [
    { value: 0, label: "自动" },
    { value: 10000, label: "1080P 高码率（高帧率）", hint: "H.264" },
    { value: 40000, label: "最高可用" },
    { value: 40000, label: "重复最高可用" },
    { value: 250, label: "720P 超清", disabled: true },
  ];
  const rows = buildQualityMenuRows(options, 10000, "自动");
  assert.deepEqual(
    rows.map((row) => [row.value, row.label, row.selected, row.auto]),
    [
      [10000, "1080P 高码率（高帧率）", true, false],
      [40000, "最高可用", false, false],
      [250, "720P 超清", false, false],
      [0, "自动", false, true],
    ],
  );
  assert.equal(rows.filter((row) => row.auto).length, 1);
  assert.equal(rows.filter((row) => row.value === 40000).length, 1);

  const autoRows = buildQualityMenuRows(options, 0, "自动");
  assert.deepEqual(
    autoRows.filter((row) => row.selected).map((row) => row.value),
    [0],
  );
  const highestRows = buildQualityMenuRows(options, 40000, "自动");
  assert.deepEqual(
    highestRows.filter((row) => row.selected).map((row) => row.value),
    [40000],
  );
  const plainRows = buildQualityMenuRows([{ value: 10000, label: "1080P" }], 10000, "自动");
  assert.deepEqual(
    plainRows.map((row) => row.value),
    [10000, 0],
    "Player must not synthesize a highest-available option itself",
  );
});

test("306 line menu preserves disabled rows, dedupes values, and checks only the selection", () => {
  const rows = buildLineRows(
    [
      { value: null, label: "自动" },
      { value: "line-a", label: "线路 1" },
      { value: "line-a", label: "重复线路" },
      { value: "line-b", label: "线路 2", hint: "不可用", disabled: true },
    ],
    "line-b",
  );
  assert.deepEqual(
    rows.map((row) => [row.value, row.label, row.selected, row.disabled]),
    [
      [null, "自动", false, undefined],
      ["line-a", "线路 1", false, undefined],
      ["line-b", "线路 2", true, true],
    ],
  );
});

test("306 first-frame confirmation requires a presentable frame and dimensions, not metadata", () => {
  assert.equal(hasPresentableFirstFrame(null), false);
  assert.equal(hasPresentableFirstFrame(undefined), false);
  assert.equal(hasPresentableFirstFrame({ readyState: 1, videoWidth: 1920, videoHeight: 1080 }), false);
  assert.equal(hasPresentableFirstFrame({ readyState: 2, videoWidth: 0, videoHeight: 1080 }), false);
  assert.equal(hasPresentableFirstFrame({ readyState: 2, videoWidth: 1920, videoHeight: 0 }), false);
  assert.equal(hasPresentableFirstFrame({ readyState: 2, videoWidth: 1920, videoHeight: 1080 }), true);
  assert.equal(hasPresentableFirstFrame({ readyState: 4, videoWidth: 1280, videoHeight: 720 }), true);
});

test("306 a published source label cannot confirm playback before the current frame", () => {
  assert.match(player, /const displayedActual = frameConfirmed && actualFullName \? actualFullName : "";/);
  assert.match(player, /displayedActual \|\| t\("watch\.playback\.checking"\)/);
  assert.match(player, /const qualityTriggerLabel = displayedActual\s*\? actualShortName\s*: t\("watch\.playback\.quality"\)/);
  assert.match(player, /qualityRelationPresentation\(\{\s*confirmed: Boolean\(displayedActual\)/);
});

test("306 lower arrow only appears after confirmation for non-auto selections", () => {
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 25000, relation: "lower" }), true);
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 40000, relation: "lower" }), true);
  assert.equal(shouldShowLowerQuality({ confirmed: false, selectedValue: 25000, relation: "lower" }), false);
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 0, relation: "lower" }), false);
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 25000, relation: "same" }), false);
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 25000, relation: "higher" }), false);
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 25000, relation: "unknown" }), false);
  assert.equal(shouldShowLowerQuality({ confirmed: true, selectedValue: 25000, relation: null }), false);

  const lower = qualityRelationPresentation({
    confirmed: true,
    selectedValue: 25000,
    relation: "lower",
    reasonText: "此设备无法播放所选 2K 视频。",
    differentText: "不同",
    higherText: "高于",
  });
  assert.deepEqual(lower, { kind: "lower", text: "此设备无法播放所选 2K 视频。" });
  assert.deepEqual(
    qualityRelationPresentation({
      confirmed: true,
      selectedValue: 25000,
      relation: "lower",
      differentText: "不同",
      higherText: "高于",
    }),
    { kind: "lower", text: "不同" },
  );
  assert.deepEqual(
    qualityRelationPresentation({
      confirmed: true,
      selectedValue: 0,
      relation: "lower",
      differentText: "不同",
      higherText: "高于",
    }),
    null,
  );
  assert.deepEqual(
    qualityRelationPresentation({
      confirmed: true,
      selectedValue: 25000,
      relation: "higher",
      differentText: "不同",
      higherText: "高于",
    }),
    { kind: "note", text: "高于" },
  );
  assert.deepEqual(
    qualityRelationPresentation({
      confirmed: true,
      selectedValue: 25000,
      relation: "unknown",
      differentText: "不同",
      higherText: "高于",
    }),
    { kind: "note", text: "不同" },
  );
});

test("306 playback info rows omit unavailable fields and keep nominal bitrate separate", () => {
  assert.deepEqual(
    playbackInfoRows({
      confirmed: false,
      width: 1920,
      height: 1080,
      kbps: 4500,
      codec: "H.264",
      format: "FLV",
      droppedText: "1/s · 1%",
    }),
    [],
  );
  assert.deepEqual(
    playbackInfoRows({
      confirmed: true,
      width: 1920,
      height: 1080,
      kbps: 4500,
      codec: " H.264 ",
      format: "FLV",
      droppedText: "1/s · 1%",
    }),
    [
      { key: "resolution", value: "1920 × 1080" },
      { key: "codec", value: "H.264" },
      { key: "format", value: "FLV" },
      { key: "bitrate", value: "4500 kbps" },
      { key: "dropped", value: "1/s · 1%" },
    ],
  );
  assert.deepEqual(
    playbackInfoRows({ confirmed: true, width: 0, height: 0, kbps: 0, codec: "  ", format: null, droppedText: null }),
    [],
  );
});

test("306 decode failure classification requires explicit evidence and separate budgets", () => {
  assert.equal(nativeMediaErrorAction(3, 0), "retry");
  assert.equal(nativeMediaErrorAction(3, 2), "retry");
  assert.equal(nativeMediaErrorAction(3, 3), "decode-failed");
  assert.equal(nativeMediaErrorAction(2, 3), "fatal");
  assert.equal(nativeMediaErrorAction(4, 3), "fatal");
  assert.equal(nativeMediaErrorAction(null, 0), "fatal");
  assert.equal(nativeRetryResumeSec(true, 42.5), 42.5);
  assert.equal(nativeRetryResumeSec(true, 0), null);
  assert.equal(nativeRetryResumeSec(false, 42.5), null);
  assert.equal(nativeRetryResumeSec(true, Number.NaN), null);

  const nonDecodeDetails = [
    "bufferAppendError",
    "bufferAppendingError",
    "bufferAddCodecError",
    "fragParsingError",
    "bufferFullError",
    "bufferStalledError",
    "bufferSeekOverHole",
    "bufferNudgeOnStall",
    "levelEmptyError",
    "quotaExceededError",
    "unknown",
  ];
  for (const details of nonDecodeDetails) {
    assert.equal(isHlsDecodeEvidence({ details }), false, `details alone is not evidence: ${details}`);
  }
  assert.equal(isHlsDecodeEvidence({ details: "bufferAppendError", videoDecodeError: true }), true);
  assert.equal(isHlsDecodeEvidence({ details: "fragParsingError", codecUnsupported: true }), true);
  assert.equal(isHlsDecodeEvidence({ details: "manifestIncompatibleCodecsError" }), true);
  assert.equal(isHlsDecodeEvidence({ details: "bufferIncompatibleCodecsError" }), true);
  assert.equal(hlsNetworkErrorAction(0), "retry");
  assert.equal(hlsNetworkErrorAction(2), "retry");
  assert.equal(hlsNetworkErrorAction(3), "fatal");
});

test("306 media recovery merges only paired HLS/video failures and keeps independent failures bounded", () => {
  // 同一失败的 HLS fatal 与 video.error 只扣一次恢复次数，但合并解码证据。
  let step = observeMediaRecoveryFailure(createMediaRecoveryState(), {
    source: "hls",
    details: "fragParsingError",
  });
  assert.equal(step.action, "retry");
  assert.deepEqual(step.state, {
    recoveries: 1,
    decodeEvidence: false,
    cycle: { hls: true, video: false },
  });
  const pair = observeMediaRecoveryFailure(step.state, {
    source: "video",
    videoDecodeError: true,
  });
  assert.equal(pair.action, "paired");
  assert.equal(pair.state.recoveries, 1);
  assert.equal(pair.state.decodeEvidence, true);
  assert.deepEqual(pair.state.cycle, { hls: true, video: true });

  // 反向顺序配对同样只计一次。
  let videoFirst = observeMediaRecoveryFailure(createMediaRecoveryState(), {
    source: "video",
    videoDecodeError: true,
  });
  assert.equal(videoFirst.action, "retry");
  const pairedHls = observeMediaRecoveryFailure(videoFirst.state, {
    source: "hls",
    details: "bufferAppendError",
  });
  assert.equal(pairedHls.action, "paired");
  assert.equal(pairedHls.state.recoveries, 1);

  // 同来源的新失败即使还在配对周期内也必须继续恢复，不能被吞掉。
  let sameVideo = observeMediaRecoveryFailure(createMediaRecoveryState(), {
    source: "video",
    videoDecodeError: true,
  });
  const sameVideoAgain = observeMediaRecoveryFailure(sameVideo.state, {
    source: "video",
    videoDecodeError: true,
  });
  assert.equal(sameVideoAgain.action, "retry");
  assert.equal(sameVideoAgain.state.recoveries, 2);

  // 配对窗口过期/attach 后清周期不丢恢复计数，后续独立失败继续恢复。
  const expired = clearMediaRecoveryCycle(sameVideoAgain.state);
  assert.equal(expired.cycle, null);
  assert.equal(expired.recoveries, 2);
  const afterExpiry = observeMediaRecoveryFailure(expired, {
    source: "hls",
    details: "bufferStalledError",
  });
  assert.equal(afterExpiry.action, "retry");
  assert.equal(afterExpiry.state.recoveries, 3);
  const pairedThird = observeMediaRecoveryFailure(afterExpiry.state, {
    source: "video",
    videoDecodeError: true,
  });
  assert.equal(pairedThird.action, "paired");
  assert.equal(pairedThird.state.recoveries, 3);
  // 恢复次数耗尽：已有解码证据才报 decode-failed。
  const exhaustedEvidence = observeMediaRecoveryFailure(pairedThird.state, {
    source: "video",
    videoDecodeError: true,
  });
  assert.equal(exhaustedEvidence.action, "decode-failed");

  // 普通追加/解析/缓冲 details 耗尽只能 fatal，不能报 decode-failed。
  let plain = createMediaRecoveryState();
  for (let attempt = 1; attempt <= 3; attempt += 1) {
    const retry = observeMediaRecoveryFailure(plain, {
      source: "hls",
      details: "bufferAppendError",
    });
    assert.equal(retry.action, "retry");
    assert.equal(retry.state.recoveries, attempt);
    plain = clearMediaRecoveryCycle(retry.state);
  }
  const plainExhausted = observeMediaRecoveryFailure(plain, {
    source: "hls",
    details: "bufferAppendError",
  });
  assert.equal(plainExhausted.action, "fatal");

  // bufferIncompatibleCodecsError 是解码证据，耗尽后 decode-failed；manifest 直接确认失败。
  let incompatible = createMediaRecoveryState();
  for (let attempt = 1; attempt <= 3; attempt += 1) {
    const retry = observeMediaRecoveryFailure(incompatible, {
      source: "hls",
      details: "bufferIncompatibleCodecsError",
    });
    assert.equal(retry.action, "retry");
    incompatible = clearMediaRecoveryCycle(retry.state);
  }
  assert.equal(
    observeMediaRecoveryFailure(incompatible, {
      source: "hls",
      details: "bufferIncompatibleCodecsError",
    }).action,
    "decode-failed",
  );
  const manifest = observeMediaRecoveryFailure(createMediaRecoveryState(), {
    source: "hls",
    details: "manifestIncompatibleCodecsError",
  });
  assert.equal(manifest.action, "decode-failed");
  assert.equal(manifest.state.recoveries, 0);

  // 正常恢复后重置状态，不把旧计数带入下一轮。
  const reset = createMediaRecoveryState();
  assert.deepEqual(reset, { recoveries: 0, decodeEvidence: false, cycle: null });
  const freshRetry = observeMediaRecoveryFailure(reset, {
    source: "video",
    videoDecodeError: true,
  });
  assert.equal(freshRetry.action, "retry");
  assert.equal(freshRetry.state.recoveries, 1);
});

test("306 native decode retry budget resets across sources but survives its own remount", () => {
  let state = createNativeDecodeAttemptState();
  state = prepareNativeDecodeAttempt(state, "https://source-a", 0);
  assert.equal(state.attempts, 0);

  state = scheduleNativeDecodeRetry("https://source-a", 0, 0);
  assert.deepEqual(state, {
    url: "https://source-a",
    attempts: 1,
    retryReloadKey: 1,
  });
  const preserved = prepareNativeDecodeAttempt(state, "https://source-a", 1);
  assert.equal(preserved.attempts, 1);
  // StrictMode 二次 effect 也不会吃掉重试次数。
  assert.equal(prepareNativeDecodeAttempt(preserved, "https://source-a", 1).attempts, 1);

  const second = scheduleNativeDecodeRetry("https://source-a", 1, 1);
  assert.equal(second.attempts, 2);
  assert.equal(second.retryReloadKey, 2);
  assert.equal(prepareNativeDecodeAttempt(second, "https://source-a", 2).attempts, 2);

  // A → B → A：即使 B 从未出错，回到 A 也不继承旧计数。
  const sourceB = prepareNativeDecodeAttempt(second, "https://source-b", 2);
  assert.equal(sourceB.attempts, 0);
  const backToA = prepareNativeDecodeAttempt(sourceB, "https://source-a", 2);
  assert.equal(backToA.attempts, 0);
  assert.equal(backToA.retryReloadKey, null);

  // 同一 URL 的普通手动/看门狗重建（非解码重试目标 reloadKey）也重置。
  const manualRebuild = prepareNativeDecodeAttempt(second, "https://source-a", 3);
  assert.equal(manualRebuild.attempts, 0);
  assert.equal(manualRebuild.retryReloadKey, null);
});

test("306 Player contract removes overlays and wires quality/lines/feedback props", () => {
  assert.match(player, /onPlaybackFeedback\?: \(decoded: boolean, reason\?: string\) => void;/);
  assert.match(player, /actualShort\?: string;/);
  assert.match(player, /target\?: string;/);
  assert.match(player, /relation\?: string \| null;/);
  assert.match(player, /reasonText\?: string;/);
  assert.match(player, /codec\?: string;/);
  assert.match(player, /format\?: string;/);
  assert.match(player, /options: \{ value: string \| null; label: string; hint\?: string; disabled\?: boolean \}\[\];/);
  assert.match(player, /actual\?: string;/);
  assert.match(player, /fallbackText\?: string;/);

  assert.doesNotMatch(player, /statsCorner/);
  assert.doesNotMatch(player, /showStats/);
  assert.doesNotMatch(player, /mediaSpec/);
  assert.doesNotMatch(player, /mediaSpecLabel/);
  assert.doesNotMatch(player, /autoQuality/);
  assert.doesNotMatch(player, /statsSpecLabel/);
  assert.doesNotMatch(player, /pointer-events-none absolute z-10 max-w-\[calc\(100%-1\.25rem\)\]/);

  assert.match(player, /buildQualityMenuRows\(quality\.options, quality\.value, t\("watch\.qn\.auto"\)\)/);
  assert.match(player, /buildLineRows\(lines\.options, lines\.value\)/);
  assert.match(player, /const menuQuality = quality && !vod \? quality : null;/);
  assert.match(player, /quality && !vod/);
  assert.match(player, /icon=\{\s*lowerQuality \?/);
  assert.match(player, /player-controls__quality-arrow/);
  assert.match(player, /active=\{lowerQuality\}/);
  assert.match(player, /shouldShowLowerQuality\(/);
  assert.match(player, /icon: row\.selected \? <Check/);
  assert.match(player, /disabled: row\.disabled/);
  assert.match(player, /watch\.playback\.lowerAria/);
  assert.match(player, /watch\.playback\.qualityAria/);
  assert.match(player, /watch\.playback\.qualityPending/);
  assert.match(player, /watch\.playback\.quality"/);
});

test("306 Player menu footer separates selected/preferred/actual and keeps details on demand", () => {
  assert.match(player, /footer=\{qualityFooter\}/);
  assert.match(player, /aria-expanded=\{detailsOpen\}/);
  assert.match(player, /onClick=\{\(\) => setDetailsOpen\(\(value\) => !value\)\}/);
  assert.match(player, /playbackInfoRows\(\{/);
  assert.match(player, /watch\.playback\.nowPlaying/);
  assert.match(player, /watch\.playback\.checking/);
  assert.match(player, /watch\.playback\.lower/);
  assert.match(player, /watch\.playback\.different/);
  assert.match(player, /watch\.playback\.higher/);
  assert.match(player, /watch\.playback\.resolution/);
  assert.match(player, /watch\.playback\.info/);
  assert.match(player, /watch\.playback\.linePreferred/);
  assert.match(player, /watch\.playback\.lineActual/);
  assert.match(player, /lines\?\.actual/);
  assert.match(player, /lines\?\.fallbackText/);

  const footerStart = player.indexOf("const qualityFooter");
  const footerEnd = player.indexOf("// 切换画质/线路子视图", footerStart);
  assert.ok(footerStart > 0 && footerEnd > footerStart);
  const footerBlock = player.slice(footerStart, footerEnd);
  assert.doesNotMatch(footerBlock, /onMenuOpen|onReload|onChange\(/);
  assert.equal((player.match(/onMenuOpen\?\.\(\)/g) ?? []).length, 1);
});

test("306 Player reports first-frame/decoding facts for the current source only", () => {
  assert.match(player, /const sourceKey = url \+ "\\u0000" \+ reloadKey;/);
  assert.match(player, /const frameConfirmed = confirmedSourceToken === sourceToken;/);
  assert.match(player, /hasPresentableFirstFrame\(video\)/);
  assert.match(player, /const events = \["loadeddata", "canplay", "playing", "resize"\] as const;/);
  assert.match(player, /confirmPresentedFrame\(video, sourceToken\)/);
  assert.match(player, /notifyPlaybackFeedback\(true, token\)/);
  assert.match(player, /notifyPlaybackFeedback\(false, sourceToken\)/);
  assert.match(player, /if \(sourceRef\.current\.token !== token\) return;/);
  assert.match(player, /if \(confirmed \|\| sourceRef\.current\.token !== sourceToken\) return;/);
  assert.match(player, /playbackFeedbackRef\.current\?\.\(decoded, reason\)/);
  assert.doesNotMatch(player, /setConfirmedSourceToken\(null\)/);

  const feedbackStart = player.indexOf("const notifyPlaybackFeedback");
  const feedbackEnd = player.indexOf("const [playing, setPlaying]", feedbackStart);
  const feedbackBlock = player.slice(feedbackStart, feedbackEnd);
  assert.match(feedbackBlock, /decodedSent/);
  assert.match(feedbackBlock, /failureSent/);
  assert.match(feedbackBlock, /if \(feedback\.failureSent\) return;/);

  const decodeFailureStart = player.indexOf("const reportDecodeFailure");
  const decodeFailureEnd = player.indexOf("};", decodeFailureStart) + 2;
  const decodeFailureBlock = player.slice(decodeFailureStart, decodeFailureEnd);
  assert.ok(decodeFailureBlock.indexOf("notifyPlaybackFeedback(false, sourceToken)") > -1);
  assert.ok(
    decodeFailureBlock.indexOf("notifyPlaybackFeedback(false, sourceToken)") <
      decodeFailureBlock.indexOf("reportFatal(detail)"),
  );

  const hlsFatalStart = player.indexOf("const reportFatal = (detail: string) => {");
  const hlsFatalEnd = player.indexOf("};", hlsFatalStart) + 2;
  const hlsFatalBlock = player.slice(hlsFatalStart, hlsFatalEnd);
  assert.match(hlsFatalBlock, /hlsLightFallbackReason\(/);
  assert.match(
    hlsFatalBlock,
    /if \(lightReason\) \{\s*notifyPlaybackFeedback\(false, sourceToken, lightReason\);\s*return;\s*\}/,
  );
  assert.match(player, /observeMediaRecoveryFailure\(recoveryState, \{/);
  assert.match(player, /nativeMediaErrorAction\(code, attemptsUsed\)/);

  // 保留既有首帧尺寸同步与翻页定位断言依赖的事件顺序。
  assert.match(player, /const events = \["loadedmetadata", "loadeddata", "playing", "resize"\] as const;/);
  assert.match(player, /const syncVideoDimensions = useCallback\(\(\) => \{/);
  assert.match(player, /if \(current\.width === width && current\.height === height\) return;/);
  assert.match(player, /for \(const name of events\) video\.addEventListener\(name, onEvent\);/);
  assert.match(player, /\}, \[url, reloadKey, syncVideoDimensions\]\);/);
  assert.match(player, /\}, \[startAtSec, seekRevision, vod, url\]\);/);
});

test("306 Player picks native HLS only for live codec evidence and never restarts on menu/language refresh", () => {
  assert.match(
    player,
    /import \{ preferNativeHls, videoCodecSupported \} from "\.\.\/\.\.\/lib\/codecSupport";/,
  );
  assert.match(player, /const preferNativeLiveRef = useRef\(false\);/);
  assert.match(
    player,
    /preferNativeLiveRef\.current = !vod && preferNativeHls\(quality\?\.codec\);/,
  );
  const effectStart = player.indexOf("// 每个播放器实例独立持有自己的 hls 实例");
  const effectEnd = player.indexOf("// 同窗复用", effectStart);
  assert.ok(effectStart > 0 && effectEnd > effectStart);
  const mediaEffect = player.slice(effectStart, effectEnd);
  assert.match(mediaEffect, /const preferNativeLive = preferNativeLiveRef\.current;/);
  assert.match(mediaEffect, /const engine = chooseLivePlaybackEngine\(\{/);
  assert.match(mediaEffect, /if \(engine === "hls"\) \{/);
  assert.match(
    mediaEffect,
    /\}, \[url, reloadKey, vod, sourceToken, livePlaybackMode, notifyPlaybackFeedback, clearPausedFrame\]\);/,
  );
  // 编码/翻译/菜单刷新只会更新 ref，不进入媒体 effect 体或依赖数组，不会重启播放。
  assert.doesNotMatch(mediaEffect, /preferNativeHls\(/);
  assert.doesNotMatch(mediaEffect, /quality/);
});

test("306 Player handles keyboard Esc, focus restore, wrap labels, and fullscreen portal", () => {
  assert.match(player, /onEscapeKeyDown=\{\(event\) => \{/);
  assert.match(player, /if \(!lineMode\) return;\s*event\.preventDefault\(\);\s*setLineMode\(false\);/);
  assert.match(player, /contentRef=\{qualityMenuRef\}/);
  assert.match(player, /previousLineModeRef/);
  assert.match(
    player,
    /target\.focus\(\{ preventScroll: true \}\);\s*target\.scrollIntoView\(\{ block: "nearest", inline: "nearest" \}\);/,
  );
  assert.match(player, /wrapItems/);
  assert.match(player, /portalContainer=\{portalContainer\}/);
  assert.match(player, /className="player-controls__quality"/);

  assert.match(dropdown, /onEscapeKeyDown\?: \(event: KeyboardEvent\) => void;/);
  assert.match(dropdown, /contentRef\?: RefObject<HTMLDivElement \| null>;/);
  assert.match(dropdown, /iconClassName\?: string;/);
  assert.match(dropdown, /wrapItems\?: boolean;/);
  assert.match(dropdown, /onEscapeKeyDown=\{onEscapeKeyDown\}/);
  assert.match(dropdown, /ref=\{contentRef\}/);
  assert.match(dropdown, /iconClassName/);
  assert.match(dropdown, /onContentKeyDown/);
  assert.match(dropdown, /footerFocusables/);
  assert.match(dropdown, /onKeyDown=\{onContentKeyDown\}/);
  assert.match(
    dropdown,
    /next\.focus\(\{ preventScroll: true \}\);\s*next\.scrollIntoView\(\{ block: "nearest", inline: "nearest" \}\);/,
  );
});

test("306 DropdownMenu morphLabel false swaps visible trigger text without AnimatePresence exit", () => {
  const start = dropdown.indexOf("function TriggerLabel");
  const end = dropdown.indexOf("export function DropdownMenu", start);
  assert.ok(start > 0 && end > start);
  const triggerLabel = dropdown.slice(start, end);
  assert.match(triggerLabel, /\{morph \? \(/);
  assert.match(triggerLabel, /<AnimatePresence mode="popLayout" initial=\{false\}>/);
  assert.match(
    triggerLabel,
    /\) : \(\s*<span key=\{text\} className=\{styles\.labelText\}>\{text\}<\/span>\s*\)\}/,
  );
  const snapBranch = triggerLabel.slice(triggerLabel.indexOf(") : ("));
  assert.doesNotMatch(snapBranch, /AnimatePresence/);
  assert.match(snapBranch, /className=\{styles\.labelText\}>\{text\}<\/span>/);
  // Player 底栏画质触发器直接切换实际短名/画质，不保留旧 label 退出节点。
  assert.match(player, /morphLabel=\{false\}/);
});

test("306 MSE video decode errors recover, dedupe paired failures, and keep network budget separate", () => {
  assert.match(player, /import \{ preferNativeHls, videoCodecSupported \} from "\.\.\/\.\.\/lib\/codecSupport";/);
  assert.match(player, /const codecUnsupportedRef = useRef\(false\);/);
  assert.match(
    player,
    /codecUnsupportedRef\.current =\s*Boolean\(quality\?\.codec\) && !videoCodecSupported\(quality\?\.codec\);/,
  );

  const mediaStart = player.indexOf("let recoveryState = createMediaRecoveryState();");
  const mediaEnd = player.indexOf("// 卡死看门狗", mediaStart);
  assert.ok(mediaStart > 0 && mediaEnd > mediaStart);
  const mediaBlock = player.slice(mediaStart, mediaEnd);
  assert.match(mediaBlock, /let recoveryCycleTimer: number \| undefined;/);
  assert.match(mediaBlock, /let networkRecoveries = 0;/);
  assert.match(mediaBlock, /const clearRecoveryCycleTimer = \(\) => \{/);
  assert.match(mediaBlock, /observeMediaRecoveryFailure\(recoveryState, \{/);
  assert.match(mediaBlock, /if \(step\.action === "paired"\) return;/);
  assert.match(mediaBlock, /if \(step\.action === "decode-failed"\)/);
  assert.match(mediaBlock, /if \(step\.action === "fatal"\)/);
  assert.match(mediaBlock, /recoveryCycleTimer = window\.setTimeout\(/);
  assert.match(mediaBlock, /recoveryState = clearMediaRecoveryCycle\(recoveryState\)/);
  assert.match(mediaBlock, /hls\.on\(Hls\.Events\.MEDIA_ATTACHED, closeRecoveryCycle\);/);
  assert.match(mediaBlock, /hls\.on\(Hls\.Events\.FRAG_BUFFERED, onHlsMediaRecovered\);/);
  assert.match(mediaBlock, /recoveryState = createMediaRecoveryState\(\);/);
  assert.doesNotMatch(mediaBlock, /mediaRecoveryGateUntil/);
  assert.doesNotMatch(mediaBlock, /mediaDecodeEvidence/);
  assert.match(mediaBlock, /const onHlsVideoError = \(\) => \{/);
  assert.match(mediaBlock, /video\.error\?\.code !== NATIVE_MEDIA_ERR_DECODE/);
  assert.match(mediaBlock, /handleMediaFailure\(null, true\)/);
  assert.match(mediaBlock, /video\.addEventListener\("error", onHlsVideoError\)/);
  assert.match(mediaBlock, /reportDecodeFailure\(/);
  assert.match(mediaBlock, /reportFatal\(/);

  const mediaHandlerStart = mediaBlock.indexOf("const handleMediaFailure =");
  const mediaHandlerEnd = mediaBlock.indexOf("const onHlsVideoError =", mediaHandlerStart);
  assert.ok(mediaHandlerStart > 0 && mediaHandlerEnd > mediaHandlerStart);
  const mediaHandler = mediaBlock.slice(mediaHandlerStart, mediaHandlerEnd);
  assert.doesNotMatch(mediaHandler, /networkRecoveries/);

  const networkStart = mediaBlock.indexOf("if (hlsNetworkErrorAction(networkRecoveries)");
  assert.ok(networkStart > 0);
  const networkBlock = mediaBlock.slice(networkStart, networkStart + 420);
  assert.match(networkBlock, /networkRecoveries \+= 1;/);
  assert.doesNotMatch(networkBlock, /recoveryState/);

  const cleanupStart = player.indexOf("clearRecoveryCycleTimer();\n        window.clearInterval(wd);");
  assert.ok(cleanupStart > 0);
  assert.match(player, /video\.removeEventListener\("error", onHlsVideoError\);/);

  // 换源/重建清掉上一段掉帧取样基线，避免相似累计帧数混算丢帧率。
  assert.match(
    player,
    /statsRef\.current = EMPTY_STATS;\s*setStats\(EMPTY_STATS\);\s*lastQualityRef\.current = null;\s*statsChangeRef\.current\?\.\(null\);/,
  );
  assert.match(
    player,
    /nativeDecodeAttemptsRef\.current = prepareNativeDecodeAttempt\(\s*nativeDecodeAttemptsRef\.current,\s*url,\s*reloadKey,\s*\);/,
  );

  const nativeStart = player.indexOf("const onNativeError = () => {");
  const nativeEnd = player.indexOf("const onLoaded = () => {", nativeStart);
  const nativeBlock = player.slice(nativeStart, nativeEnd);
  assert.match(
    nativeBlock,
    /const resumeAt = nativeRetryResumeSec\(vod, video\.currentTime\);\s*if \(resumeAt !== null\) resumeAtSecRef\.current = resumeAt;/,
  );
  assert.match(
    nativeBlock,
    /nativeDecodeAttemptsRef\.current = scheduleNativeDecodeRetry\(\s*url,\s*reloadKey,\s*attemptsUsed,\s*\);/,
  );
});

test("306 lower-quality accessible label changes with state, not per-second stats", () => {
  const ariaStart = player.indexOf("const qualityTriggerLabel");
  const ariaEnd = player.indexOf("const relationNotice", ariaStart);
  assert.ok(ariaStart > 0 && ariaEnd > ariaStart);
  const ariaBlock = player.slice(ariaStart, ariaEnd);
  assert.match(ariaBlock, /displayedActual/);
  assert.match(ariaBlock, /lowerQuality/);
  assert.match(ariaBlock, /watch\.playback\.lowerAria/);
  assert.match(ariaBlock, /watch\.playback\.qualityAria/);
  assert.match(ariaBlock, /watch\.playback\.qualityPending/);
  assert.doesNotMatch(ariaBlock, /stats\.|kbps|dropped|dropRate|dropRatio/);
});

test("306 CSS keeps 108/82/66 narrow budgets and styles lower warning/footer", () => {
  assert.match(player, /"player-controls absolute inset-x-0 bottom-0/);
  assert.match(player, /<span className="player-controls__time" data-vod=\{vod \? "" : undefined\}>/);
  assert.doesNotMatch(player, /w-\[108px\]/);

  const baseQuality = css.match(/\.player-controls \.player-controls__quality\s*\{[^}]*\}/);
  assert.ok(baseQuality, "base quality trigger rule must exist");
  assert.match(baseQuality[0], /width:\s*108px/);
  assert.match(baseQuality[0], /margin:\s*0 2px/);

  const block440 = css.match(/@container \(max-width: 440px\) \{([\s\S]*?)\n\}/)?.[1];
  assert.ok(block440, "@container (max-width: 440px) block must exist");
  assert.match(block440, /\.player-controls__area\s*\{[^}]*padding:\s*0 6px/);
  assert.match(block440, /\.player-controls__button\s*\{[^}]*width:\s*26px[^}]*height:\s*26px[^}]*margin:\s*0 1px/);
  assert.match(block440, /\.player-controls__button svg\s*\{[^}]*width:\s*20px[^}]*height:\s*20px/);
  assert.match(block440, /\.player-controls__time:not\(\[data-vod\]\)\s*\{[^}]*display:\s*none/);
  assert.match(block440, /\.player-controls__quality\s*\{[^}]*width:\s*auto[^}]*max-width:\s*82px/);

  const block325 = css.match(/@container \(max-width: 325px\) \{([\s\S]*?)\n\}/)?.[1];
  assert.ok(block325, "@container (max-width: 325px) block must exist");
  assert.match(block325, /\.player-controls__area\s*\{[^}]*padding:\s*0 4px/);
  assert.match(block325, /\.player-controls__button\s*\{[^}]*width:\s*24px[^}]*height:\s*24px[^}]*margin:\s*0;/);
  assert.match(block325, /\.player-controls__button svg\s*\{[^}]*width:\s*18px[^}]*height:\s*18px/);
  assert.match(block325, /\.player-controls__quality\s*\{[^}]*max-width:\s*66px/);

  assert.match(
    css,
    /\.player-controls \.player-controls__quality\[data-active\]\s*\{[^}]*color:\s*var\(--c-player-warning\)/,
  );
  assert.match(css, /\.player-controls__quality-icon\s*\{[^}]*color:\s*currentColor/);
  assert.match(css, /\.player-controls__quality-arrow\s*\{[^}]*flex:\s*none/);
  assert.match(css, /\.player-quality-footer\s*\{/);
  assert.match(css, /\.player-quality-details-toggle\s*\{/);
  assert.match(css, /\.player-quality-details\s*\{/);
  assert.match(css, /overflow-wrap:\s*anywhere/);
});

test("306 PlayerLab uses only the new contract and all Player playback keys exist in both locales", () => {
  assert.doesNotMatch(lab, /statsCorner|showStats|mediaSpec/);
  assert.doesNotMatch(lab, /bilivideo\.com|gotcha/);
  assert.match(lab, /actualShort:/);
  assert.match(lab, /relation: "lower"/);
  assert.match(lab, /reasonText:/);
  assert.match(lab, /codec:/);
  assert.match(lab, /format:/);
  assert.match(lab, /actual:/);
  assert.match(lab, /fallbackText:/);

  const literalKeys = new Set(
    [...player.matchAll(/watch\.playback\.([A-Za-z0-9_]+)/g)].map((match) => match[1]),
  );
  for (const rowKey of ["resolution", "codec", "format", "bitrate", "dropped"]) {
    literalKeys.add(rowKey);
  }
  for (const key of literalKeys) {
    assert.equal(typeof zh.watch.playback[key], "string", `zh missing watch.playback.${key}`);
    assert.equal(typeof en.watch.playback[key], "string", `en missing watch.playback.${key}`);
  }
  for (const key of ["quality", "checking", "nowPlaying", "info", "linePreferred", "lineActual"]) {
    assert.ok(literalKeys.has(key), `Player should reuse watch.playback.${key}`);
  }
});
