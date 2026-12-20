// 文档自检：围栏闭合、内链可达、表格列数一致。
// 用法：node scripts/check-docs.mjs
import { readFileSync, readdirSync, existsSync, statSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join, resolve } from "node:path";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const docsDir = join(root, "docs");
// 内部设计资料可以保留在开发者本地，但不随公开仓库分发。
// 本地存在且未被 .gitignore 排除时，继续执行完整文档检查，便于维护内部资料。
const docsIgnored = existsSync(join(root, ".gitignore")) &&
  readFileSync(join(root, ".gitignore"), "utf8")
    .split(/\r?\n/)
    .some((line) => line.trim() === "docs/");
const checkLocalDocs = existsSync(docsDir) && !docsIgnored;
const files = [
  join(root, "README.md"),
  ...(checkLocalDocs
    ? readdirSync(docsDir)
        .filter((name) => name.endsWith(".md"))
        .map((name) => join(docsDir, name))
    : []),
];

let problems = 0;
const report = (file, line, message) => {
  problems += 1;
  console.log(file.replace(root + "/", "") + ":" + line + " " + message);
};

// CommonMark fenced code block state machine: opening fence is up to three
// spaces followed by at least three backticks or tildes; closing fence must use
// the same character and be at least as long as the opening fence.
function fenceMask(lines) {
  const mask = new Array(lines.length).fill(false);
  let fence = null;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].replace(/\r$/, "");
    if (!fence) {
      const open = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
      if (open && !(open[1][0] === "`" && open[2].includes("`"))) {
        fence = { char: open[1][0], length: open[1].length };
        mask[i] = true;
      }
      continue;
    }
    mask[i] = true;
    const closeRe = new RegExp(
      `^ {0,3}${fence.char === "`" ? "`" : "~"}{${fence.length},}[ \\t]*$`,
    );
    if (closeRe.test(line)) fence = null;
  }
  return { mask, unclosed: fence !== null };
}

for (const file of files) {
  const text = readFileSync(file, "utf8");
  const lines = text.split("\n");
  const { mask: inFence, unclosed } = fenceMask(lines);

  // 字面控制字符会静默破坏路径/命令（例如 Windows 的 \f、\b 被写成 FF/BS）。
  lines.forEach((line, index) => {
    if (/[\x00-\x08\x0b\x0c\x0e-\x1f]/.test(line)) {
      report(file, index + 1, "包含字面控制字符");
    }
  });

  if (unclosed) report(file, lines.length, "代码围栏未闭合");

  // 表格：连续以 | 开头的行视为一个表，列数必须一致（跳过围栏代码块）。
  let block = [];
  const flush = () => {
    if (block.length >= 2) {
      const base = block[0].cells;
      block.forEach((item) => {
        if (item.cells !== base) report(file, item.line, "表格列数 " + item.cells + " 与表头 " + base + " 不一致");
      });
    }
    block = [];
  };
  lines.forEach((line, index) => {
    const trimmed = line.trim();
    if (!inFence[index] && trimmed.startsWith("|")) {
      const cells = trimmed.replace(/\\\|/g, "").replace(/^\||\|$/g, "").split("|").length;
      block.push({ line: index + 1, cells });
    } else {
      flush();
    }
  });
  flush();

  // 内链：只查相对路径与图片（跳过围栏代码块中的示例）。
  const linkRe = /!?\[[^\]]*\]\(([^)\s]+)\)/g;
  lines.forEach((line, index) => {
    if (inFence[index]) return;
    linkRe.lastIndex = 0;
    let match;
    while ((match = linkRe.exec(line)) !== null) {
      const target = match[1];
      if (/^(https?:|mailto:|#)/.test(target)) continue;
      const clean = decodeURIComponent(target.split("#")[0]);
      if (!clean) continue;
      const path = resolve(dirname(file), clean);
      if (!existsSync(path) || !statSync(path).isFile()) {
        report(file, index + 1, "内链文件不存在: " + target);
      }
    }
  });

  if (checkLocalDocs) {
    // 反引号里写 docs/xxx.md 时也要求文件存在，避免文档名漂移（跳过围栏代码块）。
    const codeRefRe = /`(docs\/[^`\s]+\.md)`/g;
    lines.forEach((line, index) => {
      if (inFence[index]) return;
      codeRefRe.lastIndex = 0;
      let match;
      while ((match = codeRefRe.exec(line)) !== null) {
        const path = resolve(root, match[1]);
        if (!existsSync(path) || !statSync(path).isFile()) {
          report(file, index + 1, "反引号文档引用不存在: " + match[1]);
        }
      }
    });
  }
}

// README 必须索引 docs/ 下每一篇 Markdown（围栏代码块里的示例链接不算索引）。
if (checkLocalDocs) {
  const readme = readFileSync(join(root, "README.md"), "utf8");
  const { mask: inFence } = fenceMask(readme.split("\n"));
  const linked = new Set();
  readme.split("\n").forEach((line, index) => {
    if (inFence[index]) return;
    for (const match of line.matchAll(/\(docs\/([^)#]+\.md)\)/g)) {
      linked.add(match[1]);
    }
  });
  for (const name of readdirSync(docsDir).filter((name) => name.endsWith(".md"))) {
    if (!linked.has(name)) report(join(root, "README.md"), 1, "README 未索引 docs/" + name);
  }
}

if (problems) {
  console.log("共 " + problems + " 处问题");
  process.exit(1);
}
console.log(checkLocalDocs
  ? "docs ok: " + files.length + " files"
  : "docs skipped: docs/ is kept as local-only material");
