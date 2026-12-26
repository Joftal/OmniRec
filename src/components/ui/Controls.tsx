import type { MouseEvent as ReactMouseEvent, ReactNode } from "react";
import { Loader2 } from "lucide-react";
import { Switch as ArcSwitch } from "../arc/switch/switch";
import { Button as ArcButton, type ButtonVariant as ArcButtonVariant } from "../arc/button/button";
import { cn as cx } from "../../lib/utils";

export { cx };

type ButtonProps = {
  children: ReactNode;
  onClick?: (event: ReactMouseEvent<HTMLButtonElement>) => void;
  onBlur?: () => void;
  variant?: "primary" | "secondary" | "ghost" | "danger" | "recording";
  size?: "sm" | "md" | "lg";
  disabled?: boolean;
  /** 阻止再次触发但保留当前外观，避免短暂操作把整行按钮闪成禁用态。 */
  ariaDisabled?: boolean;
  "aria-label"?: string;
  loading?: boolean;
  /** 加载时保留文字，用 spinner + 文案代替 Arc 的纯 spinner。 */
  loadingLabel?: ReactNode;
  title?: string;
  type?: "button" | "submit";
  className?: string;
};

const BUTTON_VARIANT: Record<NonNullable<ButtonProps["variant"]>, ArcButtonVariant> = {
  primary: "accent",
  secondary: "secondary",
  ghost: "ghost",
  danger: "danger",
  recording: "recording",
};

/** 统一使用 Arc (uiarc.dev) 的 Button：按下缩放、标签切换时弹簧收放。
 *  保留项目原有的 variant / size 语义，primary 映射到品牌强调色变体。 */
export function Button({
  children,
  onClick,
  onBlur,
  variant = "secondary",
  size = "md",
  disabled,
  ariaDisabled,
  "aria-label": ariaLabel,
  loading,
  loadingLabel,
  title,
  type = "button",
  className,
}: ButtonProps) {
  const keepLabel = Boolean(loading && loadingLabel);
  const blocked = Boolean(disabled || loading || ariaDisabled);
  const handleClick = (event: ReactMouseEvent<HTMLButtonElement>) => {
    if (blocked) {
      event.preventDefault();
      return;
    }
    if (event.defaultPrevented) return;
    onClick?.(event);
  };
  return (
    <ArcButton
      type={type}
      title={title}
      onClick={handleClick}
      onBlur={onBlur}
      disabled={Boolean(disabled || loading)}
      aria-label={ariaLabel}
      aria-busy={loading || undefined}
      aria-disabled={Boolean(loading || ariaDisabled) || undefined}
      loading={loading && !keepLabel}
      variant={BUTTON_VARIANT[variant]}
      size={size}
      className={className}
    >
      {keepLabel ? (
        <span className="inline-flex items-center gap-1.5">
          <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden />
          {loadingLabel}
        </span>
      ) : (
        children
      )}
    </ArcButton>
  );
}

export function IconButton({
  children,
  onClick,
  label,
  disabled,
  active,
  className,
}: {
  children: ReactNode;
  onClick?: () => void;
  label: string;
  disabled?: boolean;
  active?: boolean;
  className?: string;
}) {
  return (
    <ArcButton
      type="button"
      title={label}
      aria-label={label}
      onClick={onClick}
      disabled={disabled}
      variant={active ? "secondary" : "ghost"}
      size="icon"
      className={cx("shrink-0", className)}
    >
      {children}
    </ArcButton>
  );
}

type Tone = "neutral" | "accent" | "live" | "rec" | "warn" | "ok";

const STATUS_TONE: Record<Tone, string> = {
  neutral: "text-muted",
  accent: "text-accent-text",
  live: "text-live",
  rec: "text-rec",
  warn: "text-warn",
  ok: "text-ok",
};

