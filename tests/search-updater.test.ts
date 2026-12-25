// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { afterEach, expect, it, vi } from "vitest";

import { escape } from "./helpers/dialog.js";

const invoke = vi.hoisted(() => vi.fn<(command: string, args?: unknown) => Promise<unknown>>());
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.2.3+build.4" }));
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  invoke,
}));

afterEach(() => {
  window.dispatchEvent(new Event("pagehide"));
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.resetModules();
  invoke.mockReset();
});

const button = (selector: string) => document.querySelector<HTMLButtonElement>(selector)!;
const calls = (command: string) => invoke.mock.calls.filter(([name]) => name === command);
const version = () => button(".gui-version button").textContent;

async function openApp(phase = "running", offerUpdate = false) {
  vi.useFakeTimers();
  const page = readFileSync("index.html", "utf8");
  document.body.innerHTML = new DOMParser().parseFromString(page, "text/html").body.innerHTML;
  vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
  vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => {});
  const search = { phase, attempt: 7, done: 1 };
  let revision = 10;
  invoke.mockImplementation(async (command) => {
    switch (command) {
      case "search_state":
        return {
          revision: revision++,
          phase: search.phase,
          runningAttempt: search.phase === "running" ? search.attempt : null,
          stage: "analyzing",
          done: search.done,
          total: 10,
          folders: ["/Movies"],
          minimum: 60,
          completedAt: null,
          result: { videos: [], matches: [], warnings: [] },
        };
      case "search_start":
        search.phase = "running";
        return;
      case "search_pause":
        search.phase = "paused";
        return;
      case "search_cancel":
        search.phase = "complete";
        return;
      case "check_update":
        return offerUpdate
          ? { rid: 3, version: "3.0.0", currentVersion: "1.2.3+build.4", skipped: false }
          : null;
      default:
        return false;
    }
  });
  await import("../src/main");
  await vi.advanceTimersByTimeAsync(0);
  return search;
}

it("closes the stop prompt and offers the deferred update when a search completes", async () => {
  const search = await openApp("running", true);
  expect(document.getElementById("search-status")?.dataset.phase).toBe("running");
  expect(version()).toBe("v1.2.3+build.4");
  expect(document.querySelector("dialog[open]")).toBeNull();
  escape();
  expect(document.querySelector(".gui-confirm[open]")).not.toBeNull();
  search.phase = "complete";
  await vi.advanceTimersByTimeAsync(350);
  expect(document.querySelector(".gui-confirm[open]")).toBeNull();
  expect(document.querySelector("#app-update-dialog[open]")?.textContent).toContain("3.0.0");
  expect(version()).toBe("v1.2.3+build.4");
  expect(calls("search_cancel")).toHaveLength(0);
});

it("shares one stop prompt across Escape and the button, keeping it through progress", async () => {
  const search = await openApp();
  escape();
  const prompt = document.querySelector(".gui-confirm[open]")!;
  expect(prompt.textContent).toContain("検索を中止する");
  expect(prompt.textContent).toContain(
    "今回の検索の途中結果を破棄します。前回完了した検索結果は保持します。",
  );
  expect([...prompt.querySelectorAll("button")].map((item) => item.textContent)).toEqual([
    "キャンセル",
    "検索を中止",
  ]);
  expect(document.activeElement).toBe(prompt.querySelector("button"));
  button("#cancel-search").click();
  expect(document.querySelectorAll("dialog[open]")).toHaveLength(1);
  search.done++;
  await vi.advanceTimersByTimeAsync(350);
  expect(document.querySelector("#search-count")?.textContent).toContain("2 / 10");
  expect(document.querySelector("dialog[open]")).toBe(prompt);
  escape();
  expect(document.querySelector("dialog[open]")).toBeNull();

  button("#cancel-search").click();
  expect(document.querySelector("dialog[open]")?.textContent).toBe(prompt.textContent);
  button(".gui-confirm[open] button").click();
  expect(document.querySelector("dialog[open]")).toBeNull();
  expect(calls("search_pause")).toHaveLength(0);
  expect(calls("search_cancel")).toHaveLength(0);
  expect(calls("show_operation_dialog")).toHaveLength(0);

  escape();
  button(".gui-confirm[open] .gui-danger").click();
  await vi.advanceTimersByTimeAsync(0);
  expect(calls("search_cancel")).toEqual([["search_cancel", { searchAttempt: 7 }]]);
  expect(document.getElementById("search-status")?.dataset.phase).toBe("complete");
});

