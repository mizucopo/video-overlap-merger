import { getVersion } from "@tauri-apps/api/app";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { version as buildVersion } from "../package.json";
import { createHelp, createPreviewVolume, mountGui } from "./lib/tauri-gui.js";
import { startUpdater } from "./lib/updater.js";

import { bindGpuPreference } from "./lib/gpu-preference.js";
import {
  destinationFolder,
  groupsOf,
  hasMissingAudioChoice,
  range,
  time,
  type Choice,
  type Group,
  type Overlap,
  type Plan,
  type ScanResult,
  type Segment,
  type Video,
} from "./lib/timeline.js";

type ElementConstructor<T extends Element> = new () => T;
type Mode = "lossless" | "seams" | "hold";
type Assessment = { mode: Mode; reason: string };
type ExportResult = { path: string; mode: Mode; duration: number; encoder: string | null };
type PreviewContent = string | ArrayBuffer | number[];
type QuarantineItem = { id: string; original: string; retained: string; available: boolean };
type Organization =
  | { kind: "trashed" }
  | { kind: "quarantined"; item: QuarantineItem }
  | { kind: "quarantineAvailable"; reason: string };
type SearchPhase =
  "idle" | "running" | "pausing" | "paused" | "waiting" | "failed" | "cancelling" | "complete";
type SearchStage = "walking" | "analyzing" | "comparing";
type SearchSnapshot = {
  revision: number;
  runningAttempt: number | null;
  phase: SearchPhase;
  stage: SearchStage;
  done: number;
  total: number;
  folders: string[];
  minimum: number | null;
  completedAt: number | null;
  message: string | null;
  result: ScanResult;
};
type SearchCommand = "search_start" | "search_pause" | "search_resume" | "search_cancel";

function required<T extends Element>(id: string, constructor: ElementConstructor<T>): T {
  const element = document.getElementById(id);
  if (!(element instanceof constructor)) {
    throw new Error(`Missing element: ${id}`);
  }
  return element;
}

const html = (id: string): HTMLElement => required(id, HTMLElement);
const button = (id: string): HTMLButtonElement => required(id, HTMLButtonElement);
const input = (id: string): HTMLInputElement => required(id, HTMLInputElement);
const select = (id: string): HTMLSelectElement => required(id, HTMLSelectElement);
const player = (id: string): HTMLVideoElement => required(id, HTMLVideoElement);
const modeLabels: Record<Mode, string> = {
  lossless: "再エンコードなし",
  seams: "つなぎ目のみ再エンコード",
  hold: "全編の再エンコードが必要・保留",
};
const matchLabels: Record<Overlap["kind"], string> = {
  exact: "完全一致",
  contained: "全編を含む",
  partial: "部分重複",
};
const phaseLabels: Record<SearchPhase, string> = {
  idle: "待機中",
  running: "検索中",
  pausing: "一時停止中…",
  paused: "一時停止中",
  waiting: "フォルダの接続待ち",
  failed: "検索エラー",
  cancelling: "中止しています…",
  complete: "検索完了",
};
const stageLabels: Record<SearchStage, string> = {
  walking: "フォルダ走査",
  analyzing: "動画解析",
  comparing: "重複比較",
};
const countFormat = new Intl.NumberFormat("ja-JP");
const dateFormat = new Intl.DateTimeFormat("ja-JP", { dateStyle: "short", timeStyle: "short" });
const trackColors = ["#5273da", "#238c87", "#9260cb", "#bf691b", "#c64f7b", "#277fae"];
const choices = new Map<number, Choice>();
const excludedPairs = new Set<number>();
const state = {
  folders: [] as string[],
  groups: [] as Group[],
  group: null as Group | null,
  pair: 0,
  plan: null as Plan | null,
  order: [] as number[],
  segment: null as number | null,
  destination: null as string | null,
  assessment: null as Assessment | null,
  completed: null as ExportResult | null,
  organizationAvailable: false,
  originals: [] as Video[],
  confirmed: false,
  outputPlayed: false,
  busy: false,
};
let searchSnapshot: SearchSnapshot | null = null;
let searchCommandRunning = false;
let searchUnavailable = false;
let searchRead = Promise.resolve();
let prepareWhenReady = false;
let exportSequence = 0;
let exportWriting = false;
let stopAttempt: number | null | undefined;

const gui = mountGui({
  main: document.body,
  header: html("toolbar"),
  version: await getVersion().catch(() => buildVersion),
  translate(message) {
    switch (message) {
      case "処理を中止しますか？":
        return exportWriting
          ? "書き出し中\n\n動画の書き出しを中止できます。"
          : "検索を中止する\n\n今回の検索の途中結果を破棄します。前回完了した検索結果は保持します。";
      case "続ける":
        return "キャンセル";
      case "中止する":
        return exportWriting ? "中止" : "検索を中止";
      default:
        return message;
    }
  },
});

const refreshUpdater = startUpdater(
  () => {
    const phase = searchSnapshot?.phase;
    return (
      state.busy ||
      searchControlsBlocked() ||
      phase === "running" ||
      phase === "pausing" ||
      phase === "cancelling" ||
      !!document.querySelector("dialog.gui-confirm[open]")
    );
  },
  { gui },
);
document.addEventListener("close", refreshUpdater, true);

