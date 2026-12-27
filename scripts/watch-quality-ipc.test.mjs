import assert from "node:assert/strict";
import test from "node:test";
import { registerHooks } from "node:module";
import {
  preferNativeHls,
  qualityCodecSupported,
  videoCodecSupported,
  viewCodecSupport,
} from "../src/lib/codecSupport.ts";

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

test("viewCodecSupport combines MSE and native HLS while keeping unknown capabilities null", () => {
  withGlobals({ MediaSource: undefined, document: undefined }, () => {
    assert.deepEqual(viewCodecSupport(), { h264: null, h265: null, av1: null });
  });

  withGlobals(
    { MediaSource: { isTypeSupported: (mime) => mime.includes("hvc1") }, document: undefined },
    () => {
      assert.deepEqual(viewCodecSupport(), { h264: false, h265: true, av1: false });
    },
  );

  withGlobals(
    {
      MediaSource: {
        isTypeSupported: () => {
          throw new Error("probe failed");
        },
      },
      document: undefined,
    },
    () => {
      assert.deepEqual(viewCodecSupport(), { h264: null, h265: null, av1: null });
    },
  );

  const nativeHlsDocument = {
    createElement: (tag) =>
      tag === "video"
        ? {
            canPlayType: (mime) =>
              mime === "application/vnd.apple.mpegurl" || mime.includes("hvc1")
                ? "probably"
                : "",
          }
        : {},
  };
  withGlobals({ MediaSource: undefined, document: nativeHlsDocument }, () => {
    assert.deepEqual(viewCodecSupport(), {
      h264: false,
      h265: true,
      av1: false,
      mseFlv: false,
      mseH264: false,
      mseH265: false,
      mseAv1: false,
      hlsLight: true,
    });
  });

  withGlobals(
    {
      MediaSource: {
        isTypeSupported: (mime) => mime.includes("av01") || mime.includes("avc1"),
      },
      document: nativeHlsDocument,
    },
    () => {
      assert.deepEqual(viewCodecSupport(), {
        h264: true,
        h265: true,
        av1: true,
        mseFlv: true,
        mseH264: true,
        mseH265: false,
        mseAv1: true,
        hlsLight: true,
      });
    },
  );
});

test("qualityCodecSupported disables only tiers whose every codec is known unsupported", () => {
  withGlobals({ MediaSource: undefined, document: undefined }, () => {
    assert.equal(qualityCodecSupported({ codec: "h265", codecs: ["h265"] }), true);
    assert.equal(qualityCodecSupported({ codec: "av1", codecs: [] }), true);
    assert.equal(qualityCodecSupported({ codec: null, codecs: [] }), true);
    assert.equal(qualityCodecSupported({ codec: "av1", codecs: ["av1"] }, true), false);
    assert.equal(
      qualityCodecSupported({ codec: "av1", codecs: ["av1", "h264"] }, true),
      true,
    );
  });

  withGlobals(
    { MediaSource: { isTypeSupported: (mime) => mime.includes("avc1") }, document: undefined },
    () => {
      assert.equal(qualityCodecSupported({ codec: "h264", codecs: ["h264"] }), true);
      assert.equal(qualityCodecSupported({ codec: "h265", codecs: [] }), false);
      assert.equal(qualityCodecSupported({ codec: "av1", codecs: ["av1"] }), false);
      // 推荐编码（codec）明确不支持时，多编码档只要还有可播编码就不能禁用。
      assert.equal(qualityCodecSupported({ codec: "h265", codecs: ["h265", "h264"] }), true);
      assert.equal(qualityCodecSupported({ codec: "unknown", codecs: [] }), true);
      assert.equal(qualityCodecSupported({ codec: "vp9", codecs: ["vp9"] }), true);
      // 录制链路不受观看设备能力影响，只排除自身不支持的编码。
      assert.equal(qualityCodecSupported({ codec: "h265", codecs: ["h265"] }, true), true);
      assert.equal(qualityCodecSupported({ codec: "av1", codecs: ["av1"] }, true), false);
    },
  );
});

test("preferNativeHls requires explicit MSE rejection and explicit native HLS support", () => {
  const fakeVideo = {
    canPlayType: (mime) =>
      mime === "application/vnd.apple.mpegurl" || mime.includes("hvc1")
        ? "probably"
        : "",
  };
  const nativeDocument = { createElement: () => fakeVideo };
  withGlobals(
    {
      MediaSource: { isTypeSupported: (mime) => mime.includes("avc1") },
      document: nativeDocument,
    },
    () => {
      assert.equal(preferNativeHls("h265"), true);
      assert.equal(preferNativeHls("HEVC"), true);
      assert.equal(preferNativeHls("H.265"), true);
      assert.equal(preferNativeHls(" h265 "), true);
      assert.equal(preferNativeHls("h264"), false);
      assert.equal(preferNativeHls("H.264"), false);
      assert.equal(preferNativeHls("av1"), false);
      assert.equal(preferNativeHls("AV1"), false);
      assert.equal(preferNativeHls(null), false);
      assert.equal(preferNativeHls(undefined), false);
      assert.equal(preferNativeHls("vp9"), false);
    },
  );

  withGlobals({ MediaSource: undefined, document: nativeDocument }, () => {
    assert.equal(preferNativeHls("H265"), true);
    assert.equal(preferNativeHls("av1"), false);
  });

  withGlobals(
    {
      MediaSource: {
        isTypeSupported: () => {
          throw new Error("probe failed");
        },
      },
      document: nativeDocument,
    },
    () => {
      assert.equal(viewCodecSupport().h265, true);
      assert.equal(preferNativeHls("h265"), false);
    },
  );

  withGlobals(
    {
      MediaSource: { isTypeSupported: () => false },
      document: { createElement: () => ({ canPlayType: () => "" }) },
    },
    () => {
      assert.equal(viewCodecSupport().h265, false);
      assert.equal(preferNativeHls("h265"), false);
    },
  );
});

