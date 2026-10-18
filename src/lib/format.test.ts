import { describe, expect, it } from "vitest";
import { fmtTime } from "./format";

describe("fmtTime", () => {
  it("formats today as HH:MM", () => {
    const now = new Date();
    expect(fmtTime(now.getTime())).toMatch(/^\d{2}:\d{2}$/);
  });

  it("formats yesterday as 昨天", () => {
    const y = new Date();
    y.setDate(y.getDate() - 1);
    expect(fmtTime(y.getTime())).toBe("昨天");
  });

  it("formats older dates as M-D", () => {
    expect(fmtTime(new Date("2026-01-05").getTime())).toMatch(/^\d{1,2}-\d{1,2}$/);
  });
});
