import type { DanmakuMessage } from "../../lib/bindings/DanmakuMessage";
import { superChatTier } from "./superChatStyle.ts";

// 只拆开平台适配器生成的末尾数量。礼物名本身可以包含数字、空格和乘号。
// 保留数量原文供回放搜索匹配，列表统一展示为 × N。
export function listGift(content: string) {
  const suffix = /\s([×xX]\s*(\d+))$/u.exec(content.trimEnd());
  if (!suffix) return null;
  const verb = /^(赠送|开通了)\s+/u.exec(content);
  const nameStart = verb?.[0].length ?? 0;
  const name = content.slice(nameStart, suffix.index).trimEnd();
  if (!name) return null;
  return {
    name, nameStart, verbLength: verb?.[1].length ?? 0,
    count: suffix[2], countStart: suffix.index + 1, countLength: suffix[1].length,
  };
}

// 仅信任平台提供的 SC 数据。无卡片的斗鱼消息和旧录像保留全文，不能将正文中的金额当成支付凭证。
export function listSuperChat({ superChat, content }: Pick<DanmakuMessage, "superChat" | "content">) {
  const price = superChat?.price;
  const amount = typeof price === "number" && Number.isFinite(price) && price > 0 ? price : null;
  const prefix = amount === null ? "" : `[${amount} 元]`;
  const prefixLength = content.startsWith(prefix) ? prefix.length : 0;
  const body = superChat?.message || (prefixLength ? content.slice(prefixLength).trimStart() : content);
  return {
    amount,
    tier: amount === null ? "unknown" : superChatTier(amount).min,
    prefixLength,
    body,
    bodyStart: content.endsWith(body) ? content.length - body.length : undefined,
  };
}
