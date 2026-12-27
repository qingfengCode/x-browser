import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import SkillManager from "./SkillManager.vue";
import type { SavedSkill } from "../composables/useSkills";

const sample: SavedSkill = {
  id: "s1",
  name: "原有技能",
  description: "原始描述",
  content: "原始内容",
  source: "手动创建",
  ts: 1,
};

describe("SkillManager — save keeps draft until persistence succeeds (R-089)", () => {
  let wrapper: VueWrapper | undefined;

  beforeEach(() => {
    document.body.innerHTML = "";
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = undefined;
    document.body.innerHTML = "";
  });

  it("create: done(false) keeps creator form and inputs; done(true) closes and clears", async () => {
    const dones: Array<(ok: boolean) => void> = [];
    const onCreate = vi.fn((_draft: unknown, done?: (ok: boolean) => void) => {
      if (done) dones.push(done);
    });
    wrapper = mount(SkillManager, {
      props: { skills: [sample], canUse: true, onCreate },
    }) as unknown as VueWrapper;

    const newBtn = wrapper.findAll(".mgr-head button").find((b) => b.text().includes("新建"))!;
    await newBtn.trigger("click");

    const inputs = wrapper.findAll(".mgr-form input");
    await inputs[0].setValue("新技能草稿");
    await inputs[1].setValue("草稿描述");
    await wrapper.find(".mgr-form textarea").setValue("草稿正文");

    await wrapper.find(".mgr-form button.primary").trigger("click");
    expect(onCreate).toHaveBeenCalledTimes(1);
    expect(onCreate.mock.calls[0][0]).toMatchObject({ name: "新技能草稿", content: "草稿正文" });
    // Form stays open while save is in flight.
    expect(wrapper.find(".mgr-form").exists()).toBe(true);

    // Backend failed -> form MUST stay open with the typed draft untouched.
    dones[0](false);
    await flushPromises();
    expect(wrapper.find(".mgr-form").exists()).toBe(true);
    expect((wrapper.findAll(".mgr-form input")[0].element as HTMLInputElement).value).toBe(
      "新技能草稿",
    );
    expect((wrapper.find(".mgr-form textarea").element as HTMLTextAreaElement).value).toBe(
      "草稿正文",
    );

    // Retry -> succeeds -> form closes and fresh draft resets.
    await wrapper.find(".mgr-form button.primary").trigger("click");
    expect(dones).toHaveLength(2);
    dones[1](true);
    await flushPromises();
    expect(wrapper.find(".mgr-form").exists()).toBe(false);
  });

  it("edit: done(false) keeps edit form and edited values; done(true) exits edit mode", async () => {
    const dones: Array<(ok: boolean) => void> = [];
    const onUpdate = vi.fn((_id: string, _patch: unknown, done?: (ok: boolean) => void) => {
      if (done) dones.push(done);
    });
    wrapper = mount(SkillManager, {
      props: { skills: [sample], canUse: true, onUpdate },
    }) as unknown as VueWrapper;

    await wrapper
      .findAll(".mgr-actions button")
      .find((b) => b.text().includes("编辑"))!
      .trigger("click");
    const editInput = wrapper.find(".mgr-form input");
    await editInput.setValue("修改后的名字");
    await wrapper.find(".mgr-form button.primary").trigger("click");
    expect(onUpdate).toHaveBeenCalledTimes(1);
    expect(onUpdate.mock.calls[0][0]).toBe("s1");

    dones[0](false);
    await flushPromises();
    // Still in edit mode with edited value preserved.
    expect(wrapper.find(".mgr-form").exists()).toBe(true);
    expect((wrapper.find(".mgr-form input").element as HTMLInputElement).value).toBe(
      "修改后的名字",
    );

    await wrapper.find(".mgr-form button.primary").trigger("click");
    dones[1](true);
    await flushPromises();
    expect(wrapper.find(".mgr-form").exists()).toBe(false);
    expect(wrapper.find(".mgr-row").exists()).toBe(true);
  });

  it("edit: slow save from cancelled session cannot close reopened SAME skill form or wipe its draft", async () => {
    const dones: Array<(ok: boolean) => void> = [];
    const onUpdate = vi.fn((_id: string, _patch: unknown, done?: (ok: boolean) => void) => {
      if (done) dones.push(done);
    });
    wrapper = mount(SkillManager, {
      props: { skills: [sample], canUse: true, onUpdate },
    }) as unknown as VueWrapper;

    const clickEdit = async () => {
      await wrapper!
        .findAll(".mgr-actions button")
        .find((b) => b.text().includes("编辑"))!
        .trigger("click");
    };

    await clickEdit();
    await wrapper.find(".mgr-form input").setValue("第一次修改");
    await wrapper.find(".mgr-form button.primary").trigger("click");
    expect(onUpdate).toHaveBeenCalledTimes(1);
    expect(dones).toHaveLength(1);
    // Save in flight disables the primary button (single-save guard).
    expect((wrapper.find(".mgr-form button.primary").element as HTMLButtonElement).disabled).toBe(
      true,
    );

    // Cancel while the slow save is still in flight, then reopen the SAME skill.
    await wrapper
      .findAll(".mgr-form button")
      .find((b) => b.text().includes("取消"))!
      .trigger("click");
    expect(wrapper.find(".mgr-form").exists()).toBe(false);

    await clickEdit();
    await wrapper.find(".mgr-form input").setValue("重开后的新草稿");
    await wrapper.find(".mgr-form textarea").setValue("重开后的正文");

    // Old session's save now resolves TRUE — must NOT close the new editor!
    dones[0](true);
    await flushPromises();

    expect(wrapper.find(".mgr-form").exists()).toBe(true);
    expect((wrapper.find(".mgr-form input").element as HTMLInputElement).value).toBe(
      "重开后的新草稿",
    );
    expect((wrapper.find(".mgr-form textarea").element as HTMLTextAreaElement).value).toBe(
      "重开后的正文",
    );
    // Old save completion also releases `saving` cleanly so retry works.
    expect((wrapper.find(".mgr-form button.primary").element as HTMLButtonElement).disabled).toBe(
      false,
    );

    // A fresh save of the new session still closes on its own done(true).
    await wrapper.find(".mgr-form button.primary").trigger("click");
    expect(onUpdate).toHaveBeenCalledTimes(2);
    expect(onUpdate.mock.calls[1][1]).toMatchObject({
      name: "重开后的新草稿",
      content: "重开后的正文",
    });
    dones[1](true);
    await flushPromises();
    expect(wrapper.find(".mgr-form").exists()).toBe(false);
  });
});
