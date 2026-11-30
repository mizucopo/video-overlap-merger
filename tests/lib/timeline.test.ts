import { describe, expect, it } from "vitest";

import {
  groupsOf,
  hasMissingAudioChoice,
  range,
  type Plan,
  type Video,
} from "../../src/lib/timeline.js";

const video = (id: number): Video => ({
  id,
  path: `/Movies/${id}.mp4`,
  name: `${id}.mp4`,
  duration: 90,
  width: 1280,
  height: 720,
});

describe("timeline", () => {
  it("groups separately connected chains and omits videos without matches", () => {
    const groups = groupsOf({
      videos: [0, 1, 2, 3, 4, 5].map(video),
      matches: [
        { a: 0, b: 2, aStart: 15, bStart: 0, duration: 75, kind: "partial" },
        { a: 1, b: 2, aStart: 0, bStart: 25, duration: 65, kind: "partial" },
        { a: 3, b: 4, aStart: 0, bStart: 0, duration: 90, kind: "exact" },
      ],
      warnings: [],
    });
    expect(groups.map((group) => group.videos.map(({ id }) => id))).toEqual([
      [0, 1, 2],
      [3, 4],
    ]);
    expect(groups.map(({ pairs }) => pairs.length)).toEqual([2, 1]);
  });

  it("requires every ambiguous audio selection, including the first source", () => {
    const plan: Plan = {
      duration: 60,
      ambiguous: false,
      orderedIds: [0, 1],
      segments: [0, 1].map((id) => ({
        id,
        duration: 30,
        start: id * 30,
        sources: [],
        recommendedVideoId: 0,
        audioSourceId: null,
        requiresAudioChoice: true,
      })),
    };
    expect(hasMissingAudioChoice(plan, new Map([[0, { segmentId: 0, audioId: 0 }]]))).toBe(true);
    expect(
      hasMissingAudioChoice(
        plan,
        new Map([
          [0, { segmentId: 0, audioId: 0 }],
          [1, { segmentId: 1, audioId: 1 }],
        ]),
      ),
    ).toBe(false);
  });

  it("shows subsecond ranges across minutes and hours", () => {
    expect(range(3599.75, 0.5)).toBe("59:59.75 – 1:00:00.25");
  });
});
