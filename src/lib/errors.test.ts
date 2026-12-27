import { describe, expect, it } from "vitest";
import { errorMessage, friendlyError } from "./errors";

describe("friendlyError", () => {
  it("maps auth failures to a Chinese hint AND preserves the raw detail", () => {
    for (const raw of [
      "401 Unauthorized",
      "HTTP 401 Unauthorized: invalid api key",
      "invalid api key",
      "Incorrect API key provided",
      "api_key expired for org-1",
      "未授权访问",
      "API 密钥无效",
      "403 Forbidden",
    ]) {
      const out = friendlyError(raw);
      expect(out).toContain("API Key 无效或未授权");
      expect(out).toContain(raw);
    }
  });

  it("maps network failures to a Chinese hint AND preserves raw", () => {
    for (const raw of [
      "fetch failed",
      "Request timed out",
      "ECONNREFUSED 127.0.0.1:8080",
      "fetch failed after 1401ms", // 1401 must NOT trip \b401\b
    ]) {
      const out = friendlyError(raw);
      expect(out).toContain("网络连接失败");
      expect(out).toContain(raw);
    }
  });

  it("maps missing-provider errors to a Chinese hint AND preserves raw", () => {
    for (const raw of ["no active provider", "LLM not configured", "未配置模型"]) {
      const out = friendlyError(raw);
      expect(out).toContain("未配置 AI 模型");
      expect(out).toContain(raw);
    }
  });

  it("does NOT misclassify unrelated errors as API key failures (L17)", () => {
    // 1401ms duration is not HTTP 401, and not a network word beyond "fetch failed".
    expect(friendlyError("task failed after 1401ms")).not.toContain("API Key");
    expect(friendlyError("port 1401 unreachable locally")).not.toContain("API Key");

    // Filesystem / workspace permission "forbidden" without HTTP status context.
    expect(friendlyError("forbidden: path outside workspace")).toBe(
      "forbidden: path outside workspace",
    );
    // Bare `无权` on a directory must not become an API-key error.
    expect(friendlyError("当前用户对该目录无权访问")).toBe("当前用户对该目录无权访问");
    // `monkey` ends in `key` — must not match broad invalid.*key.
    expect(friendlyError("invalid parameter: monkey")).toBe("invalid parameter: monkey");
    expect(friendlyError("session key mismatch: expected key A got key B")).toBe(
      "session key mismatch: expected key A got key B",
    );
  });

  it("passes unknown errors through unchanged", () => {
    expect(friendlyError("some other failure")).toBe("some other failure");
  });

  it("tolerates empty input", () => {
    expect(friendlyError("")).toBe("");
  });

  it("is idempotent and never duplicates a canonical hint prefix", () => {
    expect(friendlyError("未配置 AI 模型")).toBe("未配置 AI 模型");
    const mapped = friendlyError("401 Unauthorized");
    expect(friendlyError(mapped)).toBe(mapped);
    expect(errorMessage(new Error("401 Unauthorized"))).toBe(mapped);
    expect(friendlyError(errorMessage(new Error("401 Unauthorized")))).toBe(mapped);
  });

  it("errorMessage handles Error instances and structured { code, message } payloads", () => {
    expect(errorMessage(new Error("HTTP 401 Unauthorized"))).toContain(
      "API Key 无效或未授权：HTTP 401 Unauthorized",
    );
    expect(errorMessage({ code: "FS_DENIED", message: "forbidden: path outside workspace" })).toBe(
      "forbidden: path outside workspace",
    );
    expect(errorMessage("plain string failure")).toBe("plain string failure");
  });
});
