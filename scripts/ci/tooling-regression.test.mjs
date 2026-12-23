import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { checkReferences } from "../check-dead-code.mjs";

test("Node 运行时、项目声明与 .node-version 一致，类型包匹配主版本", () => {
  const version = readFileSync(new URL("../../.node-version", import.meta.url), "utf8").trim();
  const pkg = JSON.parse(readFileSync(new URL("../../package.json", import.meta.url), "utf8"));
  assert.equal(process.versions.node, version);
  assert.equal(pkg.engines.node, version);
  assert.equal(pkg.devDependencies["@types/node"].split(".")[0], version.split(".")[0]);
  assert.match(pkg.packageManager, /^pnpm@\d+\.\d+\.\d+$/);
});

test("CI 和发布构建从项目文件读取 Node 和 pnpm 版本", () => {
  for (const file of ["ci.yml", "build-release.yml"]) {
    const source = readFileSync(new URL("../../.github/workflows/" + file, import.meta.url), "utf8");
    const steps = source.split(/^      - /m);
    for (const [action, input] of [
      ["actions/setup-node", "node-version-file: .node-version"],
      ["pnpm/action-setup", "package_json_file: package.json"],
    ]) {
      const setup = steps.filter(step => step.includes(`uses: ${action}@`));
      assert.ok(setup.length > 0, `${file} ${action}`);
      for (const step of setup) {
        assert.ok(step.includes(input), `${file} ${input}`);
        assert.doesNotMatch(step, /^\s*(?:node-)?version:/m, file);
      }
    }
  }
});

test("CI、发布流程和本地依赖检查共用测试入口", () => {
  for (const file of [".github/workflows/ci.yml", ".github/workflows/build-release.yml", "scripts/check-deps.sh"]) {
    const source = readFileSync(new URL("../../" + file, import.meta.url), "utf8");
    assert.match(source, /^\s*pnpm test\s*$/m, file);
    assert.doesNotMatch(source, /node --test scripts\//, file);
  }
});

test("CI 和发布流程在 Rust 录制测试之前准备 FFmpeg", () => {
  for (const workflow of ["ci.yml", "build-release.yml"]) {
    const source = readFileSync(new URL("../../.github/workflows/" + workflow, import.meta.url), "utf8");
    const setup = source.indexOf("uses: ./.github/actions/setup-test-ffmpeg");
    assert.ok(setup >= 0 && setup < source.indexOf("cargo test --locked --lib"), workflow);
  }
});

test("识别依赖子路径、动态导入、样式、invoke 别名和仅调试注册的命令", t => {
  const root = mkdtempSync(join(tmpdir(), "omnirec-refs-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const write = (file, source) => writeFileSync(join(root, file), source);
  mkdirSync(join(root, "src/lib"), { recursive: true });
  mkdirSync(join(root, "src-tauri/src"), { recursive: true });
  write("package.json", JSON.stringify({ dependencies: { "@scope/ui": "1", player: "1", style: "1", unused: "1" } }));
  write("src/app.tsx", [
    'import { open } from "./lib/ipc";',
    'export { Button } from "@scope/ui/button";',
    'const player = import("player");',
    '// import "unused";',
  ].join("\n"));
  write("src/app.css", '@import "style/base";');
  write("src/lib/ipc.ts", [
    'import { invoke as call } from "./invoke";',
    'export function open() { return call<string>("open"); }',
    'export function orphan() { return call("missing"); }',
    '// call("legacy");',
  ].join("\n"));
  write("src-tauri/src/lib.rs", [
    '.invoke_handler(tauri::generate_handler![',
    '  commands::open, commands::legacy, // commands::missing,',
    '  #[cfg(debug_assertions)] commands::demo,',
    '])',
  ].join("\n"));
  assert.deepEqual(checkReferences(root).issues.sort(), [
    "未引用的运行时依赖 unused", "后端未注册 missing", "前端未调用 legacy", "未使用的 IPC 导出 orphan",
  ].sort());
});
