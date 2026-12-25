/** A theater handles its own Escape while a menu or child dialog has priority. */
const LAYER_SELECTOR =
  '[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]';

export function layerHandlesKey(event: KeyboardEvent, owner?: Element | null, parent?: Element | null): boolean {
  if (event.defaultPrevented) return true;
  return Array.from(document.querySelectorAll(LAYER_SELECTOR))
    .some((layer) => layer !== owner && layer !== parent && (!owner || !layer.contains(owner)));
}
