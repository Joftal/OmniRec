import { pad } from "../recording/recordingTime.ts";

export function taskEventCsvFilename(now: Date): string {
  const stamp = [now.getFullYear(), pad(now.getMonth() + 1), pad(now.getDate())].join("-");
  return `omnirec-events-${stamp}.csv`;
}
