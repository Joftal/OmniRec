// 306 C2 回归：WatchPage 直播选流展示、菜单数据、源代次反馈与请求竞态纯逻辑契约。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";

const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
const watchSource = readFileSync(
  new URL("../src/features/watch/WatchPage.tsx", import.meta.url),
  "utf8",
);

function lookup(bundle, key) {
  return key
    .split(".")
    .reduce((value, part) => (value == null ? undefined : value[part]), bundle);
}

function format(template, params) {
  if (!params) return template;
  return template.replace(/\{\{\s*([A-Za-z0-9_]+)\s*\}\}/g, (_match, name) =>
    params[name] == null ? "" : String(params[name]),
  );
}

function runtime(lang) {
  const bundle = lang.startsWith("en") ? en : zh;
  return {
    english: lang.startsWith("en"),
    t: (key, params) => format(lookup(bundle, key) ?? key, params),
  };
}

const i18nStub =
  "data:text/javascript;base64," +
  Buffer.from(
    `
export default {
  get resolvedLanguage() { return globalThis.__watchQuality306I18n.lang; },
  get language() { return globalThis.__watchQuality306I18n.lang; },
  t(key) { return globalThis.__watchQuality306I18n.translate(key); },
};
`,
  ).toString("base64");

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "../i18n" && context.parentURL?.includes("/src/lib/platformText.ts")) {
      return { url: i18nStub, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});

globalThis.__watchQuality306I18n = {
  lang: "zh-CN",
  translate: (key) => lookup(zh, key) ?? key,
};

const wq = await import("../src/features/watch/watchQuality.ts?watch-quality-306=1");

function withGlobals(values, fn) {
  const originals = new Map();
  for (const [name, value] of Object.entries(values)) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
    if (value === undefined) delete globalThis[name];
    else {
      Object.defineProperty(globalThis, name, {
        configurable: true,
        writable: true,
        value,
      });
    }
  }
  try {
    return fn();
  } finally {
    for (const [name, descriptor] of originals) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
  }
}

function quality(overrides) {
  return {
    qn: 0,
    label: "",
    hint: null,
    available: true,
    codec: null,
    shortLabel: null,
    codecs: [],
    unavailableReason: null,
    rankKbps: null,
    ...overrides,
  };
}

function line(overrides) {
  return {
    lineId: null,
    name: "raw-cdn",
    priority: 0,
    quality: "1080P 高码率（高帧率）",
    codec: "h264",
    sourceFormat: "flv",
    unavailableReason: null,
    candidates: 1,
    ...overrides,
  };
}

