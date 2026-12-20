// 覆盖本项目使用的 ESM 引用、静态 invoke 调用和 Tauri 命令注册表。
// 使用 Vite 自带的解析器，避免把注释、字符串里的代码当作真实调用。
import { globSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { parseSync } from "vite";

function walk(node, visit) {
  if (!node || typeof node !== "object") return;
  if (node.type) visit(node);
  for (const value of Object.values(node)) walk(value, visit);
}

function registeredCommands(source) {
  const code = source.replace(/\/\*[\s\S]*?\*\/|\/\/.*/g, "");
  const handlers = code.match(/tauri::generate_handler!\s*\[([\s\S]*?)\]\s*\)/)?.[1];
  if (!handlers) throw new Error("找不到 Tauri 命令注册表");
  const commands = new Map();
  for (const item of handlers.split(",")) {
    if (!item.trim()) continue;
    const name = item.match(/(?:\w+::)*(\w+)\s*$/)?.[1];
    if (!name) throw new Error("无法识别命令注册项 " + item.trim());
    commands.set(name, /#\s*\[cfg\(\s*debug_assertions\s*\)\]/.test(item));
  }
  return commands;
}

export function checkReferences(root) {
  const read = file => readFileSync(join(root, file), "utf8");
  const dependencies = Object.keys(JSON.parse(read("package.json")).dependencies);
  const handlers = registeredCommands(read("src-tauri/src/lib.rs"));
  const calls = new Set();
  const imports = new Set();
  const wrappers = new Set();
  const usedWrappers = new Set();

  for (const file of globSync(["src/**/*.{js,jsx,ts,tsx,mjs}", "vite.config.ts"], { cwd: root })) {
    const { program, errors } = parseSync(file, read(file));
    if (errors.length) throw new Error(file + " " + errors[0].message);
    const invokeNames = new Set();
    for (const node of program.body) {
      if (node.type === "ExportNamedDeclaration" && file.replaceAll("\\", "/") === "src/lib/ipc.ts"
        && node.declaration?.type === "FunctionDeclaration") {
        wrappers.add(node.declaration.id.name);
      }
      if (node.type !== "ImportDeclaration") continue;
      const from = node.source.value;
      for (const spec of node.specifiers) {
        if (spec.imported?.name === "invoke" && (from === "@tauri-apps/api/core" || /\/invoke$/.test(from))) {
          invokeNames.add(spec.local.name);
        }
        if (/\/ipc$/.test(from) && spec.imported) usedWrappers.add(spec.imported.name);
      }
    }
    walk(program, node => {
      if (node.source?.type === "Literal") imports.add(node.source.value);
      if (node.type !== "CallExpression" || !invokeNames.has(node.callee.name)) return;
      const command = node.arguments[0];
      if (command?.type === "Literal" && typeof command.value === "string") calls.add(command.value);
      if (command?.type === "TemplateLiteral" && !command.expressions.length) calls.add(command.quasis[0].value.cooked);
    });
  }
  for (const file of globSync("src/**/*.css", { cwd: root })) {
    const css = read(file).replace(/\/\*[\s\S]*?\*\//g, "");
    for (const match of css.matchAll(/@import\s+(?:url\(\s*)?["']([^"']+)/g)) imports.add(match[1]);
  }

  const issues = [];
  for (const dep of dependencies) {
    if (![...imports].some(path => path === dep || path.startsWith(dep + "/"))) issues.push("未引用的运行时依赖 " + dep);
  }
  for (const name of calls) {
    if (!handlers.has(name)) issues.push("后端未注册 " + name);
  }
  for (const [name, debugOnly] of handlers) {
    if (!debugOnly && !calls.has(name)) issues.push("前端未调用 " + name);
  }
  for (const name of wrappers) {
    if (!usedWrappers.has(name)) issues.push("未使用的 IPC 导出 " + name);
  }
  return { issues, dependencies: dependencies.length, commands: handlers.size };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const result = checkReferences(process.cwd());
  if (result.issues.length) {
    console.error(result.issues.join("\n"));
    process.exitCode = 1;
  } else {
    console.log("引用检查通过，运行时依赖 %d 项，IPC 命令 %d 项", result.dependencies, result.commands);
  }
}
