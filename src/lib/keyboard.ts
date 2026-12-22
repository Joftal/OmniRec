/** A theater handles its own Escape while a menu or child dialog has priority. */
export function layerHandlesKey(event: KeyboardEvent, owner?: Element | null, parent?: Element | null): boolean {
  if (event.defaultPrevented) return true;
  return Array.from(document.querySelectorAll('[role="dialog"], [role="menu"], [role="listbox"]'))
    .some((layer) => layer !== owner && layer !== parent && (!owner || !layer.contains(owner)));
}