test("306 WatchPage removes in-player corner labels and wires the new Player playback contract", () => {
  assert.doesNotMatch(watchSource, /statsCorner|showStats|onStatsChange|mediaSpec=\{/);
  assert.doesNotMatch(watchSource, /formatDroppedFrames|mediaSpecLabel|PlayerStats/);
  assert.doesNotMatch(watchSource, /degradedHint|liveSpecText|actualQuality/);
  assert.doesNotMatch(watchSource, /videoCodecSupported/);
  assert.doesNotMatch(watchSource, /loadOptions|onMenuOpen=\{\(\) =>/);
  assert.match(watchSource, /onMenuOpen=\{ensureOptions\}/);
  assert.match(watchSource, /roomStreamOptions\(roomId, qn\)/);
  assert.equal(
    watchSource.split("roomStreamOptions(").length - 1,
    1,
    "roomStreamOptions should only be called by the guarded loader",
  );
  assert.match(watchSource, /nextOptionsRefreshState\(/);
  assert.match(watchSource, /optionsResponseApplies\(/);
  assert.match(watchSource, /WatchRequestGate/);
  assert.match(watchSource, /sourceGeneration: currentSourceGeneration/);
  assert.match(watchSource, /optionsGate\.cancel\(\)/);
  assert.match(watchSource, /streamOptionsKey\(/);
  assert.match(watchSource, /ensureOptions/);

  assert.match(watchSource, /watchSourceKey\(session\.roomId, session\.url, sourceGeneration\)/);
  assert.match(watchSource, /key=\{sourceKey\}/);
  assert.match(watchSource, /sourceKey && !fatal && !waitingForRetry/);
  assert.match(watchSource, /fatalState/);
  assert.match(watchSource, /fatalState\.sourceKey === sourceKey/);
  assert.match(watchSource, /onSourceFatal/);
  assert.match(watchSource, /onFatal=\{onSourceFatal\}/);
  assert.match(watchSource, /onPlaybackFeedback=\{onPlaybackFeedback\}/);
  assert.match(watchSource, /viewPlaybackFeedback\(/);
  assert.match(watchSource, /currentSourceKeyRef\.current !== sourceKey/);
  assert.match(watchSource, /playbackFeedbackTarget\(/);

  assert.match(watchSource, /quality=\{\{[\s\S]*options: qualityOptions/);
  for (const field of ["actual", "actualShort", "target", "relation", "reasonText", "codec", "format"]) {
    assert.match(
      watchSource,
      new RegExp(`${field}: (?:actualLabels\\.|qualityTarget|session\\.|qualityReasonText|actualCodec|actualFormat)`),
      `quality.${field} must be provided`,
    );
  }
  assert.match(watchSource, /lines=\{\{[\s\S]*actual: lineDisplay\.actual/);
  assert.match(watchSource, /fallbackText: lineDisplay\.fallbackText/);

  // 保留拖动手柄、头像、标题、关闭按钮及原有状态提示；失败仍保留重试与换档入口。
  for (const token of ["watch.dragHint", "RemoteAvatar", "cellTitle", "watch.close"]) {
    assert.ok(watchSource.includes(token), `header must keep ${token}`);
  }
  assert.match(watchSource, /watch\.status\.waitingRepair/);
  assert.match(watchSource, /watch\.status\.waitingNetwork/);
  assert.match(watchSource, /session\.status === "error" \|\| fatal/);
  assert.match(watchSource, /fallbackQualityItems/);
  assert.match(watchSource, /onClick=\{triggerRetry\}/);
});

test("quality options keep full names, multi-codec support, permission/unavailable reasons, missing target and highest", () => {
  const mse = {
    isTypeSupported: (mime) => mime.includes("avc1") || mime.includes("av01"),
  };
  withGlobals({ MediaSource: mse, document: undefined }, () => {
    const options = wq.buildWatchQualityOptions({
      qualities: [
        quality({
          qn: 25_000,
          label: "2K 原画（高帧率）",
          hint: "HEVC · 25000 kbps",
          codec: "h265",
          codecs: ["h265"],
        }),
        quality({
          qn: 10_000,
          label: "1080P 高码率（高帧率）",
          hint: "H.264 · 3000 kbps",
          codec: "h265",
          codecs: ["h265", "h264"],
        }),
        quality({
          qn: 400,
          label: "1080P 蓝光",
          hint: "H.264",
          available: false,
          codec: "h264",
          codecs: ["h264"],
          unavailableReason: "permission",
        }),
        quality({
          qn: 250,
          label: "720P 超清",
          available: false,
          codec: "h264",
          codecs: ["h264"],
          unavailableReason: "unavailable",
        }),
      ],
      requestedQn: 15_000,
      targetLabel: "2K 备用",
      runtime: runtime("zh-CN"),
    });

    assert.equal(options[0].value, 15_000);
    assert.equal(options[0].label, "2K 备用");
    assert.equal(options[0].disabled, true);
    assert.ok(options.every((option) => option.value !== 0), "Player appends auto separately");
    assert.equal(options.at(-1).value, 40_000);
    assert.equal(options.at(-1).label, "最高可用");
    assert.equal(options.at(-1).disabled, undefined);
    assert.equal(new Set(options.map((option) => option.value)).size, options.length);

    const unsupported = options.find((option) => option.value === 25_000);
    assert.equal(unsupported.label, "2K 原画（高帧率）");
    assert.equal(unsupported.disabled, true);
    assert.match(unsupported.hint, /此设备无法播放该档位的 HEVC 视频。/);

    const multiCodec = options.find((option) => option.value === 10_000);
    assert.equal(multiCodec.disabled, false, "single recommended codec cannot disable a multi-codec tier");
    assert.equal(multiCodec.label, "1080P 高码率（高帧率）");
    assert.match(multiCodec.hint, /H\.264/);

    const permission = options.find((option) => option.value === 400);
    assert.equal(permission.disabled, true);
    assert.match(permission.hint, /当前账号无法使用该画质。/);

    const unavailable = options.find((option) => option.value === 250);
    assert.equal(unavailable.disabled, true);
    assert.match(unavailable.hint, /当前未获取到所选画质。/);
  });

  withGlobals({ MediaSource: undefined, document: undefined }, () => {
    const masked = wq.buildWatchQualityOptions({
      qualities: [],
      requestedQn: 150,
      targetLabel: "",
      runtime: runtime("zh-CN"),
    });
    assert.equal(masked[0].value, 150);
    assert.equal(masked[0].label, "画质待确认");
    assert.equal(masked[0].disabled, true);
    assert.ok(!masked[0].label.includes("150"), "generic qn must not be used as a display name");
    assert.equal(masked.at(-1).value, 40_000);
  });

  const localized = wq.buildWatchQualityOptions({
    qualities: [
      quality({
        qn: 25_000,
        label: "2K 原画（高帧率）",
        codec: "h265",
        codecs: ["h265"],
      }),
    ],
    requestedQn: 0,
    runtime: runtime("en-US"),
  });
  assert.equal(localized[0].label, "2K Original (High frame rate)");
  assert.equal(localized.at(-1).label, "Best available");
});

test("actual labels, target names, codec/format and reason text use real backend facts", () => {
  const zhRuntime = runtime("zh-CN");
  const enRuntime = runtime("en-US");

  const zhActual = wq.buildWatchActualLabels({
    session: { actualLabel: "1080P 高码率（高帧率）" },
    runtime: zhRuntime,
  });
  assert.equal(zhActual.actual, "1080P 高码率（高帧率）");
  assert.equal(zhActual.actualShort, "1080P 高码率");
  const enActual = wq.buildWatchActualLabels({
    session: { actualLabel: "1080P 高码率（高帧率）" },
    runtime: enRuntime,
  });
  assert.equal(enActual.actual, "1080P High bitrate (High frame rate)");
  assert.equal(enActual.actualShort, "1080P High bitrate");
  assert.deepEqual(
    wq.buildWatchActualLabels({ session: { actualLabel: null }, runtime: zhRuntime }),
    {},
    "actual must not be guessed from requested quality",
  );

  const qualities = [
    quality({ qn: 25_000, label: "2K 原画（高帧率）", codec: "h265", codecs: ["h265"] }),
    quality({ qn: 10_000, label: "1080P 高码率（高帧率）", codec: "h264", codecs: ["h264", "h265"] }),
  ];
  assert.equal(
    wq.buildWatchQualityTarget({
      requestedQn: 40_000,
      targetLabel: "2K 原画（高帧率）",
      relation: "lower",
      qualities,
      runtime: zhRuntime,
    }),
    "2K 原画（高帧率）",
    "highest confirmed lower prefers backend targetLabel",
  );
  assert.equal(
    wq.buildWatchQualityTarget({
      requestedQn: 40_000,
      targetLabel: "2K 原画（高帧率）",
      relation: "same",
      qualities,
      runtime: zhRuntime,
    }),
    "最高可用",
    "highest mode name stays highest available unless confirmed lower",
  );
  assert.equal(
    wq.buildWatchQualityTarget({
      requestedQn: 10_000,
      targetLabel: null,
      relation: "same",
      qualities,
      runtime: zhRuntime,
    }),
    "1080P 高码率（高帧率）",
  );
  assert.equal(
    wq.buildWatchQualityTarget({
      requestedQn: 15_000,
      targetLabel: null,
      relation: "unknown",
      qualities,
      runtime: zhRuntime,
    }),
    "画质待确认",
  );

  assert.equal(wq.buildWatchActualCodec({ actualCodec: "h265" }), "HEVC");
  assert.equal(wq.buildWatchActualCodec({ actualCodec: "h264" }), "H.264");
  assert.equal(wq.buildWatchActualCodec({ actualCodec: "av1" }), "AV1");
  assert.equal(wq.buildWatchActualCodec({ actualCodec: null }), undefined);
  assert.equal(wq.buildWatchActualFormat({ actualFormat: "flv" }), "FLV");
  assert.equal(wq.buildWatchActualFormat({ actualFormat: "hls" }), "HLS");
  assert.equal(wq.buildWatchActualFormat({ actualFormat: "ts" }), "TS");
  assert.equal(wq.buildWatchActualFormat({ actualFormat: null }), undefined);

  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "unavailable",
      runtime: zhRuntime,
    }),
    "当前未获取到所选画质。",
  );
  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "unavailable",
      relation: "higher",
      runtime: zhRuntime,
    }),
    undefined,
    "higher actual keeps the extra-traffic prompt instead of a downgrade reason",
  );
  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "unsupported_codec",
      relation: "higher",
      targetQuality: quality({ codec: "h265", codecs: ["h265"] }),
      runtime: zhRuntime,
    }),
    undefined,
  );
  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "unavailable",
      relation: "lower",
      runtime: zhRuntime,
    }),
    "当前未获取到所选画质。",
  );
  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "permission",
      runtime: enRuntime,
    }),
    "This account cannot use this quality.",
  );
  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "decode_failed",
      runtime: zhRuntime,
    }),
    "所选画质的视频无法解码，已尝试其他可用视频。",
  );
  assert.equal(
    wq.buildWatchQualityReasonText({
      reason: "line_fallback",
      actualLineLabel: "线路 2",
      runtime: zhRuntime,
    }),
    "偏好线路暂时无法提供所选画质，当前使用 线路 2。",
  );
  assert.equal(wq.buildWatchQualityReasonText({ reason: null, runtime: zhRuntime }), undefined);
  assert.equal(wq.buildWatchQualityReasonText({ reason: "other", runtime: zhRuntime }), undefined);

  withGlobals(
    { MediaSource: { isTypeSupported: (mime) => mime.includes("avc1") }, document: undefined },
    () => {
      const reason = wq.buildWatchQualityReasonText({
        reason: "unsupported_codec",
        targetQuality: quality({ codec: "h265", codecs: ["h265"] }),
        runtime: zhRuntime,
      });
      assert.equal(reason, "此设备无法播放该档位的 HEVC 视频。");
    },
  );
});

