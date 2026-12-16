use crate::archive::FileIdentity;
use crate::media::{Video, ffmpeg, ffprobe, input_options, passthrough_fps_option, probe_with};
use crate::scan::Overlap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod gpu;
pub(crate) use gpu::gpu_available;
use gpu::{AttemptError, Step};

type RunCommand<'a> = dyn Fn(&mut Command) -> io::Result<Output> + 'a;

const EPSILON: f64 = 0.000_01;
const OVERLAP_CONFLICT: &str = "一致区間の対応が交差または重複しており、各動画の順序を保ったまま一度ずつ残せません。比較候補を見直してください。";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Plan {
    pub(crate) segments: Vec<Segment>,
    pub(crate) ordered_ids: Vec<usize>,
    pub(crate) ambiguous: bool,
    pub(crate) duration: f64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Segment {
    pub(crate) id: usize,
    pub(crate) start: f64,
    pub(crate) duration: f64,
    pub(crate) sources: Vec<Source>,
    pub(crate) recommended_video_id: usize,
    pub(crate) audio_source_id: Option<usize>,
    pub(crate) requires_audio_choice: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Source {
    pub(crate) video_id: usize,
    pub(crate) start: f64,
    pub(crate) has_audio: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Choice {
    pub(crate) segment_id: usize,
    pub(crate) video_id: Option<usize>,
    pub(crate) audio_id: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExportMode {
    Lossless,
    Seams,
    Hold,
}

#[derive(Debug, Serialize)]
pub(crate) struct ExportAssessment {
    pub(crate) mode: ExportMode,
    pub(crate) reason: String,
}

#[derive(Serialize)]
pub(crate) struct ExportResult {
    pub(crate) path: PathBuf,
    pub(crate) mode: ExportMode,
    pub(crate) duration: f64,
    pub(crate) encoder: Option<String>,
}

pub(crate) fn plan(
    videos: &[Video],
    overlaps: &[Overlap],
    ordered_ids: &[usize],
    manual_order: bool,
) -> Result<Plan, String> {
    if ordered_ids.len() < 2 {
        return Err("結合する動画を2本以上選んでください。".into());
    }

    let mut selected = Vec::new();
    let mut rank = HashMap::new();
    for &id in ordered_ids {
        let video = videos
            .iter()
            .find(|video| video.id == id)
            .ok_or("選択した動画が見つかりません。")?;
        if rank.insert(id, selected.len()).is_some() {
            return Err("同じ動画が複数回選択されています。".into());
        }
        selected.push(video);
    }

    let alignment = align_segments(&selected, overlaps, &rank)?;
    let mut plan_order = Vec::with_capacity(ordered_ids.len());
    let mut seen = HashSet::new();
    if manual_order {
        plan_order.extend(ordered_ids);
    } else {
        for interval in &alignment.intervals {
            for span in &interval.spans {
                let id = selected[span.source].id;
                if seen.insert(id) {
                    plan_order.push(id);
                }
            }
        }
    }

    let mut duration = 0.0;
    let segments = alignment
        .intervals
        .into_iter()
        .enumerate()
        .map(|(id, interval)| {
            let sources: Vec<_> = interval
                .spans
                .iter()
                .map(|span| Source {
                    video_id: selected[span.source].id,
                    start: span.start,
                    has_audio: selected[span.source].has_audio,
                })
                .collect();
            let best = interval
                .spans
                .iter()
                .map(|span| span.source)
                .max_by_key(|&index| {
                    let video = selected[index];
                    (
                        u64::from(video.width) * u64::from(video.height),
                        video.bit_rate,
                        std::cmp::Reverse(index),
                    )
                })
                .expect("an interval always covers at least one source");
            let segment_duration = interval.end - interval.start;
            let requires_audio_choice = audio_differs(&selected, &rank, &sources, segment_duration);
            let segment = Segment {
                id,
                start: duration,
                duration: segment_duration,
                sources,
                recommended_video_id: selected[best].id,
                audio_source_id: (!requires_audio_choice).then_some(selected[best].id),
                requires_audio_choice,
            };
            duration += segment_duration;
            segment
        })
        .collect();

    Ok(Plan {
        segments,
        ordered_ids: plan_order,
        ambiguous: alignment.ambiguous && !manual_order,
        duration,
    })
}

#[derive(Clone, Copy)]
struct Span {
    source: usize,
    start: f64,
}

struct Interval {
    start: f64,
    end: f64,
    spans: Vec<Span>,
}

struct MatchRange {
    spans: [Span; 2],
    duration: f64,
}

struct Alignment {
    intervals: Vec<Interval>,
    ambiguous: bool,
}

fn align_segments(
    videos: &[&Video],
    overlaps: &[Overlap],
    rank: &HashMap<usize, usize>,
) -> Result<Alignment, String> {
    let mut boundaries: Vec<_> = videos
        .iter()
        .map(|video| vec![0.0, video.duration])
        .collect();
    let mut ranges = Vec::new();
    let mut incident = vec![Vec::new(); videos.len()];
    for overlap in overlaps {
        let (Some(&a), Some(&b)) = (rank.get(&overlap.a), rank.get(&overlap.b)) else {
            continue;
        };
        let duration = overlap
            .duration
            .min(videos[a].duration - overlap.a_start)
            .min(videos[b].duration - overlap.b_start);
        if duration <= EPSILON {
            continue;
        }
        let spans = [
            Span {
                source: a,
                start: overlap.a_start,
            },
            Span {
                source: b,
                start: overlap.b_start,
            },
        ];
        for span in spans {
            incident[span.source].push(ranges.len());
            boundaries[span.source].extend([span.start, span.start + duration]);
        }
        ranges.push(MatchRange { spans, duration });
    }

    // A cut inside a match also divides the same footage in its other sources.
    // A cut on the exact edge needs no projection: both endpoints are already
    // present, and the next span may have a different trim or edit offset.
    let seeds: Vec<_> = boundaries
        .iter()
        .enumerate()
        .flat_map(|(source, times)| times.iter().map(move |&start| Span { source, start }))
        .collect();
    for seed in seeds {
        let mut projected = HashMap::from([(seed.source, seed.start)]);
        let mut frontier = vec![seed];
        while let Some(point) = frontier.pop() {
            for &index in &incident[point.source] {
                let range = &ranges[index];
                let [from, to] = if range.spans[0].source == point.source {
                    range.spans
                } else {
                    [range.spans[1], range.spans[0]]
                };
                let relative = point.start - from.start;
                if relative <= EPSILON || relative >= range.duration - EPSILON {
                    continue;
                }
                let time = to.start + relative;
                if let Some(&previous) = projected.get(&to.source) {
                    if (time - previous).abs() > EPSILON {
                        return Err(OVERLAP_CONFLICT.into());
                    }
                } else {
                    projected.insert(to.source, time);
                    frontier.push(Span {
                        source: to.source,
                        start: time,
                    });
                    boundaries[to.source].push(time);
                }
            }
        }
    }

    let mut starts = Vec::with_capacity(boundaries.len());
    let mut interval_count = 0;
    for times in &mut boundaries {
        times.sort_unstable_by(f64::total_cmp);
        times.dedup_by(|a, b| (*a - *b).abs() < EPSILON);
        starts.push(interval_count);
        interval_count += times.len() - 1;
    }
    let mut parents: Vec<_> = (0..interval_count).collect();
    for range in ranges {
        let [a, b] = range.spans;
        let cuts = |span: Span| {
            let times = &boundaries[span.source];
            let start = times.partition_point(|time| *time < span.start - EPSILON);
            let end = times.partition_point(|time| *time < span.start + range.duration - EPSILON);
            (start, end, &times[start..=end])
        };
        let (a_cut, a_end, a_times) = cuts(a);
        let (b_cut, b_end, b_times) = cuts(b);
        if a_times.len() != b_times.len()
            || a_times
                .iter()
                .zip(b_times)
                .any(|(time_a, time_b)| ((time_a - a.start) - (time_b - b.start)).abs() > EPSILON)
        {
            return Err(OVERLAP_CONFLICT.into());
        }
        for (i, j) in (a_cut..a_end).zip(b_cut..b_end) {
            let a_rep = representative(&mut parents, starts[a.source] + i);
            let b_rep = representative(&mut parents, starts[b.source] + j);
            parents[a_rep.max(b_rep)] = a_rep.min(b_rep);
        }
    }

    let mut classes = HashMap::new();
    let mut intervals: Vec<Interval> = Vec::new();
    let mut successors: Vec<HashSet<usize>> = Vec::new();
    let mut indegrees = Vec::new();
    for (source, times) in boundaries.iter().enumerate() {
        let mut previous: Option<usize> = None;
        for (index, times) in times.windows(2).enumerate() {
            let start = times[0];
            let end = times[1];
            let id = representative(&mut parents, starts[source] + index);
            let class = *classes.entry(id).or_insert_with(|| {
                let class = intervals.len();
                intervals.push(Interval {
                    start,
                    end,
                    spans: Vec::new(),
                });
                successors.push(HashSet::new());
                indegrees.push(0);
                class
            });
            let interval = &mut intervals[class];
            if interval
                .spans
                .last()
                .is_some_and(|span| span.source == source)
            {
                return Err(OVERLAP_CONFLICT.into());
            }
            interval.spans.push(Span { source, start });
            if let Some(previous) = previous
                && successors[previous].insert(class)
            {
                indegrees[class] += 1;
            }
            previous = Some(class);
        }
    }

    // Each source's relative order is mandatory. The caller's source ranking
    // breaks ties only where the match graph leaves multiple valid orders.
    let mut ready: BTreeSet<_> = indegrees
        .iter()
        .enumerate()
        .filter(|&(_, &degree)| degree == 0)
        .map(|(id, _)| (intervals[id].spans[0].source, id))
        .collect();
    let mut ambiguous = false;
    let mut ordered: Vec<Interval> = Vec::new();
    let mut visited = 0;
    while let Some((_, class)) = ready.pop_first() {
        visited += 1;
        ambiguous |= !ready.is_empty();
        let interval = &intervals[class];
        if let Some(previous) = ordered.last_mut()
            && joins(previous, interval)
        {
            previous.end += interval.end - interval.start;
        } else {
            ordered.push(Interval {
                start: interval.start,
                end: interval.end,
                spans: interval.spans.clone(),
            });
        }
        for &next in &successors[class] {
            indegrees[next] -= 1;
            if indegrees[next] == 0 {
                ready.insert((intervals[next].spans[0].source, next));
            }
        }
    }
    if visited != intervals.len() {
        return Err(OVERLAP_CONFLICT.into());
    }
    Ok(Alignment {
        intervals: ordered,
        ambiguous,
    })
}

fn representative(parents: &mut [usize], mut index: usize) -> usize {
    while index != parents[index] {
        parents[index] = parents[parents[index]];
        index = parents[index];
    }
    index
}

fn joins(previous: &Interval, next: &Interval) -> bool {
    let previous_duration = previous.end - previous.start;
    previous.spans.len() == next.spans.len()
        && previous.spans.iter().zip(&next.spans).all(|(a, b)| {
            a.source == b.source && (a.start + previous_duration - b.start).abs() < EPSILON
        })
}

fn audio_differs(
    videos: &[&Video],
    rank: &HashMap<usize, usize>,
    sources: &[Source],
    duration: f64,
) -> bool {
    if sources.len() < 2 || sources.iter().all(|source| !source.has_audio) {
        return false;
    }
    if sources.iter().any(|source| !source.has_audio) {
        return true;
    }
    let fingerprints: Option<Vec<_>> = sources
        .iter()
        .map(|source| {
            let video = videos[rank[&source.video_id]];
            let index = video.audio_index?;
            command_output(
                input_options(ffmpeg().args(["-v", "error", "-nostdin"]))
                    .arg("-ss")
                    .arg(timestamp(source.start))
                    .arg("-i")
                    .arg(&video.path)
                    .arg("-t")
                    .arg(timestamp(duration))
                    .args([
                        "-map",
                        &format!("0:{index}"),
                        "-c:a",
                        "pcm_s32le",
                        "-f",
                        "hash",
                        "-hash",
                        "sha256",
                        "pipe:1",
                    ]),
            )
            .ok()
            .map(|result| result.stdout)
        })
        .collect();
    fingerprints.is_none_or(|hashes| hashes.windows(2).any(|pair| pair[0] != pair[1]))
}

#[derive(Clone, Copy)]
struct Clip<'a> {
    video: &'a Video,
    start: f64,
    end: f64,
    output_start: f64,
}

fn chosen_clips<'a>(
    videos: &'a [Video],
    plan: &Plan,
    choices: &[Choice],
    audio: bool,
) -> Result<Vec<Clip<'a>>, String> {
    let mut clips: Vec<Clip<'_>> = Vec::new();
    for segment in &plan.segments {
        let choice = choices
            .iter()
            .find(|choice| choice.segment_id == segment.id);
        let selected = if audio {
            choice
                .and_then(|choice| choice.audio_id)
                .or(segment.audio_source_id)
                .ok_or("音声が異なる区間を聴き比べて、使う音声を選んでください。")?
        } else {
            choice
                .and_then(|choice| choice.video_id)
                .unwrap_or(segment.recommended_video_id)
        };
        let source = segment
            .sources
            .iter()
            .find(|source| source.video_id == selected)
            .ok_or("この区間で選べないソースが指定されました。")?;
        let video = videos
            .iter()
            .find(|video| video.id == source.video_id)
            .ok_or("選択した動画が見つかりません。")?;
        let clip = Clip {
            video,
            start: source.start,
            end: source.start + segment.duration,
            output_start: segment.start,
        };
        if let Some(previous) = clips.last_mut()
            && previous.video.id == clip.video.id
            && (previous.end - clip.start).abs() < EPSILON
        {
            previous.end = clip.end;
        } else {
            clips.push(clip);
        }
    }
    Ok(clips)
}

const PROFILE_FIELDS: &str = concat!(
    "stream=codec_name,profile,level,width,height,pix_fmt,",
    "sample_aspect_ratio,field_order,color_range,color_space,color_transfer,color_primaries,",
    "sample_rate,channels,channel_layout,extradata_hash"
);

fn profile(video: &Video, index: usize, run: &RunCommand<'_>) -> Result<serde_json::Value, String> {
    let output = checked_output(
        input_options(ffprobe().args(["-v", "error"]))
            .arg("-select_streams")
            .arg(index.to_string())
            .args([
                "-show_streams",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                PROFILE_FIELDS,
                "-of",
                "json",
            ])
            .arg(&video.path),
        run,
    )?;
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    let mut profile = value["streams"]
        .as_array()
        .and_then(|streams| streams.first())
        .and_then(serde_json::Value::as_object)
        .cloned()
        .ok_or_else(|| format!("{} のストリーム情報を取得できません。", video.name))?;
    // ffprobe also emits nested container tags and dispositions with -show_streams.
    // They can change on a remux without changing the compressed media.
    profile.remove("tags");
    profile.remove("disposition");
    // ffprobe 4.4 has no stream_side_data selector. Keep the same rotation
    // comparison by selecting the field from the nested stream data here.
    if let Some(side_data) = profile
        .get_mut("side_data_list")
        .and_then(serde_json::Value::as_array_mut)
    {
        for item in side_data
            .iter_mut()
            .filter_map(serde_json::Value::as_object_mut)
        {
            item.retain(|key, _| key == "rotation");
        }
    }
    Ok(serde_json::Value::Object(profile))
}

#[derive(Deserialize)]
struct PacketInfo {
    pts_time: Option<String>,
    duration_time: Option<String>,
    flags: String,
}

#[derive(Deserialize)]
struct Packets {
    packets: Vec<PacketInfo>,
    format: PacketFormat,
}

#[derive(Deserialize)]
struct PacketFormat {
    start_time: Option<String>,
}

struct PacketTimeline {
    copy_boundaries: Vec<(f64, usize)>,
    frames: Vec<f64>,
    end: f64,
}

fn packet_timeline(video: &Video, run: &RunCommand<'_>) -> Result<PacketTimeline, String> {
    let result = checked_output(
        input_options(ffprobe().args(["-v", "error"]))
            .arg("-select_streams")
            .arg(video.video_index.to_string())
            .args([
                "-show_packets",
                "-show_format",
                "-show_entries",
                "packet=pts_time,duration_time,flags:format=start_time",
                "-of",
                "json",
            ])
            .arg(&video.path),
        run,
    )?;
    let packets: Packets = serde_json::from_slice(&result.stdout)
        .map_err(|error| format!("{} のフレーム情報を読み取れません。{error}", video.name))?;
    let origin = parse_time(packets.format.start_time.as_deref()).unwrap_or_default();
    let mut frames = Vec::with_capacity(packets.packets.len());
    let mut end: f64 = 0.0;
    for packet in &packets.packets {
        let pts = parse_time(packet.pts_time.as_deref())
            .ok_or_else(|| format!("{} に時刻が不明な映像パケットがあります。", video.name))?
            - origin;
        let duration =
            parse_time(packet.duration_time.as_deref()).unwrap_or(1.0 / video.fps.max(1.0));
        frames.push(pts);
        end = end.max(pts + duration);
    }
    let mut suffix_minimum = vec![f64::INFINITY; frames.len() + 1];
    for index in (0..frames.len()).rev() {
        suffix_minimum[index] = frames[index].min(suffix_minimum[index + 1]);
    }
    let mut copy_boundaries = Vec::new();
    let mut prefix_maximum = f64::NEG_INFINITY;
    for (index, (frame, packet)) in frames.iter().zip(&packets.packets).enumerate() {
        // Exclude open GOPs with pictures presented on the other side of the cut.
        if packet.flags.starts_with('K')
            && *frame > prefix_maximum
            && *frame <= suffix_minimum[index]
        {
            copy_boundaries.push((*frame, index));
        }
        prefix_maximum = prefix_maximum.max(*frame);
    }
    copy_boundaries.push((end, frames.len()));
    frames.sort_by(f64::total_cmp);
    Ok(PacketTimeline {
        copy_boundaries,
        frames,
        end,
    })
}

struct VideoPart<'a> {
    clip: Clip<'a>,
    start: f64,
    end: f64,
    action: VideoAction,
}

