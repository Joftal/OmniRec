import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button, cx, fieldClass } from "../../components/ui/Controls";
import { SelectMenu } from "../../components/ui/SelectMenu";
import InfoTip from "../../components/ui/InfoTip";
import type { RoomRecord } from "../../lib/bindings/RoomRecord";
import { useNotify } from "../../lib/notify";
import {
  parseTags,
  toRulesInput,
  diffRoomRules,
  isExcludeOnlyTitleRules,
  resolveEffectiveRoomSplit,
  MAX_ROOM_TAGS,
  type GlobalSplitDefaults,
} from "./roomRuleInput";
import { observeRoomRules, patchRoomRules } from "./roomRulesSync";

const inputClass = cx(fieldClass("md"), "w-full px-2");

type NotifyChoice = "inherit" | "on" | "off";

const toChoice = (value: boolean | null): NotifyChoice =>
  value === null ? "inherit" : value ? "on" : "off";
const fromChoice = (value: NotifyChoice): boolean | null =>
  value === "inherit" ? null : value === "on";

function toOptionalNumber(value: string): number | null {
  const trimmed = value.trim();
  if (!trimmed) return null;
  const parsed = Number(trimmed);
  if (!Number.isFinite(parsed)) return null;
  return Math.max(0, Math.round(parsed));
}

