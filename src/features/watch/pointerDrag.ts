export function listenForDrag(
  target: Window,
  move: (event: PointerEvent) => void,
  finish: (commit: boolean) => void,
) {
  const release = () => finish(true);
  const cancel = () => finish(false);
  target.addEventListener("pointermove", move);
  target.addEventListener("pointerup", release);
  target.addEventListener("pointercancel", cancel);
  return () => {
    target.removeEventListener("pointermove", move);
    target.removeEventListener("pointerup", release);
    target.removeEventListener("pointercancel", cancel);
  };
}
