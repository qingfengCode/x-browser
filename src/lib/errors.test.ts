import { describe, expect, it } from "vitest";
import { friendlyError } from "./errors";

describe("friendlyError", () => {
  it("maps auth failures to a Chinese hint", () => {
    expect(friendlyError("401 Unauthorized")).toBe("API Key 无效或未授权");
    expect(friendlyError("invalid api key")).toBe("API Key 无效或未授权");
    expect(friendlyError("未授权访问")).toBe("API Key 无效或未授权");
  });

  it("maps network failures to a Chinese hint", () => {
    expect(friendlyError("fetch failed")).toBe("网络连接失败");
    expect(friendlyError("Request timed out")).toBe("网络连接失败");
    expect(friendlyError("ECONNREFUSED 127.0.0.1:8080")).toBe("网络连接失败");
  });

  it("maps missing-provider errors to a Chinese hint", () => {
    expect(friendlyError("no active provider")).toBe("未配置 AI 模型");
    expect(friendlyError("LLM not configured")).toBe("未配置 AI 模型");
  });

  it("passes unknown errors through unchanged", () => {
    expect(friendlyError("some other failure")).toBe("some other failure");
  });

  it("tolerates empty input", () => {
    expect(friendlyError("")).toBe("");
  });
});
