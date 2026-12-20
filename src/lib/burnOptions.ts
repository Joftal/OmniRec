import type { BurnOptions } from "./bindings/BurnOptions";
import type { Settings } from "./ipc";

export const BURN_CRF_MIN = 18;
export const BURN_CRF_MAX = 28;

export const BURN_RESOLUTION_OPTIONS = [
  { value: "source", labelKey: "burn.resolutionSource" },
  { value: "2160p", labelKey: "burn.resolution4k" },
  { value: "1440p", labelKey: "burn.resolution2k" },
  { value: "1080p", labelKey: "burn.resolution1080" },
  { value: "720p", labelKey: "burn.resolution720" },
  { value: "480p", labelKey: "burn.resolution480" },
] as const;

export const BURN_PRESET_OPTIONS = [
  { value: "veryfast", labelKey: "burn.presetVeryfast" },
  { value: "fast", labelKey: "burn.presetFast" },
  { value: "medium", labelKey: "burn.presetMedium" },
  { value: "slow", labelKey: "burn.presetSlow" },
] as const;

export const BURN_AUDIO_OPTIONS = [
  { value: "aac192", labelKey: "burn.audioAac192" },
  { value: "aac128", labelKey: "burn.audioAac128" },
  { value: "copy", labelKey: "burn.audioCopy" },
  { value: "none", labelKey: "burn.audioNone" },
] as const;

export const DEFAULT_BURN_OPTIONS: BurnOptions = {
  resolution: "source",
  crf: 20,
  preset: "medium",
  audio: "aac192",
};

export function burnOptionsFromSettings(settings: Settings): BurnOptions {
  return sanitizeBurnOptions({
    resolution: settings.burnResolution,
    crf: settings.burnCrf,
    preset: settings.burnPreset,
    audio: settings.burnAudio,
  });
}

export function sanitizeBurnOptions(options: BurnOptions): BurnOptions {
  const resolution = BURN_RESOLUTION_OPTIONS.some((item) => item.value === options.resolution)
    ? options.resolution
    : DEFAULT_BURN_OPTIONS.resolution;
  const preset = BURN_PRESET_OPTIONS.some((item) => item.value === options.preset)
    ? options.preset
    : DEFAULT_BURN_OPTIONS.preset;
  const audio = BURN_AUDIO_OPTIONS.some((item) => item.value === options.audio)
    ? options.audio
    : DEFAULT_BURN_OPTIONS.audio;
  const crf = Number.isFinite(options.crf)
    ? Math.min(BURN_CRF_MAX, Math.max(BURN_CRF_MIN, Math.round(options.crf)))
    : DEFAULT_BURN_OPTIONS.crf;
  return { resolution, crf, preset, audio };
}
