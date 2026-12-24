// 启动首屏主题预同步（v1.4.1）：在 #splash 绘制前同步写入 data-theme，
// 配合 index.html 内联 #splash 规则消除深色偏好冷启动闪白（遵守 CSP script-src 'self'）。
try {
  const t = localStorage.getItem("bl-theme");
  if (t === "dark" || t === "light") document.documentElement.setAttribute("data-theme", t);
} catch (_) { /* 忽略 */ }
