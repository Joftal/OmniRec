import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Eye, EyeOff } from "lucide-react";
import { Button, fieldClass } from "../../components/ui/Controls";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { credentialsList, describeError, openUrl, roomsList, viewSlots, soopCancelLogin, soopLogin, type CredentialInfo } from "../../lib/ipc";

export function SoopAccountImpact() {
  const { t } = useTranslation();
  const [detail, setDetail] = useState("");
  useEffect(() => {
    let active = true;
    void Promise.all([roomsList(), viewSlots()]).then(([rooms, slots]) => {
      if (!active) return;
      const soop = rooms.filter(v => v.room.platform === "soop");
      const ids = new Set(soop.map(v => v.room.id));
      const watching = slots.filter(s => ids.has(s.roomId));
      const recording = soop.filter(v => v.recording || v.recordingTransition === "starting");
      const affected = new Set([...watching.map(s => s.roomId), ...recording.map(v => v.room.id)]);
      const names = soop.filter(v => affected.has(v.room.id)).map(v => v.room.hostName || v.room.roomKey);
      if (names.length) setDetail(t("soop.impact", {
        rooms: names.length, views: watching.length, recordings: recording.length, names: names.join(" · "),
      }));
    }).catch(() => { if (active) setDetail(t("soop.impactUnknown")); });
    return () => { active = false; };
  }, [t]);
  return <div role="status" className="space-y-1 text-caption text-warn">
    <p>{t("soop.changeHint")}</p>
    {detail && <p className="max-h-24 overflow-auto break-words">{detail}</p>}
  </div>;
}

export function SoopSignInDialog({ close, onSuccess }: { close: () => void; onSuccess: () => void }) {
  const { t } = useTranslation();
  const [current, setCurrent] = useState<string>();
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    void credentialsList().then(accounts => {
      if (active) setCurrent(accounts.find(a => a.platform === "soop")?.uid ?? "");
    }).catch(e => { if (active) setError(describeError(e)); });
    return () => { active = false; };
  }, []);
  return <Dialog open onOpenChange={open => { if (!open) close(); }}>
    <DialogContent size="sm" title={t("account.modalSignInTitle", {name: "SOOP"})} description={t("soop.hint")}>
      {error && <p role="alert" className="text-caption text-rec">{error}</p>}
      {current !== undefined && <SoopSignIn current={current} close={close} onSuccess={() => {
        close();
        onSuccess();
      }}/>}
    </DialogContent>
  </Dialog>;
}

