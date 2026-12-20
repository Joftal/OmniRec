// Node 24 的 globSync 也能在 Windows 上发现新增用例，无需依赖 shell 通配符。
import { execFileSync } from "node:child_process";
import { globSync } from "node:fs";

const options = { cwd: new URL("../", import.meta.url), stdio: "inherit" };
const suites = (pattern) => globSync(pattern, { cwd: options.cwd }).sort();

execFileSync(process.execPath, ["scripts/check-dead-code.mjs"], options);
const tests = suites("scripts/**/*.test.mjs");
if (!tests.length) throw new Error("未找到 Node 测试文件");
execFileSync(process.execPath, ["--test", ...tests], options);
if (process.platform !== "win32") {
  for (const file of suites("scripts/**/*.test.sh")) execFileSync("bash", [file], options);
}