enum VideoAction {
    Copy(usize),
    Seam(Vec<f64>),
}

fn video_parts<'a>(
    clips: &[Clip<'a>],
    profiles: &HashMap<usize, serde_json::Value>,
    run: &RunCommand<'_>,
) -> Result<Vec<VideoPart<'a>>, String> {
    let mut timelines = HashMap::new();
    let mut parts = Vec::new();
    for &clip in clips {
        let timeline = match timelines.entry(clip.video.id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(packet_timeline(clip.video, run)?)
            }
        };
        let closest = |time: f64| {
            let next = timeline.frames.partition_point(|&frame| frame < time);
            let candidates = [
                next.checked_sub(1).map(|index| timeline.frames[index]),
                Some(timeline.frames.get(next).copied().unwrap_or(timeline.end)),
            ];
            let frame = candidates
                .into_iter()
                .flatten()
                .min_by(|a, b| (a - time).abs().total_cmp(&(b - time).abs()))?;
            ((frame - time).abs() <= (0.55 / clip.video.fps.max(1.0)).min(0.12)).then_some(frame)
        };
        let Some(start) = closest(clip.start) else {
            return Err(format!(
                "{} の開始位置に対応する映像フレームがありません。",
                clip.video.name
            ));
        };
        let Some(end) = closest(clip.end) else {
            return Err(format!(
                "{} の終了位置に対応する映像フレームがありません。",
                clip.video.name
            ));
        };
        if start + EPSILON >= end {
            return Err(format!(
                "{} に映像1フレーム未満の区間があります。",
                clip.video.name
            ));
        }

        let in_range = |time: f64| start - EPSILON <= time && time <= end + EPSILON;
        let cut_indices: Vec<_> = timeline
            .copy_boundaries
            .iter()
            .copied()
            .filter(|&(time, _)| in_range(time))
            .collect();
        let mut cursor = start;
        let seam = |from: f64, to: f64| {
            let first = timeline.frames.partition_point(|&t| t < from);
            let last = timeline.frames.partition_point(|&t| t < to);
            VideoAction::Seam(
                timeline.frames[first..last]
                    .iter()
                    .map(|t| t - from)
                    .collect(),
            )
        };
        if let (Some(&(copy_start, first)), Some(&(copy_end, last))) =
            (cut_indices.first(), cut_indices.last())
            && first < last
        {
            if copy_start > start + EPSILON {
                parts.push(VideoPart {
                    clip,
                    start,
                    end: copy_start,
                    action: seam(start, copy_start),
                });
            }
            parts.push(VideoPart {
                clip,
                start: copy_start,
                end: copy_end,
                action: VideoAction::Copy(last - first),
            });
            cursor = copy_end;
        }
        if end > cursor + EPSILON {
            parts.push(VideoPart {
                clip,
                start: cursor,
                end,
                action: seam(cursor, end),
            });
        }
    }
    for part in parts
        .iter()
        .filter(|part| matches!(part.action, VideoAction::Seam(_)))
    {
        let profile = &profiles[&part.clip.video.id];
        if profile["codec_name"] != "h264"
            || profile["pix_fmt"] != "yuv420p"
            || profile["field_order"]
                .as_str()
                .is_some_and(|order| order != "progressive" && order != "unknown")
            || profile.get("side_data_list").is_some()
        {
            return Err(
                "キーフレームのない境界を、前後だけの再エンコードでは処理できません。".into(),
            );
        }
    }
    if parts
        .iter()
        .all(|part| matches!(part.action, VideoAction::Seam(_)))
    {
        return Err("選択した区間全体の再エンコードが必要です。".into());
    }
    Ok(parts)
}

