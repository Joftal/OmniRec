export function unsignedSetting(raw: string, max: number, min = 0): number {
  const value = Number(raw);
  return Number.isFinite(value) ? Math.min(max, Math.max(min, Math.trunc(value))) : min;
}

/** 0 表示关闭；正数按 [min, max] 夹紧，复用 unsignedSetting 处理非数与上界。 */
export function zeroOrBoundedSetting(raw: string, min: number, max: number): number {
  const value = unsignedSetting(raw, max);
  return value === 0 ? 0 : Math.max(min, value);
}