it("invalidates a stop prompt when another search attempt takes over", async () => {
  const search = await openApp();
  button("#cancel-search").click();
  const stale = button(".gui-confirm[open] .gui-danger");
  search.attempt++;
  await vi.advanceTimersByTimeAsync(350);
  expect(document.querySelector("dialog[open]")).toBeNull();
  stale.click();
  expect(calls("search_cancel")).toHaveLength(0);
  escape();
  button(".gui-confirm[open] .gui-danger").click();
  await vi.advanceTimersByTimeAsync(0);
  expect(calls("search_cancel")).toEqual([["search_cancel", { searchAttempt: 8 }]]);
});

it("reuses the header search button after completion and blocks duplicate starts", async () => {
  await openApp("idle");
  const start = button("header #search");
  expect(start.textContent).toBe("検索");
  expect(version()).toBe("v1.2.3+build.4");
  start.click();
  start.click();
  await vi.advanceTimersByTimeAsync(0);
  expect(start.disabled).toBe(true);
  start.form!.requestSubmit();
  expect(calls("search_start")).toHaveLength(1);

  button("#pause-search").click();
  await vi.advanceTimersByTimeAsync(0);
  expect(button("#resume-search").hidden).toBe(false);
  expect(version()).toBe("v1.2.3+build.4");
  button("#cancel-search").click();
  button(".gui-confirm[open] .gui-danger").click();
  await vi.advanceTimersByTimeAsync(0);
  expect(calls("search_cancel")).toEqual([["search_cancel", { searchAttempt: null }]]);
  expect(document.body.textContent).not.toContain("再検索");
  expect(button("header #search")).toBe(start);
  expect(start.hidden).toBe(false);
  expect(start.textContent).toBe("検索");
  start.click();
  await vi.advanceTimersByTimeAsync(0);
  expect(calls("search_start")).toHaveLength(2);
});

it.each([null, new Error("offline")])(
  "defers the manual notice until a search finishes (%s)",
  async (result) => {
    const search = await openApp("idle");
    let respond!: () => void;
    invoke.mockImplementationOnce(
      () =>
        new Promise((resolve, reject) => {
          respond = () => (result instanceof Error ? reject(result) : resolve(result));
        }),
    );
    button(".gui-version button").click();
    button("#search").click();
    await vi.advanceTimersByTimeAsync(0);
    expect(document.getElementById("search-status")?.dataset.phase).toBe("running");
    escape();
    const prompt = document.querySelector(".gui-confirm[open]")!;
    expect(document.activeElement).toBe(prompt.querySelector("button"));
    respond();
    await vi.advanceTimersByTimeAsync(0);
    expect(document.querySelector("dialog[open]")).toBe(prompt);
    expect(document.querySelector(".gui-notice[open]")).toBeNull();
    expect(document.activeElement).toBe(prompt.querySelector("button"));
    search.phase = "complete";
    await vi.advanceTimersByTimeAsync(1200);
    const notice = document.querySelector(".gui-notice[open]")!;
    expect(notice.textContent).toContain(
      result instanceof Error ? "バージョンを確認できませんでした" : "最新版を使用しています",
    );
    expect(document.querySelectorAll("dialog[open]")).toHaveLength(1);
    expect(document.activeElement).toBe(notice.querySelector("button"));
    button(".gui-notice[open] button").click();
    await vi.advanceTimersByTimeAsync(350);
    expect(document.querySelector("dialog[open]")).toBeNull();
    expect(calls("check_update")).toHaveLength(2);
  },
);