fn parse_time(text: Option<&str>) -> Option<f64> {
    text?.parse::<f64>().ok().filter(|value| value.is_finite())
}

enum Preparation<'a> {
    Ready {
        assessment: ExportAssessment,
        video: Vec<VideoPart<'a>>,
        audio: Vec<Clip<'a>>,
        video_profile: serde_json::Value,
    },
    Hold(String),
}

fn prepare<'a>(
    videos: &'a [Video],
    plan: &Plan,
    choices: &[Choice],
    run: &RunCommand<'_>,
) -> Result<Preparation<'a>, String> {
    if plan.ambiguous {
        return Err("動画の順序を並べ替えて確認してください。".into());
    }
    let mut unique_choices = HashSet::new();
    if choices.iter().any(|choice| {
        choice.segment_id >= plan.segments.len() || !unique_choices.insert(choice.segment_id)
    }) {
        return Err("区間の選択が無効です。プランを更新してください。".into());
    }
    let video = chosen_clips(videos, plan, choices, false)?;
    let audio = chosen_clips(videos, plan, choices, true)?;
    let mut profiles = HashMap::new();
    for clip in &video {
        if let std::collections::hash_map::Entry::Vacant(entry) = profiles.entry(clip.video.id) {
            entry.insert(profile(clip.video, clip.video.video_index, run)?);
        }
    }
    let first = profiles
        .values()
        .next()
        .ok_or("結合する映像がありません。")?;
    if profiles.values().any(|profile| profile != first) {
        return Ok(Preparation::Hold(
            "選択した映像のコーデック・解像度・色設定などが異なり、全編の再エンコードが必要です。"
                .into(),
        ));
    }
    let mut audio_profiles = HashMap::new();
    for clip in &audio {
        if let Some(index) = clip.video.audio_index
            && let std::collections::hash_map::Entry::Vacant(entry) =
                audio_profiles.entry(clip.video.id)
        {
            entry.insert(profile(clip.video, index, run)?);
        }
    }
    if let Some(first) = audio_profiles.values().next()
        && audio_profiles.values().any(|profile| profile != first)
    {
        return Ok(Preparation::Hold(
            "選択した音声のコーデック・サンプルレート・チャンネル設定などが異なり、音声全編の再エンコードが必要です。".into(),
        ));
    }

    let parts = match video_parts(&video, &profiles, run) {
        Ok(parts) => parts,
        Err(reason) => return Ok(Preparation::Hold(reason)),
    };
    let assessment = if parts
        .iter()
        .any(|part| matches!(part.action, VideoAction::Seam(_)))
    {
        ExportAssessment {
            mode: ExportMode::Seams,
            reason:
                "キーフレームがないつなぎ目の前後だけを再エンコードし、その他の区間はコピーします。"
                    .into(),
        }
    } else {
        ExportAssessment {
            mode: ExportMode::Lossless,
            reason: "映像・音声を再エンコードせずにコピーします。".into(),
        }
    };
    Ok(Preparation::Ready {
        assessment,
        video: parts,
        audio,
        video_profile: first.clone(),
    })
}

