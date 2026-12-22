import { ChevronLeft, ChevronRight } from "lucide-react";
import { useEffect, useRef, useState, type CSSProperties } from "react";
import { useTranslation } from "react-i18next";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { Button, Segmented, cx } from "../../components/ui/Controls";
import { SelectMenu } from "../../components/ui/SelectMenu";
import { useWatchPrefs } from "../../lib/watchPrefs";
import type { ColumnSettings } from "./columnChat";
import { activateFocusTrap } from "../../lib/focusTrap";
import { shouldCloseDanmakuPanelOnEscape } from "./danmakuPanel";
import DanmakuFontPreview from "./DanmakuFontPreview";
import {
  flushPendingDanmakuSave,
  snapArea,
  useDanmakuPrefs,
  type DanmakuFontFamily,
  type DanmakuOutline,
  type DanmakuScMode,
  type DanmakuScSide,
} from "../../lib/danmakuPrefs";

type RangeProps = {
  value: number;
  min: number;
  max: number;
  step: number;
  label: string;
  onChange: (value: number) => void;
};

function PanelRange({ value, min, max, step, label, onChange }: RangeProps) {
  const progress = max > min ? ((value - min) / (max - min)) * 100 : 0;
  return (
    <div className="hv-range dm-settings__range">
      <input
        type="range"
        min={min}
        max={max}
        step={step}
        value={value}
        aria-label={label}
        onChange={(event) => onChange(Number(event.target.value))}
        className="hv-range__input"
        style={{ "--progress": `${progress}%` } as CSSProperties}
      />
    </div>
  );
}

type SliderRowProps = Omit<RangeProps, "label"> & {
  label: string;
  valueLabel: string;
};

function SliderRow({ label, valueLabel, ...range }: SliderRowProps) {
  return (
    <div className="dm-settings__row">
      <span className="dm-settings__label">{label}</span>
      <PanelRange {...range} label={label} />
      <span className="dm-settings__value">{valueLabel}</span>
    </div>
  );
}

const FONT_OPTIONS: { value: DanmakuFontFamily; labelKey: string }[] = [
  { value: "sans", labelKey: "watch.danmakuFontSans" },
  { value: "serif", labelKey: "watch.danmakuFontSerif" },
  { value: "kai", labelKey: "watch.danmakuFontKai" },
];

const OUTLINE_OPTIONS: { value: DanmakuOutline; labelKey: string }[] = [
  { value: "heavy", labelKey: "watch.danmakuOutlineHeavy" },
  { value: "outline", labelKey: "watch.danmakuOutlineOutline" },
  { value: "shadow45", labelKey: "watch.danmakuOutlineShadow" },
];

const AREA_OPTIONS = [
  { key: "1", labelKey: "watch.danmakuAreaQuarter" },
  { key: "2", labelKey: "watch.danmakuAreaHalf" },
  { key: "3", labelKey: "watch.danmakuAreaThreeQuarter" },
  { key: "4", labelKey: "watch.danmakuAreaFull" },
] as const;

const SC_MODE_OPTIONS: { key: DanmakuScMode; labelKey: string }[] = [
  { key: "scroll", labelKey: "watch.danmakuScScroll" },
  { key: "card", labelKey: "watch.danmakuScCard" },
];

const SC_SIDE_OPTIONS: { key: DanmakuScSide; labelKey: string }[] = [
  { key: "left", labelKey: "watch.danmakuScLeft" },
  { key: "right", labelKey: "watch.danmakuScRight" },
];

type Props = {
  /** session：播放器临时覆盖；global：设置页全局默认。 */
  scope?: "session" | "global";
  /** 嵌在设置页里时不要伪装成 modal dialog。 */
  embedded?: boolean;
  identityPending?: boolean;
  column?: ColumnSettings;
  /** 全屏容器：传给内部 SelectMenu Portal，避免被浏览器 Top Layer 盖住。 */
  portalContainer?: HTMLElement | null;
  /** 非嵌入的浮层面板：Escape 关闭时通知外层收起，不能在剧院/全屏里死锁。 */
  onClose?: () => void;
};

