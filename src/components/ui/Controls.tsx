import type { ReactNode } from "react";
import { Loader2 } from "lucide-react";
import { Switch as ArcSwitch } from "../arc/switch/switch";
import { Button as ArcButton, type ButtonVariant as ArcButtonVariant } from "../arc/button/button";

export function cx(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(" ");
}

type ButtonProps = {
  children: ReactNode;
  onClick?: () => void;
  onBlur?: () => void;
  variant?: "primary" | "secondary" | "ghost" | "danger" | "recording";
  size?: "sm" | "md" | "lg";
  disabled?: boolean;
  /** 阻止再次触发但保留当前外观，避免短暂操作把整行按钮闪成禁用态。 */
  ariaDisabled?: boolean;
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
  loading,
  loadingLabel,
  title,
  type = "button",
  className,
}: ButtonProps) {
  const keepLabel = Boolean(loading && loadingLabel);
  const blocked = Boolean(loading || ariaDisabled);
  return (
    <ArcButton
      type={type}
      title={title}
      onClick={blocked ? (event) => event.preventDefault() : onClick}
      onBlur={onBlur}
      disabled={Boolean(disabled || loading)}
      aria-busy={loading || undefined}
      aria-disabled={blocked || undefined}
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

const CHIP_TONE: Record<Tone, string> = {
  neutral: "bg-raised text-muted",
  accent: "bg-accent-soft text-accent-text",
  live: "bg-live/12 text-live",
  rec: "bg-rec/12 text-rec",
  warn: "bg-warn/12 text-warn",
  ok: "bg-ok/12 text-ok",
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

export function StatusBadge({
  children,
  tone = "neutral",
  dot,
  size = "md",
  className,
}: {
  children: ReactNode;
  tone?: Tone;
  dot?: boolean;
  size?: "sm" | "md";
  className?: string;
}) {
  return (
    <span
      className={cx(
        "inline-flex shrink-0 items-center gap-1.5 rounded-full font-medium leading-none",
        size === "sm" ? "px-2 py-[2px] text-micro" : "px-2 py-[3px] text-meta",
        CHIP_TONE[tone],
        className,
      )}
    >
      {dot ? <span className="h-[5px] w-[5px] rounded-full bg-current" /> : null}
      {children}
    </span>
  );
}

/** 通用徽章保留原 API；内部与 StatusBadge 共用同一套规格。 */
export function Chip({
  children,
  tone = "neutral",
  dot,
  size,
  className,
}: {
  children: ReactNode;
  tone?: Tone;
  dot?: boolean;
  size?: "sm" | "md";
  className?: string;
}) {
  return (
    <StatusBadge tone={tone} dot={dot} size={size} className={className}>
      {children}
    </StatusBadge>
  );
}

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
                item.badge.warn
                  ? "rounded-full bg-warn/15 px-1.5 font-semibold text-warn"
                  : "opacity-70",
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

export function TextField({
  value,
  onChange,
  placeholder,
  onSubmit,
  size = "md",
  className,
}: {
  value: string;
  onChange: (next: string) => void;
  placeholder?: string;
  onSubmit?: () => void;
  size?: "sm" | "md" | "lg";
  className?: string;
}) {
  return (
    <input
      value={value}
      onChange={(event) => onChange(event.target.value)}
      placeholder={placeholder}
      spellCheck={false}
      onKeyDown={(event) => {
        if (event.key === "Enter" && onSubmit) onSubmit();
      }}
      className={cx(
        fieldClass(size),
        "w-full",
        className,
      )}
    />
  );
}