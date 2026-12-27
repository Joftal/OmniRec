export type MpegtsModule = typeof import("mpegts.js").default;
export type MpegtsPlayerInstance = ReturnType<MpegtsModule["createPlayer"]>;

export type MpegtsCapabilities = {
  supported: boolean;
  liveSupported: boolean;
  h265Supported: boolean;
};

let mpegtsPromise: Promise<MpegtsModule> | null = null;

/** 按需动态加载 mpegts.js：避免在 Node SSR/测试环境或非 FLV 场景顶层访问 self。 */
export async function loadMpegts(): Promise<MpegtsModule> {
  if (!mpegtsPromise) {
    mpegtsPromise = import("mpegts.js")
      .then((mod) => (mod.default ?? mod) as MpegtsModule)
      .catch((error) => {
        mpegtsPromise = null;
        throw error;
      });
  }
  return mpegtsPromise;
}

/** 同步预检当前运行环境是否具备 mpegts.js MSE 直播的基本条件（不触发模块加载）。 */
export function hasBasicMseFlvSupport(): boolean {
  try {
    const mse = typeof MediaSource !== "undefined" ? MediaSource : null;
    const managed = (globalThis as { ManagedMediaSource?: unknown }).ManagedMediaSource ?? null;
    return Boolean(
      (mse || managed) && typeof ReadableStream !== "undefined" && typeof fetch === "function",
    );
  } catch {
    return false;
  }
}

/** 运行时再次核对 mpegts.js 真实可用性（与 Rust 侧预筛选形成双保险）。 */
export function probeMpegtsCapabilities(mpegts: MpegtsModule): MpegtsCapabilities {
  try {
    const supported = mpegts.isSupported();
    const features = mpegts.getFeatureList();
    return {
      supported: Boolean(supported),
      liveSupported: Boolean(features?.mseLivePlayback),
      h265Supported: Boolean(features?.mseH265Playback),
    };
  } catch {
    return { supported: false, liveSupported: false, h265Supported: false };
  }
}

export type MpegtsLiveHandlers = {
  onStats?: (info: { speed?: number }) => void;
  onError?: (errorType: string, errorDetail: string) => void;
};

/**
 * 创建并启动直播 FLV 实例：事件监听必须在 attachMediaElement 与 load 之前注册，
 * 避免 load 同步触发 ERROR 漏接；任意一步同步抛错时先清理半创建实例再向上抛出，由调用方有界回退。
 */
export function createMpegtsLivePlayer(
  mpegts: MpegtsModule,
  url: string,
  video: HTMLVideoElement,
  handlers?: MpegtsLiveHandlers,
): MpegtsPlayerInstance {
  let player: MpegtsPlayerInstance | null = null;
  try {
    player = mpegts.createPlayer(
      {
        type: "flv",
        isLive: true,
        cors: true,
        withCredentials: false,
        url,
      },
      {
        enableWorker: false,
        enableStashBuffer: true,
        stashInitialSize: 128 * 1024,
        isLive: true,
        // 内置 liveBufferLatencyChasing 缺少冷却/seeking/首帧/短暂停恢复门控，liveSync 会调 playbackRate；
        // 统一关闭并由 Player.tsx 的保守追帧逻辑处理长延迟追赶。
        liveBufferLatencyChasing: false,
        liveBufferLatencyChasingOnPaused: false,
        liveSync: false,
        lazyLoad: false,
        autoCleanupSourceBuffer: true,
        autoCleanupMaxBackwardDuration: 30,
        autoCleanupMinBackwardDuration: 15,
        fixAudioTimestampGap: true,
        deferLoadAfterSourceOpen: true,
        statisticsInfoReportInterval: 1000,
      },
    );
    if (handlers?.onStats) player.on(mpegts.Events.STATISTICS_INFO, handlers.onStats);
    if (handlers?.onError) player.on(mpegts.Events.ERROR, handlers.onError);
    player.attachMediaElement(video);
    player.load();
    return player;
  } catch (error) {
    if (player) {
      try {
        if (handlers?.onStats) player.off(mpegts.Events.STATISTICS_INFO, handlers.onStats);
      } catch {
        // 忽略半创建实例解绑异常。
      }
      try {
        if (handlers?.onError) player.off(mpegts.Events.ERROR, handlers.onError);
      } catch {
        // 忽略半创建实例解绑异常。
      }
      destroyMpegtsPlayer(player);
    }
    throw error;
  }
}

/**
 * 按 detachMediaElement -> unload -> destroy 顺序销毁 mpegts.js 实例：
 * mpegts.js 1.8.2 的 unload() 会先置空 _loading_controller 再 flush() SourceBuffer，
 * 若仍挂载 MSE 监听器，异步 updateend 会触发 _loading_controller.notifyBufferedPositionChanged 空引用异常。
 * 先 detachMediaElement() 会同步执行 MSEController.shutdown() 移除 updateend/error 监听，再由 unload() 立即关流。
 */
export function destroyMpegtsPlayer(player: MpegtsPlayerInstance | null) {
  if (!player) return;
  try {
    player.pause();
  } catch {
    // 忽略已停止实例的重复暂停。
  }
  try {
    player.detachMediaElement();
  } catch {
    // 忽略分离异常。
  }
  try {
    player.unload();
  } catch {
    // 忽略已卸载实例的清理异常。
  }
  try {
    player.destroy();
  } catch {
    // 忽略重复销毁。
  }
}