function isPending(phase: SearchPhase | undefined): boolean {
  return phase !== undefined && phase !== "idle" && phase !== "complete";
}

function searchControlsBlocked(): boolean {
  return searchSnapshot === null || searchUnavailable || searchCommandRunning;
}

function searchIsComplete(): boolean {
  return searchSnapshot?.phase === "complete" && !searchControlsBlocked();
}

function updateSearchStop(): void {
  if (exportWriting) return;
  const attempt = button("cancel-search").disabled ? undefined : searchSnapshot?.runningAttempt;
  // Re-registering the action would close the prompt on every progress update.
  if (attempt === stopAttempt) return;
  stopAttempt = attempt;
  gui.setStopAction(
    attempt === undefined
      ? undefined
      : () => void controlSearch("search_cancel", { searchAttempt: attempt }),
  );
}

function status(message: string, error = false): void {
  const element = html("status");
  element.hidden = !message;
  element.textContent = message;
  element.parentElement?.toggleAttribute("data-error", error);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function run(message: string, action: () => Promise<void>): Promise<void> {
  if (state.busy || searchCommandRunning) {
    return;
  }
  state.busy = true;
  status(message);
  updateActions();
  try {
    await action();
  } catch (error) {
    status(errorMessage(error), true);
  } finally {
    state.busy = false;
    updateActions();
    prepareCompletedSelection();
  }
}

function updateActions(): void {
  const phase = searchSnapshot?.phase;
  const pending = isPending(phase);
  const complete = searchIsComplete();
  const controlsBlocked = searchControlsBlocked();
  const unavailable = controlsBlocked || state.busy;
  const resumable = phase === "paused" || phase === "waiting" || phase === "failed";
  const missingAudio = state.plan ? hasMissingAudioChoice(state.plan, choices) : false;
  const ready =
    complete && state.plan !== null && !state.plan.ambiguous && !state.busy && !missingAudio;
  button("choose-folders").disabled = unavailable || pending;
  input("minimum").disabled = unavailable || pending;
  button("search").disabled = unavailable || pending || !state.folders.length;
  button("pause-search").hidden = phase !== "running" && phase !== "pausing";
  button("pause-search").disabled = controlsBlocked || phase !== "running";
  button("resume-search").hidden = !resumable;
  button("resume-search").disabled = unavailable;
  button("cancel-search").hidden = !pending;
  button("cancel-search").disabled = controlsBlocked || !pending || phase === "cancelling";
  updateSearchStop();
  refreshUpdater();
  button("compare").disabled = unavailable || !state.group;
  select("pair").disabled = unavailable;
  input("include-pair").disabled = !complete || state.busy;
  button("confirm-order").disabled = !complete || state.busy;
  required("settings", HTMLFieldSetElement).disabled = !complete || !state.group || state.busy;
  button("assess").disabled = !ready;
  button("export").disabled = !ready || !state.assessment || state.assessment.mode === "hold";
  button("load-output").disabled = state.busy || searchCommandRunning || !state.completed;
  button("confirm-output").hidden = !state.organizationAvailable;
  button("confirm-output").disabled =
    !state.organizationAvailable ||
    !complete ||
    state.busy ||
    state.confirmed ||
    !state.outputPlayed;
  html("quarantine").hidden = !state.organizationAvailable;
  for (const action of document.querySelectorAll<HTMLButtonElement>("#original-list button")) {
    action.disabled = !complete || state.busy;
  }
  for (const action of document.querySelectorAll<HTMLButtonElement>("#quarantine-list button")) {
    action.disabled = unavailable || pending || action.hasAttribute("data-unavailable");
  }
}

function videoFor(id: number): Video {
  const video = state.group?.videos.find((item) => item.id === id);
  if (!video) {
    throw new Error("選択した候補に動画がありません。");
  }
  return video;
}

function addOption(element: HTMLSelectElement, value: number, label: string): void {
  element.add(new Option(label, String(value)));
}

function pairKey(pair: Overlap | undefined): string | undefined {
  return pair && `${pair.a},${pair.b},${pair.aStart},${pair.bStart},${pair.duration},${pair.kind}`;
}

function samePair(left: Overlap, right: Overlap | undefined): boolean {
  return (
    right !== undefined &&
    left.a === right.a &&
    left.b === right.b &&
    left.aStart === right.aStart &&
    left.bStart === right.bStart &&
    left.duration === right.duration &&
    left.kind === right.kind
  );
}

function renderGroups(): void {
  const list = html("groups");
  const focused = document.activeElement;
  const focusKey =
    focused instanceof HTMLButtonElement && list.contains(focused)
      ? focused.dataset.firstPair
      : undefined;
  const phase = searchSnapshot?.phase;
  const pending = isPending(phase);
  html("partial-results").hidden = !pending;
  html("timeline-empty").textContent = pending
    ? "結合は検索完了後にできます。"
    : "一致区間と結合後の並びを確認できます。";
  html("candidate-title").textContent =
    phase && phase !== "idle"
      ? `重複候補 ${countFormat.format(state.groups.length)} 組`
      : "重複候補";
  list.replaceChildren();
  if (!state.groups.length) {
    const paragraph = document.createElement("p");
    paragraph.className = "muted";
    paragraph.textContent =
      phase === "complete"
        ? "重複候補が見つかりませんでした。"
        : pending
          ? "見つかった候補をここに表示します。"
          : "検索するフォルダを選択してください。";
    list.append(paragraph);
    return;
  }
  for (const group of state.groups) {
    const item = document.createElement("button");
    item.type = "button";
    item.className = "group-button";
    item.dataset.firstPair = pairKey(group.pairs[0]);
    item.setAttribute("aria-pressed", String(group === state.group));
    const title = document.createElement("span");
    title.textContent = `${group.videos.length} 本の動画 · ${group.pairs.length} 件`;
    const names = document.createElement("small");
    names.textContent = group.videos.map(({ name }) => name).join(" / ");
    item.title = names.textContent;
    item.append(title, names);
    item.addEventListener("click", () => chooseGroup(group));
    list.append(item);
    if (focusKey !== undefined && group.pairs.some((pair) => pairKey(pair) === focusKey)) {
      item.focus({ preventScroll: true });
    }
  }
}

function renderWarnings(warnings: string[]): void {
  html("warnings").hidden = warnings.length === 0;
  html("warning-list").replaceChildren(
    ...warnings.map((warning) => {
      const item = document.createElement("li");
      item.textContent = warning;
      return item;
    }),
  );
}

function setFolders(folders: string[]): void {
  state.folders = folders;
  const label = html("folder-label");
  label.textContent = folders.join(" · ") || "未選択";
  label.title = label.textContent;
}

function renderSearch(snapshot: SearchSnapshot): void {
  const { phase, stage, done, total, completedAt, message } = snapshot;
  const pending = isPending(phase);
  const panel = html("search-status");
  panel.hidden = phase === "idle";
  panel.dataset.phase = phase;
  const label = html("search-phase");
  if (label.textContent !== phaseLabels[phase]) {
    label.textContent = phaseLabels[phase];
  }
  const finished = phase === "complete";
  const stageLabel = html("search-stage");
  const stageText = finished
    ? `重複候補 ${countFormat.format(state.groups.length)} 組`
    : stage === "walking" && phase === "running"
      ? "フォルダ走査 · 動画を探しています"
      : stageLabels[stage];
  if (stageLabel.textContent !== stageText) {
    stageLabel.textContent = stageText;
  }
  const measured = pending && stage !== "walking";
  html("search-count").textContent = measured
    ? `${countFormat.format(done)} / ${countFormat.format(total)} ${stage === "analyzing" ? "本" : "組"}`
    : "";
  const progress = required("search-progress", HTMLProgressElement);
  progress.hidden = !measured && !(phase === "running" && stage === "walking");
  if (measured) {
    progress.max = Math.max(total, 1);
    progress.value = done;
  } else {
    progress.removeAttribute("value");
  }
  const detail = html("search-message");
  detail.textContent =
    finished && completedAt !== null
      ? `最終検索日時 ${dateFormat.format(completedAt * 1000)}`
      : (message ?? "");
  detail.hidden = !detail.textContent;
}

function applySearch(snapshot: SearchSnapshot, restart: boolean): void {
  const previous = searchSnapshot;
  const wasPending = isPending(previous?.phase);
  const pending = isPending(snapshot.phase);
  searchSnapshot = snapshot;
  if (!previous || wasPending || pending || restart) {
    setFolders(snapshot.folders);
    if (snapshot.minimum !== null) {
      input("minimum").value = String(snapshot.minimum);
    }
  }
  const oldMatches = previous?.result.matches;
  const matches = snapshot.result.matches;
  const matchesChanged =
    oldMatches?.length !== matches.length ||
    matches.some((match, index) => !samePair(match, oldMatches[index]));
  const resetSelection = restart || (pending && !wasPending);
  const oldWarnings = previous?.result.warnings;
  const warnings = snapshot.result.warnings;
  if (
    oldWarnings?.length !== warnings.length ||
    warnings.some((value, index) => value !== oldWarnings[index])
  ) {
    renderWarnings(warnings);
  }
  const resultChanged = resetSelection || matchesChanged;
  if (resultChanged) {
    const selectedPair = resetSelection ? undefined : state.group?.pairs[state.pair];
    const firstPair = resetSelection ? undefined : state.group?.pairs[0];
    state.groups = groupsOf(snapshot.result);
    const groupOf = (match: Overlap | undefined): Group | null =>
      match
        ? (state.groups.find(({ pairs }) => pairs.some((pair) => samePair(pair, match))) ?? null)
        : null;
    state.group = groupOf(selectedPair) ?? groupOf(firstPair);
    const pairIndex = state.group?.pairs.findIndex((pair) => samePair(pair, selectedPair)) ?? -1;
    renderComparison(Math.max(pairIndex, 0), pairIndex >= 0);
  }
  if (resultChanged || previous?.phase !== snapshot.phase) {
    renderGroups();
  }
  if (
    resetSelection ||
    (snapshot.phase === "complete" && (previous?.phase !== "complete" || resultChanged))
  ) {
    resetPlan();
    prepareWhenReady = snapshot.phase === "complete" && state.group !== null;
  }
  if (!previous) {
    status(snapshot.phase === "idle" ? phaseLabels.idle : "");
  }
  renderSearch(snapshot);
  updateActions();
  prepareCompletedSelection();
}

function refreshSearch(restart = false): Promise<void> {
  searchRead = searchRead
    .then(async () => {
      const snapshot = await invoke<SearchSnapshot | null>("search_state", {
        since: restart ? null : (searchSnapshot?.revision ?? null),
      });
      const wasUnavailable = searchUnavailable;
      searchUnavailable = false;
      if (wasUnavailable) {
        status("");
      }
      if (snapshot) {
        applySearch(snapshot, restart);
      } else if (wasUnavailable) {
        updateActions();
        prepareCompletedSelection();
      }
    })
    .catch((error: unknown) => {
      if (searchUnavailable) {
        return;
      }
      searchUnavailable = true;
      status(`検索状況を取得できませんでした。${errorMessage(error)}`, true);
      updateActions();
    });
  return searchRead;
}

async function pollSearch(): Promise<void> {
  await refreshSearch();
  window.setTimeout(() => void pollSearch(), isPending(searchSnapshot?.phase) ? 350 : 1200);
}

async function controlSearch(
  command: SearchCommand,
  args?: { minimum: number } | { searchAttempt: number | null },
): Promise<void> {
  const stopping = command === "search_cancel" || command === "search_pause";
  if (searchControlsBlocked() || (state.busy && !stopping)) return;
  searchCommandRunning = true;
  updateActions();
  try {
    await invoke(command, args);
    status("");
    await refreshSearch(command === "search_start");
  } catch (error) {
    status(errorMessage(error), true);
  } finally {
    searchCommandRunning = false;
    updateActions();
    prepareCompletedSelection();
  }
}

const volumes = new Map<HTMLVideoElement, ReturnType<typeof createPreviewVolume>>();
for (const id of ["left-video", "right-video", "output-video"]) {
  const media = player(id);
  const volume = createPreviewVolume(media);
  volumes.set(media, volume);
  volume.setDisabled(true);
  media.after(volume.element);
  media.addEventListener("loadedmetadata", () => volume.setDisabled(false));
  media.addEventListener("emptied", () => volume.setDisabled(true));
  media.addEventListener("error", () => {
    volume.setDisabled(true);
    status("プレビューを再生できませんでした。", true);
    updateActions();
  });
}

window.addEventListener(
  "pagehide",
  () => {
    document.removeEventListener("close", refreshUpdater, true);
    for (const volume of volumes.values()) volume.dispose();
    gui.dispose();
  },
  { once: true },
);

function setPreview(element: HTMLVideoElement, preview?: PreviewContent): void {
  volumes.get(element)?.setDisabled(true);
  const previous = element.getAttribute("src");
  if (preview === undefined) {
    element.removeAttribute("src");
    element.load();
  } else if (typeof preview === "string") {
    element.src = convertFileSrc(preview);
  } else {
    const bytes = Array.isArray(preview) ? Uint8Array.from(preview) : preview;
    element.src = URL.createObjectURL(new Blob([bytes], { type: "video/mp4" }));
  }
  if (previous?.startsWith("blob:")) {
    URL.revokeObjectURL(previous);
  }
}

function setPair(index: number, keepPlayback = false): void {
  state.pair = index;
  if (!keepPlayback) {
    input("preview-offset").value = "0";
    setPreview(player("left-video"));
    setPreview(player("right-video"));
  }
  const pair = state.group?.pairs[index];
  if (!pair) {
    return;
  }
  select("pair").value = String(index);
  input("include-pair").checked = !excludedPairs.has(pair.index);
  html("left-title").textContent =
    `${videoFor(pair.a).name} · ${range(pair.aStart, pair.duration)}`;
  html("right-title").textContent =
    `${videoFor(pair.b).name} · ${range(pair.bStart, pair.duration)}`;
  html("comparison-range").textContent = `${matchLabels[pair.kind]} · ${time(pair.duration)}`;
}

function renderComparison(index = 0, keepPlayback = false): void {
  html("comparison-detail").hidden = !state.group;
  html("comparison-empty").hidden = Boolean(state.group);
  const pairs = select("pair");
  pairs.replaceChildren();
  state.group?.pairs.forEach((pair, i) => {
    addOption(
      pairs,
      i,
      `${videoFor(pair.a).name} ↔ ${videoFor(pair.b).name} · ${matchLabels[pair.kind]} ${time(pair.duration)}`,
    );
  });
  html("comparison-range").textContent = "";
  setPair(index, keepPlayback);
}

function selection(): Choice[] {
  return [...choices.values()];
}

function renderDestination(): void {
  const basis = Number(select("basis").value);
  const path = state.group?.videos.find(({ id }) => id === basis)?.path;
  const parent = path ? destinationFolder(path) : "";
  html("destination").textContent = state.destination || parent || "基準動画と同じフォルダ";
  button("reset-destination").hidden = state.destination === null;
}

function setAssessment(assessment: Assessment | null): void {
  state.assessment = assessment;
  const element = html("assessment");
  delete element.dataset.mode;
  element.replaceChildren();
  if (assessment) {
    element.dataset.mode = assessment.mode;
    const title = document.createElement("strong");
    title.textContent = modeLabels[assessment.mode];
    element.append(title, assessment.reason);
  } else if (state.plan?.ambiguous) {
    element.textContent = "動画の順序を確定してください。";
  } else if (state.plan && hasMissingAudioChoice(state.plan, choices)) {
    element.textContent = "音声差のある区間を聴き比べ、音声ソースを選択してください。";
  } else {
    element.textContent = "「方式を確認」で書き出し方法を判定します。";
  }
  updateActions();
}

function settingsFor(group: Group | null): void {
  const basis = select("basis");
  basis.replaceChildren();
  for (const video of group?.videos ?? []) {
    addOption(basis, video.id, video.name);
  }
  renderDestination();
}

async function prepare(manualOrder: boolean): Promise<void> {
  if (!searchIsComplete() || !state.group) {
    return;
  }
  choices.clear();
  state.plan = null;
  renderTimeline();
  setAssessment(null);
  const plan = await invoke<Plan>("prepare_plan", {
    request: {
      orderedIds: state.order,
      pairIndexes: state.group?.pairs
        .filter(({ index }) => !excludedPairs.has(index))
        .map(({ index }) => index),
      manualOrder,
    },
  });
  state.plan = plan;
  state.order = plan.orderedIds;
  state.segment =
    plan.segments.find(({ sources }) => sources.length > 1)?.id ?? plan.segments[0]?.id ?? null;
  renderTimeline();
  setAssessment(null);
  status(
    plan.ambiguous
      ? "動画の並びを確認してください。"
      : "一致区間と結合タイムラインを確認できます。",
  );
}

function resetPlan(): void {
  state.plan = null;
  state.segment = null;
  choices.clear();
  excludedPairs.clear();
  state.order = state.group?.videos.map(({ id }) => id) ?? [];
  settingsFor(state.group);
  setAssessment(null);
  renderTimeline();
}

function prepareCompletedSelection(): void {
  if (prepareWhenReady && !state.busy && searchIsComplete()) {
    prepareWhenReady = false;
    void run("結合タイムラインを計算中…", () => prepare(false));
  }
}

function chooseGroup(group: Group): void {
  if (state.busy || searchCommandRunning || searchUnavailable) {
    return;
  }
  state.group = group;
  renderGroups();
  renderComparison();
  resetPlan();
  prepareWhenReady = searchIsComplete();
  prepareCompletedSelection();
}

function color(id: number): string {
  return (
    trackColors[
      (state.group?.videos.findIndex((video) => video.id === id) ?? 0) % trackColors.length
    ] ?? "var(--teal)"
  );
}

function labeledTrack(name: string, trackColor: string): [HTMLElement, HTMLElement] {
  const row = document.createElement("div");
  row.className = "timeline-row";
  row.style.setProperty("--track-color", trackColor);
  const label = document.createElement("span");
  label.className = "track-label";
  label.textContent = name;
  label.title = name;
  const track = document.createElement("div");
  track.className = "track";
  row.append(label, track);
  return [row, track];
}

function setPosition(element: HTMLElement, start: number, duration: number, total: number): void {
  element.style.left = `${100 * (start / total)}%`;
  element.style.width = `${100 * (duration / total)}%`;
}

function chosenVideo(segment: Segment): number {
  return choices.get(segment.id)?.videoId ?? segment.recommendedVideoId;
}

function chosenAudio(segment: Segment): number | null {
  return choices.get(segment.id)?.audioId ?? segment.audioSourceId;
}

function selectSegment(segment: Segment): void {
  if (state.busy) {
    return;
  }
  state.segment = segment.id;
  const sources = new Map(segment.sources.map(({ videoId, start }) => [videoId, start]));
  const index = state.group?.pairs.findIndex((pair) => {
    if (excludedPairs.has(pair.index)) {
      return false;
    }
    const aStart = sources.get(pair.a);
    const bStart = sources.get(pair.b);
    return (
      aStart !== undefined &&
      bStart !== undefined &&
      Math.abs(aStart - pair.aStart - (bStart - pair.bStart)) < 0.5 &&
      aStart < pair.aStart + pair.duration &&
      aStart + segment.duration > pair.aStart
    );
  });
  if (index !== undefined && index >= 0 && index !== state.pair) {
    setPair(index);
  }
  renderTimeline();
  html("segment-range").focus();
}

function timelineBlock(segment: Segment, id: number, localStart?: number): HTMLButtonElement {
  const block = document.createElement("button");
  block.type = "button";
  block.className = "block";
  block.classList.toggle("overlap", segment.sources.length > 1 && localStart !== undefined);
  block.classList.toggle(
    "audio-needed",
    segment.requiresAudioChoice && chosenAudio(segment) === null && localStart === undefined,
  );
  block.style.setProperty("--track-color", color(id));
  const name = localStart === undefined ? "結合結果" : videoFor(id).name;
  block.title = `${name} ${range(localStart ?? segment.start, segment.duration)}`;
  block.setAttribute("aria-label", block.title);
  block.setAttribute("aria-pressed", String(segment.id === state.segment));
  block.addEventListener("click", () => selectSegment(segment));
  return block;
}

function renderOrder(ambiguous: boolean): void {
  html("manual-order").hidden = !ambiguous;
  const list = html("order-list");
  list.replaceChildren();
  if (!ambiguous) {
    return;
  }
  state.order.forEach((id, index) => {
    const row = document.createElement("li");
    row.append(videoFor(id).name);
    for (const [direction, label] of [
      [-1, "上へ"],
      [1, "下へ"],
    ] as const) {
      const move = document.createElement("button");
      move.type = "button";
      move.textContent = label;
      move.setAttribute("aria-label", `${videoFor(id).name} を${label}移動`);
      const destination = index + direction;
      move.disabled = destination < 0 || destination >= state.order.length;
      move.addEventListener("click", () => {
        if (!state.busy) {
          state.order.splice(index, 1);
          state.order.splice(destination, 0, id);
          renderOrder(true);
        }
      });
      row.append(move);
    }
    list.append(row);
  });
}

function renderTimeline(): void {
  const plan = state.plan;
  html("timeline-detail").hidden = plan === null;
  html("timeline-empty").hidden = plan !== null;
  html("timeline-duration").textContent = plan?.duration ? `結合後 ${time(plan.duration)}` : "";
  const timeline = html("timeline");
  timeline.replaceChildren();
  renderOrder(plan?.ambiguous ?? false);
  if (!plan || plan.duration <= 0) {
    html("segment-controls").hidden = true;
    return;
  }

  const rulerRow = document.createElement("div");
  rulerRow.className = "timeline-row";
  const ruler = document.createElement("div");
  ruler.className = "ruler";
  rulerRow.append(document.createElement("span"), ruler);
  for (const tick of [0, 1, 2, 3, 4]) {
    const label = document.createElement("span");
    label.className = "tick";
    label.style.left = `${tick * 25}%`;
    label.textContent = time((tick * plan.duration) / 4);
    ruler.append(label);
  }
  timeline.append(rulerRow);
  for (const id of plan.orderedIds) {
    const [row, track] = labeledTrack(videoFor(id).name, color(id));
    for (const segment of plan.segments) {
      const source = segment.sources.find(({ videoId }) => videoId === id);
      if (source) {
        const block = timelineBlock(segment, id, source.start);
        setPosition(block, segment.start, segment.duration, plan.duration);
        track.append(block);
      }
    }
    timeline.append(row);
  }
  const [row, track] = labeledTrack("結合結果", "var(--teal)");
  for (const segment of plan.segments) {
    const block = timelineBlock(segment, chosenVideo(segment));
    setPosition(block, segment.start, segment.duration, plan.duration);
    track.append(block);
  }
  timeline.append(row);
  renderSegment(plan.segments.find(({ id }) => id === state.segment));
}

function renderSegment(segment: Segment | undefined): void {
  html("segment-controls").hidden = !segment;
  if (!segment) {
    return;
  }
  const outputRange = html("segment-range");
  outputRange.textContent = range(segment.start, segment.duration);
  outputRange.tabIndex = -1;
  const video = select("video-source");
  const audio = select("audio-source");
  video.replaceChildren();
  audio.replaceChildren();
  if (segment.requiresAudioChoice) {
    audio.add(new Option("聴き比べて選択", ""));
  }
  for (const source of segment.sources) {
    const name = videoFor(source.videoId).name;
    addOption(
      video,
      source.videoId,
      name + (source.videoId === segment.recommendedVideoId ? "（推奨）" : ""),
    );
    addOption(audio, source.videoId, name + (source.hasAudio ? "" : "（音声なし）"));
  }
  video.value = String(chosenVideo(segment));
  const audioId = chosenAudio(segment);
  audio.value = audioId === null ? "" : String(audioId);
  video.disabled = segment.sources.length < 2;
  audio.disabled = segment.sources.length < 2;
  html("audio-note").textContent = segment.requiresAudioChoice ? "音声に差があります。" : "";
}

function setChoice(kind: "videoId" | "audioId", value: string): void {
  if (state.busy || state.segment === null) {
    return;
  }
  const choice = choices.get(state.segment) ?? { segmentId: state.segment };
  if (value === "") {
    delete choice[kind];
  } else {
    choice[kind] = Number(value);
  }
  choices.set(choice.segmentId, choice);
  setAssessment(null);
  const focused = document.activeElement;
  renderTimeline();
  if (focused instanceof HTMLSelectElement) {
    focused.focus();
  }
}

function offset(id: string, length: number): number {
  const element = input(id);
  const value = element.valueAsNumber;
  if (!Number.isFinite(value) || value < 0 || value >= length) {
    throw new Error(`開始位置には 0 以上 ${length} 秒未満を入力してください。`);
  }
  return value;
}

async function loadComparison(): Promise<void> {
  const pair = state.group?.pairs[state.pair];
  if (!pair) {
    return;
  }
  const start = offset("preview-offset", pair.duration);
  const duration = pair.duration - start;
  const left = await invoke<PreviewContent>("preview_source", {
    id: pair.a,
    start: pair.aStart + start,
    duration,
  });
  const stillSelected = () => samePair(pair, state.group?.pairs[state.pair]);
  const right = stillSelected()
    ? await invoke<PreviewContent>("preview_source", {
        id: pair.b,
        start: pair.bStart + start,
        duration,
      })
    : null;
  if (right === null || !stillSelected()) {
    status("候補が更新されました。再生する一致区間を選んでください。");
    return;
  }
  setPreview(player("left-video"), left);
  setPreview(player("right-video"), right);
  status("左右の動画を再生して比較できます。");
}

function renderCompleted(): void {
  html("completed").hidden = !state.completed;
  html("originals").hidden = !state.organizationAvailable || !state.confirmed;
  if (!state.completed) {
    return;
  }
  html("export-path").textContent =
    `${state.completed.path} · ${time(state.completed.duration)} · ${modeLabels[state.completed.mode]}`;
  const encoder = html("export-encoder");
  encoder.hidden = !state.completed.encoder;
  encoder.textContent = state.completed.encoder;
  if (!state.organizationAvailable || !state.confirmed) {
    return;
  }
  const list = html("original-list");
  list.replaceChildren(
    ...state.originals.map((video) => {
      const item = document.createElement("li");
      item.append(video.name);
      const organize = document.createElement("button");
      organize.type = "button";
      organize.textContent = "ゴミ箱へ移す";
      organize.disabled = !searchIsComplete() || state.busy;
      organize.addEventListener(
        "click",
        () => void run("元動画を確認中…", () => organizeOriginal(video)),
      );
      item.append(organize);
      return item;
    }),
  );
  if (state.confirmed && state.originals.length === 0) {
    const item = document.createElement("li");
    item.textContent = "この書き出しの元動画は整理済みです。";
    list.append(item);
  }
}

function confirm(
  title: string,
  message: string,
  confirmLabel: string,
  danger = true,
): Promise<boolean> {
  return new Promise((resolve) => {
    const dialog = gui.confirm({
      title,
      message,
      confirmLabel,
      danger,
      onConfirm: () => resolve(true),
    });
    dialog.addEventListener("close", () => resolve(false), { once: true });
  });
}

// Permanent deletion additionally requires the exact phrase checked by the backend.
function confirmDeletion(path: string): Promise<boolean> {
  const dialog = required("delete-dialog", HTMLDialogElement);
  html("dialog-message").textContent = path;
  input("dialog-typed").value = "";
  button("dialog-accept").disabled = true;
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "confirm"), {
      once: true,
    });
  });
}