test("line display numbers raw names, keeps preference distinct from actual, and explains fallback", () => {
  const zhRuntime = runtime("zh-CN");
  const lines = [
    line({
      name: "cn-gotcha01.example.internal",
      quality: "1080P 高码率（高帧率）",
      codec: "h264",
      sourceFormat: "flv",
    }),
    line({
      name: "aliyun-host.secret",
      quality: "2K 原画（高帧率）",
      codec: "h265",
      sourceFormat: "hls",
      unavailableReason: "unsupported_codec",
      candidates: 1,
    }),
    line({
      name: "empty-host",
      quality: "—",
      codec: null,
      sourceFormat: null,
      unavailableReason: "unavailable",
      candidates: 0,
    }),
  ];
  const display = wq.buildWatchLineDisplay({
    lines,
    preferredLine: "cn-gotcha01.example.internal",
    actualLine: "aliyun-host.secret",
    qualityReason: "line_fallback",
    runtime: zhRuntime,
  });
  assert.equal(display.value, "cn-gotcha01.example.internal");
  assert.equal(display.options[0].value, null);
  assert.equal(display.options[0].label, "自动");
  assert.equal(display.options[1].value, "cn-gotcha01.example.internal");
  assert.equal(display.options[1].label, "线路 1");
  assert.match(display.options[1].hint, /1080P 高码率（高帧率）/);
  assert.match(display.options[1].hint, /FLV/);
  assert.match(display.options[1].hint, /H\.264/);
  assert.equal(display.options[1].disabled, false);
  assert.equal(display.options[2].label, "线路 2");
  assert.equal(display.options[2].disabled, true);
  assert.match(display.options[2].hint, /HEVC/);
  assert.equal(display.options[3].label, "线路 3");
  assert.equal(display.options[3].disabled, true);
  assert.match(display.options[3].hint, /当前线路不可用/);
  for (const option of display.options) {
    assert.ok(!option.label.includes("internal"), "raw line name must not be shown");
    assert.ok(!option.label.includes("secret"), "raw line name must not be shown");
  }
  assert.equal(display.actual, "线路 2");
  assert.equal(
    display.fallbackText,
    "偏好线路暂时无法提供所选画质，当前使用 线路 2。",
  );

  const missingPreferred = wq.buildWatchLineDisplay({
    lines,
    preferredLine: "removed-host.example",
    actualLine: "cn-gotcha01.example.internal",
    runtime: zhRuntime,
  });
  assert.equal(missingPreferred.value, "removed-host.example");
  const missing = missingPreferred.options.find((option) => option.value === "removed-host.example");
  assert.ok(missing);
  assert.equal(missing.label, "线路名称未知");
  assert.ok(!missing.label.includes("线路 4"), "must not guess a new line number from raw names");
  assert.equal(missing.disabled, true);
  assert.match(missing.hint, /当前线路不可用/);
  assert.equal(missingPreferred.actual, "线路 1");
  assert.equal(
    missingPreferred.fallbackText,
    "偏好线路暂时无法提供所选画质，当前使用 线路 1。",
  );
  assert.ok(!missingPreferred.options.some((option) => option.label.includes("removed-host")));

  const missingActual = wq.buildWatchLineDisplay({
    lines: [line({ name: "known-host" })],
    preferredLine: "known-host",
    actualLine: "playing-host-not-in-list",
    runtime: zhRuntime,
  });
  assert.equal(
    missingActual.actual,
    "线路名称未知",
    "a playing line absent from the list must not be reported as unavailable or guessed",
  );
  assert.equal(missingActual.fallbackText, undefined);
  assert.ok(!missingActual.options.some((option) => option.label.includes("playing-host")));

  const loading = wq.buildWatchLineDisplay({
    lines: null,
    preferredLine: null,
    actualLine: "raw-host",
    runtime: zhRuntime,
  });
  assert.deepEqual(loading.options, [{ value: null, label: "自动" }]);
  assert.equal(loading.actual, "线路名称未知");
  assert.equal(loading.value, null);
});

