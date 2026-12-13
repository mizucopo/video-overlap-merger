export interface Video {
  id: number;
  path: string;
  name: string;
  duration: number;
  width: number;
  height: number;
}

export function destinationFolder(path: string): string {
  // Rust canonicalizes Windows paths with a verbatim drive or UNC prefix.
  const normal = path.replace(/^\\\\\?\\UNC\\/i, "\\\\").replace(/^\\\\\?\\(?=[a-z]:\\)/i, "");
  const separator = normal.startsWith("/") ? "/" : "\\";
  const end = normal.lastIndexOf(separator);
  if (end < 0) {
    return "";
  }
  return end === 0 || /^[a-z]:\\[^\\]+$/i.test(normal)
    ? normal.slice(0, end + 1)
    : normal.slice(0, end);
}

export interface Overlap {
  a: number;
  b: number;
  aStart: number;
  bStart: number;
  duration: number;
  kind: "exact" | "contained" | "partial";
}

export interface ScanResult {
  videos: Video[];
  matches: Overlap[];
  warnings: string[];
}

export type CandidatePair = Overlap & { index: number };

export interface Group {
  videos: Video[];
  pairs: CandidatePair[];
}

export interface SegmentSource {
  videoId: number;
  start: number;
  hasAudio: boolean;
}

export interface Segment {
  id: number;
  start: number;
  duration: number;
  sources: SegmentSource[];
  recommendedVideoId: number;
  audioSourceId: number | null;
  requiresAudioChoice: boolean;
}

export interface Plan {
  segments: Segment[];
  orderedIds: number[];
  ambiguous: boolean;
  duration: number;
}

export interface Choice {
  segmentId: number;
  videoId?: number;
  audioId?: number;
}

export function groupsOf({ videos, matches }: ScanResult): Group[] {
  const edges = new Map<number, CandidatePair[]>();
  for (const [index, overlap] of matches.entries()) {
    const pair = { ...overlap, index };
    for (const id of [pair.a, pair.b]) {
      const adjacent = edges.get(id) ?? [];
      adjacent.push(pair);
      edges.set(id, adjacent);
    }
  }
  const groups: Group[] = [];
  const groupByVideo = new Map<number, Group>();
  // Map iteration starts each connected group at its earliest discovered overlap.
  for (const first of edges.keys()) {
    if (groupByVideo.has(first)) {
      continue;
    }
    const group: Group = { videos: [], pairs: [] };
    const members = new Set([first]);
    const pairs = new Set<CandidatePair>();
    for (const id of members) {
      groupByVideo.set(id, group);
      for (const pair of edges.get(id) ?? []) {
        members.add(pair.a);
        members.add(pair.b);
        pairs.add(pair);
      }
    }
    group.pairs = [...pairs].sort((a, b) => a.index - b.index);
    groups.push(group);
  }
  for (const video of videos) {
    groupByVideo.get(video.id)?.videos.push(video);
  }
  return groups;
}

function pad(value: number): string {
  return String(value).padStart(2, "0");
}

export function time(seconds: number): string {
  const milliseconds = Math.max(0, Math.round(seconds * 1000));
  const whole = Math.floor(milliseconds / 1000);
  const hours = Math.floor(whole / 3600);
  const minutes = Math.floor((whole % 3600) / 60);
  const suffix = milliseconds % 1000;
  const fraction = suffix === 0 ? "" : `.${String(suffix).padStart(3, "0").replace(/0+$/, "")}`;
  const minutesAndSeconds = `${hours ? pad(minutes) : minutes}:${pad(whole % 60)}`;
  return `${hours ? `${hours}:` : ""}${minutesAndSeconds}${fraction}`;
}

export function range(start: number, duration: number): string {
  return `${time(start)} – ${time(start + duration)}`;
}

export function hasMissingAudioChoice(plan: Plan, choices: ReadonlyMap<number, Choice>): boolean {
  return plan.segments.some(
    (segment) => segment.requiresAudioChoice && choices.get(segment.id)?.audioId === undefined,
  );
}