async function organizeOriginal(video: Video): Promise<void> {
  if (!(await confirm("元動画をゴミ箱へ移す", video.path, "ゴミ箱へ移す"))) {
    status("元動画の整理をキャンセルしました。");
    return;
  }
  let result = await invoke<Organization>("organize_original", {
    id: video.id,
    allowNasQuarantine: false,
  });
  if (result.kind === "quarantineAvailable") {
    if (!(await confirm("同じ NAS 共有内へ退避する", result.reason, "共有内へ退避"))) {
      status("元動画の整理をキャンセルしました。");
      return;
    }
    result = await invoke<Organization>("organize_original", {
      id: video.id,
      allowNasQuarantine: true,
    });
  }
  if (result.kind === "quarantineAvailable") {
    throw new Error(result.reason);
  }
  state.originals = state.originals.filter(({ id }) => id !== video.id);
  renderCompleted();
  await refreshQuarantine();
  status(
    result.kind === "trashed"
      ? "元動画をゴミ箱へ移しました。"
      : "元動画を同じ NAS 共有内へ退避しました。",
  );
}

async function quarantineAction(item: QuarantineItem, remove: boolean): Promise<void> {
  const action = remove ? "完全削除" : "復元";
  const path = remove ? item.retained : item.original;
  const confirmed = remove
    ? await confirmDeletion(path)
    : await confirm("退避済みの動画を復元", path, action, false);
  if (!confirmed) {
    status(`${action}をキャンセルしました。`);
    return;
  }
  await invoke(remove ? "delete_quarantine" : "restore_quarantine", {
    id: item.id,
    ...(remove ? { confirmation: input("dialog-typed").value } : {}),
  });
  await refreshQuarantine();
  status(`退避済みの動画を${action}しました。`);
}

