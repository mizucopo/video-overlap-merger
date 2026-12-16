// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { afterEach, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn<(command: string) => Promise<unknown>>());
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.2.3+build.4" }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-updater", () => ({
  check: async () => ({ rid: 3, version: "3.0.0", currentVersion: "2.0.0" }),
}));

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

it("defers an update while a background search is running and offers it on completion", async () => {
  vi.useFakeTimers();
  const page = readFileSync("index.html", "utf8");
  document.body.innerHTML = new DOMParser().parseFromString(page, "text/html").body.innerHTML;
  vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
  vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => {});
  Object.defineProperty(HTMLDialogElement.prototype, "showModal", {
    value(this: HTMLDialogElement) {
      this.open = true;
    },
    configurable: true,
  });
  let phase = "running";
  invoke.mockImplementation(async (command) => {
    switch (command) {
      case "search_state":
        return {
          phase,
          stage: "walking",
          folders: [],
          minimum: null,
          completedAt: null,
          result: { videos: [], matches: [], warnings: [] },
        };
      case "should_offer_update":
        return true;
      default:
        return false;
    }
  });
  await import("../src/main");
  await vi.advanceTimersByTimeAsync(0);
  expect(document.getElementById("search-status")?.dataset.phase).toBe("running");
  const version = () => document.querySelector("footer #app-version")?.textContent;
  expect(version()).toBe("バージョン 1.2.3+build.4");
  expect(document.querySelector("dialog[open]")).toBeNull();
  phase = "complete";
  await vi.advanceTimersToNextTimerAsync();
  expect(document.querySelector("dialog[open]")?.textContent).toContain("3.0.0");
  expect(version()).toBe("バージョン 1.2.3+build.4");
});