pub(crate) fn analyze(
    videos: &[Video],
    plan: &Plan,
    choices: &[Choice],
) -> Result<ExportAssessment, String> {
    match prepare(videos, plan, choices, &Command::output)? {
        Preparation::Ready { assessment, .. } => Ok(assessment),
        Preparation::Hold(reason) => Ok(ExportAssessment {
            mode: ExportMode::Hold,
            reason,
        }),
    }
}

pub(crate) struct StagedExport {
    working: tempfile::TempDir,
    video: Video,
    result: ExportResult,
}

impl StagedExport {
    pub(crate) fn publish(self) -> Result<(ExportResult, Video), String> {
        let Self {
            working,
            mut video,
            result,
        } = self;
        publish(&video.path, &result.path).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                "保存先に同名のファイルが存在します。".into()
            } else {
                format!("書き出しを保存先に配置できません。{error}")
            }
        })?;
        // Publication or removal of the temporary hard link can update ctime.
        drop(working);
        video.path = result.path.clone();
        video.name = video
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let identity = FileIdentity::read(&video.path)
            .map_err(|error| format!("書き出した動画を確認できません。{error}"))?;
        if !video.identity.same_file_after_move(&identity) {
            return Err("書き出した動画が変更または置換されています。".into());
        }
        video.identity = identity;
        Ok((result, video))
    }
}

pub(crate) fn stage_export(
    videos: &[Video],
    plan: &Plan,
    choices: &[Choice],
    output: &Path,
    use_gpu: bool,
    run: &RunCommand<'_>,
) -> Result<StagedExport, String> {
    if !output.is_absolute()
        || !output
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
    {
        return Err("書き出し先には拡張子 .mkv の絶対パスを指定してください。".into());
    }
    match fs::symlink_metadata(output) {
        Ok(_) => return Err("保存先に同名のファイルが存在します。".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("保存先を確認できません。{error}")),
    }

    let (assessment, video, audio, video_profile) = match prepare(videos, plan, choices, run)? {
        Preparation::Ready {
            assessment,
            video,
            audio,
            video_profile,
        } => (assessment, video, audio, video_profile),
        Preparation::Hold(reason) => return Err(reason),
    };
    let h264 = video_profile["codec_name"] == "h264";
    let parent = output
        .parent()
        .ok_or("保存先のフォルダが見つかりません。")?;
    let working = working_directory(parent)?;
    let mut video_names = Vec::with_capacity(video.len());
    let mut seams = Vec::new();
    let mut cursor = 0.0;
    for (index, part) in video.iter().enumerate() {
        // MP4 carries H.264 parameter sets per part. The concat demuxer converts
        // each one to Annex B, preserving the headers of copied and encoded GOPs.
        let extension = if h264 { "mp4" } else { "mkv" };
        let name = format!("video-{index}.{extension}");
        let path = working.path().join(&name);
        match &part.action {
            VideoAction::Copy(_) => write_video_part(part, &path, h264, None, run)?,
            VideoAction::Seam(pts) => seams.push((part, path, pts)),
        }
        video_names.push((name, cursor));
        cursor += part.end - part.start;
    }
    let gap_limit = (0.025 * video.len() as f64).clamp(0.15, 0.35);
    if (cursor - plan.duration).abs() > gap_limit {
        return Err(
            "映像フレームの境界に合わせた結果、結合プランと書き出しの長さに差が出ました。".into(),
        );
    }

    let mut audio_names = Vec::new();
    for (index, clip) in audio.iter().enumerate() {
        let Some(stream) = clip.video.audio_index else {
            continue;
        };
        let name = format!("audio-{index}.mkv");
        if let Some(delay) = write_audio_part(clip, stream, &working.path().join(&name), run)? {
            // The concat demuxer subtracts each part's start timestamp.
            audio_names.push((name, clip.output_start + delay));
        }
    }

    let video_list = write_manifest(working.path(), "video.ffconcat", &video_names, cursor)?;
    let temporary_output = working.path().join("output.mkv");
    let audio_list = audio_names
        .first()
        .map(|(_, start)| {
            write_manifest(
                working.path(),
                "audio.ffconcat",
                &audio_names,
                plan.duration,
            )
            .map(|list| (list, *start))
        })
        .transpose()?;

    // Only the seams and their muxed result depend on the encoder. Reuse the
    // exact same copied packets, manifests and source selections on fallback.
    let render = |encoder: Option<&gpu::Encoder>| -> Result<f64, AttemptError> {
        for (part, path, pts) in &seams {
            write_video_part(part, path, h264, encoder, run)?;
            if encoder.is_some() {
                gpu::verify_seam(path, &video_profile, pts, run)?;
            }
        }
        let mut command = ffmpeg();
        // FFmpeg resolves concat entries as URLs. Keep the verbatim Windows
        // prefix (\\?\) and any '#' in the destination out of the manifest URL.
        command.current_dir(working.path());
        command.args(["-v", "error", "-nostdin", "-xerror", "-n"]);
        concat_input(&mut command, video_list);
        if let Some((list, start)) = &audio_list {
            command.arg("-itsoffset").arg(timestamp(*start));
            concat_input(&mut command, list);
        }
        command.args(["-map", "0:v:0"]);
        if audio_list.is_some() {
            command.args(["-map", "1:a:0"]);
        }
        command
            .args([
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-c",
                "copy",
                "-f",
                "matroska",
            ])
            .arg(&temporary_output);
        gpu::checked(&mut command, run, encoder.map(|_| Step::Mux))?;
        let expected_frames = encoder.map(|_| {
            video
                .iter()
                .map(|part| match &part.action {
                    VideoAction::Copy(count) => *count,
                    VideoAction::Seam(pts) => pts.len(),
                })
                .sum()
        });
        verify_output(
            &temporary_output,
            plan.duration,
            gap_limit,
            expected_frames,
            run,
        )
    };
    let (duration, encoder) = if seams.is_empty() {
        (render(None)?, None)
    } else {
        let discard = || {
            for path in seams
                .iter()
                .map(|(_, path, _)| path)
                .chain([&temporary_output])
            {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("一時ファイルを削除できません。{e}")),
                }
            }
            Ok(())
        };
        let (duration, description) = gpu::render(use_gpu, &video_profile, run, render, discard)?;
        (duration, Some(description))
    };
    let video = probe_with(&temporary_output, 0, run)?;
    for video in videos
        .iter()
        .filter(|video| plan.ordered_ids.contains(&video.id))
    {
        video.identity.verify(&video.path).map_err(|error| {
            format!(
                "書き出し中に元動画 {} の状態が変わりました。{error}",
                video.name
            )
        })?;
    }
    // Windows requires a write handle for FlushFileBuffers.
    fs::File::options()
        .write(true)
        .open(&temporary_output)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("書き出しを保存できません。{error}"))?;
    Ok(StagedExport {
        working,
        video,
        result: ExportResult {
            path: output.to_path_buf(),
            mode: assessment.mode,
            duration,
            encoder,
        },
    })
}

