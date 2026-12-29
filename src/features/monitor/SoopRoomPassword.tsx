import { useEffect, useRef, useState } from "react";
import { useNotify } from "../../lib/notify";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { Button, cx, fieldClass } from "../../components/ui/Controls";
import { soopRoomPassword, soopRoomPasswordStatus, type RoomRecord } from "../../lib/ipc";
import {
  formatSoopRoomPasswordError,
  soopRoomPasswordDescriptionKey,
  soopRoomPasswordOutcomeWarningKey,
  soopRoomPasswordStatusCopyKey,
} from "../../lib/soopRoomPassword";

export function SoopRoomPassword({room, close, granted, manual = false, watching = false}: {
  room: RoomRecord;
  close: () => void;
  granted?: () => void;
  manual?: boolean;
  watching?: boolean;
}) {
  const { t } = useTranslation();
  const translate = (key: string, params?: Record<string, string>) => (params ? t(key, params) : t(key));
  const notify = useNotify();
  const field = useRef<HTMLInputElement>(null);
  const [remember, setRemember] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [status, setStatus] = useState<Awaited<ReturnType<typeof soopRoomPasswordStatus>>>();
  useEffect(() => {
    let current = true;
    void soopRoomPasswordStatus(room.id)
      .then(value => { if (current) setStatus(value); })
      .catch(e => { if (current) setError(formatSoopRoomPasswordError(e, translate)); });
    return () => { current = false; };
  }, [room.id, t]);
  const submit = async (action: "forget" | "verify" | "resume") => {
    if (busy || (action === "verify" && !field.current?.value)) return;
    setBusy(true);
    setError("");
    try {
      const result = soopRoomPassword(room.id, action === "verify" ? field.current!.value : null,
        action === "verify" && remember, manual, action === "resume", watching);
      if (field.current) field.current.value = "";
      const outcome = await result;
      const warningKey = soopRoomPasswordOutcomeWarningKey(outcome);
      if (warningKey) notify.warning(t(warningKey));
      close();
      if (action !== "forget") granted?.();
    } catch (e) {
      setError(formatSoopRoomPasswordError(e, translate));
      if (action === "resume") {
        setStatus(await soopRoomPasswordStatus(room.id).catch(() => undefined));
      }
    } finally {
      setBusy(false);
    }
  };
  const statusCopyKey = soopRoomPasswordStatusCopyKey(status);
  return <Dialog open onOpenChange={open => { if (!open && !busy) close(); }}>
    <DialogContent size="sm" title={t("soop.room") + " · " + (room.hostName || room.roomKey)}
      description={t(soopRoomPasswordDescriptionKey(watching, room))}>
      <form className="space-y-4" autoComplete="off"
        onSubmit={event => {event.preventDefault(); void submit("verify");}}>
        {status === "suspended" ? <div className="space-y-2 text-caption text-warn">
          <p>{t("soop.roomSuspended")}</p>
          <Button type="button" variant="secondary" disabled={busy}
            onClick={() => void submit("resume")}>{t("soop.roomResume")}</Button>
        </div> : statusCopyKey && <p className="text-caption text-ink">
          {t(statusCopyKey)}
        </p>}
        <input ref={field} aria-label={t("soop.room")} type="password" required
          className={cx(fieldClass("md"), "block w-full")} autoComplete="off" disabled={busy}/>
        <Checkbox label={t("soop.roomRemember")} checked={remember} disabled={busy}
          onCheckedChange={value => setRemember(value === true)}/>
        {error && <p role="alert" className="text-caption text-rec">{error}</p>}
        <div className="flex items-center justify-end gap-2">
          {status && status !== "none" && <Button type="button" className="mr-auto" variant="ghost" disabled={busy}
            onClick={() => void submit("forget")}>{t("soop.roomForget")}</Button>}
          <Button type="button" variant="secondary" disabled={busy} onClick={close}>{t("account.cancel")}</Button>
          <Button type="submit" variant="primary" loading={busy} disabled={busy}>{t("soop.roomSubmit")}</Button>
        </div>
      </form>
    </DialogContent>
  </Dialog>;
}
