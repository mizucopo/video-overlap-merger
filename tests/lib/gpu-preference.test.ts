import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { bindGpuPreference } from "../../src/lib/gpu-preference.js";

function openSettings(availability = Promise.resolve(true)) {
  const checkbox = Object.assign(new EventTarget(), { checked: false, disabled: false });
  const note = { textContent: "" };
  const warn = vi.fn();
  const ready = bindGpuPreference(checkbox, note, availability, warn);
  return { checkbox, note, ready, warn };
}

describe("GPU preference", () => {
  beforeEach(() => {
    const values = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => values.get(key) ?? null,
      setItem: (key: string, value: string) => values.set(key, value),
    });
  });
  afterEach(() => vi.unstubAllGlobals());

  it("defaults to on only after availability is confirmed", async () => {
    const { checkbox, note, ready } = openSettings();
    expect(checkbox.disabled).toBe(true);
    expect(checkbox.checked).toBe(false);
    expect(note.textContent).toContain("確認中");
    await ready;
    expect(checkbox.disabled).toBe(false);
    expect(checkbox.checked).toBe(true);
    expect(note.textContent).toBe("");
  });

  it("remembers disabling and re-enabling across unavailable launches", async () => {
    let settings = openSettings();
    await settings.ready;
    for (const choice of [false, true]) {
      settings.checkbox.checked = choice;
      settings.checkbox.dispatchEvent(new Event("change"));

      const unavailable = openSettings(Promise.resolve(false));
      await unavailable.ready;
      expect(unavailable.checkbox.disabled).toBe(true);
      expect(unavailable.checkbox.checked).toBe(false);
      expect(unavailable.note.textContent).toContain("利用できません");
      expect(localStorage.getItem("useGpu")).toBe(String(choice));

      settings = openSettings();
      await settings.ready;
      expect(settings.checkbox.disabled).toBe(false);
      expect(settings.checkbox.checked).toBe(choice);
    }
  });

  it("does not turn automatic detection into a saved choice", async () => {
    for (const available of [false, true]) {
      const settings = openSettings(Promise.resolve(available));
      await settings.ready;
      expect(settings.checkbox.checked).toBe(available);
      expect(localStorage.getItem("useGpu")).toBeNull();
    }
  });

  it("resolves with GPU disabled if the check fails", async () => {
    localStorage.setItem("useGpu", "false");
    const { checkbox, note, ready } = openSettings(Promise.reject(new Error("FFmpeg")));
    await ready;
    expect(checkbox.disabled).toBe(true);
    expect(checkbox.checked).toBe(false);
    expect(note.textContent).toContain("確認できません");
    const recovered = openSettings();
    await recovered.ready;
    expect(recovered.checkbox.disabled).toBe(false);
    expect(recovered.checkbox.checked).toBe(false);
  });

  it("keeps the current choice usable and reports a failed save without storage", async () => {
    vi.stubGlobal("localStorage", undefined);
    const { checkbox, ready, warn } = openSettings();
    await ready;
    expect(checkbox.checked).toBe(true);
    checkbox.checked = false;
    checkbox.dispatchEvent(new Event("change"));
    expect(warn).toHaveBeenCalledOnce();
    expect(checkbox.checked).toBe(false);
  });
});