const SINGLE_PLACEMENTS = ["right", "inside"] as const;

function PlacementControls(column: ColumnSettings) {
  const { t } = useTranslation();
  const contrast = useWatchPrefs(state => state.chatContrast);
  const setContrast = useWatchPrefs(state => state.setChatContrast);
  if (column.single) {
    const current = column.inside ? "inside" : "right";
    return (
      <>
        <div className="dm-settings__block">
          <div className="dm-settings__field-label">{t("watch.columnChat.singlePlacement")}</div>
          <Segmented fullWidth ariaLabel={t("watch.columnChat.singlePlacement")} value={current}
            onChange={(next) => column.onSinglePlacement?.(next)} items={SINGLE_PLACEMENTS.map(key => ({
              key, label: t(`watch.columnChat.${key}`),
            }))} />
        </div>
        {column.inside && (
          <div className="dm-settings__block">
            <div className="dm-settings__field-label">{t("watch.columnChat.contrastSingle")}</div>
            <Segmented fullWidth ariaLabel={t("watch.columnChat.contrastSingle")} value={contrast}
              onChange={setContrast} items={(["light", "standard", "strong"] as const).map(key => ({
                key, label: t(`watch.columnChat.${key}`),
              }))} />
            <div className="column-sample" data-contrast={contrast}><span>{t("watch.columnChat.sample")}</span></div>
          </div>
        )}
      </>
    );
  }
  return (
    <>
      <div className="dm-settings__block">
        <div className="dm-settings__field-label">{t("watch.columnChat.placement")}</div>
        <Segmented fullWidth ariaLabel={t("watch.columnChat.placement")} value={column.placement}
          onChange={column.onPlacement} items={(["auto", "inside", "below"] as const).map(key => ({
            key, label: t(`watch.columnChat.${key}`),
          }))} />
      </div>
      {column.inside && (
        <div className="dm-settings__block">
          <div className="dm-settings__field-label">{t("watch.columnChat.contrast")}</div>
          <Segmented fullWidth ariaLabel={t("watch.columnChat.contrast")} value={contrast}
            onChange={setContrast} items={(["light", "standard", "strong"] as const).map(key => ({
              key, label: t(`watch.columnChat.${key}`),
            }))} />
          <div className="column-sample" data-contrast={contrast}><span>{t("watch.columnChat.sample")}</span></div>
        </div>
      )}
    </>
  );
}