export function SoopSignIn({ current, close, onSuccess }: {
  current?: string;
  close: () => void;
  onSuccess: (info: CredentialInfo) => void;
}) {
  const { t } = useTranslation();
  const [username, setUsername] = useState(current ?? "");
  const [remember, setRemember] = useState(false);
  const [saveFailed, setSaveFailed] = useState(false);
  const [shown, setShown] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const input = useRef<HTMLInputElement>(null);
  const pending = useRef(false);
  const [verification, setVerification] = useState<"offer" | "required" | "waiting" | "return" | null>(null);
  const deadline = useRef(0);
  const expire = () => {
    deadline.current = 0;
    setVerification(null);
    setError(t("soop.verificationTimeout"));
    if (input.current) input.current.value = "";
  };
  useEffect(() => {
    if (verification !== "waiting" && verification !== "return") return;
    const timer = window.setTimeout(expire, Math.max(0, deadline.current - Date.now()));
    if (verification === "return") input.current?.focus();
    return () => window.clearTimeout(timer);
  }, [verification]);
  const startVerification = async () => {
    if (input.current) input.current.value = "";
    setShown(false);
    setError("");
    deadline.current = Date.now() + 5 * 60_000;
    setVerification("waiting");
    try {
      await openUrl("https://www.sooplive.com/");
    } catch (e) {
      if (deadline.current) {
        setVerification("offer");
        setError(describeError(e));
      }
    }
  };
  useEffect(() => () => {
    if (pending.current) {
      pending.current = false;
      void soopCancelLogin().catch(() => {});
    }
  }, []);
  return (
    <form className="space-y-4" autoComplete="off" onSubmit={async (event) => {
      event.preventDefault();
      if (pending.current || !username.trim() || !input.current?.value) return;
      if (verification === "waiting") return;
      if (verification === "return" && Date.now() >= deadline.current) return expire();
      deadline.current = 0;
      setVerification(null);
      pending.current = true;
      setBusy(true);
      setSaveFailed(false);
      setError("");
      const result = soopLogin(username.trim(), input.current.value, remember);
      input.current.value = "";
      setShown(false);
      try {
        const saved = await result;
        if (pending.current) onSuccess(saved);
      } catch (e) {
        if (pending.current) {
          const code = (e as {code?: string})?.code;
          if (code === "soop_storage_capacity") {
            setRemember(false);
            setError(t("soop.storageCapacity"));
          } else if (code === "soop_remember_failed") {
            setSaveFailed(true);
            setError(t(current ? "soop.keepBinding" : "soop.notBound"));
          } else if (code === "soop_challenge") setVerification("required");
          else {
            if (code === "soop_verification") setVerification("offer");
            setError(describeError(e));
          }
        }
      } finally {
        if (pending.current) setBusy(false);
        pending.current = false;
      }
    }}>
      <label className="block space-y-1.5 text-body text-ink">
        <span>{t("soop.username")}</span>
        <input required pattern=".*\S.*" autoCapitalize="off" autoCorrect="off" spellCheck={false}
          className={fieldClass("md")} disabled={busy} value={username}
          onChange={event => { setUsername(event.target.value); setSaveFailed(false); setVerification(null); setError(""); }}
          readOnly={verification === "waiting" || verification === "return"} />
      </label>
      <div className="space-y-1.5 text-body text-ink">
        <label htmlFor="soop-pass">{t("soop.password")}</label>
        <div className="flex items-center gap-2">
          <input required id="soop-pass" autoComplete="off" autoCapitalize="off" autoCorrect="off"
            spellCheck={false} type={shown ? "text" : "password"} className={fieldClass("md")}
            ref={input} disabled={busy || verification === "waiting"} />
          <Button type="button" variant="ghost" aria-label={t("soop.reveal")}
            aria-pressed={shown} onClick={() => setShown(!shown)} disabled={busy}>
            {shown ? <EyeOff size={16}/> : <Eye size={16}/>}
          </Button>
        </div>
      </div>
      <Checkbox label={t("soop.remember")} description={t("soop.rememberHint")}
        checked={remember} onCheckedChange={v => setRemember(v === true)} disabled={busy}/>
      {current && username.trim() !== current && <SoopAccountImpact/>}
      {error && <p role="alert" className="text-caption text-rec">{error}</p>}
      {saveFailed && remember && <Button type="button" variant="secondary" onClick={() => {
        setRemember(false);
        setError(t("soop.retryWithoutSaving"));
        input.current?.focus();
      }}>{t("soop.disableRemember")}</Button>}
      {verification && <div role="status" className="space-y-2 text-caption text-muted">
        {verification === "waiting" ? <>
          <p>{t("soop.verificationWaiting")}</p>
          <Button type="button" variant="secondary" onClick={() => {
            if (Date.now() >= deadline.current) expire();
            else setVerification("return");
          }}>{t("soop.verificationDone")}</Button>
        </> : verification === "return" ? <p>{t("soop.verificationReturn")}</p> : <>
          {verification === "required" && <p>{t("soop.verificationRequired")}</p>}
          <Button type="button" variant="secondary" onClick={() => void startVerification()}>
            {t("soop.verificationOpen")}
          </Button>
        </>}
      </div>}
      <div className="flex justify-end gap-2">
        <Button type="button" variant="ghost" onClick={close}>{t("account.cancel")}</Button>
        <Button type="submit" variant="primary" loading={busy} disabled={busy || verification === "waiting"}>{t("soop.submit")}</Button>
      </div>
    </form>
  );
}
