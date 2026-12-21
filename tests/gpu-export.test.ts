// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { afterEach, expect, it, vi } from "vitest";

import { escape } from "./helpers/dialog.js";

const invoke = vi.hoisted(() => vi.fn<(command: string, args?: unknown) => Promise<unknown>>());
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.0.0" }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

afterEach(() => {
  window.dispatchEvent(new Event("pagehide"));
  localStorage.clear();
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.resetModules();
  invoke.mockReset();
});

async function click(selector: string) {
  const control = document.querySelector<HTMLElement>(selector);
  expect(control?.matches(":enabled")).toBe(true);
  control?.click();
  await vi.advanceTimersByTimeAsync(0);
}

const cpu = "CPU（libx264）";
const fallback = `${cpu}に切り替えました。この映像の色設定は GPU 支援の対象外です。`;

const displayedEncoder = () =>
  document.querySelector("#completed:not([hidden]) #export-encoder:not([hidden])")?.textContent;

async function prepareSeams(
  probe: Promise<boolean>,
  encoder: string,
  pendingExport?: Promise<null>,
) {
  const result = { path: "/Movies/merged.mkv", mode: "seams", duration: 15, encoder };
  vi.useFakeTimers();
  const page = readFileSync("index.html", "utf8");
  document.body.innerHTML = new DOMParser().parseFromString(page, "text/html").body.innerHTML;
  vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => {});
  Object.assign(document.getElementById("completed")!, { scrollIntoView: vi.fn() });
  invoke.mockImplementation(async (command) => {
    switch (command) {
      case "gpu_available":
        return probe;
      case "search_state":
        return {
          phase: "complete",
          folders: ["/Movies"],
          minimum: 5,
          completedAt: null,
          result: {
            videos: [0, 1].map((id) => ({ id, name: `${id}.mp4`, path: `/Movies/${id}.mp4` })),
            matches: [{ a: 0, b: 1, aStart: 5, bStart: 0, duration: 5, kind: "partial" }],
            warnings: [],
          },
        };
      case "prepare_plan":
        return { orderedIds: [0, 1], segments: [], ambiguous: false, duration: 15 };
      case "assess_export":
        return { mode: "seams", reason: "" };
      case "write_export":
        return pendingExport ?? result;
      default:
        return false;
    }
  });
  await import("../src/main");
  await vi.advanceTimersByTimeAsync(0);
  await click("#groups button");
  await click("#assess");
  return result;
}

it.each([
  { available: true, encoder: "GPU（h264_videotoolbox）" },
  { available: false, encoder: cpu },
])(
  "waits for the GPU probe (available=$available) before exporting seams",
  async ({ available, encoder }) => {
    let finishProbe!: (value: boolean) => void;
    const probe = new Promise<boolean>((resolve) => {
      finishProbe = resolve;
    });
    await prepareSeams(probe, encoder);
    await click("#export");
    expect(invoke).not.toHaveBeenCalledWith("write_export", expect.anything());
    finishProbe(available);
    await vi.advanceTimersByTimeAsync(0);
    expect(invoke).toHaveBeenCalledWith(
      "write_export",
      expect.objectContaining({ useGpu: available }),
    );
    expect(document.querySelector("#completed:not([hidden]) #export-path")?.textContent).toContain(
      "つなぎ目のみ再エンコード",
    );
    expect(displayedEncoder()).toBe(encoder);
  },
);

it("shows the CPU fallback reason without turning off GPU support, then respects manual off", async () => {
  localStorage.setItem("useGpu", "true");
  const result = await prepareSeams(Promise.resolve(true), fallback);
  await click("#export");
  expect(invoke).toHaveBeenCalledWith("write_export", expect.objectContaining({ useGpu: true }));
  expect(displayedEncoder()).toBe(fallback);
  expect(document.querySelector("#use-gpu:checked")).not.toBeNull();
  expect(localStorage.getItem("useGpu")).toBe("true");

  await click("#use-gpu");
  result.encoder = cpu;
  await click("#export");
  expect(invoke).toHaveBeenCalledWith("write_export", expect.objectContaining({ useGpu: false }));
  expect(displayedEncoder()).toBe(cpu);
  expect(localStorage.getItem("useGpu")).toBe("false");
});

it("keeps exporting on Escape and only cancels the current write on explicit confirmation", async () => {
  let finish!: (result: null) => void;
  const pending = new Promise<null>((resolve) => {
    finish = resolve;
  });
  await prepareSeams(Promise.resolve(true), cpu, pending);
  await click("#export");
  escape();
  const actions = () => document.querySelectorAll("dialog[open] button");
  expect([...actions()].map((action) => action.textContent)).toEqual(["キャンセル", "中止"]);
  escape();
  expect(actions()).toHaveLength(0);
  expect(invoke.mock.calls.some(([cmd]) => cmd === "cancel_export")).toBe(false);
  escape();
  await click("dialog[open] .gui-danger");
  const write = invoke.mock.calls.find(([cmd]) => cmd === "write_export")?.[1] as { jobId: number };
  expect(invoke).toHaveBeenCalledWith("cancel_export", { jobId: write.jobId });
  finish(null);
  await vi.advanceTimersByTimeAsync(0);
  escape();
  expect(actions()).toHaveLength(0);
  expect(document.getElementById("status")?.textContent).toContain("書き出しを中止しました");
});

it("enables only a loaded preview's volume controls and resets them on failure", async () => {
  await prepareSeams(Promise.resolve(true), cpu);
  const media = document.querySelector<HTMLVideoElement>("#left-video")!;
  const slider = document.querySelector<HTMLInputElement>("#left-video + .gui-volume input")!;
  const mute = "#left-video + .gui-volume button";
  expect(slider.disabled).toBe(true);
  media.dispatchEvent(new Event("loadedmetadata"));
  expect(slider.disabled).toBe(false);
  slider.value = "37";
  slider.dispatchEvent(new Event("input"));
  await click(mute);
  expect(media.muted).toBe(true);
  expect(media.volume).toBe(0.37);
  expect(slider.value).toBe("0");
  await click(mute);
  expect(slider.value).toBe("37");
  expect(document.querySelector<HTMLVideoElement>("#right-video")?.volume).toBe(1);
  media.dispatchEvent(new Event("error"));
  expect(slider.disabled).toBe(true);
  expect(document.querySelector<HTMLButtonElement>(mute)?.disabled).toBe(true);
});
