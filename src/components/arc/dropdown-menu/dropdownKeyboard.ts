/** 计算菜单内 Tab/Shift+Tab 的循环落点索引；列表为空返回 -1。 */
export function cycleMenuFocusIndex(current: number, length: number, shiftKey: boolean): number {
  if (length <= 0) return -1;
  if (current < 0 || current >= length) return shiftKey ? length - 1 : 0;
  const delta = shiftKey ? -1 : 1;
  return (current + delta + length) % length;
}
