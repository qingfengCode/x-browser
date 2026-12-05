import { describe, expect, it } from "vitest";
import { settleReply, type TurnEnd } from "./chatReply";

const end = (overrides: Partial<TurnEnd> = {}): TurnEnd => ({
  sawEvent: true,
  sawDone: true,
  sawThinking: false,
  truncated: false,
  ...overrides,
});

describe("settleReply", () => {
  it("leaves a real reply alone, and marks one the provider cut off", () => {
    expect(settleReply("你好！", end())).toEqual({ content: "你好！", hint: false });
    const cut = settleReply("半句话", end({ truncated: true }));
    expect(cut.hint).toBe(false);
    expect(cut.content).toBe(
      "半句话\n\n⚠️ 回复因达到输出长度上限被截断，可能不完整。",
    );
  });

  it("names the kind of nothing an empty reply was", () => {
    // Nothing at all.
    expect(settleReply("", end())).toEqual({
      content: "模型返回了空内容（既没有正文，也没有报错）。可以点「重新生成」再试一次。",
      hint: true,
    });
    // Thinking only.
    expect(settleReply("", end({ sawThinking: true }))).toEqual({
      content: "（模型只输出了思考过程，没有正文）",
      hint: true,
    });
    // Out of output before the first character.
    const starved = settleReply("", end({ truncated: true, sawThinking: true }));
    expect(starved.hint).toBe(true);
    expect(starved.content).toContain("输出长度上限");
    // Whitespace is not a reply either.
    expect(settleReply(" \n", end()).hint).toBe(true);
  });

  it("a stream that closed without a done is a broken reply, never a clean one", () => {
    // Not one event arrived: the backend failed.
    expect(settleReply("", end({ sawDone: false, sawEvent: false }))).toEqual({
      content: "出错了：没有收到模型服务的任何输出。",
      hint: true,
    });
    // Part of a reply arrived: it is kept, and marked as partial.
    const partial = settleReply("前半句", end({ sawDone: false }));
    expect(partial).toEqual({
      content: "前半句\n\n⚠️ 连接中断，回复可能不完整。",
      hint: false,
    });
    expect(settleReply("", end({ sawDone: false })).hint).toBe(true);
  });

  it("never shows the old empty-reply placeholder, nor a blank bubble", () => {
    const cases: TurnEnd[] = [];
    for (const sawEvent of [false, true])
      for (const sawDone of [false, true])
        for (const sawThinking of [false, true])
          for (const truncated of [false, true])
            cases.push({ sawEvent, sawDone, sawThinking, truncated });
    for (const e of cases) {
      for (const content of ["", "正文"]) {
        const settled = settleReply(content, e);
        expect(settled.content, JSON.stringify([e, content])).not.toContain("空回复");
        expect(settled.content.trim(), JSON.stringify([e, content])).not.toBe("");
      }
    }
  });
});