export default function DanmakuSettingsPanel({
  scope = "session",
  embedded = false,
  identityPending = false,
  column,
  portalContainer = null,
  onClose,
}: Props) {
  const { t } = useTranslation();
  const prefs = useDanmakuPrefs();
  const [advanced, setAdvanced] = useState(false);
  const panelRef = useRef<HTMLElement | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  // 浮层面板：接管焦点循环、Escape 关闭与关闭后的焦点归还；Escape 在捕获阶段
  // 消费并阻止传播，保证剧院/全屏本身不会跟着退出或形成死锁。
  useEffect(() => {
    if (embedded) return;
    const panel = panelRef.current;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    panel?.focus({ preventScroll: true });
    const trap = panel ? activateFocusTrap(panel, null) : null;
    const onKeyDown = (event: KeyboardEvent) => {
      if (!onCloseRef.current) return;
      if (!shouldCloseDanmakuPanelOnEscape(event, panel)) return;
      event.preventDefault();
      event.stopPropagation();
      if (typeof event.stopImmediatePropagation === "function") event.stopImmediatePropagation();
      onCloseRef.current();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      trap?.();
      const active = document.activeElement;
      const restore =
        !active || active === document.body || (panel ? panel.contains(active) : false);
      if (restore && previous?.isConnected) previous.focus({ preventScroll: true });
    };
  }, [embedded]);
  useEffect(
    () => (scope === "global" ? () => flushPendingDanmakuSave() : undefined),
    [scope],
  );
  const apply = (patch: Parameters<typeof prefs.set>[0]) => {
    if (scope === "global") prefs.setGlobal(patch);
    else prefs.set(patch);
  };
  const reset = scope === "global" ? prefs.resetGlobal : prefs.resetOverride;

  const saveError = scope === "global" && prefs.saveError ? (
    <div role="alert" className="flex items-center gap-2 px-3 py-2 text-body text-rec">
      <span>{t("settings.saveFailed")} · {prefs.saveError}</span>
      <button type="button" className="focus-ring underline" onClick={() => prefs.retrySave()}>
        {t("media.retry")}
      </button>
    </div>
  ) : null;

  if (column?.inside) {
    return (
      <section ref={panelRef} tabIndex={-1} className="dm-settings outline-none" role="dialog"
        aria-label={t("watch.danmakuSettings")}>
        <div className="dm-settings__body">
          <PlacementControls {...column} />
        </div>
      </section>
    );
  }

  if (advanced) {
    return (
      <section
        ref={panelRef}
        tabIndex={embedded ? undefined : -1}
        className={cx("dm-settings outline-none", embedded && "dm-settings--embedded")}
        role={embedded ? "group" : "dialog"}
        aria-label={t("watch.danmakuAdvancedTitle")}
      >
        <button
          type="button"
          className="dm-settings__header"
          onClick={() => setAdvanced(false)}
        >
          <ChevronLeft size={16} strokeWidth={1.8} aria-hidden />
          <span>{t("watch.danmakuAdvancedTitle")}</span>
        </button>

        {saveError}
        <div className="dm-settings__advanced">
          <div className="dm-settings__block">
            <div className="dm-settings__field-label">{t("watch.danmakuFontFamily")}</div>
            <div className="dm-settings__font-row">
              <SelectMenu
                value={prefs.fontFamily}
                ariaLabel={t("watch.danmakuFontFamily")}
                options={FONT_OPTIONS.map((option) => ({
                  value: option.value,
                  label: t(option.labelKey),
                }))}
                onChange={(value) =>
                  apply({ fontFamily: value as DanmakuFontFamily })
                }
                menuVariant={embedded ? "default" : "video"}
                portalContainer={portalContainer}
                className="min-w-[112px]"
              />
              <div className={cx("dm-settings__checkbox-row dm-settings__bold", prefs.bold && "is-checked")}>
                <Checkbox
                  checked={prefs.bold}
                  onCheckedChange={(next) => apply({ bold: next === true })}
                  label={t("watch.danmakuBold")}
                />
              </div>
            </div>
          </div>

          <div className="dm-settings__block">
            <div className="dm-settings__field-label">{t("watch.danmakuOutline")}</div>
            <Segmented
              fullWidth
              value={prefs.outline}
              onChange={(next) => apply({ outline: next })}
              items={OUTLINE_OPTIONS.map((option) => ({
                key: option.value,
                label: t(option.labelKey),
              }))}
            />
          </div>

          <DanmakuFontPreview />
        </div>

        <div className="dm-settings__advanced-footer">
          <Button size="sm" variant="ghost" onClick={reset}>
            {scope === "session"
              ? t("watch.danmakuResetToGlobal")
              : t("watch.danmakuResetDefaults")}
          </Button>
        </div>
      </section>
    );
  }

  return (
    <section
      ref={panelRef}
      tabIndex={embedded ? undefined : -1}
      className={cx("dm-settings outline-none", embedded && "dm-settings--embedded")}
      role={embedded ? "group" : "dialog"}
      aria-label={t("watch.danmakuSettings")}
    >
      {saveError}
      <div className="dm-settings__body">
        {scope === "session" && identityPending ? (
          <div className="dm-settings__scope">
            <span>{t("watch.danmakuStatus.huyaPending")}</span>
          </div>
        ) : null}
        {column && <PlacementControls {...column} />}
        {scope === "session" && prefs.hasOverride ? (
          <div className="dm-settings__scope">
            <span>{t("watch.danmakuSessionOverride")}</span>
            <button type="button" onClick={prefs.resetOverride}>
              {t("watch.danmakuResetToGlobal")}
            </button>
          </div>
        ) : null}
        <div className="dm-settings__block">
          <div className="dm-settings__field-label">{t("watch.danmakuArea")}</div>
          <div className="dm-settings__area">
            <Segmented
              fullWidth
              value={String(Math.round(snapArea(prefs.area) * 4))}
              onChange={(next) => apply({ area: Number(next) / 4 })}
              items={AREA_OPTIONS.map((option) => ({
                key: option.key,
                label: t(option.labelKey),
              }))}
            />
          </div>
        </div>

        <div className="dm-settings__block">
          <div className="dm-settings__field-label">{t("watch.danmakuScMode")}</div>
          <Segmented
            fullWidth
            value={prefs.scMode}
            onChange={(next) => apply({ scMode: next })}
            items={SC_MODE_OPTIONS.map((option) => ({
              key: option.key,
              label: t(option.labelKey),
            }))}
          />
          {prefs.scMode === "card" ? (
            <div className="dm-settings__subblock">
              <div className="dm-settings__field-label">{t("watch.danmakuScSide")}</div>
              <Segmented
                fullWidth
                value={prefs.scSide}
                onChange={(next) => apply({ scSide: next })}
                items={SC_SIDE_OPTIONS.map((option) => ({
                  key: option.key,
                  label: t(option.labelKey),
                }))}
              />
              <p className="dm-settings__hint">{t("watch.danmakuScCardHint")}</p>
              <p className="dm-settings__hint">{t("watch.danmakuScCardSettingsHint")}</p>
            </div>
          ) : (
            <p className="dm-settings__hint">{t("watch.danmakuScScrollHint")}</p>
          )}
        </div>

        <div className="dm-settings__block">
          <div className="dm-settings__checkbox-row">
            <Checkbox
              checked={prefs.overlap}
              onCheckedChange={(next) => apply({ overlap: next === true })}
              label={t("watch.danmakuOverlap")}
            />
          </div>
          {!prefs.overlap && (
            <p className="dm-settings__hint">{t("watch.danmakuOverlapHint")}</p>
          )}
        </div>

        <SliderRow
          label={t("watch.danmakuOpacity")}
          value={prefs.opacity}
          min={0.3}
          max={1}
          step={0.05}
          valueLabel={`${Math.round(prefs.opacity * 100)}%`}
          onChange={(next) => apply({ opacity: next })}
        />

        <SliderRow
          label={t("watch.danmakuFont")}
          value={prefs.fontScale}
          min={0.75}
          max={1.6}
          step={0.05}
          valueLabel={`${Math.round(prefs.fontScale * 100)}%`}
          onChange={(next) => apply({ fontScale: next })}
        />

        <SliderRow
          label={t("watch.danmakuSpeed")}
          value={prefs.speed}
          min={0.5}
          max={2}
          step={0.1}
          valueLabel={
            prefs.speed < 0.85
              ? t("watch.danmakuSpeedSlow")
              : prefs.speed > 1.15
                ? t("watch.danmakuSpeedFast")
                : t("watch.danmakuSpeedMedium")
          }
          onChange={(next) => apply({ speed: next })}
        />

        <div className="dm-settings__quick">
          <div className={cx("dm-settings__checkbox-row", prefs.scaleWithScreen && "is-checked")}>
            <Checkbox
              checked={prefs.scaleWithScreen}
              onCheckedChange={(next) => apply({ scaleWithScreen: next === true })}
              label={t("watch.danmakuScaleWithScreen")}
            />
          </div>
        </div>
      </div>

      <button type="button" className="dm-settings__footer" onClick={() => setAdvanced(true)}>
        <span>{t("watch.danmakuAdvanced")}</span>
        <ChevronRight size={16} strokeWidth={1.7} aria-hidden />
      </button>
    </section>
  );
}