test("capability probes are cached per environment, refresh on mock changes, and never cache unknown results", () => {
  let videoCreates = 0;
  const nativeVideo = {
    canPlayType: (mime) =>
      mime === "application/vnd.apple.mpegurl" || mime.includes("hvc1") ? "probably" : "",
  };
  withGlobals(
    {
      MediaSource: { isTypeSupported: (mime) => mime.includes("avc1") },
      document: {
        createElement: () => {
          videoCreates += 1;
          return nativeVideo;
        },
      },
    },
    () => {
      assert.deepEqual(viewCodecSupport(), {
        h264: true,
        h265: true,
        av1: false,
        mseFlv: true,
        mseH264: true,
        mseH265: false,
        mseAv1: false,
        hlsLight: true,
      });
      assert.equal(videoCreates, 1);
      assert.equal(qualityCodecSupported({ codec: "h265", codecs: ["h265"] }), true);
      assert.equal(preferNativeHls("h265"), true);
      for (let index = 0; index < 5; index += 1) {
        viewCodecSupport();
        qualityCodecSupported({ codec: "av1", codecs: ["av1"] });
        qualityCodecSupported({ codec: "h265", codecs: ["h265"] });
      }
      assert.equal(videoCreates, 1);

      globalThis.MediaSource = { isTypeSupported: (mime) => mime.includes("av01") };
      assert.deepEqual(viewCodecSupport(), {
        h264: false,
        h265: true,
        av1: true,
        mseFlv: false,
        mseH264: false,
        mseH265: false,
        mseAv1: true,
        hlsLight: true,
      });
      assert.equal(preferNativeHls("h265"), true);
      assert.equal(preferNativeHls("av1"), false);
      assert.equal(videoCreates, 2);
    },
  );

  let unknownCreates = 0;
  withGlobals(
    {
      MediaSource: undefined,
      document: {
        createElement: () => {
          unknownCreates += 1;
          return { canPlayType: undefined };
        },
      },
    },
    () => {
      assert.deepEqual(viewCodecSupport(), {
        h264: null,
        h265: null,
        av1: null,
        mseFlv: false,
        mseH264: false,
        mseH265: false,
        mseAv1: false,
        hlsLight: false,
      });
      assert.equal(unknownCreates, 1);
      assert.deepEqual(viewCodecSupport(), {
        h264: null,
        h265: null,
        av1: null,
        mseFlv: false,
        mseH264: false,
        mseH265: false,
        mseAv1: false,
        hlsLight: false,
      });
      assert.equal(unknownCreates, 2);

      globalThis.document = {
        createElement: () => ({
          canPlayType: (mime) =>
            mime === "application/vnd.apple.mpegurl"
              ? "maybe"
              : mime.includes("hvc1")
                ? "probably"
                : "",
        }),
      };
      assert.deepEqual(viewCodecSupport(), {
        h264: false,
        h265: true,
        av1: false,
        mseFlv: false,
        mseH264: false,
        mseH265: false,
        mseAv1: false,
        hlsLight: true,
      });
      assert.equal(unknownCreates, 2);
    },
  );

  let mseCalls = 0;
  withGlobals(
    {
      MediaSource: {
        isTypeSupported: () => {
          mseCalls += 1;
          throw new Error("probe failed");
        },
      },
      document: undefined,
    },
    () => {
      assert.deepEqual(viewCodecSupport(), { h264: null, h265: null, av1: null });
      const firstCalls = mseCalls;
      assert.ok(firstCalls > 0);
      viewCodecSupport();
      assert.ok(mseCalls > firstCalls);
    },
  );
});

