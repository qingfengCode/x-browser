import { describe, expect, it } from "vitest";
import { ref } from "vue";
import { useInputHistory } from "./useInputHistory";

/** Bare key event (no target) — the composable falls back to content-based
 *  single-line checks. */
function key(k: string): KeyboardEvent {
  return new KeyboardEvent("keydown", { key: k });
}

/** Key event carrying a fake textarea target with a caret position, so the
 *  multi-line caret rules are exercised. */
function keyAt(k: string, selStart: number, selEnd = selStart): KeyboardEvent {
  const e = new KeyboardEvent("keydown", { key: k });
  Object.defineProperty(e, "target", {
    value: { selectionStart: selStart, selectionEnd: selEnd },
  });
  return e;
}

describe("useInputHistory — starting a browse", () => {
  it("↑ on EMPTY input recalls the newest sent text", () => {
    const input = ref("");
    const { push, recall } = useInputHistory(input);
    push("第一条");
    push("第二条");
    expect(recall(key("ArrowUp"))).toBe(true);
    expect(input.value).toBe("第二条");
  });

  it("↑ with a TYPED DRAFT also starts browsing (the old empty-only rule made ↑ feel dead)", () => {
    const input = ref("打了一半的草稿");
    const { push, recall } = useInputHistory(input);
    push("历史");
    expect(recall(key("ArrowUp"))).toBe(true);
    expect(input.value).toBe("历史");
  });

  it("↑ does nothing when history is empty", () => {
    const input = ref("x");
    const { recall } = useInputHistory(input);
    expect(recall(key("ArrowUp"))).toBe(false);
  });
});

describe("useInputHistory — continuous browsing", () => {
  it("repeated ↑ walks older, entry by entry", () => {
    const input = ref("");
    const { push, recall } = useInputHistory(input);
    push("一");
    push("二");
    push("三");
    recall(key("ArrowUp")); // 三
    expect(recall(key("ArrowUp"))).toBe(true); // 二
    expect(input.value).toBe("二");
    expect(recall(key("ArrowUp"))).toBe(true); // 一 (oldest — stays)
    expect(input.value).toBe("一");
    expect(recall(key("ArrowUp"))).toBe(true); // clamped at the oldest
    expect(input.value).toBe("一");
  });

  it("↓ walks forward and past the newest RESTORES the draft", () => {
    const input = ref("草稿");
    const { push, recall } = useInputHistory(input);
    push("a");
    push("b");
    recall(key("ArrowUp")); // → b (draft saved)
    recall(key("ArrowUp")); // → a
    expect(recall(key("ArrowDown"))).toBe(true);
    expect(input.value).toBe("b");
    expect(recall(key("ArrowDown"))).toBe(true); // past newest → draft
    expect(input.value).toBe("草稿");
    // Browse mode left: ↓ is now the default caret move again.
    expect(recall(key("ArrowDown"))).toBe(false);
  });

  it("editing a recalled entry locks recall: only an EMPTY input can browse again", () => {
    const input = ref("");
    const { push, recall } = useInputHistory(input);
    push("旧任务");
    push("新任务");
    recall(key("ArrowUp")); // 新任务
    recall(key("ArrowUp")); // 旧任务
    input.value = "旧任务（改）";
    // The edit makes it the user's own text: ↑ moves the caret, no content
    // swap, browse mode silently left AND locked.
    expect(recall(key("ArrowUp"))).toBe(false);
    expect(input.value).toBe("旧任务（改）");
    // Locked with non-empty content: further ↑/↓ stay caret keys.
    expect(recall(key("ArrowUp"))).toBe(false);
    expect(recall(key("ArrowDown"))).toBe(false);
    expect(input.value).toBe("旧任务（改）");
    // Emptying the input is the key: ↑ starts a fresh browse.
    input.value = "";
    expect(recall(key("ArrowUp"))).toBe(true);
    expect(input.value).toBe("新任务");
    expect(recall(key("ArrowDown"))).toBe(true); // past newest → draft ""
    expect(input.value).toBe("");
  });

  it("sending (push) unlocks recall even with content present", () => {
    const input = ref("");
    const h = useInputHistory(input);
    h.push("a");
    h.recall(key("ArrowUp")); // browsing
    input.value = "a（改）";
    expect(h.recall(key("ArrowUp"))).toBe(false); // locked
    h.push("a（改）"); // sent → unlocked
    // A non-empty fresh draft can start browsing again (no lock anymore).
    expect(h.recall(key("ArrowUp"))).toBe(true);
    expect(input.value).toBe("a（改）"); // newest entry
  });

  it("push (send) leaves browse mode", () => {
    const input = ref("");
    const h = useInputHistory(input);
    h.push("a");
    h.recall(key("ArrowUp")); // browsing
    h.push("新发送");
    // Next ↑ starts a FRESH browse from the newest (= 新发送), draft = "a".
    expect(h.recall(key("ArrowUp"))).toBe(true);
    expect(input.value).toBe("新发送");
  });

  it("consecutive duplicates collapse", () => {
    const input = ref("");
    const h = useInputHistory(input);
    h.push("same");
    h.push("same");
    h.recall(key("ArrowUp"));
    expect(input.value).toBe("same");
    expect(h.recall(key("ArrowDown"))).toBe(true);
    expect(input.value).toBe("");
  });
});

describe("useInputHistory — multi-line caret protection", () => {
  it("↑ does NOT hijack the caret when it sits below the first line", () => {
    const input = ref("第一行\n第二行");
    const { push, recall } = useInputHistory(input);
    push("历史");
    // caret at offset 5 = start of the second line
    expect(recall(keyAt("ArrowUp", 5))).toBe(false);
    expect(input.value).toBe("第一行\n第二行");
    // caret on the first line → browse starts
    expect(recall(keyAt("ArrowUp", 2))).toBe(true);
    expect(input.value).toBe("历史");
  });

  it("↓ does NOT hijack the caret when text follows on later lines", () => {
    const input = ref("a\nb");
    const { push, recall } = useInputHistory(input);
    push("h");
    // Start browsing with the caret on the FIRST line (offset 0).
    expect(recall(keyAt("ArrowUp", 0))).toBe(true);
    expect(input.value).toBe("h");
    // Caret now inside the (single-line) recalled value: ↓ browses forward
    // past the newest entry → the multi-line draft comes back.
    expect(recall(keyAt("ArrowDown", 1))).toBe(true);
    expect(input.value).toBe("a\nb");
  });
});
