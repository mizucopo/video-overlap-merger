import { convertFileSrc, invoke } from "@tauri-apps/api/core";

import {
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
type ExportResult = { path: string; mode: Mode; duration: number };
type QuarantineItem = { id: string; original: string; retained: string; available: boolean };
type Organization =
  | { kind: "trashed" }
  | { kind: "quarantined"; item: QuarantineItem }
  | { kind: "quarantineAvailable"; reason: string };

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
const trackColors = ["#4c99fa", "#f6b44e", "#a97bf5", "#52cba6", "#e881a4", "#73bdff"];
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
  originals: [] as Video[],
  confirmed: false,
  outputPlayed: false,
  busy: false,
};

function status(message: string, error = false): void {
  const element = html("status");
  element.textContent = message;
  element.parentElement?.toggleAttribute("data-error", error);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function run(message: string, action: () => Promise<void>): Promise<void> {
  if (state.busy) {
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
  }
}

function updateActions(): void {
  const missingAudio = state.plan ? hasMissingAudioChoice(state.plan, choices) : false;
  const ready = state.plan !== null && !state.plan.ambiguous && !state.busy && !missingAudio;
  button("choose-folders").disabled = state.busy;
  button("search").disabled = state.busy || !state.folders.length;
  button("compare").disabled = state.busy || !state.group;
  select("pair").disabled = state.busy;
  input("include-pair").disabled = state.busy;
  required("settings", HTMLFieldSetElement).disabled = !state.group || state.busy;
  button("assess").disabled = !ready;
  button("export").disabled = !ready || !state.assessment || state.assessment.mode === "hold";
  button("load-output").disabled = state.busy || !state.completed;
  button("confirm-output").disabled = state.busy || state.confirmed || !state.outputPlayed;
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

function renderGroups(scanned = true): void {
  const list = html("groups");
  list.replaceChildren();
  if (!state.groups.length) {
    const paragraph = document.createElement("p");
    paragraph.className = "muted";
    paragraph.textContent = scanned
      ? "重複候補が見つかりませんでした。"
      : "検索するフォルダを選択してください。";
    list.append(paragraph);
    return;
  }
  for (const group of state.groups) {
    const item = document.createElement("button");
    item.type = "button";
    item.className = "group-button";
    item.setAttribute("aria-pressed", String(group === state.group));
    const title = document.createElement("span");
    title.textContent = `${group.videos.length} 本の動画 · ${group.pairs.length} 件`;
    const names = document.createElement("small");
    names.textContent = group.videos.map(({ name }) => name).join(" / ");
    item.title = names.textContent;
    item.append(title, names);
    item.addEventListener(
      "click",
      () => void run("結合タイムラインを計算中…", () => chooseGroup(group)),
    );
    list.append(item);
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

function unload(element: HTMLVideoElement): void {
  element.removeAttribute("src");
  element.load();
}

function setPair(index: number): void {
  state.pair = index;
  input("preview-offset").value = "0";
  unload(player("left-video"));
  unload(player("right-video"));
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

function renderComparison(): void {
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
  setPair(0);
}

function selection(): Choice[] {
  return [...choices.values()];
}

function renderDestination(): void {
  const basis = Number(select("basis").value);
  const path = state.group?.videos.find(({ id }) => id === basis)?.path;
  const parent = path?.slice(0, path.lastIndexOf("/")) ?? "";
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

async function chooseGroup(group: Group): Promise<void> {
  state.group = group;
  excludedPairs.clear();
  state.order = group.videos.map(({ id }) => id);
  renderGroups();
  renderComparison();
  settingsFor(group);
  await prepare(false);
}

function color(id: number): string {
  return (
    trackColors[
      (state.group?.videos.findIndex((video) => video.id === id) ?? 0) % trackColors.length
    ] ?? "#55d9d4"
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
  const left = await invoke<string>("preview_source", {
    id: pair.a,
    start: pair.aStart + start,
    duration,
  });
  const right = await invoke<string>("preview_source", {
    id: pair.b,
    start: pair.bStart + start,
    duration,
  });
  player("left-video").src = convertFileSrc(left);
  player("right-video").src = convertFileSrc(right);
  status("左右の動画を再生して比較できます。");
}

function renderCompleted(): void {
  html("completed").hidden = !state.completed;
  html("originals").hidden = !state.confirmed;
  if (!state.completed) {
    return;
  }
  html("export-path").textContent =
    `${state.completed.path} · ${time(state.completed.duration)} · ${modeLabels[state.completed.mode]}`;
  const list = html("original-list");
  list.replaceChildren(
    ...state.originals.map((video) => {
      const item = document.createElement("li");
      item.append(video.name);
      const organize = document.createElement("button");
      organize.type = "button";
      organize.textContent = "ゴミ箱へ移す";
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

function confirm(title: string, message: string, label: string, typed = false): Promise<boolean> {
  const dialog = required("confirm-dialog", HTMLDialogElement);
  html("dialog-title").textContent = title;
  html("dialog-message").textContent = message;
  html("dialog-typed-label").hidden = !typed;
  input("dialog-typed").value = "";
  button("dialog-accept").textContent = label;
  button("dialog-accept").disabled = typed;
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
  if (!(await confirm(`退避済みの動画を${action}`, path, action, remove))) {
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
      action.disabled = !item.available;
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
  state.folders = await invoke<string[]>("pick_folders");
  const label = html("folder-label");
  label.textContent = state.folders.join(" · ") || "未選択";
  label.title = label.textContent;
  status(state.folders.length ? `${state.folders.length} 個のフォルダを選択しました。` : "待機中");
});

required("search-form", HTMLFormElement).addEventListener("submit", (event) => {
  event.preventDefault();
  void run("選択したフォルダの動画から一致区間を検索中…", async () => {
    const result = await invoke<ScanResult>("search", { minimum: input("minimum").valueAsNumber });
    state.groups = groupsOf(result);
    state.group = null;
    state.plan = null;
    renderGroups();
    renderComparison();
    settingsFor(null);
    setAssessment(null);
    renderTimeline();
    renderWarnings(result.warnings);
    status(`${result.videos.length} 本を検索し、${state.groups.length} 組の候補が見つかりました。`);
  });
});

select("pair").addEventListener("change", () => setPair(Number(select("pair").value)));
input("include-pair").addEventListener("change", () => {
  const pair = state.group?.pairs[state.pair];
  if (!pair || state.busy) {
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
  const completed = await invoke<ExportResult>("write_export", {
    choices: selection(),
    basisId: Number(select("basis").value),
    name: input("filename").value,
  });
  state.completed = completed;
  state.originals = state.group?.videos.slice() ?? [];
  state.confirmed = false;
  state.outputPlayed = false;
  const output = player("output-video");
  unload(output);
  output.hidden = true;
  input("output-offset").value = "0";
  renderCompleted();
  html("completed").scrollIntoView({ block: "nearest" });
  status("書き出しが完了しました。結果をプレビューできます。");
});
click("load-output", "書き出し結果のプレビューを準備中…", async () => {
  if (!state.completed) {
    return;
  }
  const output = player("output-video");
  const start = offset("output-offset", state.completed.duration);
  const path = await invoke<string>("preview_output", { start });
  output.src = convertFileSrc(path);
  output.hidden = false;
  status("書き出し結果を再生できます。");
});
click("confirm-output", "書き出し結果を確認中…", async () => {
  await invoke("confirm_output");
  state.confirmed = true;
  renderCompleted();
  status("プレビューを確認しました。元動画を整理できます。");
});

player("output-video").addEventListener("playing", () => {
  state.outputPlayed = true;
  updateActions();
});
for (const id of ["left-video", "right-video", "output-video"]) {
  player(id).addEventListener("error", () => {
    status("プレビューを再生できませんでした。", true);
    updateActions();
  });
}
input("dialog-typed").addEventListener("input", () => {
  button("dialog-accept").disabled = input("dialog-typed").value !== "完全削除";
});
required("quarantine", HTMLDetailsElement).addEventListener("toggle", (event) => {
  if ((event.currentTarget as HTMLDetailsElement).open) {
    void run("退避済みの動画を確認中…", async () => {
      await refreshQuarantine();
      status("退避済みの動画を確認しました。");
    });
  }
});

renderGroups(false);
updateActions();
