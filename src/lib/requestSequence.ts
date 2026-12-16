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
