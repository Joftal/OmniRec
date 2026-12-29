import { describeError, type ErrorTranslator } from "./describeError.ts";

export type SoopRoomPasswordStatus = "saved" | "temporary" | "locked" | "suspended" | "none";
export type SoopRoomPasswordOutcome = "ok" | "temporary_only" | "cleanup_pending";

export function isSoopRoomPasswordErrorCode(code: unknown): boolean {
  return code === "soop_room_password" || code === "soop_room_password_invalid";
}

export function soopRoomPasswordDescriptionKey(
  watching: boolean,
  room: { autoRecord: boolean; monitorPaused: boolean },
): "soop.watchFirst" | "soop.roomHint" {
  return watching && room.autoRecord && !room.monitorPaused ? "soop.watchFirst" : "soop.roomHint";
}

export function soopRoomPasswordStatusCopyKey(
  status: SoopRoomPasswordStatus | undefined,
): "soop.roomSuspended" | "soop.roomLocked" | "soop.roomSaved" | "soop.roomTemporary" | null {
  switch (status) {
    case "suspended":
      return "soop.roomSuspended";
    case "locked":
      return "soop.roomLocked";
    case "saved":
      return "soop.roomSaved";
    case "temporary":
      return "soop.roomTemporary";
    default:
      return null;
  }
}

export function soopRoomPasswordOutcomeWarningKey(
  outcome: SoopRoomPasswordOutcome,
): "soop.roomSaveFailed" | "soop.roomCleanupFailed" | null {
  if (outcome === "temporary_only") return "soop.roomSaveFailed";
  if (outcome === "cleanup_pending") return "soop.roomCleanupFailed";
  return null;
}

export function formatSoopRoomPasswordError(
  err: unknown,
  t: ErrorTranslator,
): string {
  const code =
    typeof err === "object" && err !== null && "code" in err
      ? (err as { code?: unknown }).code
      : null;
  if (code === "soop_room_password") return t("soop.roomPasswordRequired");
  return describeError(err, { t });
}