async function refreshQuarantine(): Promise<void> {
  const items = await invoke<QuarantineItem[]>("list_quarantine");
  const list = html("quarantine-list");
  list.replaceChildren();
  if (!items.length) {
    const li = document.createElement("li");
    li.className = "muted";
    li.textContent = "退避済みの動画はありません。";
    list.append(li);
  }
  for (const item of items) {
    const row = document.createElement("li");
    row.append(item.original + (item.available ? "" : "（共有またはファイルを使用できません）"));
    for (const [remove, text] of [
      [false, "復元"],
      [true, "完全削除"],
    ] as const) {
      const action = document.createElement("button");
      action.type = "button";
      action.textContent = text;
      action.toggleAttribute("data-unavailable", !item.available);
      action.disabled = !item.available || isPending(searchSnapshot?.phase) || state.busy;
      action.addEventListener(
        "click",
        () => void run("退避した動画を確認中…", () => quarantineAction(item, remove)),
      );
      row.append(action);
    }
    list.append(row);
  }
}

function click(id: string, message: string, action: () => Promise<void>): void {
  button(id).addEventListener("click", () => void run(message, action));
}

click("choose-folders", "フォルダを選択中…", async () => {
  setFolders(await invoke<string[]>("pick_folders"));
  status(state.folders.length ? `${state.folders.length} 個のフォルダを選択しました。` : "待機中");
});

