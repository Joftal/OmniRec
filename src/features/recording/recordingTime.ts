export function pad(value: number): string {
  return String(value).padStart(2, "0");
}

function clock(seconds: number): string {
  const total = Math.max(0, Math.floor(seconds));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  return (h > 0 ? h + ":" : "") + pad(m) + ":" + pad(s);
}

// 实时进度只显示已录到的完整秒。文件时长按秒四舍五入。
export function clockMs(ms: number): string {
  return Number.isFinite(ms) ? clock(ms / 1000) : "—";
}

export function recordedClock(ms: number): string {
  return Number.isFinite(ms) ? clock(Math.round(ms / 1000)) : "—";
}

export function dateTimeParts(seconds: number | null | undefined) {
  if (!seconds) return null;
  const date = new Date(seconds * 1000);
  if (!Number.isFinite(date.getTime())) return null;
  return {
    date: [date.getFullYear(), pad(date.getMonth() + 1), pad(date.getDate())].join("-"),
    time: [pad(date.getHours()), pad(date.getMinutes()), pad(date.getSeconds())].join(":"),
  };
}

export function datetime(seconds: number | null | undefined): string {
  const parts = dateTimeParts(seconds);
  return parts ? parts.date + " " + parts.time : "—";
}
