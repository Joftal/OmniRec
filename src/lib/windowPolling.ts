type Subscribe = (handler: (visible: boolean) => void) => Promise<() => void>;
type PollLoader = () => Promise<unknown>;

export function pollWhileVisible(load: PollLoader, interval: number, subscribe: Subscribe, immediate = false) {
  let visible = true;
  let closed = false;
  let timer: number | undefined;
  let unsubscribe: (() => void) | undefined;
  let running = false;
  let rerun = false;

  const active = () => !closed && visible && !document.hidden;

  const run = () => {
    if (!active()) return;
    // 轮询防重入：上一拍还在查询时跳过，不堆积并发请求。
    if (running) return;
    running = true;
    let result: void | Promise<unknown>;
    try {
      result = load();
    } catch {
      result = undefined;
    }
    void Promise.resolve(result)
      .catch(() => undefined)
      .finally(() => {
        running = false;
        if (!active()) {
          rerun = false;
          return;
        }
        if (rerun) {
          rerun = false;
          run();
        }
      });
  };

  const refreshIfVisible = () => {
    if (!active()) return;
    if (running) {
      // 恢复可见时若上一拍仍在途，等它结束后补一次，不丢失恢复刷新。
      rerun = true;
      return;
    }
    run();
  };

  function update(refresh: boolean) {
    if (!active()) {
      window.clearInterval(timer);
      timer = undefined;
      rerun = false;
    } else if (timer === undefined) {
      if (refresh) refreshIfVisible();
      timer = window.setInterval(run, interval);
    }
  }

  const changed = () => update(true);
  document.addEventListener("visibilitychange", changed);
  void subscribe((next) => { visible = next; changed(); }).then((stop) => {
    if (closed) stop(); else unsubscribe = stop;
  }).catch(() => undefined);
  update(immediate);
  return () => {
    closed = true;
    update(false);
    document.removeEventListener("visibilitychange", changed);
    unsubscribe?.();
  };
}
