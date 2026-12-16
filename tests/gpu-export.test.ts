// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { afterEach, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn<(command: string) => Promise<unknown>>());
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.0.0" }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: async () => null }));

afterEach(() => {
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

async function prepareSeams(probe: Promise<boolean>, encoder: string) {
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
        return result;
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
