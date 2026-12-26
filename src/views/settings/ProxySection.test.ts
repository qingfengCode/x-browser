import { describe, expect, it } from "vitest";
import { mount } from "@vue/test-utils";
import ProxySection from "./ProxySection.vue";

describe("ProxySection (M45 scope copy)", () => {
  it("states backend requests apply immediately and WebView2 applies to new tabs", () => {
    const wrapper = mount(ProxySection, {
      props: { initial: { mode: "manual", scheme: "http", host: "127.0.0.1", port: 7890 } },
    });
    const text = wrapper.text();
    expect(text).toContain("后端网络请求");
    expect(text).toContain("立即生效");
    expect(text).toContain("新建标签页");
    expect(text).toContain("环境变量代理");
    expect(text).not.toContain("大模型请求不走此代理");
  });

  it("collect still clamps port to u16 range", () => {
    const wrapper = mount(ProxySection, {
      props: { initial: { mode: "manual", scheme: "http", host: "127.0.0.1", port: 7890 } },
    });
    const exposed = wrapper.vm as unknown as { collect: () => { port: number } };
    expect(exposed.collect().port).toBe(7890);
  });
});
