import { useState } from "react";
import Player from "../watch/Player";

/** Development-only harness for checking the live player chrome without opening a Tauri window. */
export default function PlayerLab() {
  const [volume, setVolume] = useState(0);
  const [danmaku, setDanmaku] = useState(true);
  const [fit, setFit] = useState<"contain" | "cover">("contain");
  const [quality, setQuality] = useState(25000);

  return (
    <div className="flex h-full min-h-0 flex-col bg-canvas p-6">
      <div className="min-h-0 flex-1 overflow-hidden bg-black">
        <Player
          url="https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8"
          volume={volume}
          onVolumeChange={setVolume}
          danmakuEnabled={danmaku}
          onToggleDanmaku={() => setDanmaku((value) => !value)}
          fit={fit}
          onToggleFit={() => setFit((value) => (value === "contain" ? "cover" : "contain"))}
          quality={{
            value: quality,
            options: [
              {
                value: 25000,
                label: "2K 原画（高帧率）",
                hint: "HEVC",
                disabled: true,
              },
              { value: 10000, label: "1080P 高码率（高帧率）", hint: "H.264 · 15100 kbps" },
              { value: 400, label: "1080P 蓝光", hint: "H.264 · 4000 kbps" },
              { value: 250, label: "720P 超清", hint: "H.264 · 2000 kbps" },
              { value: 150, label: "高清", hint: "H.264 · 900 kbps" },
              { value: 80, label: "流畅", hint: "H.264 · 500 kbps" },
              { value: 40000, label: "最高可用", hint: "源码率" },
            ],
            actual: "1080P 高码率（高帧率）",
            actualShort: "1080P 高码率",
            target: "2K 原画（高帧率）",
            relation: "lower",
            reasonText: "此设备无法播放所选的 2K 视频。",
            codec: "H.264",
            format: "FLV",
            onChange: setQuality,
          }}
          lines={{
            value: "line-1",
            options: [
              { value: null, label: "自动" },
              { value: "line-1", label: "线路 1" },
              { value: "line-2", label: "线路 2", disabled: true },
              { value: "line-3", label: "线路 3" },
            ],
            actual: "线路 2",
            fallbackText: "偏好线路暂时无法提供所选画质，当前使用线路 2。",
            onChange: () => undefined,
          }}
        />
      </div>
    </div>
  );
}
