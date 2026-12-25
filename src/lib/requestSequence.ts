/**
 * 单调递增请求序号守卫：只让最新一次请求的响应应用状态或回滚，
 * 过时的迟到回包（例如连切主题/语言后的旧设置响应）直接忽略。
 */
export type RequestSeqHolder = { current: number };

export function nextRequestSeq(holder: RequestSeqHolder): number {
  holder.current += 1;
  return holder.current;
}

export function invalidateRequestSeq(holder: RequestSeqHolder): number {
  holder.current += 1;
  return holder.current;
}

export function isLatestRequestSeq(holder: RequestSeqHolder, seq: number): boolean {
  return seq === holder.current;
}

/** 请求既要仍为最新导航，也要用户点击后仍停留在发起时页签，防止慢回包抢回页面。 */
export function isOriginRequestCurrent(
  holder: RequestSeqHolder,
  seq: number,
  originTab: string,
  currentTab: string,
): boolean {
  return isLatestRequestSeq(holder, seq) && originTab === currentTab;
}
