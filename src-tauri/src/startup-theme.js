// Tauri 在文档开始时执行。WebView2 可能还没创建根元素，等它出现即写入主题。
(() => {
  const mode = "__MODE__";
  function apply() {
    const root = document.documentElement;
    if (!root) return false;
    root.dataset.startupTheme = mode;
    root.dataset.theme = mode === "system"
      ? (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light")
      : mode;
    return true;
  }
  if (!apply()) {
    const observer = new MutationObserver(() => { if (apply()) observer.disconnect(); });
    observer.observe(document, { childList: true });
  }
})();
