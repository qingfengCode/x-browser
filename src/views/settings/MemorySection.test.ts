import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";

const { listCredentialsMock, listSitesMock, listProcsMock, saveCredentialMock } = vi.hoisted(
  () => ({
    listCredentialsMock: vi.fn(),
    listSitesMock: vi.fn(),
    listProcsMock: vi.fn(),
    saveCredentialMock: vi.fn(),
  })
);

vi.mock("../../lib/tauri", () => ({
  listCredentials: listCredentialsMock,
  listSiteKnowledge: listSitesMock,
  listProcedures: listProcsMock,
  saveCredential: saveCredentialMock,
  deleteCredential: vi.fn().mockResolvedValue(undefined),
  deleteSiteKnowledge: vi.fn().mockResolvedValue(undefined),
  deleteProcedure: vi.fn().mockResolvedValue(undefined),
}));

import MemorySection from "./MemorySection.vue";

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("MemorySection credential saving", () => {
  beforeEach(() => {
    listCredentialsMock.mockReset().mockResolvedValue([]);
    listSitesMock.mockReset().mockResolvedValue([]);
    listProcsMock.mockReset().mockResolvedValue([]);
    saveCredentialMock.mockReset().mockResolvedValue(undefined);
  });

  async function mountFilled(name = "github.com:login", secret = "first-secret") {
    // Start inactive so mounting itself doesn't race a loadMemory() IPC call.
    const wrapper = mount(MemorySection, { props: { active: false } });
    const inputs = wrapper.findAll("input");
    await inputs[0].setValue(name);
    await inputs[1].setValue(secret);
    return { wrapper, nameInput: inputs[0], secretInput: inputs[1] };
  }

  it("prevents concurrent submits and only clears fields unchanged since submit", async () => {
    const d = deferred<void>();
    saveCredentialMock.mockReturnValueOnce(d.promise);
    const { wrapper, nameInput, secretInput } = await mountFilled();

    const button = wrapper.find(".span2 button");
    expect((button.element as HTMLButtonElement).disabled).toBe(false);
    await button.trigger("click");
    expect(saveCredentialMock).toHaveBeenCalledTimes(1);
    expect(saveCredentialMock).toHaveBeenCalledWith("github.com:login", "first-secret");
    expect((button.element as HTMLButtonElement).disabled).toBe(true);
    expect(button.text()).toContain("保存中");

    // Enter/click while saving must not fire a second save.
    await secretInput.trigger("keyup.enter");
    await button.trigger("click");
    expect(saveCredentialMock).toHaveBeenCalledTimes(1);

    // User starts typing the NEXT credential while the save is still pending.
    await nameInput.setValue("gitlab.com:token");
    await secretInput.setValue("second-secret");
    d.resolve();
    await flushPromises();

    expect((nameInput.element as HTMLInputElement).value).toBe("gitlab.com:token");
    expect((secretInput.element as HTMLInputElement).value).toBe("second-secret");
    expect((button.element as HTMLButtonElement).disabled).toBe(false);
  });

  it("clears each unchanged field independently when only one changed", async () => {
    const d = deferred<void>();
    saveCredentialMock.mockReturnValueOnce(d.promise);
    const { wrapper, nameInput, secretInput } = await mountFilled();

    await wrapper.find(".span2 button").trigger("click");
    await secretInput.setValue("next-secret");
    d.resolve();
    await flushPromises();

    // Name was untouched -> cleared; secret changed -> preserved.
    expect((nameInput.element as HTMLInputElement).value).toBe("");
    expect((secretInput.element as HTMLInputElement).value).toBe("next-secret");
  });

  it("clears both fields when untouched", async () => {
    const { wrapper, nameInput, secretInput } = await mountFilled("example.com:login", "pw-1");
    await wrapper.find(".span2 button").trigger("click");
    await flushPromises();
    expect((nameInput.element as HTMLInputElement).value).toBe("");
    expect((secretInput.element as HTMLInputElement).value).toBe("");
  });

  it("keeps inputs and shows the error when saving fails, resetting saving", async () => {
    const d = deferred<void>();
    saveCredentialMock.mockReturnValueOnce(d.promise);
    const { wrapper, nameInput, secretInput } = await mountFilled();

    const button = wrapper.find(".span2 button");
    await button.trigger("click");
    expect((button.element as HTMLButtonElement).disabled).toBe(true);

    d.reject(new Error("credential vault locked"));
    await flushPromises();

    expect((nameInput.element as HTMLInputElement).value).toBe("github.com:login");
    expect((secretInput.element as HTMLInputElement).value).toBe("first-secret");
    expect(wrapper.text()).toContain("credential vault locked");
    expect((button.element as HTMLButtonElement).disabled).toBe(false);
  });
});