test("videoCodecSupported reuses unified probing and keeps legacy compatibility", () => {
  withGlobals(
    { MediaSource: { isTypeSupported: (mime) => mime.includes("hvc1") }, document: undefined },
    () => {
      assert.equal(videoCodecSupported(undefined), true);
      assert.equal(videoCodecSupported("unknown"), true);
      assert.equal(videoCodecSupported("vp9"), true);
      assert.equal(videoCodecSupported("h264"), true);
      assert.equal(videoCodecSupported("h265"), true);
      assert.equal(videoCodecSupported("av1"), false);
    },
  );

  const nativeDocument = {
    createElement: () => ({
      canPlayType: (mime) =>
        mime === "application/vnd.apple.mpegurl"
          ? "maybe"
          : mime.includes("hvc1")
            ? "probably"
            : "",
    }),
  };
  withGlobals({ MediaSource: undefined, document: nativeDocument }, () => {
    assert.equal(videoCodecSupported("h265"), true);
    assert.equal(videoCodecSupported("HEVC"), true);
    assert.equal(videoCodecSupported("av1"), false);
    assert.equal(videoCodecSupported("h264"), false);
    assert.equal(qualityCodecSupported({ codec: "h264", codecs: ["h264"] }), false);
  });

  withGlobals({ MediaSource: undefined, document: undefined }, () => {
    assert.equal(videoCodecSupported("h265"), false);
    assert.equal(viewCodecSupport().h265, null);
    assert.equal(qualityCodecSupported({ codec: "h265", codecs: ["h265"] }), true);
  });
});

test("watch IPC attaches device capability while recording preview keeps original args", async () => {
  const invokeStub =
    "data:text/javascript;base64," +
    Buffer.from(
      "export const invoke = (command, args) => globalThis.__viewQualityIpcStub.invoke(command, args);",
    ).toString("base64");
  const eventStub =
    "data:text/javascript;base64," +
    Buffer.from("export const listen = () => Promise.resolve(() => {});").toString("base64");
  const describeStub =
    "data:text/javascript;base64," +
    Buffer.from("export function describeError(error) { return String(error); }").toString("base64");
  const undoStub =
    "data:text/javascript;base64," +
    Buffer.from("export const normalizeSettingsUpdateResult = (value) => value;").toString(
      "base64",
    );
  const diffStub =
    "data:text/javascript;base64," +
    Buffer.from("export const settingsChanges = () => ({});").toString("base64");
  registerHooks({
    resolve(specifier, context, nextResolve) {
      if (context.parentURL?.includes("/src/lib/ipc.ts")) {
        if (specifier === "./invoke") return { url: invokeStub, shortCircuit: true };
        if (specifier === "@tauri-apps/api/event") return { url: eventStub, shortCircuit: true };
        if (specifier === "./describeError") return { url: describeStub, shortCircuit: true };
        if (specifier === "../features/settings/settingsUndo.ts") {
          return { url: undoStub, shortCircuit: true };
        }
        if (specifier === "../features/settings/settingsDiff") {
          return { url: diffStub, shortCircuit: true };
        }
      }
      return nextResolve(specifier, context);
    },
  });

  const calls = [];
  const previous = globalThis.__viewQualityIpcStub;
  globalThis.__viewQualityIpcStub = {
    invoke(command, args) {
      calls.push({ command, args });
      return Promise.resolve(command === "view_playback_feedback" ? true : undefined);
    },
  };
  try {
    const ipc = await import("../src/lib/ipc.ts?view-quality-ipc-test=1");
    const support = viewCodecSupport();

    await ipc.viewOpen("room-1", 250);
    assert.deepEqual(calls.at(-1), {
      command: "view_open",
      args: { roomId: "room-1", qn: 250, support },
    });

    await ipc.viewReplace(1, "room-2");
    assert.deepEqual(calls.at(-1), {
      command: "view_replace",
      args: { slot: 1, roomId: "room-2", support },
    });

    await ipc.viewSetQuality(0, 10000);
    assert.deepEqual(calls.at(-1), {
      command: "view_set_quality",
      args: { slot: 0, qn: 10000, support },
    });

    await ipc.viewSetLine(0, "线路A");
    assert.deepEqual(calls.at(-1), {
      command: "view_set_line",
      args: { slot: 0, line: "线路A", support },
    });

    await ipc.viewSetLine(0, null);
    assert.deepEqual(calls.at(-1), {
      command: "view_set_line",
      args: { slot: 0, line: null, support },
    });

    await ipc.viewRetry(2);
    assert.deepEqual(calls.at(-1), {
      command: "view_retry",
      args: { slot: 2, support },
    });

    assert.equal(await ipc.viewPlaybackFeedback(1, "room-1", "gen-7", true), true);
    assert.deepEqual(calls.at(-1), {
      command: "view_playback_feedback",
      args: { slot: 1, roomId: "room-1", sourceGeneration: "gen-7", decoded: true },
    });

    await ipc.roomStreamOptions("room-1", 0);
    assert.deepEqual(calls.at(-1), {
      command: "room_stream_options",
      args: { id: "room-1", qn: 0, support },
    });

    await ipc.roomStreamOptions("room-1", 250);
    assert.deepEqual(calls.at(-1), {
      command: "room_stream_options",
      args: { id: "room-1", qn: 250, support },
    });

    await ipc.roomStreamOptions("room-1", undefined, true);
    assert.deepEqual(calls.at(-1), {
      command: "room_stream_options",
      args: { id: "room-1", qn: null, recording: true },
    });
  } finally {
    if (previous === undefined) delete globalThis.__viewQualityIpcStub;
    else globalThis.__viewQualityIpcStub = previous;
  }
});