/** 输入框共用规格：控件高度、圆角、字号只在这里定义。 */
export function fieldClass(size: "sm" | "md" | "lg" = "md"): string {
  return cx(
    "focus-ring rounded-ctl border border-line bg-surface text-ink transition-colors placeholder:text-faint hover:border-line-strong",
    size === "sm"
      ? "h-7 px-2 text-field"
      : size === "lg"
        ? "h-9 px-3 text-field"
        : "h-8 px-2.5 text-field",
  );
}

/** 展示型标签与相邻正文对齐，只用文字色表达状态。筛选按钮独立使用 PageChip / FilterChip。 */
export function StatusBadge({
  children,
  tone = "neutral",
  dot,
  size = "md",
  title,
  className,
}: {
  children: ReactNode;
  tone?: Tone;
  dot?: boolean;
  size?: "sm" | "md";
  title?: string;
  className?: string;
}) {
  return (
    <span
      title={title}
      className={cx(
        "inline-flex shrink-0 items-center gap-1.5 font-medium leading-4",
        size === "sm" ? "text-meta" : "text-caption",
        STATUS_TONE[tone],
        className,
      )}
    >
      {dot ? <span aria-hidden="true" className="h-[5px] w-[5px] shrink-0 rounded-full bg-current" /> : null}
      {children}
    </span>
  );
}

export const Chip = StatusBadge;

/** 统一使用 Arc (uiarc.dev) 的 Switch：按下时 thumb 拉伸、松开后弹簧归位。
 *  保留项目原有的 onChange / label 调用方式，label 只作为 aria-label，不再在轨道旁重复显示文字。 */
export function Switch({
  checked,
  onChange,
  label,
  disabled,
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  label: string;
  disabled?: boolean;
}) {
  return (
    <ArcSwitch
      checked={checked}
      onCheckedChange={onChange}
      aria-label={label}
      disabled={disabled}
    />
  );
}

export function Segmented<T extends string>({
  items,
  value,
  onChange,
  fullWidth,
  ariaLabel,
}: {
  items: Array<{
    key: T;
    label: string;
    icon?: ReactNode;
    badge?: { text: string | number; warn?: boolean };
    disabled?: boolean;
  }>;
  value: T;
  onChange: (next: T) => void;
  fullWidth?: boolean;
  ariaLabel?: string;
}) {
  const index = Math.max(0, items.findIndex((item) => item.key === value));
  return (
    <div
      role="tablist"
      aria-label={ariaLabel}
      className={cx(
        "relative grid rounded-panel bg-raised p-[3px] text-caption",
        fullWidth ? "w-full" : "w-fit",
      )}
      style={{ gridTemplateColumns: `repeat(${items.length}, minmax(0, 1fr))` }}
    >
      <span
        aria-hidden
        className="pointer-events-none absolute inset-y-[3px] left-[3px] rounded-card bg-surface shadow-[var(--shadow-control)] transition-transform duration-[260ms] ease-[var(--ease-spring)]"
        style={{
          width: `calc((100% - 6px) / ${items.length})`,
          transform: `translateX(${index * 100}%)`,
        }}
      />
      {items.map((item) => (
        <button
          key={item.key}
          type="button"
          role="tab"
          aria-selected={value === item.key}
          disabled={item.disabled}
          onClick={() => onChange(item.key)}
          className={cx(
            "focus-ring relative z-10 inline-flex items-center justify-center gap-1.5 rounded-card px-3 py-[5px] font-medium transition-colors duration-200 disabled:cursor-not-allowed disabled:opacity-50",
            value === item.key ? "text-ink" : "text-muted hover:text-ink-soft",
          )}
        >
          {item.icon}
          <span>{item.label}</span>
          {item.badge ? (
            <span
              className={cx(
                "font-mono text-meta tabular-nums",
                item.badge.warn ? "font-semibold text-warn" : "opacity-70",
              )}
            >
              {item.badge.text}
            </span>
          ) : null}
        </button>
      ))}
    </div>
  );
}
