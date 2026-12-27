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

/** Auth/API-key errors. Deliberately TIGHT because `errorMessage` runs on ALL
 *  IPC errors (file, path permission, download, MCP…), not just LLM calls:
 *  - `\b401\b` / `\b403\b` word-bounded HTTP statuses (never matches "1401ms").
 *  - `unauthor` (`unauthorized` / `unauthorised`).
 *  - `api key` / `api_key` / `apikey` paired nearby with invalid/expired/etc.,
 *    NEVER bare `invalid.*key` (which matched "invalid parameter: monkey").
 *  - `forbidden` only together with an HTTP 401/403 status context (never a
 *    bare filesystem/workspace permission "forbidden" error).
 *  - Targeted Chinese auth phrases instead of bare `无权` (目录无权访问). */
const AUTH_ERROR_RE = new RegExp(
  [
    "\\b401\\b",
    "\\b403\\b",
    "unauthor",
    "\\bapi[ _-]?key[^.\\n]{0,40}(invalid|incorrect|unauthorized|unauthorised|expired|missing)",
    "(invalid|incorrect|expired)[^.\\n]{0,30}api[ _-]?key",
    "invalid[^.\\n]{0,20}apikey|apikey[^.\\n]{0,20}(invalid|incorrect|expired)",
    "未授权|密钥无效|密钥错误|无效的密钥|令牌无效|身份验证失败",
    "forbidden[^.\\n]{0,20}\\b(401|403)\\b|\\b(401|403)\\b[^.\\n]{0,20}forbidden",
  ].join("|"),
  "i",
);

const NETWORK_ERROR_RE =
  /network|fetch failed|timeout|timed out|econnrefused|econnreset|dns|failed to fetch|connect/i;

const CONFIG_ERROR_RE =
  /no active provider|未配置|not configured|no provider|missing[^.\n]{0,20}provider/i;

/** Turn a raw backend/Rust error string into a friendlier Chinese hint.
 *  Mapped hints ALWAYS append the original `raw` so diagnostic details
 *  (URLs, status text, provider error codes) are never swallowed. Unknown
 *  errors pass through unchanged. */
export function friendlyError(raw: string): string {
  const s = raw || "";
  // Idempotent: callers compose `friendlyError(errorMessage(e))` and the
  // backend already emits some canonical hints (e.g. exactly "未配置 AI 模型").
  // Re-wrapping an existing hint duplicated its prefix.
  if (
    s === "API Key 无效或未授权" ||
    s.startsWith("API Key 无效或未授权：") ||
    s === "网络连接失败" ||
    s.startsWith("网络连接失败：") ||
    s === "未配置 AI 模型" ||
    s.startsWith("未配置 AI 模型：")
  ) {
    return s;
  }
  if (AUTH_ERROR_RE.test(s)) {
    return `API Key 无效或未授权：${s}`;
  }
  if (NETWORK_ERROR_RE.test(s)) {
    return `网络连接失败：${s}`;
  }
  if (CONFIG_ERROR_RE.test(s)) {
    return `未配置 AI 模型：${s}`;
  }
  return s;
}
