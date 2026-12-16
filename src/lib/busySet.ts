/** 按对象键独立跟踪忙态：新增/移除只影响对应 key，互不提前解禁其他行。 */
export function addBusyKey<T>(current: ReadonlySet<T>, key: T): Set<T> {
  if (current.has(key)) return current as Set<T>;
  const next = new Set(current);
  next.add(key);
  return next;
}

export function removeBusyKey<T>(current: ReadonlySet<T>, key: T): Set<T> {
  if (!current.has(key)) return current as Set<T>;
  const next = new Set(current);
  next.delete(key);
  return next;
}
