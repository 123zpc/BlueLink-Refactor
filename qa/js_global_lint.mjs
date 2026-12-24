/**
 * 前端 JS 语法、全局声明冲突与 CSP 脚本检查（v1.4.1 / O8）：
 * 1. 对 ui/ 下所有 .js 文件执行 `node --check` 语法校验；
 * 2. 校验 ui/index.html 不含违反 CSP（script-src 'self'）的内联 <script> 块，
 *    且每个 <script src="..."> 引用的本地文件均存在；
 * 3. 对 index.html 按顺序加载的共享全局脚本执行：
 *    a) V8 原生合并编译（new vm.Script），百分百捕获跨文件 let/const/class 冲突；
 *    b) 词法深度 0 扫描，捕获静默覆盖彼此的重复顶层 function / var 声明
 *       （防 paintPinBtn 同类隐患复发）。
 * 纯 Node 零依赖，纳入 CI qa-regression 门禁。
 */
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { execFileSync } from "node:child_process";

const ROOT = process.cwd();
const UI_DIR = path.join(ROOT, "ui");

function collectJsFiles(dir) {
  const out = [];
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) out.push(...collectJsFiles(full));
    else if (ent.isFile() && ent.name.endsWith(".js")) out.push(full);
  }
  return out.sort();
}

// 1. node --check on every ui/**/*.js
const allJs = collectJsFiles(UI_DIR);
if (!allJs.length) {
  console.error("FAIL: ui/ 下未找到任何 .js 文件");
  process.exit(1);
}
for (const file of allJs) {
  execFileSync(process.execPath, ["--check", file], { stdio: "pipe" });
}
console.log(`PASS syntax: ${allJs.length} ui/*.js files passed node --check`);

