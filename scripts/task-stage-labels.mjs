// 可复用的一致性检查：前端 TaskPresentation.STAGE_KEYS 与 Rust labels.rs 的两套
// 阶段映射、以及 i18n 中英任务阶段文案必须逐项一致，防止某一侧补了阶段名而另一侧漏掉。

function lookup(object, key) {
  return key.split(".").reduce((value, part) => (value == null ? undefined : value[part]), object);
}

function parseRustMap(source, name) {
  const declaration = source.indexOf(`pub const ${name}`);
  if (declaration < 0) return { entries: null, duplicates: [] };
  const start = source.indexOf("&[", declaration);
  const end = source.indexOf("];", start);
  if (start < 0 || end < 0) return { entries: null, duplicates: [] };
  const body = source.slice(start, end);
  const entries = new Map();
  const duplicates = [];
  for (const match of body.matchAll(/\("((?:[^"\\]|\\.)*)",\s*"((?:[^"\\]|\\.)*)"\)/g)) {
    const key = match[1];
    if (entries.has(key)) duplicates.push(`${name}:${key}`);
    entries.set(key, match[2]);
  }
  return { entries, duplicates };
}

function parseFrontendStageKeys(source) {
  const declaration = source.indexOf("export const STAGE_KEYS");
  if (declaration < 0) return { entries: null, duplicates: [] };
  const start = source.indexOf("{", declaration);
  const end = source.indexOf("\n};", start);
  if (start < 0 || end < 0) return { entries: null, duplicates: [] };
  const body = source.slice(start + 1, end);
  const entries = new Map();
  const duplicates = [];
  for (const line of body.split("\n")) {
    const match = line.match(/^\s*([A-Za-z0-9_]+)\s*:\s*"([^"]+)"\s*,?\s*$/);
    if (!match) continue;
    const [, key, i18nKey] = match;
    if (entries.has(key)) duplicates.push(`STAGE_KEYS:${key}`);
    entries.set(key, i18nKey);
  }
  return { entries, duplicates };
}

export function collectStageLabelIssues({ presentationSource, labelsSource, zh, en }) {
  const issues = [];
  const frontend = parseFrontendStageKeys(presentationSource);
  const rustZh = parseRustMap(labelsSource, "STAGE_LABELS");
  const rustEn = parseRustMap(labelsSource, "STAGE_LABELS_EN");
  if (!frontend.entries) issues.push("前端 TaskPresentation.tsx 未找到 STAGE_KEYS");
  if (!rustZh.entries) issues.push("Rust labels.rs 未找到 STAGE_LABELS");
  if (!rustEn.entries) issues.push("Rust labels.rs 未找到 STAGE_LABELS_EN");
  if (!frontend.entries || !rustZh.entries || !rustEn.entries) return issues;

  for (const duplicate of [...frontend.duplicates, ...rustZh.duplicates, ...rustEn.duplicates]) {
    issues.push(`重复阶段键 ${duplicate}`);
  }
  const allKeys = new Set([
    ...frontend.entries.keys(),
    ...rustZh.entries.keys(),
    ...rustEn.entries.keys(),
  ]);
  for (const key of allKeys) {
    if (!frontend.entries.has(key)) issues.push(`Rust 阶段 ${key} 未在前端 STAGE_KEYS 映射`);
    if (!rustZh.entries.has(key)) issues.push(`阶段 ${key} 缺少 Rust 中文标签`);
    if (!rustEn.entries.has(key)) issues.push(`阶段 ${key} 缺少 Rust 英文标签`);
    if (!frontend.entries.has(key)) continue;
    const i18nKey = frontend.entries.get(key);
    const zhValue = lookup(zh, i18nKey);
    const enValue = lookup(en, i18nKey);
    if (typeof zhValue !== "string") issues.push(`阶段 ${key} 缺少中文文案 ${i18nKey}`);
    if (typeof enValue !== "string") issues.push(`阶段 ${key} 缺少英文文案 ${i18nKey}`);
    const rustZhValue = rustZh.entries.get(key);
    const rustEnValue = rustEn.entries.get(key);
    if (rustZhValue !== undefined && typeof zhValue === "string" && rustZhValue !== zhValue) {
      issues.push(`阶段 ${key} 中文不一致: Rust="${rustZhValue}" i18n="${zhValue}"`);
    }
    if (rustEnValue !== undefined && typeof enValue === "string" && rustEnValue !== enValue) {
      issues.push(`阶段 ${key} 英文不一致: Rust="${rustEnValue}" i18n="${enValue}"`);
    }
  }
  return issues;
}
