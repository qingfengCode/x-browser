// Shared error → user-hint mapping for backend/Rust errors shown in the UI.

/**
 * Extract a displayable message from ANY thrown invoke error — string (the
 * legacy backend form) or the structured `{ code, message }` AppError the
 * converted commands reject with (workspace is first; the rest migrate).
 * The `code` field is left for callers that want to branch on it later.
 */
export function errorMessage(e: unknown): string {
  if (e && typeof e === "object" && "message" in e) {
    const msg = (e as { message?: unknown }).message;
    if (typeof msg === "string" && msg) return friendlyError(msg);
  }
  return friendlyError(String(e ?? ""));
}

/** Turn a raw backend/Rust error string into a friendlier Chinese hint.
 *  Unknown errors pass through unchanged. */
export function friendlyError(raw: string): string {
  const s = (raw || "").toLowerCase();
  if (/401|unauthor|forbidden|api[ _-]?key|invalid.*key|key.*invalid|未授权|无权/.test(s)) {
    return "API Key 无效或未授权";
  }
  if (
    /network|fetch failed|timeout|timed out|econnrefused|econnreset|dns|failed to fetch|connect/.test(
      s,
    )
  ) {
    return "网络连接失败";
  }
  if (/no active provider|未配置|not configured|no provider|missing.*provider/.test(s)) {
    return "未配置 AI 模型";
  }
  return raw;
}