test("SOOP menus only consume the published source, including remounts and manual retry", () => {
  const sourceOptions = { qualities: [{ qn: 540 }], lines: [{ name: "SOOP" }] };
  const slot = { status: "playing", url: "local", sourceGeneration: "1", sourceOptions };
  assert.equal(wq.publishedWatchOptions(undefined, slot), null);
  for (const status of ["starting", "reconnecting", "error"]) {
    assert.equal(wq.publishedWatchOptions("soop", { ...slot, status }), null);
  }
  for (const missing of ["sourceOptions", "sourceGeneration", "url"]) {
    assert.equal(wq.publishedWatchOptions("soop", { ...slot, [missing]: null }), null);
  }
  assert.equal(wq.publishedWatchOptions("soop", slot), sourceOptions);
  for (const platform of ["bilibili", "douyu", "huya", "douyin"]) {
    assert.equal(wq.publishedWatchOptions(platform, slot), undefined);
  }
  assert.match(watchSource, /fetchOptions = useCallback\(\(\) => \{\s*if \(!queryOptions\) return;/);
});

test("options refresh policy refreshes once per new real source and rejects stale responses", () => {
  let cursor = null;
  const step = (key, generation) => {
    const result = wq.nextOptionsRefreshState({
      previous: cursor,
      key,
      sourceGeneration: generation,
    });
    cursor = result.state;
    return result;
  };

  let result = step("A", null);
  assert.equal(result.refresh, true);
  assert.deepEqual(result.state, {
    key: "A",
    sourceGeneration: null,
    initialRequested: true,
  });
  result = step("A", "g1");
  assert.equal(result.refresh, false, "initial empty source to first source must not refetch");
  assert.equal(result.state.sourceGeneration, "g1");
  result = step("A", "g1");
  assert.equal(result.refresh, false);
  result = step("A", null);
  assert.equal(result.refresh, false, "reconnect placeholder must not fetch");
  assert.equal(result.state.sourceGeneration, "g1");
  result = step("A", "g2");
  assert.equal(result.refresh, true, "same target new real source refreshes once");
  assert.equal(result.state.sourceGeneration, "g2");
  result = step("A", "g2");
  assert.equal(result.refresh, false);

  result = step("B", "g2");
  assert.equal(result.refresh, true);
  assert.equal(result.state.key, "B");
  result = step("A", "g2");
  assert.equal(result.refresh, true, "A→B→A key return refreshes");

  const direct = wq.nextOptionsRefreshState({
    previous: null,
    key: "C",
    sourceGeneration: "g1",
  });
  assert.equal(direct.refresh, true);
  assert.equal(direct.state.initialRequested, false);
  assert.equal(
    wq.nextOptionsRefreshState({
      previous: direct.state,
      key: "C",
      sourceGeneration: "g1",
    }).refresh,
    false,
  );

  const gate = new wq.WatchRequestGate();
  const initialToken = gate.next();
  const initialRequest = { token: initialToken, key: "A", sourceGeneration: null };
  assert.equal(
    wq.optionsResponseApplies({
      request: initialRequest,
      gate,
      currentKey: "A",
      currentSourceGeneration: "g1",
    }),
    true,
    "initial empty-source response may serve the first real source",
  );
  const refreshToken = gate.next();
  const refreshRequest = { token: refreshToken, key: "A", sourceGeneration: "g1" };
  assert.equal(
    wq.optionsResponseApplies({
      request: initialRequest,
      gate,
      currentKey: "A",
      currentSourceGeneration: "g2",
    }),
    false,
  );
  assert.equal(
    wq.optionsResponseApplies({
      request: refreshRequest,
      gate,
      currentKey: "A",
      currentSourceGeneration: "g1",
    }),
    true,
  );
  assert.equal(
    wq.optionsResponseApplies({
      request: refreshRequest,
      gate,
      currentKey: "A",
      currentSourceGeneration: null,
    }),
    false,
    "old source response during reconnect must not overwrite",
  );
  assert.equal(
    wq.optionsResponseApplies({
      request: refreshRequest,
      gate,
      currentKey: "A",
      currentSourceGeneration: "g2",
    }),
    false,
    "old source generation must not overwrite new source",
  );
  assert.equal(
    wq.optionsResponseApplies({
      request: refreshRequest,
      gate,
      currentKey: "B",
      currentSourceGeneration: "g1",
    }),
    false,
    "old key snapshot must not overwrite A→B→A",
  );
  gate.cancel();
  assert.equal(
    wq.optionsResponseApplies({
      request: refreshRequest,
      gate,
      currentKey: "A",
      currentSourceGeneration: "g1",
    }),
    false,
    "cancelled request response/error must be dropped",
  );
});

test("source generation keys, request gate and playback feedback binding reject stale A→B→A results", () => {
  const gate = new wq.WatchRequestGate();
  const firstA = { key: "A", token: gate.next() };
  const middleB = { key: "B", token: gate.next() };
  const latestA = { key: "A", token: gate.next() };
  assert.equal(gate.isCurrent(firstA.token), false);
  assert.equal(gate.isCurrent(middleB.token), false);
  assert.equal(gate.isCurrent(latestA.token), true);
  const applied = [];
  for (const response of [firstA, middleB, latestA]) {
    if (gate.isCurrent(response.token)) applied.push(response.key);
  }
  assert.deepEqual(applied, ["A"], "only the latest A→B→A response may commit");
  gate.cancel();
  assert.equal(gate.isCurrent(latestA.token), false);

  assert.notEqual(wq.streamOptionsKey("room-a", 10_000), wq.streamOptionsKey("room-a", 250));
  assert.notEqual(wq.streamOptionsKey("room-a", 250), wq.streamOptionsKey("room-b", 250));

  assert.equal(wq.watchSourceKey("room", null, "gen-1"), null);
  assert.equal(wq.watchSourceKey("room", "url", null), null);
  assert.equal(wq.watchSourceKey("room", "url", "  "), null);
  const sourceA = wq.watchSourceKey("room", "url-a", "gen-a");
  const sourceB = wq.watchSourceKey("room", "url-b", "gen-b");
  assert.ok(sourceA && sourceB);
  assert.notEqual(sourceA, sourceB);
  assert.notEqual(wq.watchSourceKey("room", "url", "gen-a"), wq.watchSourceKey("room", "url", "gen-b"));

  assert.deepEqual(
    wq.playbackFeedbackTarget(
      { slot: 2, roomId: "room", sourceGeneration: "gen-a" },
      true,
    ),
    { slot: 2, roomId: "room", sourceGeneration: "gen-a", decoded: true },
  );
  assert.deepEqual(
    wq.playbackFeedbackTarget(
      { slot: 0, roomId: "room", sourceGeneration: " gen-b " },
      false,
    ),
    { slot: 0, roomId: "room", sourceGeneration: "gen-b", decoded: false },
  );
  assert.equal(
    wq.playbackFeedbackTarget({ slot: 0, roomId: "room", sourceGeneration: null }, true),
    null,
  );
  assert.equal(
    wq.playbackFeedbackTarget({ slot: 0, roomId: "room", sourceGeneration: " " }, false),
    null,
  );
});