export default function RoomRules({
  room,
  busy,
  globalSplit,
}: {
  room: RoomRecord;
  busy: boolean;
  /** 全局时长/大小默认值；未知时只保留静态提示，不猜测实际生效规则。 */
  globalSplit?: GlobalSplitDefaults | null;
}) {
  const { t } = useTranslation();
  const notify = useNotify();
  const [note, setNote] = useState(room.note);
  const [tags, setTags] = useState(room.tags);
  const [titleInclude, setTitleInclude] = useState(room.titleInclude ?? "");
  const [titleExclude, setTitleExclude] = useState(room.titleExclude ?? "");
  const [splitDuration, setSplitDuration] = useState(
    room.splitMaxDurationSec === null ? "" : String(room.splitMaxDurationSec),
  );
  const [splitSize, setSplitSize] = useState(
    room.splitMaxSizeMb === null ? "" : String(room.splitMaxSizeMb),
  );
  const [notifyLive, setNotifyLive] = useState<NotifyChoice>(toChoice(room.notifyLive));
  const [notifyError, setNotifyError] = useState<NotifyChoice>(toChoice(room.notifyError));
  const [saving, setSaving] = useState(false);
  const [open, setOpen] = useState(true);

  useEffect(() => {
    observeRoomRules(room);
  }, [room]);

  const save = async () => {
    if (saving || busy) return;
    const parsedTags = parseTags(tags);
    if (parsedTags.length > MAX_ROOM_TAGS) {
      notify.warning(t("monitor.tagLimit", { max: MAX_ROOM_TAGS }));
      return;
    }
    setSaving(true);
    try {
      const normalizedTags = parsedTags.join(", ");
      const nextRules = {
        ...toRulesInput(room),
        note: note.trim(),
        tags: normalizedTags,
        titleInclude: titleInclude.trim() || null,
        titleExclude: titleExclude.trim() || null,
        splitMaxDurationSec: toOptionalNumber(splitDuration),
        splitMaxSizeMb: toOptionalNumber(splitSize),
        notifyLive: fromChoice(notifyLive),
        notifyError: fromChoice(notifyError),
      };
      const patch = diffRoomRules(toRulesInput(room), nextRules);
      if (Object.keys(patch).length > 0) {
        await patchRoomRules(room, patch);
      }
      setTags(normalizedTags);
      notify.success(t("monitor.rulesSaved"));
    } catch (err) {
      notify.error(err);
    } finally {
      setSaving(false);
    }
  };

  const notifyOptions = [
    { value: "inherit", label: t("monitor.inherit") },
    { value: "on", label: t("monitor.enabled") },
    { value: "off", label: t("monitor.disabled") },
  ];
  const excludeOnly = isExcludeOnlyTitleRules({ titleInclude, titleExclude });
  const effectiveSplit = globalSplit
    ? resolveEffectiveRoomSplit(
        {
          splitMaxDurationSec: toOptionalNumber(splitDuration),
          splitMaxSizeMb: toOptionalNumber(splitSize),
        },
        globalSplit,
      )
    : null;
  const splitDurationLabel = effectiveSplit
    ? effectiveSplit.durationSec > 0
      ? t("monitor.splitEffectiveSeconds", { n: effectiveSplit.durationSec })
      : t("monitor.splitEffectiveUnlimited")
    : "";
  const splitSizeLabel = effectiveSplit
    ? effectiveSplit.sizeMb > 0
      ? t("monitor.splitEffectiveSize", { n: effectiveSplit.sizeMb })
      : t("monitor.splitEffectiveUnlimited")
    : "";

  return (
    <details
      className="group mt-5"
      open={open}
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary className="focus-ring flex cursor-pointer list-none items-center gap-1.5 rounded-ctl text-caption font-medium text-muted [&::-webkit-details-marker]:hidden">
        {t("monitor.rulesTitle")}
        <svg
          width="12"
          height="12"
          viewBox="0 0 16 16"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.5"
          className="ml-auto transition-transform group-open:rotate-180"
          aria-hidden
        >
          <path d="m4 6 4 4 4-4" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      </summary>
      <div className="mt-2 space-y-2.5 rounded-card border border-line p-3">
        <label className="block">
          <span className="mb-1 flex items-center gap-1 text-caption text-faint">
            {t("monitor.note")}
            <InfoTip content={t("monitor.tip.note")} />
          </span>
          <textarea
            value={note}
            onChange={(event) => setNote(event.target.value)}
            rows={2}
            placeholder={t("monitor.notePlaceholder")}
            className={cx(inputClass, "h-auto min-h-[52px] resize-y py-1.5 leading-4")}
          />
        </label>

        <label className="block">
          <span className="mb-1 flex items-center gap-1 text-caption text-faint">
            {t("monitor.tags")}
            <InfoTip content={t("monitor.tip.tags")} />
          </span>
          <input
            value={tags}
            onChange={(event) => setTags(event.target.value)}
            placeholder={t("monitor.tagsPlaceholder")}
            className={inputClass}
          />
        </label>

        <div className="grid grid-cols-2 gap-2">
          <label className="block">
            <span className="mb-1 flex items-center gap-1 text-caption text-faint">
              {t("monitor.titleInclude")}
              <InfoTip content={t("monitor.tip.titleInclude")} />
            </span>
            <input
              value={titleInclude}
              onChange={(event) => setTitleInclude(event.target.value)}
              placeholder={t("monitor.keywordPlaceholder")}
              className={inputClass}
            />
          </label>
          <label className="block">
            <span className="mb-1 flex items-center gap-1 text-caption text-faint">
              {t("monitor.titleExclude")}
              <InfoTip content={t("monitor.tip.titleExclude")} />
            </span>
            <input
              value={titleExclude}
              onChange={(event) => setTitleExclude(event.target.value)}
              placeholder={t("monitor.keywordPlaceholder")}
              className={inputClass}
            />
          </label>
        </div>

        {excludeOnly ? (
          <div
            role="note"
            className="flex items-start gap-2 rounded-ctl border border-warn/30 bg-warn/10 px-2.5 py-2 text-caption leading-4 text-warn"
          >
            <svg
              width="13"
              height="13"
              viewBox="0 0 16 16"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.5"
              className="mt-0.5 shrink-0"
              aria-hidden
            >
              <path d="M8 1.9 14.2 13H1.8L8 1.9Z" strokeLinejoin="round" />
              <path d="M8 6.1v3.2M8 11.2v.1" strokeLinecap="round" />
            </svg>
            <span className="min-w-0 flex-1">{t("monitor.titleExcludeOnlyWarning")}</span>
          </div>
        ) : null}
        <p className="text-caption leading-4 text-faint">{t("monitor.titleRulesHint")}</p>

        <div className="grid grid-cols-2 gap-2">
          <label className="block">
            <span className="mb-1 flex items-center gap-1 text-caption text-faint">
              {t("monitor.splitDuration")}
              <InfoTip content={t("monitor.tip.splitDuration")} />
            </span>
            <input
              type="number"
              min={0}
              value={splitDuration}
              onChange={(event) => setSplitDuration(event.target.value)}
              placeholder={t("monitor.inherit")}
              className={inputClass}
            />
          </label>
          <label className="block">
            <span className="mb-1 flex items-center gap-1 text-caption text-faint">
              {t("monitor.splitSize")}
              <InfoTip content={t("monitor.tip.splitSize")} />
            </span>
            <input
              type="number"
              min={0}
              value={splitSize}
              onChange={(event) => setSplitSize(event.target.value)}
              placeholder={t("monitor.inherit")}
              className={inputClass}
            />
          </label>
        </div>

        {effectiveSplit ? (
          <div className="space-y-1 rounded-ctl border border-line bg-canvas/60 px-2.5 py-2 text-caption leading-4">
            <p className="text-muted">
              {t("monitor.splitEffectiveSummary", {
                duration: splitDurationLabel,
                size: splitSizeLabel,
              })}
            </p>
            <p className={effectiveSplit.blocksAutoMerge ? "text-warn" : "text-faint"}>
              {t(
                effectiveSplit.blocksAutoMerge
                  ? "monitor.splitAutoMergeManual"
                  : "monitor.splitAutoMergeEligible",
              )}
            </p>
          </div>
        ) : null}

        <div className="grid grid-cols-2 gap-2">
          <div>
            <span className="mb-1 flex items-center gap-1 text-caption text-faint">
              {t("monitor.notifyLive")}
              <InfoTip content={t("monitor.tip.notifyLive")} />
            </span>
            <SelectMenu
              value={notifyLive}
              size="sm"
              onChange={(value) => setNotifyLive(value as NotifyChoice)}
              options={notifyOptions}
              className="w-full justify-between"
            />
          </div>
          <div>
            <span className="mb-1 flex items-center gap-1 text-caption text-faint">
              {t("monitor.notifyError")}
              <InfoTip content={t("monitor.tip.notifyError")} />
            </span>
            <SelectMenu
              value={notifyError}
              size="sm"
              onChange={(value) => setNotifyError(value as NotifyChoice)}
              options={notifyOptions}
              className="w-full justify-between"
            />
          </div>
        </div>

        <p className="text-caption leading-4 text-faint">{t("monitor.splitTitleHint")}</p>
        <p className="text-caption leading-4 text-faint">{t("monitor.rulesHint")}</p>

        <div className="flex justify-end pt-0.5">
          <Button
            size="sm"
            variant="secondary"
            loading={saving}
            disabled={busy}
            onClick={() => void save()}
          >
            {saving ? t("monitor.rulesSaving") : t("monitor.rulesSave")}
          </Button>
        </div>
      </div>
    </details>
  );
}