required("search-form", HTMLFormElement).addEventListener("submit", (event) => {
  event.preventDefault();
  if (!isPending(searchSnapshot?.phase) && state.folders.length) {
    void controlSearch("search_start", { minimum: input("minimum").valueAsNumber });
  }
});
button("pause-search").addEventListener("click", () => void controlSearch("search_pause"));
button("resume-search").addEventListener("click", () => void controlSearch("search_resume"));
button("cancel-search").addEventListener("click", () => {
  if (document.activeElement === document.body) button("cancel-search").focus();
  gui.confirmStop();
});

select("pair").addEventListener("change", () => setPair(Number(select("pair").value)));
input("include-pair").addEventListener("change", () => {
  const pair = state.group?.pairs[state.pair];
  if (!pair || state.busy || !searchIsComplete()) {
    return;
  }
  if (input("include-pair").checked) {
    excludedPairs.delete(pair.index);
  } else {
    excludedPairs.add(pair.index);
  }
  void run("一致区間を反映しています…", () => prepare(false));
});
select("basis").addEventListener("change", renderDestination);
html("gpu-setting").append(
  createHelp(
    "つなぎ目の映像を再エンコードするときだけ GPU を使います。利用できない場合は CPU で処理します。",
    "GPU 支援の補足",
  ),
);
const gpuReady = bindGpuPreference(
  input("use-gpu"),
  html("gpu-note"),
  invoke<boolean>("gpu_available"),
  () => status("GPU 支援の設定を保存できませんでした。変更は今回の起動中のみ有効です。", true),
);
select("video-source").addEventListener("change", () =>
  setChoice("videoId", select("video-source").value),
);
select("audio-source").addEventListener("change", () =>
  setChoice("audioId", select("audio-source").value),
);
click("compare", "比較プレビューを準備中…", loadComparison);
click("confirm-order", "指定順序で結合タイムラインを計算中…", () => prepare(true));
click("choose-destination", "保存先を選択中…", async () => {
  state.destination = await invoke<string | null>("pick_destination", {
    basisId: Number(select("basis").value),
  });
  renderDestination();
  status("保存先を表示しました。");
});
click("reset-destination", "保存先を変更中…", async () => {
  await invoke("reset_destination");
  state.destination = null;
  renderDestination();
  status("基準動画と同じフォルダに戻しました。");
});
click("assess", "書き出し方法を判定中…", async () => {
  setAssessment(await invoke<Assessment>("assess_export", { choices: selection() }));
  status("書き出し方法を確認できます。");
});
click("export", "動画を書き出しています…", async () => {
  if (state.assessment?.mode === "seams") {
    await gpuReady;
  }
  const jobId = ++exportSequence;
  exportWriting = true;
  // The disabled export button cannot regain focus when the prompt closes.
  html("status").focus({ preventScroll: true });
  gui.setStopAction(() => {
    void invoke("cancel_export", { jobId }).catch((error: unknown) =>
      status(errorMessage(error), true),
    );
  });
  let completed: ExportResult | null;
  try {
    completed = await invoke<ExportResult | null>("write_export", {
      jobId,
      choices: selection(),
      basisId: Number(select("basis").value),
      name: input("filename").value,
      useGpu: input("use-gpu").checked,
    });
  } finally {
    gui.setStopAction(undefined);
    exportWriting = false;
  }
  state.completed = completed;
  state.originals = completed ? (state.group?.videos.slice() ?? []) : [];
  state.confirmed = false;
  state.outputPlayed = false;
  const output = player("output-video");
  setPreview(output);
  output.hidden = true;
  input("output-offset").value = "0";
  renderCompleted();
  if (!completed) {
    status("書き出しを中止しました。");
    return;
  }
  html("completed").scrollIntoView({ block: "nearest" });
  status("書き出しが完了しました。結果をプレビューできます。");
});
click("load-output", "書き出し結果のプレビューを準備中…", async () => {
  if (!state.completed) {
    return;
  }
  const output = player("output-video");
  const start = offset("output-offset", state.completed.duration);
  const preview = await invoke<PreviewContent>("preview_output", { start });
  setPreview(output, preview);
  output.hidden = false;
  status("書き出し結果を再生できます。");
});
click("confirm-output", "書き出し結果を確認中…", async () => {
  if (!state.organizationAvailable) {
    return;
  }
  await invoke("confirm_output");
  state.confirmed = true;
  renderCompleted();
  status("プレビューを確認しました。元動画を整理できます。");
});

player("output-video").addEventListener("playing", () => {
  state.outputPlayed = true;
  updateActions();
});
input("dialog-typed").addEventListener("input", () => {
  button("dialog-accept").disabled = input("dialog-typed").value !== "完全削除";
});
required("quarantine", HTMLDetailsElement).addEventListener("toggle", (event) => {
  if (state.organizationAvailable && (event.currentTarget as HTMLDetailsElement).open) {
    void run("退避済みの動画を確認中…", async () => {
      await refreshQuarantine();
      status("退避済みの動画を確認しました。");
    });
  }
});

renderGroups();
updateActions();
void invoke<boolean>("organization_available").then(
  (available) => {
    state.organizationAvailable = available;
    updateActions();
  },
  (error: unknown) => status(errorMessage(error), true),
);
void pollSearch();
