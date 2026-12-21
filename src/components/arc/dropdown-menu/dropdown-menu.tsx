"use client";

import { Fragment, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { CSSProperties, FocusEvent, KeyboardEvent as ReactKeyboardEvent, ReactNode, RefObject } from "react";
import * as DropdownPrimitive from "@radix-ui/react-dropdown-menu";
import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { ChevronDown } from "lucide-react";
import { motionTokens } from "../lib/motion-tokens";
import { cycleMenuFocusIndex } from "./dropdownKeyboard";
import styles from "./dropdown-menu.module.css";

export interface DropdownItem { key?: string; label: string; onSelect?: () => void; disabled?: boolean; icon?: ReactNode; destructive?: boolean; separatorBefore?: boolean; hint?: string; /** 选择后保持菜单打开，用于画质/线路这类二级切换。 */ keepOpen?: boolean; }
export interface DropdownMenuProps {
  label: string;
  items: DropdownItem[];
  icon?: ReactNode;
  /** default: form field plate; bare: toolbar text button; chip: 与 PageChip 同尺寸的筛选芯片; dark: in-video overlay; video: in-video trigger with an always-dark glass menu. */
  variant?: "default" | "bare" | "chip" | "dark" | "video";
  /** 单独指定菜单表面；默认跟随 variant。用于深色面板里「触发器是表单、菜单是深色玻璃」的组合。 */
  menuVariant?: "default" | "dark" | "video";
  size?: "sm" | "md";
  align?: "start" | "center" | "end";
  side?: "top" | "right" | "bottom" | "left";
  disabled?: boolean;
  /** Bare/dark trigger highlighted as an active filter. */
  active?: boolean;
  ariaLabel?: string;
  /** 只显示图标，用于行尾「⋯」这类工具按钮；label 仍作为无障碍名称。 */
  iconOnly?: boolean;
  /** 触发器宽度是否随文案做弹簧变形。长文案被宽度裁切时会像逐字打印，选择菜单默认关闭。 */
  morphLabel?: boolean;
  className?: string;
  /** 菜单底部自定义内容，例如「按住移除」的 HoldToConfirm。 */
  footer?: ReactNode;
  /** 指定 Portal 挂载容器；单播放器 DOM 全屏时挂进全屏节点才能进入 Top Layer。 */
  portalContainer?: HTMLElement | null;
  onOpenChange?: (open: boolean) => void;
  /** 允许长文案在菜单内换行，完整展示平台档名。 */
  wrapItems?: boolean;
  /** Esc 优先交给调用方（例如先退出线路子菜单）；preventDefault 可阻止菜单关闭。 */
  onEscapeKeyDown?: (event: KeyboardEvent) => void;
  /** 供调用方在切换菜单子视图后恢复焦点。 */
  contentRef?: RefObject<HTMLDivElement | null>;
  /** 追加到触发器图标容器的类名，便于调用方设置图标颜色。 */
  iconClassName?: string;
}

type Highlight = { top: number; height: number; danger: boolean; glide: boolean };

/** A new trigger label rises in while the old one leaves, and the trigger width springs to the measured text instead of snapping. */
function TriggerLabel({ text, morph }: { text: string; morph: boolean }) {
  const reduced = useReducedMotion();
  const measure = useRef<HTMLSpanElement>(null);
  const measured = useRef<string | null>(null);
  const [size, setSize] = useState<{ width: number | "auto"; animate: boolean }>({ width: "auto", animate: false });
  useLayoutEffect(() => {
    const node = measure.current;
    if (!node) return;
    const observer = new ResizeObserver(([entry]) => {
      if (!entry) return;
      const current = node.textContent;
      // Only a text change morphs; the first measure and font swaps settle instantly.
      const animate = measured.current !== null && measured.current !== current;
      measured.current = current;
      setSize({ width: Math.ceil(entry.borderBoxSize?.[0]?.inlineSize ?? node.offsetWidth), animate });
    });
    observer.observe(node);
    return () => observer.disconnect();
  }, []);
  return <motion.span className={styles.label} initial={false} animate={{ width: size.width }} transition={size.animate && morph && !reduced ? motionTokens.spring.morph : { duration: 0 }}>
    <span ref={measure} className={styles.labelMeasure} aria-hidden="true">{text}</span>
    {morph ? (
      <AnimatePresence mode="popLayout" initial={false}>
        <motion.span key={text} className={styles.labelText} initial={reduced ? false : { opacity: 0, y: "0.3em", filter: `blur(${motionTokens.blur.soft}px)` }} animate={{ opacity: 1, y: 0, filter: "blur(0px)" }} exit={reduced ? { opacity: 0, transition: { duration: 0 } } : { opacity: 0, y: "-0.3em", filter: `blur(${motionTokens.blur.subtle}px)`, transition: { duration: motionTokens.duration.fast, ease: [...motionTokens.ease.standard] } }} transition={{ duration: motionTokens.duration.standard, ease: [...motionTokens.ease.enter] }}>{text}</motion.span>
      </AnimatePresence>
    ) : (
      <span key={text} className={styles.labelText}>{text}</span>
    )}
  </motion.span>;
}

export function DropdownMenu({ label, items, icon, variant = "default", menuVariant, size = "sm", align = "end", side = "bottom", disabled = false, active = false, ariaLabel, iconOnly = false, morphLabel = true, className, footer, portalContainer, onOpenChange, wrapItems = false, onEscapeKeyDown, contentRef, iconClassName }: DropdownMenuProps) {
  const reduced = useReducedMotion();
  const [highlight, setHighlight] = useState<Highlight | null>(null);
  const pointer = useRef(false);
  const clearTimer = useRef(0);
  const footerRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => () => window.clearTimeout(clearTimer.current), []);

  // Radix 菜单默认拦截 Tab 且漫游焦点只覆盖 menuitem；把 footer 里的可聚焦控件
  // （例如「按住移除」按钮）纳入同一 Tab 循环，键盘用户也能聚焦并按住 Space/Enter 确认。
  function onContentKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    if (event.key !== "Tab") return;
    const footer = footerRef.current;
    if (!footer) return;
    const menuItems = Array.from(
      event.currentTarget.querySelectorAll<HTMLElement>('[role="menuitem"]:not([aria-disabled="true"])'),
    );
    const footerFocusables = Array.from(
      footer.querySelectorAll<HTMLElement>(
        'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
      ),
    ).filter((element) => element.getAttribute("aria-disabled") !== "true" && element.tabIndex >= 0);
    if (footerFocusables.length === 0) return;
    const focusables = [...menuItems, ...footerFocusables];
    const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const index = active ? focusables.indexOf(active) : -1;
    const nextIndex = cycleMenuFocusIndex(index, focusables.length, event.shiftKey);
    if (nextIndex < 0) return;
    event.preventDefault();
    const next = focusables[nextIndex];
    if (!next) return;
    next.focus({ preventScroll: true });
    next.scrollIntoView({ block: "nearest", inline: "nearest" });
  }
  // Radix focuses the highlighted item (pointer or keyboard) and the content when the pointer leaves an item.
  function onMenuFocus(event: FocusEvent<HTMLDivElement>) {
    const item = event.target instanceof HTMLElement ? event.target.closest<HTMLElement>('[role="menuitem"]') : null;
    window.clearTimeout(clearTimer.current);
    if (!item) {
      // A short grace period keeps the highlight gliding across separators and item gaps.
      clearTimer.current = window.setTimeout(() => setHighlight(null), pointer.current ? 70 : 0);
      return;
    }
    const next = { top: item.offsetTop, height: item.offsetHeight, danger: item.dataset.tone === "danger" };
    const glide = pointer.current;
    setHighlight(current => ({ ...next, glide: glide && current !== null }));
  }
  return <DropdownPrimitive.Root onOpenChange={open => { onOpenChange?.(open); if (open) { window.clearTimeout(clearTimer.current); setHighlight(null); } }}>
    <DropdownPrimitive.Trigger
      className={[styles.trigger, className].filter(Boolean).join(" ")}
      data-variant={variant}
      data-size={size}
      data-active={active ? "" : undefined}
      data-icon-only={iconOnly ? "" : undefined}
      disabled={disabled}
      aria-label={ariaLabel ?? label}
      type="button"
    >{icon && <span className={[styles.triggerIcon, iconClassName].filter(Boolean).join(" ")} aria-hidden="true">{icon}</span>}{iconOnly ? null : <TriggerLabel text={label} morph={morphLabel}/>}{iconOnly ? null : <ChevronDown className={styles.chevron} size={15} strokeWidth={1.8} aria-hidden="true"/>}</DropdownPrimitive.Trigger>
    <DropdownPrimitive.Portal container={portalContainer ?? undefined}><DropdownPrimitive.Content ref={contentRef} className={styles.menu} data-variant={menuVariant ?? variant} sideOffset={6} align={align} side={side} collisionPadding={12} loop onEscapeKeyDown={onEscapeKeyDown} onFocus={onMenuFocus} onPointerMoveCapture={() => { pointer.current = true; }} onKeyDownCapture={() => { pointer.current = false; }} onKeyDown={onContentKeyDown}>
      {/* One highlight glides between items for the pointer and jumps instantly for the keyboard. */}
      <motion.span className={styles.highlight} data-tone={highlight?.danger ? "danger" : undefined} aria-hidden="true" initial={false} animate={highlight ? { y: highlight.top, height: highlight.height, opacity: 1 } : { opacity: 0 }} transition={{ default: highlight?.glide && !reduced ? motionTokens.spring.snappy : { duration: 0 }, opacity: { duration: reduced ? 0 : .08 } }}/>
      {items.map((item, index) => <Fragment key={item.key ?? item.label}>{item.separatorBefore && <DropdownPrimitive.Separator className={styles.separator}/>}<DropdownPrimitive.Item className={[styles.item, item.destructive ? styles.destructive : ""].filter(Boolean).join(" ")} data-tone={item.destructive ? "danger" : undefined} style={{ "--i": index } as CSSProperties} disabled={item.disabled} onSelect={(event) => { if (item.keepOpen) event.preventDefault(); item.onSelect?.(); }}>{item.icon && <span className={styles.icon} aria-hidden="true">{item.icon}</span>}<span className={styles.itemLabel} style={wrapItems ? { whiteSpace: "normal", overflow: "visible", textOverflow: "clip", overflowWrap: "anywhere" } : undefined}>{item.label}</span>{item.hint && <span className={styles.hint} style={wrapItems ? { whiteSpace: "normal", overflow: "visible", textOverflow: "clip", overflowWrap: "anywhere" } : undefined}>{item.hint}</span>}</DropdownPrimitive.Item></Fragment>)}
      {footer ? <div ref={footerRef} className={styles.footer}>{footer}</div> : null}
    </DropdownPrimitive.Content></DropdownPrimitive.Portal>
  </DropdownPrimitive.Root>;
}
