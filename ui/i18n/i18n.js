// BlueLink 国际化核心（QA 323）：标准 i18n。
// 文案全进分语言资源文件（ui/i18n/locales/<语言>.js），代码里只按语义 key
// 查，不许再出现硬编码界面文案。key 是稳定的语义 key（如 common.copy）；
// 查不到时先回落默认中文，再回落 key 本身，永不空白、不报错。
// 加一种语言 = 加一个资源文件 + index.html 里加一行 <script>（即注册），
// 设置页的语言选项由注册表动态生成，业务代码不动。
(function (global) {
  "use strict";

  var DEFAULT_LOCALE = "zh";
  var STORE_KEY = "bl-locale";
  var locales = {}; // code -> { name, dict }
  var order = []; // 注册顺序
  var current = DEFAULT_LOCALE;
  var listeners = [];
  var warned = {};

  // 注册一种语言：code（如 zh/en），info = { name, dict }。
  // name 是该语言自称（如 中文 / English），显示在语言选项里。
  function register(code, info) {
    if (!code || !info || !info.dict) return;
    if (!locales[code]) order.push(code);
    locales[code] = { name: info.name || code, dict: info.dict };
  }

  function supported() {
    return order.map(function (code) {
      return { code: code, name: locales[code].name };
    });
  }

  function getLocale() {
    return current;
  }

  function localeTag() {
    if (current === "zh") return "zh-CN";
    if (current === "en") return "en-US";
    return current;
  }

  function lookup(key) {
    var dict = locales[current] && locales[current].dict;
    if (dict && Object.prototype.hasOwnProperty.call(dict, key)) return dict[key];
    var zh = locales[DEFAULT_LOCALE] && locales[DEFAULT_LOCALE].dict;
    if (zh && Object.prototype.hasOwnProperty.call(zh, key)) return zh[key];
    return null;
  }

  function fmtNumber(n, opts) {
    try {
      return new Intl.NumberFormat(localeTag(), opts).format(n);
    } catch (_) {
      return String(n);
    }
  }

  function fmtDate(d, opts) {
    try {
      return new Intl.DateTimeFormat(localeTag(), opts).format(d);
    } catch (_) {
      return String(d);
    }
  }

  function fmtTime(d, opts) {
    return fmtDate(d, opts || { hour: "2-digit", minute: "2-digit" });
  }

  function fmtDateTime(d) {
    return fmtDate(d, {
      year: "numeric",
      month: "numeric",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
    });
  }

  // 字节数 → 本地化表示（单位符号 B/KB/MB/GB 各语言通用）。
  function fmtSize(n) {
    var num = function (v, d) {
      return fmtNumber(v, { minimumFractionDigits: d, maximumFractionDigits: d });
    };
    if (n < 1024) return fmtNumber(n) + " B";
    if (n < 1024 * 1024) return num(n / 1024, 1) + " KB";
    if (n < 1024 * 1024 * 1024) return num(n / 1024 / 1024, 1) + " MB";
    return num(n / 1024 / 1024 / 1024, 2) + " GB";
  }

  // 查文案：当前语言 → 中文 → key 本身。vars 里的 {name} 占位符按名替换，
  // 数字型变量走本地化数字格式；缺变量的占位符原样保留，不吞字。
  function t(key, vars) {
    var text = lookup(key);
    if (text == null) {
      if (!warned[key]) {
        warned[key] = true;
        if (typeof console !== "undefined" && console.warn)
          console.warn("[i18n] 缺翻译 key:", key);
      }
      text = key;
    }
    if (!vars) return text;
    return text.replace(/\{([A-Za-z0-9_]+)\}/g, function (m, name) {
      if (!Object.prototype.hasOwnProperty.call(vars, name)) return m;
      var v = vars[name];
      if (typeof v === "number") return fmtNumber(v);
      return String(v);
    });
  }

  // 静态文案回填：[data-i18n] 文本、[data-i18n-ph] placeholder、
  // [data-i18n-title] title、[data-i18n-aria] aria-label。
  // 文本只替换元素自身的文本节点，子元素（如按钮里的 svg）不动。
  function applyStatic(root) {
    if (typeof document === "undefined") return;
    var scope = root || document;
    scope.querySelectorAll("[data-i18n]").forEach(function (el) {
      var text = t(el.getAttribute("data-i18n"));
      var nodes = Array.prototype.slice.call(el.childNodes);
      var done = false;
      nodes.forEach(function (n) {
        if (n.nodeType !== 3) return;
        if (!/\S/.test(n.nodeValue)) return; // 纯空白节点不动（缩进换行）
        if (!done) {
          var lead = (n.nodeValue.match(/^\s*/) || [""])[0];
          var trail = (n.nodeValue.match(/\s*$/) || [""])[0];
          n.nodeValue = lead + text + trail;
          done = true;
        } else {
          n.nodeValue = "";
        }
      });
      if (!done) el.textContent = text;
    });
    scope.querySelectorAll("[data-i18n-ph]").forEach(function (el) {
      el.placeholder = t(el.getAttribute("data-i18n-ph"));
    });
    scope.querySelectorAll("[data-i18n-title]").forEach(function (el) {
      el.title = t(el.getAttribute("data-i18n-title"));
    });
    scope.querySelectorAll("[data-i18n-aria]").forEach(function (el) {
      el.setAttribute("aria-label", t(el.getAttribute("data-i18n-aria")));
    });
  }

  function onLocaleChange(cb) {
    if (typeof cb === "function") listeners.push(cb);
    return function () {
      var i = listeners.indexOf(cb);
      if (i >= 0) listeners.splice(i, 1);
    };
  }

  function notify(code) {
    listeners.slice().forEach(function (cb) {
      try {
        cb(code);
      } catch (e) {
        if (typeof console !== "undefined" && console.error) console.error(e);
      }
    });
  }

  // 启动时读保存的偏好，无保存值默认中文；只设定、不回填（回填由调用方在
  // 界面就绪后做一次 applyStatic，避免启动路径里多一次全量遍历）。
  function initLocale() {
    var saved = null;
    try {
      saved = localStorage.getItem(STORE_KEY);
    } catch (_) {
      /* 忽略 */
    }
    if (saved && locales[saved]) current = saved;
    else current = DEFAULT_LOCALE;
    if (typeof document !== "undefined") document.documentElement.lang = localeTag();
    return current;
  }

  function setLocale(code, opts) {
    if (!locales[code]) code = DEFAULT_LOCALE;
    current = code;
    try {
      localStorage.setItem(STORE_KEY, code);
    } catch (_) {
      /* 忽略 */
    }
    if (typeof document !== "undefined") {
      document.documentElement.lang = localeTag();
      if (!opts || !opts.skipApply) applyStatic(document);
    }
    notify(code);
    return current;
  }

  global.I18N = {
    register: register,
    supported: supported,
    getLocale: getLocale,
    localeTag: localeTag,
    initLocale: initLocale,
    setLocale: setLocale,
    onLocaleChange: onLocaleChange,
    t: t,
    fmtNumber: fmtNumber,
    fmtDate: fmtDate,
    fmtTime: fmtTime,
    fmtDateTime: fmtDateTime,
    fmtSize: fmtSize,
    applyStatic: applyStatic,
    defaultLocale: DEFAULT_LOCALE,
  };
})(typeof window !== "undefined" ? window : globalThis);