fn write_video_part(
    part: &VideoPart<'_>,
    path: &Path,
    h264: bool,
    encoder: Option<&gpu::Encoder>,
    run: &RunCommand<'_>,
) -> Result<(), AttemptError> {
    let mut command = ffmpeg();
    if let Some(encoder) = encoder {
        encoder.device_options(&mut command);
    }
    input_options(command.args(["-v", "error", "-nostdin", "-xerror", "-n"]))
        .arg("-ss")
        .arg(timestamp(part.start.max(0.0)))
        .arg("-i")
        .arg(&part.clip.video.path)
        .args([
            "-map",
            &format!("0:{}", part.clip.video.video_index),
            "-map_chapters",
            "-1",
            "-map_metadata",
            "-1",
        ]);
    if let VideoAction::Copy(count) = part.action {
        command
            .args(["-c:v", "copy", "-frames:v"])
            .arg(count.to_string());
    } else {
        let fps_option = passthrough_fps_option(run).map_err(|error| error.to_string())?;
        command
            .arg("-t")
            .arg(timestamp(part.end - part.start))
            .args([fps_option, "passthrough"]);
        if let Some(encoder) = encoder {
            encoder.encode_options(&mut command);
        } else {
            command.args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "open-gop=0:repeat-headers=1:sps-id=1",
            ]);
        }
    }
    if h264 {
        command.args(["-video_track_timescale", "90000", "-f", "mp4"]);
    }
    command.arg(path);
    gpu::checked(&mut command, run, encoder.map(|_| Step::Encode))?;
    Ok(())
}

fn write_audio_part(
    clip: &Clip<'_>,
    stream: usize,
    path: &Path,
    run: &RunCommand<'_>,
) -> Result<Option<f64>, String> {
    let mut command = ffmpeg();
    input_options(command.args([
        "-v",
        "error",
        "-nostdin",
        "-xerror",
        "-n",
        "-abort_on",
        "empty_output",
    ]))
    .arg("-ss")
    .arg(timestamp((clip.start - 2.0).max(0.0)))
    .arg("-i")
    .arg(&clip.video.path)
    .arg("-ss")
    .arg(timestamp(clip.start.min(2.0)))
    .arg("-t")
    .arg(timestamp(clip.end - clip.start))
    .args([
        "-map",
        &format!("0:{stream}"),
        "-map_chapters",
        "-1",
        "-map_metadata",
        "-1",
        "-c:a",
        "copy",
    ])
    .arg(path);
    let result = run(&mut command).map_err(|error| format!("FFmpeg を起動できません: {error}"))?;
    if !result.status.success() {
        let error = String::from_utf8_lossy(&result.stderr);
        let no_packets = |line: &str| {
            line == "Empty output"
                || line.contains("Output file is empty, nothing was encoded")
                || (line.contains("Nothing was written into output file")
                    && line.ends_with(", because at least one of its streams received no packets."))
        };
        if error.lines().any(no_packets)
            && error
                .lines()
                .all(|line| no_packets(line) || line == "Conversion failed!")
        {
            // A source can have an audio stream without packets in this interval.
            return Ok(None);
        }
        return Err(error.trim().to_owned());
    }
    audio_start(path, run).map(Some)
}