// 2. Parse ui/index.html <script> tags for CSP compliance & missing files
const indexHtml = fs.readFileSync(path.join(UI_DIR, "index.html"), "utf8");
const scriptTags = [...indexHtml.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
const loadedScripts = [];
for (const m of scriptTags) {
  const attrs = m[1] || "";
  const body = (m[2] || "").trim();
  const srcMatch = attrs.match(/\bsrc\s*=\s*["']([^"']+)["']/i);
  if (!srcMatch) {
    console.error("FAIL CSP: ui/index.html 包含内联 <script>（会被 script-src 'self' 拦截）");
    process.exit(1);
  }
  if (body.length > 0) {
    console.error(`FAIL CSP: <script src="${srcMatch[1]}"> 标签内不应包含内联脚本体`);
    process.exit(1);
  }
  const relSrc = srcMatch[1];
  const resolved = path.join(UI_DIR, relSrc);
  if (!fs.existsSync(resolved)) {
    console.error(`FAIL missing script: ui/index.html 引用的 ${relSrc} 不存在`);
    process.exit(1);
  }
  loadedScripts.push({ rel: path.relative(ROOT, resolved), full: resolved });
}
console.log(`PASS CSP & script refs: ${loadedScripts.length} scripts in ui/index.html valid, 0 inline scripts`);

// 3a. V8 combined compile check for all classic global scripts loaded by index.html
const combined = loadedScripts
  .map((s) => `// === ${s.rel} ===\n${fs.readFileSync(s.full, "utf8")}\n`)
  .join("\n");
try {
  new vm.Script(combined, { filename: "ui/combined-global-check.js" });
} catch (err) {
  console.error("FAIL global lexical collision (V8 vm.Script):", err.message);
  process.exit(1);
}
console.log("PASS V8 combined lexical check: 0 cross-file let/const/class collisions");

// 3b. Depth-0 top-level declaration scanner (catches duplicate function / var / mixed decls)
function stripNonCodeKeepLines(src) {
  // Replace comments, strings, template literals, and regex literals with spaces (preserving \n)
  // while tracking nesting so we can inspect brace depth 0 cleanly.
  const out = [];
  const n = src.length;
  let i = 0;
  let prevSig = ""; // last non-whitespace char/token hint for regex vs division

  const canPrecedeRegex = (ch, word) => {
    if (!ch && !word) return true;
    if (word) {
      return ["return", "case", "throw", "in", "of", "typeof", "void", "delete", "new", "else", "do", "yield", "await"].includes(word);
    }
    return ch.length === 1 && "([{:;,=!?&|+-*%^~<>".includes(ch);
  };

  let lastWord = "";
  const tplBraceStack = []; // brace depths where a template `${` opened

  while (i < n) {
    const c = src[i];
    const next = src[i + 1];

    // Line comment
    if (c === "/" && next === "/") {
      while (i < n && src[i] !== "\n") { out.push(" "); i++; }
      continue;
    }
    // Block comment
    if (c === "/" && next === "*") {
      out.push(" ", " "); i += 2;
      while (i < n && !(src[i] === "*" && src[i + 1] === "/")) {
        out.push(src[i] === "\n" ? "\n" : " ");
        i++;
      }
      if (i < n) { out.push(" ", " "); i += 2; }
      continue;
    }
    // Single/double-quoted string
    if (c === "'" || c === '"') {
      const q = c;
      out.push(" "); i++;
      while (i < n && src[i] !== q) {
        if (src[i] === "\\") {
          out.push(" "); i++;
          if (i < n) { out.push(src[i] === "\n" ? "\n" : " "); i++; }
        } else {
          out.push(src[i] === "\n" ? "\n" : " "); i++;
        }
      }
      if (i < n) { out.push(" "); i++; }
      prevSig = '"'; lastWord = "";
      continue;
    }
    // Template literal (may contain ${...} expressions)
    if (c === "`") {
      out.push(" "); i++;
      while (i < n) {
        if (src[i] === "\\") {
          out.push(" "); i++;
          if (i < n) { out.push(src[i] === "\n" ? "\n" : " "); i++; }
        } else if (src[i] === "$" && src[i + 1] === "{") {
          // Push placeholder brace depth marker and exit to normal code scanning
          tplBraceStack.push(0);
          out.push("(", " "); i += 2;
          prevSig = "("; lastWord = "";
          break;
        } else if (src[i] === "`") {
          out.push(" "); i++;
          prevSig = "`"; lastWord = "";
          break;
        } else {
          out.push(src[i] === "\n" ? "\n" : " "); i++;
        }
      }
      continue;
    }
    // Regex literal
    if (c === "/" && canPrecedeRegex(prevSig, lastWord)) {
      out.push(" "); i++;
      let inClass = false;
      while (i < n) {
        if (src[i] === "\\") {
          out.push(" "); i++;
          if (i < n) { out.push(src[i] === "\n" ? "\n" : " "); i++; }
        } else if (src[i] === "[") {
          inClass = true; out.push(" "); i++;
        } else if (src[i] === "]") {
          inClass = false; out.push(" "); i++;
        } else if (src[i] === "/" && !inClass) {
          out.push(" "); i++;
          while (i < n && /[a-z]/i.test(src[i])) { out.push(" "); i++; }
          break;
        } else if (src[i] === "\n") {
          out.push("\n"); i++; break;
        } else {
          out.push(" "); i++;
        }
      }
      prevSig = "/"; lastWord = "";
      continue;
    }
    // Track closing `}` of template `${...}` interpolation
    if (tplBraceStack.length > 0) {
      if (c === "{") {
        tplBraceStack[tplBraceStack.length - 1]++;
      } else if (c === "}") {
        if (tplBraceStack[tplBraceStack.length - 1] === 0) {
          tplBraceStack.pop();
          out.push(")"); i++;
          // Resume scanning the remainder of the template literal
          while (i < n) {
            if (src[i] === "\\") {
              out.push(" "); i++;
              if (i < n) { out.push(src[i] === "\n" ? "\n" : " "); i++; }
            } else if (src[i] === "$" && src[i + 1] === "{") {
              tplBraceStack.push(0);
              out.push("(", " "); i += 2;
              prevSig = "("; lastWord = "";
              break;
            } else if (src[i] === "`") {
              out.push(" "); i++;
              prevSig = "`"; lastWord = "";
              break;
            } else {
              out.push(src[i] === "\n" ? "\n" : " "); i++;
            }
          }
          continue;
        } else {
          tplBraceStack[tplBraceStack.length - 1]--;
        }
      }
    }

    out.push(c);
    if (/[A-Za-z0-9_$]/.test(c)) {
      let j = i;
      while (j < n && /[A-Za-z0-9_$]/.test(src[j])) j++;
      lastWord = src.slice(i, j);
      prevSig = "";
      for (let k = i + 1; k < j; k++) out.push(src[k]);
      i = j;
      continue;
    } else if (!/\s/.test(c)) {
      prevSig = c;
      lastWord = "";
    }
    i++;
  }
  return out.join("");
}

function collectTopLevelDecls(src, label) {
  const clean = stripNonCodeKeepLines(src);
  const decls = [];
  let braceDepth = 0;
  let parenDepth = 0;
  let bracketDepth = 0;
  let line = 1;
  let i = 0;
  const n = clean.length;

  const isIdentStart = (ch) => /[A-Za-z_$]/.test(ch);
  const isIdent = (ch) => /[A-Za-z0-9_$]/.test(ch);

  const skipWs = () => {
    while (i < n && /\s/.test(clean[i])) {
      if (clean[i] === "\n") line++;
      i++;
    }
  };

  const readIdent = () => {
    if (i >= n || !isIdentStart(clean[i])) return null;
    const start = i;
    while (i < n && isIdent(clean[i])) i++;
    return clean.slice(start, i);
  };

  while (i < n) {
    const ch = clean[i];
    if (ch === "\n") { line++; i++; continue; }
    if (ch === "{") { braceDepth++; i++; continue; }
    if (ch === "}") { braceDepth--; i++; continue; }
    if (ch === "(") { parenDepth++; i++; continue; }
    if (ch === ")") { parenDepth--; i++; continue; }
    if (ch === "[") { bracketDepth++; i++; continue; }
    if (ch === "]") { bracketDepth--; i++; continue; }

    if (braceDepth === 0 && parenDepth === 0 && bracketDepth === 0 && isIdentStart(ch)) {
      const declLine = line;
      const kw = readIdent();
      if (kw === "async") {
        const savedI = i, savedLine = line;
        skipWs();
        const nextKw = readIdent();
        if (nextKw === "function") {
          skipWs();
          if (clean[i] === "*") { i++; skipWs(); }
          const name = readIdent();
          if (name) decls.push({ name, kind: "async function", line: declLine });
          continue;
        }
        i = savedI; line = savedLine;
        continue;
      }
      if (kw === "function" || kw === "class") {
        skipWs();
        if (kw === "function" && clean[i] === "*") { i++; skipWs(); }
        const name = readIdent();
        if (name) decls.push({ name, kind: kw, line: declLine });
        continue;
      }
      if (kw === "const" || kw === "let" || kw === "var") {
        skipWs();
        const name = readIdent();
        if (name) decls.push({ name, kind: kw, line: declLine });
        continue;
      }
      continue;
    }
    i++;
  }
  if (braceDepth !== 0 || parenDepth !== 0 || bracketDepth !== 0) {
    console.error(`FAIL lexer self-check (${label}): unbalanced EOF depths {=${braceDepth}, (=${parenDepth}, [=${bracketDepth}`);
    process.exit(1);
  }
  return decls;
}

const seen = new Map(); // name -> { file, line, kind }
const collisions = [];
let totalDecls = 0;

for (const s of loadedScripts) {
  const src = fs.readFileSync(s.full, "utf8");
  const decls = collectTopLevelDecls(src, s.rel);
  totalDecls += decls.length;
  for (const d of decls) {
    if (seen.has(d.name)) {
      const prev = seen.get(d.name);
      collisions.push({ name: d.name, first: prev, second: { file: s.rel, line: d.line, kind: d.kind } });
    } else {
      seen.set(d.name, { file: s.rel, line: d.line, kind: d.kind });
    }
  }
}

if (collisions.length > 0) {
  console.error(`FAIL: 发现 ${collisions.length} 处顶层全局声明冲突：`);
  for (const c of collisions) {
    console.error(`  - '${c.name}': ${c.first.file}:${c.first.line} (${c.first.kind}) vs ${c.second.file}:${c.second.line} (${c.second.kind})`);
  }
  process.exit(1);
}

console.log(`PASS global declarations: ${totalDecls} top-level bindings across ${loadedScripts.length} scripts, 0 duplicates`);
