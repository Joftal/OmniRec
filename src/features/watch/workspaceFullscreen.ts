/** 观看区只拥有一个窗口全屏状态。异步 resize 查询不能覆盖较晚发起的切换。 */
export function createWorkspaceFullscreen(
  win: { isFullscreen(): Promise<boolean>; setFullscreen(active: boolean): Promise<void> },
  publish: (active: boolean) => void,
  onError: (error: unknown) => void,
) {
  // 初次同步即使读到 false 也要发布，防止重新挂载监听器后仍显示旧的退出图标。
  let active: boolean | undefined;
  let pending = false;
  let disposed = false;
  let revision = 0;

  function apply(value: boolean) {
    if (active === value) return;
    active = value;
    publish(value);
  }

  async function sync() {
    if (disposed || pending) return;
    const request = ++revision;
    const value = await win.isFullscreen().catch(() => undefined);
    if (!disposed && request === revision && value !== undefined) apply(value);
  }

  async function toggle() {
    if (disposed || pending) return;
    ++revision;
    pending = true;
    const next = !active;
    try {
      await win.setFullscreen(next);
      if (!disposed) apply(next);
      else if (next) await win.setFullscreen(false);
    } catch (err) {
      if (!disposed) onError(err);
    } finally {
      pending = false;
    }
  }

  function dispose() {
    disposed = true;
    if (active && !pending) void win.setFullscreen(false).catch(() => undefined);
  }
  return { sync, toggle, dispose };
}
