import { isTauri, onWindowVisibility } from "./ipc";

// 共享窗口信号。切换页面时仍需记住托盘状态，不能用失焦代替最小化。
const subscribers = new Set<() => void>();
let nativeVisible = true;
let listening = false;
let visible = true;
function sync() {
  const next = nativeVisible && !document.hidden;
  if (next === visible) return;
  visible = next;
  for (const listener of subscribers) listener();
}

export function windowActive() {
  return nativeVisible && !document.hidden;
}

export function subscribeActivity(listener: () => void) {
  subscribers.add(listener);
  if (!listening) {
    listening = true;
    document.addEventListener("visibilitychange", sync);
    if (isTauri()) {
      void onWindowVisibility(next => {
        nativeVisible = next;
        sync();
      }).catch(() => undefined);
    }
    sync();
  }
  return () => { subscribers.delete(listener); };
}
