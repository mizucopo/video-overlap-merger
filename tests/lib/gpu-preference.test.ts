import { afterEach, describe, expect, it, vi } from "vitest";

import { bindGpuPreference } from "../../src/lib/gpu-preference.js";

afterEach(() => vi.unstubAllGlobals());

function openSettings(onSaveError = vi.fn()) {
  const checkbox = Object.assign(new EventTarget(), { checked: false });
  bindGpuPreference(checkbox, onSaveError);
  return checkbox;
}

describe("GPU preference", () => {
  it("starts disabled and remembers both enabling and disabling across launches", () => {
    const values = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => values.get(key) ?? null,
      setItem: (key: string, value: string) => values.set(key, value),
    });
    const first = openSettings();
    expect(first.checked).toBe(false);
    first.checked = true;
    first.dispatchEvent(new Event("change"));
    const next = openSettings();
    expect(next.checked).toBe(true);
    next.checked = false;
    next.dispatchEvent(new Event("change"));
    expect(openSettings().checked).toBe(false);
  });

  it("keeps the current choice usable and reports a failed save without storage", () => {
    vi.stubGlobal("localStorage", undefined);
    const warn = vi.fn();
    const checkbox = openSettings(warn);
    expect(checkbox.checked).toBe(false);
    checkbox.checked = true;
    checkbox.dispatchEvent(new Event("change"));
    expect(warn).toHaveBeenCalledOnce();
    expect(checkbox.checked).toBe(true);
  });
});