fn audio_start(path: &Path, run: &RunCommand<'_>) -> Result<f64, String> {
    let result = checked_output(
        input_options(ffprobe().args(["-v", "error"]))
            .args([
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=start_time",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(path),
        run,
    )?;
    parse_time(std::str::from_utf8(&result.stdout).ok().map(str::trim))
        .map(|delay| delay.max(0.0))
        .ok_or_else(|| "音声の開始時刻を確認できません。".into())
}

fn concat_input(command: &mut Command, name: &str) {
    command
        .args([
            "-protocol_whitelist",
            "file",
            "-f",
            "concat",
            "-safe",
            "1",
            "-i",
        ])
        .arg(name);
}

fn write_manifest(
    root: &Path,
    name: &'static str,
    files: &[(String, f64)],
    end: f64,
) -> Result<&'static str, String> {
    let mut script = String::from("ffconcat version 1.0\n");
    for (index, (file, start)) in files.iter().enumerate() {
        let next = files
            .get(index + 1)
            .map_or(end, |(_, next_start)| *next_start);
        script.push_str(&format!(
            "file {file}\nduration {}\n",
            timestamp(next - start)
        ));
    }
    fs::write(root.join(name), script)
        .map_err(|error| format!("結合用の一覧を作成できません。{error}"))?;
    Ok(name)
}

fn verify_output(
    path: &Path,
    expected: f64,
    tolerance: f64,
    expected_frames: Option<usize>,
    run: &RunCommand<'_>,
) -> Result<f64, AttemptError> {
    let step = expected_frames.map(|_| Step::Verify);
    let result = gpu::checked(
        ffprobe()
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(path),
        run,
        step,
    )?;
    let duration = parse_time(std::str::from_utf8(&result.stdout).ok().map(str::trim))
        .ok_or_else(|| AttemptError::Incompatible("結合版の長さを検証できません。".into()))?;
    if (duration - expected).abs() > tolerance {
        return Err(AttemptError::Incompatible(format!(
            "結合版の長さがプランと一致しません（{duration:.2} 秒 / {expected:.2} 秒）。"
        )));
    }
    let mut command = ffmpeg();
    command
        .args([
            "-v",
            "error",
            "-nostdin",
            "-xerror",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(path)
        .args(["-map", "0:v:0", "-map", "0:a:0?"]);
    if expected_frames.is_some() {
        let fps_option = passthrough_fps_option(run).map_err(|error| error.to_string())?;
        command.args([fps_option, "passthrough", "-progress", "pipe:1"]);
    }
    let decoded = gpu::checked(command.args(["-f", "null", "-"]), run, step)?;
    if let Some(expected) = expected_frames {
        let progress = String::from_utf8_lossy(&decoded.stdout);
        let frames = progress
            .lines()
            .rev()
            .find_map(|s| s.strip_prefix("frame="));
        if frames.and_then(|value| value.trim().parse().ok()) != Some(expected) {
            return Err(AttemptError::Incompatible(
                "結合後のフレーム数が一致しません。".into(),
            ));
        }
    }
    Ok(duration)
}

fn working_directory(parent: &Path) -> Result<tempfile::TempDir, String> {
    tempfile::Builder::new()
        .prefix(".video-overlap-merger-")
        .tempdir_in(parent)
        .map_err(|error| format!("保存先に作業用フォルダを作成できません。{error}"))
}

#[cfg(target_os = "macos")]
fn publish(source: &Path, dest: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source_arg = CString::new(source.as_os_str().as_bytes())?;
    let dest_arg = CString::new(dest.as_os_str().as_bytes())?;
    // renamex_np reads these two NUL-terminated path strings during the call.
    if unsafe { libc::renamex_np(source_arg.as_ptr(), dest_arg.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Unsupported {
        return fs::hard_link(source, dest).map_err(|error| match error.kind() {
            io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied => io::Error::new(
                error.kind(),
                "このフォルダは上書きなしの書き出しに対応していません。保存先を変更してください。",
            ),
            _ => error,
        });
    }
    Err(error)
}

#[cfg(not(target_os = "macos"))]
fn publish(source: &Path, dest: &Path) -> io::Result<()> {
    fs::hard_link(source, dest)
}

fn timestamp(seconds: f64) -> String {
    format!("{seconds:.6}")
}

fn command_output(command: &mut Command) -> Result<Output, String> {
    checked_output(command, &Command::output)
}

fn checked_output(command: &mut Command, run: &RunCommand<'_>) -> Result<Output, String> {
    let result = run_output(command, run)?;
    check_status(command, result)
}

fn run_output(command: &mut Command, run: &RunCommand<'_>) -> Result<Output, String> {
    run(command).map_err(|error| {
        format!(
            "{} を起動できません。{error}",
            command.get_program().to_string_lossy()
        )
    })
}

fn check_status(command: &Command, result: Output) -> Result<Output, String> {
    if !result.status.success() {
        return Err(command_error(command, &result));
    }
    Ok(result)
}

fn command_error(command: &Command, result: &Output) -> String {
    let message = String::from_utf8_lossy(&result.stderr);
    let tail: Vec<_> = message.lines().rev().take(4).collect();
    let details = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    format!(
        "{} の処理に失敗しました。{details}",
        command.get_program().to_string_lossy()
    )
}

#[cfg(test)]
mod tests {
    mod gpu_export;

    use super::*;
    use crate::media::{check_tools, interruptible_output, probe};
    use crate::scan::MatchKind;

    fn export(
        videos: &[Video],
        plan: &Plan,
        choices: &[Choice],
        output: &Path,
    ) -> Result<ExportResult, String> {
        let staged = stage_export(videos, plan, choices, output, false, &Command::output)?;
        assert!(!output.exists());
        let (result, video) = staged.publish()?;
        assert_eq!(video.path, result.path);
        video.identity.verify(&result.path).unwrap();
        Ok(result)
    }

    fn overlap(a: usize, b: usize, a_start: f64, b_start: f64, duration: f64) -> Overlap {
        Overlap {
            a,
            b,
            a_start,
            b_start,
            duration,
            kind: MatchKind::Partial,
        }
    }

    fn mock_video(root: &Path, id: usize, duration: f64) -> Video {
        let path = root.join(format!("{id}.mkv"));
        fs::write(&path, []).unwrap();
        Video {
            id,
            identity: FileIdentity::read(&path).unwrap(),
            path,
            name: id.to_string(),
            duration,
            width: 1920,
            height: 1080,
            fps: 30.0,
            bit_rate: 1000,
            has_audio: false,
            video_index: 0,
            audio_index: None,
        }
    }

    #[test]
    fn positions_a_70_minute_pair_and_joins_a_third_recording() {
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = mock_video(work.path(), 0, 3_600.0);
        let b = mock_video(work.path(), 1, 2_400.0);
        let c = mock_video(work.path(), 2, 1_200.0);
        let videos = [a, b, c];
        let overlaps = [
            overlap(0, 1, 1_800.0, 0.0, 1_800.0),
            overlap(1, 2, 2_100.0, 0.0, 300.0),
        ];
        let pair = plan(&videos, &overlaps, &[1, 0], false).unwrap();
        assert_eq!(pair.duration, 4_200.0);
        assert_eq!(pair.ordered_ids, [0, 1]);
        assert_eq!(pair.segments.len(), 3);
        assert_eq!(pair.segments[1].sources.len(), 2);
        assert_eq!(pair.segments[2].sources[0].start, 1_800.0);
        let chain = plan(&videos, &overlaps, &[2, 1, 0], false).unwrap();
        assert!(!chain.ambiguous);
        assert_eq!(chain.duration, 5_100.0);
        assert_eq!(chain.ordered_ids, [0, 1, 2]);
        assert_eq!(
            chain
                .segments
                .iter()
                .map(|s| s.sources.len())
                .collect::<Vec<_>>(),
            [1, 2, 1, 2, 1]
        );
    }

    #[test]
    fn matches_both_sides_of_different_length_edits() {
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = mock_video(work.path(), 0, 27.0);
        let b = mock_video(work.path(), 1, 32.0);
        let videos = [a, b];
        let overlaps = [
            overlap(0, 1, 0.0, 0.0, 10.0),
            overlap(0, 1, 15.0, 20.0, 12.0),
        ];
        let unconfirmed = plan(&videos, &overlaps, &[0, 1], false).unwrap();
        assert!(unconfirmed.ambiguous);
        let confirmed = plan(&videos, &overlaps, &[1, 0], true).unwrap();
        assert_eq!(confirmed.duration, 37.0);
        assert!(!confirmed.ambiguous);
        assert_eq!(confirmed.segments.len(), 4);
        let segments = confirmed.segments;
        assert_eq!(segments[0].sources.len(), 2);
        assert_eq!(segments[1].sources[0].video_id, 1);
        assert_eq!(segments[1].duration, 10.0);
        assert_eq!(segments[2].sources[0].video_id, 0);
        assert_eq!(segments[2].duration, 5.0);
        assert_eq!(segments[3].sources[0].start, 20.0);
        assert_eq!(segments[3].sources[1].start, 15.0);
        assert_eq!(segments[3].duration, 12.0);
    }

    #[test]
    fn propagates_a_contained_overlap_across_matching_sources() {
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let videos = [
            mock_video(work.path(), 0, 20.0),
            mock_video(work.path(), 1, 20.0),
            mock_video(work.path(), 2, 10.0),
        ];
        let overlaps = [overlap(0, 1, 0.0, 0.0, 20.0), overlap(0, 2, 5.0, 0.0, 10.0)];
        let plan = plan(&videos, &overlaps, &[0, 1, 2], false).unwrap();
        assert_eq!(plan.duration, 20.0);
        assert!(!plan.ambiguous);
        assert_eq!(plan.segments.len(), 3);
        assert_eq!(plan.segments[1].sources.len(), 3);
        assert_eq!(plan.segments[1].sources[1].start, 5.0);
        assert_eq!(plan.segments[1].sources[2].start, 0.0);
    }

    #[test]
    fn refuses_crossed_matches_even_when_an_order_was_confirmed() {
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let videos = [
            mock_video(work.path(), 0, 20.0),
            mock_video(work.path(), 1, 20.0),
        ];
        let overlaps = [
            overlap(0, 1, 0.0, 10.0, 10.0),
            overlap(0, 1, 10.0, 0.0, 10.0),
        ];
        for manual_order in [false, true] {
            let result = plan(&videos, &overlaps, &[0, 1], manual_order);
            assert_eq!(result.err().as_deref(), Some(OVERLAP_CONFLICT));
        }
    }

    #[test]
    fn preserves_distinct_footage_when_recordings_diverge_and_honors_confirmed_order() {
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = mock_video(work.path(), 0, 24.0);
        let b = mock_video(work.path(), 1, 24.0);
        let videos = [a, b];
        let overlaps = [overlap(0, 1, 6.0, 0.0, 10.0)];
        let unconfirmed = plan(&videos, &overlaps, &[0, 1], false).unwrap();
        assert!(unconfirmed.ambiguous);
        assert!(
            analyze(&videos, &unconfirmed, &[])
                .unwrap_err()
                .contains("順序")
        );
        let confirmed = plan(&videos, &overlaps, &[1, 0], true).unwrap();
        assert!(!confirmed.ambiguous);
        assert_eq!(confirmed.duration, 38.0);
        assert_eq!(confirmed.ordered_ids, [1, 0]);
        assert_eq!(confirmed.segments[2].sources[0].video_id, 1);
        assert_eq!(confirmed.segments[3].sources[0].video_id, 0);
    }

    fn media(root: &Path, id: usize, size: &str, duration: u8, gop: u8, tone: u16) -> Video {
        media_with_options(root, id, size, duration, gop, tone, &[])
    }

    fn media_with_options(
        root: &Path,
        id: usize,
        size: &str,
        duration: u8,
        gop: u8,
        tone: u16,
        options: &[&str],
    ) -> Video {
        let path = root.join(format!("{id}.mp4"));
        command_output(
            ffmpeg()
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
                .arg(format!("testsrc2=s={size}:r=10:d={duration}"))
                .args(["-f", "lavfi", "-i"])
                .arg(format!(
                    "sine=frequency={tone}:sample_rate=48000:duration={duration}"
                ))
                .args(["-c:v", "libx264", "-g"])
                .arg(gop.to_string())
                .args(["-sc_threshold", "0", "-c:a", "aac"])
                .args(options)
                .arg(&path),
        )
        .unwrap();
        probe(&path, id).unwrap()
    }

    fn tone_crossings(output: &Path, offset: f64) -> usize {
        let samples = command_output(
            ffmpeg()
                .args(["-v", "error", "-nostdin", "-ss"])
                .arg(timestamp(offset))
                .arg("-i")
                .arg(output)
                .args(["-t", "0.25", "-map", "0:a:0", "-f", "s16le", "pipe:1"]),
        )
        .unwrap()
        .stdout;
        samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes(*bytes))
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|wave| wave[0] <= 0 && wave[1] > 0)
            .count()
    }

    fn frame_hashes(path: &Path) -> Vec<String> {
        let output = command_output(
            ffmpeg()
                .args(["-v", "error", "-nostdin", "-i"])
                .arg(path)
                .args([
                    "-map",
                    "0:v:0",
                    passthrough_fps_option(Command::output).unwrap(),
                    "passthrough",
                    "-f",
                    "framemd5",
                    "pipe:1",
                ]),
        )
        .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.rsplit_once(','))
            .map(|(_, hash)| hash.trim().to_owned())
            .collect()
    }

    fn assert_export_length(exported: &ExportResult, expected: f64) {
        let output = probe(&exported.path, 0).unwrap();
        assert_eq!(exported.duration, output.duration);
        // AAC padding can extend the container duration independently of the video.
        let video_duration = packet_timeline(&output, &Command::output).unwrap().end;
        assert!((video_duration - expected).abs() < 0.05, "{video_duration}");
    }

    fn forbid_gpu(command: &mut Command) -> io::Result<Output> {
        assert!(
            !command
                .get_args()
                .any(|arg| arg == "-encoders" || arg.to_string_lossy().starts_with("h264_"))
        );
        command.output()
    }

    #[test]
    fn exports_lossless_with_separate_audio_selection_and_never_overwrites() {
        if check_tools().is_err() {
            return;
        }
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = media(work.path(), 0, "128x96", 6, 10, 440);
        let b = media(work.path(), 1, "128x96", 4, 10, 880);
        let videos = [a, b];
        let mut plan = plan(&videos, &[overlap(0, 1, 3.0, 0.0, 3.0)], &[0, 1], false).unwrap();
        assert!(plan.segments[1].requires_audio_choice);
        assert!(analyze(&videos, &plan, &[]).unwrap_err().contains("音声"));
        plan.segments[1].recommended_video_id = 0;
        let choices = [Choice {
            segment_id: 1,
            video_id: Some(0),
            audio_id: Some(1),
        }];
        assert_eq!(
            analyze(&videos, &plan, &choices).unwrap().mode,
            ExportMode::Lossless
        );
        let destination = work.path().join("動画 #1");
        fs::create_dir(&destination).unwrap();
        let output = destination.canonicalize().unwrap().join("combined.mkv");
        let staged = stage_export(&videos, &plan, &choices, &output, true, &forbid_gpu).unwrap();
        let (exported, _) = staged.publish().unwrap();
        assert!(exported.encoder.is_none());
        assert_export_length(&exported, 7.0);
        assert_eq!(exported.mode, ExportMode::Lossless);
        assert!((105..=115).contains(&tone_crossings(&output, 1.0)));
        assert!((215..=225).contains(&tone_crossings(&output, 4.0)));
        let mut expected_frames = frame_hashes(&videos[0].path);
        expected_frames.extend(frame_hashes(&videos[1].path).into_iter().skip(30));
        assert_eq!(frame_hashes(&output), expected_frames);
        let before = fs::read(&output).unwrap();
        assert!(export(&videos, &plan, &choices, &output).is_err());
        assert_eq!(fs::read(&output).unwrap(), before);
        assert!(
            videos
                .iter()
                .all(|video| video.identity.verify(&video.path).is_ok())
        );
    }

    #[test]
    fn interrupted_export_removes_staged_output_and_preserves_sources() {
        if check_tools().is_err() {
            return;
        }
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = media(work.path(), 0, "128x96", 6, 10, 440);
        let b = media(work.path(), 1, "128x96", 4, 10, 880);
        let videos = [a, b];
        let plan = plan(&videos, &[overlap(0, 1, 3.0, 0.0, 3.0)], &[0, 1], false).unwrap();
        let choices = [Choice {
            segment_id: 1,
            video_id: Some(0),
            audio_id: Some(0),
        }];
        let output = work.path().join("interrupted.mkv");
        let saw_staged_output = std::cell::Cell::new(false);
        let stopped = || {
            let staged_output_exists = work
                .path()
                .read_dir()
                .unwrap()
                .any(|entry| entry.unwrap().path().join("output.mkv").is_file());
            saw_staged_output.set(staged_output_exists);
            staged_output_exists
        };
        assert!(
            stage_export(&videos, &plan, &choices, &output, false, &|cmd| {
                interruptible_output(cmd, &stopped)
            })
            .is_err()
        );
        assert!(saw_staged_output.get());
        assert!(!output.exists());
        assert_eq!(work.path().read_dir().unwrap().count(), 2);
        assert!(
            videos
                .iter()
                .all(|video| video.identity.verify(&video.path).is_ok())
        );

        let staged =
            stage_export(&videos, &plan, &choices, &output, false, &Command::output).unwrap();
        assert!(!output.exists());
        fs::write(&output, b"existing output").unwrap();
        assert!(staged.publish().is_err());
        assert_eq!(fs::read(&output).unwrap(), b"existing output");
        assert_eq!(work.path().read_dir().unwrap().count(), 3);
    }

    #[test]
    fn preserves_delayed_audio_and_skips_ranges_without_audio_packets() {
        if check_tools().is_err() {
            return;
        }
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let path = work.path().join("delayed.mp4");
        command_output(
            ffmpeg()
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=128x96:r=10:d=4",
                    "-itsoffset",
                    "2",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=2",
                    "-c:v",
                    "libx264",
                    "-g",
                    "10",
                    "-sc_threshold",
                    "0",
                    "-c:a",
                    "aac",
                ])
                .arg(&path),
        )
        .unwrap();
        let a = probe(&path, 0).unwrap();
        let b = media(work.path(), 1, "128x96", 4, 10, 880);
        let videos = [a, b];
        let timeline = plan(&videos, &[overlap(0, 1, 1.0, 0.0, 3.0)], &[0, 1], false).unwrap();

        let mix = |audio_id| {
            [Choice {
                segment_id: 1,
                video_id: Some(0),
                audio_id: Some(audio_id),
            }]
        };
        let delayed = work.path().join("preserved-delay.mkv");
        export(&videos, &timeline, &mix(0), &delayed).unwrap();
        assert!(
            (audio_start(&delayed, &Command::output).unwrap()
                - audio_start(&path, &Command::output).unwrap())
            .abs()
                < 0.03
        );

        let joined = work.path().join("silent-first-part.mkv");
        export(&videos, &timeline, &mix(1), &joined).unwrap();
        let joined_start = audio_start(&joined, &Command::output).unwrap();
        assert!((joined_start - 1.0).abs() < 0.05, "{joined_start}");
        assert!((215..=225).contains(&tone_crossings(&joined, 1.5)));
        let preview = work.path().join("preview.mp4");
        crate::media::preview(&probe(&joined, 0).unwrap(), 1.5, 0.75, &preview).unwrap();
        let excerpt = probe(&preview, 0).unwrap();
        assert!((excerpt.duration - 0.75).abs() < 0.1);
        assert!(excerpt.has_audio);
    }

    #[test]
    fn exports_three_sources_and_keeps_each_selected_frame_once() {
        if check_tools().is_err() {
            return;
        }
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = media(work.path(), 0, "128x96", 6, 10, 440);
        let b = media(work.path(), 1, "128x96", 4, 10, 880);
        let c = media(work.path(), 2, "128x96", 4, 10, 220);
        let videos = [a, b, c];
        let edges = [overlap(0, 1, 3.0, 0.0, 3.0), overlap(1, 2, 3.0, 0.0, 1.0)];
        let plan = plan(&videos, &edges, &[2, 1, 0], false).unwrap();
        let choices = [
            Choice {
                segment_id: 1,
                video_id: Some(0),
                audio_id: Some(0),
            },
            Choice {
                segment_id: 2,
                video_id: Some(1),
                audio_id: Some(1),
            },
        ];
        let output = work.path().join("three-sources.mkv");
        let exported = export(&videos, &plan, &choices, &output).unwrap();
        assert_eq!(exported.mode, ExportMode::Lossless);
        assert_export_length(&exported, 10.0);
        let mut expected = frame_hashes(&videos[0].path);
        expected.extend(frame_hashes(&videos[1].path).into_iter().skip(30));
        expected.extend(frame_hashes(&videos[2].path).into_iter().skip(10));
        assert_eq!(frame_hashes(&output), expected);
    }

    #[test]
    fn reencodes_only_non_keyframe_joins_and_holds_incompatible_video() {
        if check_tools().is_err() {
            return;
        }
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let a = media(work.path(), 0, "128x96", 6, 20, 440);
        let b = media(work.path(), 1, "128x96", 4, 20, 880);
        let c = media(work.path(), 2, "160x128", 4, 20, 440);
        let videos = [a, b, c];
        let seam = plan(&videos, &[overlap(0, 1, 3.0, 0.0, 3.0)], &[0, 1], false).unwrap();
        let choices = [Choice {
            segment_id: 1,
            video_id: Some(0),
            audio_id: Some(1),
        }];
        assert_eq!(
            analyze(&videos, &seam, &choices).unwrap().mode,
            ExportMode::Seams
        );
        let output = work.path().join("seam.mkv");
        let staged = stage_export(&videos, &seam, &choices, &output, false, &forbid_gpu).unwrap();
        let (exported, _) = staged.publish().unwrap();
        assert_eq!(exported.encoder.as_deref(), Some("CPU（libx264）"));
        assert_export_length(&exported, 7.0);
        let frames = frame_hashes(&output);
        assert_eq!(frames.len(), 70);
        assert_eq!(frames[..60], frame_hashes(&videos[0].path));
        let second_video = [Choice {
            segment_id: 1,
            video_id: Some(1),
            audio_id: Some(1),
        }];
        let output = work.path().join("tail-seam.mkv");
        assert_eq!(
            export(&videos, &seam, &second_video, &output).unwrap().mode,
            ExportMode::Seams
        );
        let frames = frame_hashes(&output);
        assert_eq!(frames.len(), 70);
        assert_eq!(frames[..20], frame_hashes(&videos[0].path)[..20]);
        assert_eq!(frames[30..], frame_hashes(&videos[1].path));
        let hold = plan(&videos, &[overlap(0, 2, 3.0, 0.0, 3.0)], &[0, 2], false).unwrap();
        let choices = [Choice {
            segment_id: 1,
            video_id: Some(0),
            audio_id: Some(0),
        }];
        assert_eq!(
            analyze(&videos, &hold, &choices).unwrap().mode,
            ExportMode::Hold
        );
        let absent = work.path().join("held.mkv");
        assert!(export(&videos, &hold, &choices, &absent).is_err());
        assert!(stage_export(&videos, &hold, &choices, &absent, true, &forbid_gpu).is_err());
        assert!(!absent.exists());
    }

    #[test]
    fn exports_with_available_hardware_or_reports_cpu_fallback() {
        if check_tools().is_err() {
            return;
        }
        let available = gpu_available();
        eprintln!("GPU available: {available}");
        let work = working_directory(&std::env::temp_dir()).unwrap();
        let color = [
            "-x264-params",
            "colorprim=bt709:transfer=bt709:colormatrix=bt709",
        ];
        let videos = [
            media_with_options(work.path(), 0, "320x240", 6, 20, 440, &color),
            media_with_options(work.path(), 1, "320x240", 4, 20, 880, &color),
        ];
        let seam = plan(&videos, &[overlap(0, 1, 3.0, 0.0, 3.0)], &[0, 1], false).unwrap();
        let choices = [Choice {
            segment_id: 1,
            video_id: Some(1),
            audio_id: Some(0),
        }];
        let render = |enabled: bool| {
            let output = work
                .path()
                .join(if enabled { "gpu.mkv" } else { "cpu.mkv" });
            let start = std::time::Instant::now();
            let staged =
                stage_export(&videos, &seam, &choices, &output, enabled, &Command::output).unwrap();
            assert!(!output.exists());
            let (exported, _) = staged.publish().unwrap();
            let encoder = exported.encoder.as_deref().unwrap();
            eprintln!("{encoder}: {:?}", start.elapsed());
            if enabled {
                assert!(
                    encoder.starts_with("GPU（h264_")
                        || encoder.contains("CPU（libx264）に切り替え")
                );
            } else {
                assert_eq!(encoder, "CPU（libx264）");
            }
            assert_eq!(exported.mode, ExportMode::Seams);
            assert_export_length(&exported, 7.0);
            let frames = frame_hashes(&output);
            assert_eq!(frames.len(), 70);
            assert_eq!(frames[..20], frame_hashes(&videos[0].path)[..20]);
            assert_eq!(frames[30..], frame_hashes(&videos[1].path));
            assert!((105..=115).contains(&tone_crossings(&output, 4.0)));
            assert!((215..=225).contains(&tone_crossings(&output, 6.5)));
            output
        };
        let cpu = render(false);
        let gpu = render(true);
        // Stream metadata describes the leading copied GOP. Check each decoded
        // frame across the seam, plus the content and timing of the copied audio.
        let probe_entries = |path: &Path, stream: &str, entries: &str| {
            let result = command_output(
                ffprobe()
                    .args([
                        "-v",
                        "error",
                        "-select_streams",
                        stream,
                        "-show_data_hash",
                        "sha256",
                        "-show_entries",
                        entries,
                        "-of",
                        "default=noprint_wrappers=1",
                    ])
                    .arg(path),
            )
            .unwrap();
            assert!(!result.stdout.is_empty());
            String::from_utf8(result.stdout).unwrap()
        };
        let video = "frame=best_effort_timestamp_time,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries";
        let audio = "packet=pts_time,duration_time,data_hash";
        let frames = probe_entries(&cpu, "v:0", video);
        let packets = probe_entries(&cpu, "a:0", audio);
        for field in ["color_space", "color_transfer", "color_primaries"] {
            assert_eq!(frames.matches(&format!("{field}=bt709")).count(), 70);
        }
        assert!(packets.contains("data_hash=SHA256:"));
        assert_eq!(probe_entries(&gpu, "v:0", video), frames);
        assert_eq!(probe_entries(&gpu, "a:0", audio), packets);
    }
}
