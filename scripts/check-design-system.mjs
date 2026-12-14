// 设计系统防回退检查：默认仅报告，加 --strict 在发现问题时退出 1（CI 与 check-deps 启用 strict）。
//
// 检查范围：
// - CSS（src/features、src/components/ui、src/styles/index.css 非 token 区）：
//   固定字号、非语义圆角、业务样式中的字面 box-shadow
// - TSX（src/features、src/components/ui、src/App.tsx，排除 src/features/design/）：
//   任意字号 text-[Npx]、任意圆角 rounded-[Npx]、任意阴影 shadow-[...]、
//   Tailwind 默认/死阴影类（shadow-sm/md/lg/xl/2xl/resting 等）、
//   内联 boxShadow 字面值、Tailwind 硬编码十六进制颜色 bg-[#...] 等
//
// Arc 底层组件（src/components/arc/**）通过 arc-bridge.css 映射 token，不在本脚本扫描范围内；
// 确属品牌字标等刻意例外时，可在同行标注 `/* design-ignore */` 或 `// design-ignore`。
import { readFileSync, readdirSync, statSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const CSS_ROOTS = ["src/features", "src/components/ui", "src/styles/index.css"];
const TSX_ROOTS = ["src/features", "src/components/ui", "src/App.tsx"];
const TSX_EXCLUDE = ["src/features/design/"];

export const toPosixPath = (path) => path.replace(/\\/g, "/");

function filesUnder(path, extensions) {
  const absolute = join(root, path);
  let stat;
  try {
    stat = statSync(absolute);
  } catch {
    return [];
  }
  if (!stat.isDirectory()) return extensions.test(absolute) ? [absolute] : [];
  const out = [];
  for (const entry of readdirSync(absolute, { withFileTypes: true })) {
    const child = join(absolute, entry.name);
    if (entry.isDirectory()) out.push(...filesUnder(relative(root, child), extensions));
    else if (extensions.test(entry.name)) out.push(child);
  }
  return out;
}

const lineOf = (text, index) => text.slice(0, index).split("\n").length;
const lineTextAt = (text, index) => {
  const start = text.lastIndexOf("\n", index) + 1;
  const end = text.indexOf("\n", index);
  return text.slice(start, end === -1 ? text.length : end);
};

export function scanCssText(file, text, { checkBoxShadow = true } = {}) {
  const findings = [];
  const pushMatches = (pattern, message) => {
    for (const match of text.matchAll(pattern)) {
      const idx = match.index ?? 0;
      const lineText = lineTextAt(text, idx);
      if (lineText.includes("design-ignore")) continue;
      findings.push({
        file: toPosixPath(file),
        line: lineOf(text, idx),
        text: match[0],
        message,
      });
    }
  };

  pushMatches(/font-size:\s*[0-9.]+(?:px|rem|em)\b/g, "固定字号，请使用 --text-* token");
  // 允许 0 / 50% / 999px / 9999px（无圆角或胶囊/圆形）；其余 px 圆角走 --radius-* token。
  pushMatches(
    /border-radius:\s*(?!0(?:px)?\b|999+px\b)[0-9.]+px\b/g,
    "固定圆角，请使用 --radius-* token",
  );
  if (checkBoxShadow) {
    pushMatches(
      /box-shadow:[ \t\r\n]*(?!none\b|var\()[^\s;][^;]*;/g,
      "字面 box-shadow，请使用 --shadow-* token",
    );
  }
  return findings;
}

export function scanTsxText(file, text) {
  const findings = [];
  const pushMatches = (pattern, message) => {
    for (const match of text.matchAll(pattern)) {
      const idx = match.index ?? 0;
      const lineText = lineTextAt(text, idx);
      if (lineText.includes("design-ignore")) continue;
      findings.push({
        file: toPosixPath(file),
        line: lineOf(text, idx),
        text: match[0],
        message,
      });
    }
  };

  pushMatches(/\btext-\[\d+(?:\.\d+)?(?:px|rem|em)\]/g, "任意字号，请使用 --text-* token");
  pushMatches(
    /\brounded(?:-[a-z]+)?-\[\d+(?:\.\d+)?(?:px|rem|em)\]/g,
    "任意圆角，请使用 --radius-* token",
  );
  // drop-shadow-[...] 是文字/图标投影，不强制走卡片阴影 token；只查真正的阴影工具类。
  pushMatches(/(?<!drop-)shadow-\[(?!var\()[^\]]+\]/g, "任意阴影，请使用 --shadow-* token");
  pushMatches(
    /(?<!drop-)\bshadow-(?:2xs|xs|sm|md|lg|xl|2xl|inner|resting)\b/g,
    "默认或未定义阴影类，请使用 shadow-card / shadow-pop 或 --shadow-* token",
  );
  pushMatches(/boxShadow\s*:\s*["'`](?!var\()[^"'`]+["'`]/g, "内联 boxShadow，请使用 --shadow-* token");
  pushMatches(
    /\b(?:bg|text|border|ring|fill|stroke|from|via|to)-\[#[0-9a-fA-F]{3,8}\]/g,
    "硬编码十六进制颜色，请使用语义颜色 token",
  );

  return findings;
}

export function runDesignCheck() {
  const cssFiles = CSS_ROOTS.flatMap((dir) => filesUnder(dir, /\.css$/));
  const tsxFiles = TSX_ROOTS.flatMap((dir) => filesUnder(dir, /\.tsx$/)).filter(
    (file) => !TSX_EXCLUDE.some((prefix) => toPosixPath(relative(root, file)).startsWith(prefix)),
  );

  const findings = [];
  for (const file of cssFiles) {
    const rel = toPosixPath(relative(root, file));
    // src/styles/index.css 定义全局玻璃/品牌特效阴影，只检查字号和圆角；业务 CSS 同时检查 box-shadow。
    const checkBoxShadow = rel !== "src/styles/index.css";
    findings.push(...scanCssText(rel, readFileSync(file, "utf8"), { checkBoxShadow }));
  }
  for (const file of tsxFiles) {
    const rel = toPosixPath(relative(root, file));
    findings.push(...scanTsxText(rel, readFileSync(file, "utf8")));
  }

  return { cssFiles, tsxFiles, findings };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const strict = process.argv.includes("--strict");
  const { cssFiles, tsxFiles, findings } = runDesignCheck();

  if (findings.length === 0) {
    console.log(`design system ok: ${cssFiles.length} css, ${tsxFiles.length} tsx`);
    process.exit(0);
  }

  console.log(`design system warnings: ${findings.length}`);
  for (const finding of findings) {
    console.log(`${finding.file}:${finding.line} ${finding.message}: ${finding.text}`);
  }
  if (strict) {
    console.error("--strict: design system warnings are treated as errors");
    process.exit(1);
  }
  console.log("warning mode: not failing the build");
}
