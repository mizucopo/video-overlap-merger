use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::{FileIdentity, QUARANTINE_DIRECTORY, network_mount};
use crate::media::{Video, ffmpeg, input_options, wait_interruptible};

const SAMPLE_RATE: usize = 24;
const SAMPLE_SECONDS: f64 = 1.0 / SAMPLE_RATE as f64;
const WIDTH: usize = 36;
const HEIGHT: usize = 26;
const FRAME_BYTES: usize = 3 * WIDTH * HEIGHT;
const ANCHOR_BANDS: usize = 8;
const MAX_BUCKET_SIZE: usize = 512;
const MAX_ALIGNMENTS: usize = 40;
const FINGERPRINT_BYTES: usize = 86;

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScanResult {
    pub(crate) videos: Vec<Video>,
    pub(crate) matches: Vec<Overlap>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum MatchKind {
    Exact,
    Contained,
    Partial,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Overlap {
    pub(crate) a: usize,
    pub(crate) b: usize,
    pub(crate) a_start: f64,
    pub(crate) b_start: f64,
    pub(crate) duration: f64,
    pub(crate) kind: MatchKind,
}

#[derive(Debug)]
pub(crate) struct WalkError {
    pub(crate) path: PathBuf,
    pub(crate) cause: io::Error,
}

impl WalkError {
    fn at(path: &Path) -> impl FnOnce(io::Error) -> Self + '_ {
        |cause| Self {
            path: path.to_path_buf(),
            cause,
        }
    }
}

pub(crate) fn inventory(
    folders: &[PathBuf],
    warnings: &mut Vec<String>,
    nested_mounts: &mut BTreeMap<PathBuf, String>,
    stopped: &impl Fn() -> bool,
) -> Result<BTreeMap<PathBuf, FileIdentity>, WalkError> {
    let mut pending = Vec::new();
    for folder in folders {
        let metadata = fs::symlink_metadata(folder).map_err(WalkError::at(folder))?;
        if !metadata.is_dir() || is_quarantine(folder) {
            return Err(WalkError {
                path: folder.clone(),
                cause: io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "通常のフォルダを選択してください。",
                ),
            });
        }
        pending.push((folder.canonicalize().map_err(WalkError::at(folder))?, None));
    }
    let mut visited = BTreeSet::new();
    let mut files = BTreeMap::new();
    while let Some((directory, parent_device)) = pending.pop() {
        check_stopped(stopped).map_err(WalkError::at(&directory))?;
        if !visited.insert(directory.clone()) {
            continue;
        }
        let metadata = fs::symlink_metadata(&directory).map_err(WalkError::at(&directory))?;
        if !metadata.is_dir() {
            return Err(WalkError {
                path: directory,
                cause: io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "走査中にフォルダの状態が変わりました。",
                ),
            });
        }
        #[cfg(unix)]
        let device = Some(metadata.dev());
        #[cfg(windows)]
        let device = None::<u64>;
        if parent_device.is_some()
            && parent_device != device
            && let Some(signature) = network_mount(&directory).map_err(WalkError::at(&directory))?
        {
            nested_mounts.insert(directory.clone(), signature);
        }
        let children = fs::read_dir(&directory).map_err(WalkError::at(&directory))?;
        for child in children {
            check_stopped(stopped).map_err(WalkError::at(&directory))?;
            let child = child.map_err(WalkError::at(&directory))?;
            let path = child.path();
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
                };
                // Read directory-entry attributes before opening a cloud placeholder.
                // A later identity check still rejects a replacement with a reparse point.
                let attributes = child
                    .metadata()
                    .map_err(WalkError::at(&path))?
                    .file_attributes();
                if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 || is_video(&path) {
                        warnings.push(format!(
                            "{}: 再解析ポイントのため検索対象から除外しました。",
                            path.display()
                        ));
                    }
                    continue;
                }
            }
            let kind = child.file_type().map_err(WalkError::at(&path))?;
            if kind.is_dir() && !is_quarantine(&path) {
                pending.push((path, device));
            } else if kind.is_file() && is_video(&path) {
                if path.to_str().is_none() {
                    warnings.push(format!(
                        "{}: UTF-8 で表現できないパスです。",
                        path.display()
                    ));
                    continue;
                }
                let identity = FileIdentity::read(&path).map_err(WalkError::at(&path))?;
                files.insert(path, identity);
            }
        }
    }
    Ok(files)
}

fn check_stopped(stopped: &impl Fn() -> bool) -> io::Result<()> {
    if stopped() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "検索を停止しています。",
        ));
    }
    Ok(())
}

fn is_quarantine(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == QUARANTINE_DIRECTORY)
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "mp4"
                    | "mov"
                    | "m4v"
                    | "mkv"
                    | "webm"
                    | "avi"
                    | "mts"
                    | "m2ts"
                    | "ts"
                    | "mpg"
                    | "mpeg"
                    | "wmv"
                    | "flv"
                    | "3gp"
                    | "vob"
                    | "ogv"
                    | "mxf"
                    | "insv"
                    | "f4v"
                    | "asf"
                    | "rm"
                    | "rmvb"
                    | "dv"
            )
        })
}

pub(crate) fn digest(path: &Path, stopped: &impl Fn() -> bool) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 128 * 1024];
    loop {
        check_stopped(stopped)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(digest.finalize().to_vec());
        }
        digest.update(&buffer[..count]);
    }
}

pub(crate) fn fingerprints(video: &Video, stopped: &impl Fn() -> bool) -> Result<Vec<u8>, String> {
    // Offset timestamps slightly so container rounding does not select different frames at ties.
    let sampling = format!(
        "settb=AVTB,setpts=PTS+2000,fps=fps={SAMPLE_RATE}:start_time=0:round=near,scale={WIDTH}:{HEIGHT}:flags=area,format=rgb24"
    );
    let mut command = ffmpeg();
    command
        .env("LC_ALL", "C")
        .args(["-nostdin", "-hide_banner", "-v", "error", "-xerror"]);
    let mut child = input_options(&mut command)
        .arg("-i")
        .arg(&video.path)
        .arg("-map")
        .arg(format!("0:{}", video.video_index))
        .args([
            "-an", "-sn", "-dn", "-vf", &sampling, "-c:v", "rawvideo", "-threads", "1", "-f",
            "rawvideo", "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("FFmpeg を起動できません: {error}"))?;

    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut stderr = BufReader::new(child.stderr.take().expect("stderr is piped"));
    let (status, result, diagnostics) = thread::scope(|scope| {
        let output = scope.spawn(move || collect_fingerprints(&mut stdout));
        let diagnostics = scope.spawn(move || {
            let mut prefix = Vec::new();
            let _ = stderr.by_ref().take(4096).read_to_end(&mut prefix);
            let _ = io::copy(&mut stderr, &mut io::sink());
            String::from_utf8_lossy(&prefix).trim().to_owned()
        });
        let status = wait_interruptible(&mut child, stopped);
        (
            status,
            output.join().expect("fingerprint reader"),
            diagnostics.join().expect("diagnostic reader"),
        )
    });
    if !status.map_err(|error| error.to_string())?.success() {
        return Err(format!("映像を読み取れません: {diagnostics}"));
    }
    result.map_err(|error| error.to_string())
}

fn collect_fingerprints(mut reader: impl Read) -> io::Result<Vec<u8>> {
    let mut frame = [0; FRAME_BYTES];
    let mut bytes = Vec::new();
    loop {
        // Starting the next frame distinguishes a clean end from a short frame.
        if reader.read(&mut frame[..1])? == 0 {
            return Ok(bytes);
        }
        reader.read_exact(&mut frame[1..])?;
        let frame = Fingerprint::new(&frame);
        bytes.extend(frame.structure.to_le_bytes());
        bytes.extend(frame.detail.to_le_bytes());
        bytes.extend(frame.luma.to_le_bytes());
        bytes.extend(frame.red_blue.to_le_bytes());
        bytes.extend(frame.green.to_le_bytes());
        bytes.extend(frame.cells);
    }
}

#[derive(Clone, Copy)]
struct Fingerprint {
    structure: u64,
    detail: u64,
    luma: i16,
    red_blue: i16,
    green: i16,
    cells: [u8; 64],
}

impl Fingerprint {
    fn new(frame: &[u8; FRAME_BYTES]) -> Self {
        // Sample the interior where watermarks and subtitles have less influence.
        let mut cells = [0; 64];
        let mut red_blue = 0;
        let mut green = 0;
        for (cell, luma) in cells.iter_mut().enumerate() {
            let x = 6 + cell % 8 * 3;
            let y = 3 + cell / 8 * 2;
            for row in y..y + 2 {
                for column in x..x + 3 {
                    let base = (row * WIDTH + column) * 3;
                    let r = i32::from(frame[base]);
                    let g = i32::from(frame[base + 1]);
                    let b = i32::from(frame[base + 2]);
                    *luma += (3 * r + 6 * g + b) / 10;
                    red_blue += r - b;
                    green += g - (r + b) / 2;
                }
            }
            *luma /= 6;
        }

        let average = cells.iter().sum::<i32>() / 64;
        let mut structure = 0;
        let mut detail = 0;
        for (i, &value) in cells.iter().enumerate() {
            if value > average + 4 {
                structure |= 1 << i;
            }
            let adjacent = if i % 8 < 7 {
                i + 1
            } else if i < 56 {
                i + 8
            } else {
                i - 8
            };
            if value > cells[adjacent] + 7 {
                detail |= 1 << i;
            }
        }

        Self {
            structure,
            detail,
            luma: average as i16,
            red_blue: (red_blue / 384) as i16,
            green: (green / 384) as i16,
            cells: cells.map(|value| value as u8),
        }
    }

    fn bands(self) -> impl Iterator<Item = u32> {
        (0..ANCHOR_BANDS).map(move |i| {
            let shift = 8 * i;
            let structure = ((self.structure >> shift) & 0xff) as u32;
            let detail = ((self.detail >> shift) & 0xff) as u32;
            ((i as u32) << 16) | (structure << 8) | detail
        })
    }

    fn distance(&self, other: &Self) -> Option<u32> {
        let structure = (self.structure ^ other.structure).count_ones();
        let detail = (self.detail ^ other.detail).count_ones();
        let luma = u32::from(self.luma.abs_diff(other.luma));
        let chroma =
            u32::from(self.red_blue.abs_diff(other.red_blue) + self.green.abs_diff(other.green));
        if structure > 13 || detail > 18 || luma > 26 || chroma > 32 {
            return None;
        }
        let pixel_error = self
            .cells
            .iter()
            .zip(&other.cells)
            .map(|(&a, &b)| {
                // Cap local discrepancies so a small logo or subtitle does not dominate.
                u32::from(a.abs_diff(b).min(32))
            })
            .sum::<u32>();
        (pixel_error <= 64 * 5)
            .then_some(2 * structure + detail + luma / 4 + chroma / 4 + pixel_error / 16)
    }

    fn informative(&self) -> bool {
        self.structure.count_ones() >= 6 && self.detail.count_ones() >= 3
    }
}

pub(crate) struct FrameIndex {
    frames: Vec<Fingerprint>,
    buckets: HashMap<u32, Vec<usize>>,
}

impl FrameIndex {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (chunks, remainder) = bytes.as_chunks::<FINGERPRINT_BYTES>();
        if !remainder.is_empty() {
            return Err("保存した解析データを読み取れません。".into());
        }
        Ok(Self::new(
            chunks
                .iter()
                .map(|chunk| Fingerprint {
                    structure: u64::from_le_bytes(chunk[0..8].try_into().expect("fixed width")),
                    detail: u64::from_le_bytes(chunk[8..16].try_into().expect("fixed width")),
                    luma: i16::from_le_bytes(chunk[16..18].try_into().expect("fixed width")),
                    red_blue: i16::from_le_bytes(chunk[18..20].try_into().expect("fixed width")),
                    green: i16::from_le_bytes(chunk[20..22].try_into().expect("fixed width")),
                    cells: chunk[22..].try_into().expect("fixed width"),
                })
                .collect(),
        ))
    }

    pub(crate) fn size(&self) -> usize {
        self.frames.capacity() * std::mem::size_of::<Fingerprint>()
            + self.buckets.capacity() * std::mem::size_of::<(u32, Vec<usize>)>()
            + self
                .buckets
                .values()
                .map(|bucket| bucket.capacity() * std::mem::size_of::<usize>())
                .sum::<usize>()
    }

    fn new(frames: Vec<Fingerprint>) -> Self {
        let mut buckets: HashMap<u32, Vec<usize>> = HashMap::new();
        for (i, &frame) in frames.iter().enumerate() {
            if frame.informative() {
                for key in frame.bands() {
                    let bucket = buckets.entry(key).or_default();
                    if bucket.len() <= MAX_BUCKET_SIZE {
                        bucket.push(i);
                    }
                }
            }
        }
        // Common patterns (such as a black bar) contribute little evidence and can multiply work.
        buckets.retain(|_, bucket| bucket.len() <= MAX_BUCKET_SIZE);
        Self { frames, buckets }
    }
}

fn alignment_offsets(
    a: &FrameIndex,
    b: &FrameIndex,
    minimum: f64,
    stopped: &impl Fn() -> bool,
) -> Option<Vec<isize>> {
    let mut votes = HashMap::new();
    let mut visited = vec![usize::MAX; b.frames.len()];
    let sample_count = a.frames.len().min(b.frames.len());
    let stride = ((minimum * SAMPLE_RATE as f64 / 2.0) as usize)
        .clamp(1, SAMPLE_RATE)
        .min((sample_count / 3).max(1));
    for (i, &anchor) in a.frames.iter().enumerate().step_by(stride) {
        if stopped() {
            return None;
        }
        if !anchor.informative() {
            continue;
        }
        for key in anchor.bands() {
            let Some(bucket) = b.buckets.get(&key) else {
                continue;
            };
            for &j in bucket {
                if visited[j] == i {
                    continue;
                }
                visited[j] = i;
                if let Some(distance) = anchor.distance(&b.frames[j]) {
                    let vote = votes.entry(j as isize - i as isize).or_insert((0, 0u64));
                    vote.0 += 1;
                    vote.1 += u64::from(distance);
                }
            }
        }
    }
    let mut ordered: Vec<_> = votes
        .into_iter()
        .filter(|(_, (count, _))| *count >= 2)
        .collect();
    ordered.sort_unstable_by(
        |(offset_a, (count_a, score_a)), (offset_b, (count_b, score_b))| {
            count_b
                .cmp(count_a)
                .then(score_a.cmp(score_b))
                .then(offset_a.cmp(offset_b))
        },
    );
    let mut offsets = vec![0, b.frames.len() as isize - a.frames.len() as isize];
    offsets.extend(
        ordered
            .into_iter()
            .take(MAX_ALIGNMENTS)
            .map(|(offset, _)| offset),
    );
    offsets.sort_unstable();
    offsets.dedup();
    Some(offsets)
}

#[derive(Default)]
struct Run {
    first: usize,
    last: usize,
    count: usize,
    informative: usize,
    distance: u64,
}

struct Candidate {
    overlap: Overlap,
    mean_distance: f64,
}

pub(crate) fn find_overlaps(
    a: &FrameIndex,
    b: &FrameIndex,
    a_video: (usize, f64),
    b_video: (usize, f64),
    minimum: f64,
    stopped: &impl Fn() -> bool,
) -> Option<Vec<Overlap>> {
    if a.frames.is_empty() || b.frames.is_empty() {
        return Some(Vec::new());
    }
    let mut candidates = Vec::new();
    for offset in alignment_offsets(a, b, minimum, stopped)? {
        let first = (-offset).max(0) as usize;
        let stop = a
            .frames
            .len()
            .min((b.frames.len() as isize - offset).max(0) as usize);
        let mut run = Run::default();
        for i in first..stop {
            if i % 1024 == 0 && stopped() {
                return None;
            }
            let j = (i as isize + offset) as usize;
            let x = &a.frames[i];
            let y = &b.frames[j];
            if let Some(distance) = sample_distance(&a.frames, &b.frames, i, j) {
                if run.count == 0 {
                    run.first = i;
                }
                run.last = i;
                run.count += 1;
                run.informative += usize::from(x.informative() && y.informative());
                run.distance += u64::from(distance);
            } else {
                add_run(&mut candidates, &run, offset, a_video, b_video, minimum);
                run = Run::default();
            }
        }
        add_run(&mut candidates, &run, offset, a_video, b_video, minimum);
    }

    candidates.sort_unstable_by(|a, b| {
        b.overlap
            .duration
            .total_cmp(&a.overlap.duration)
            .then(a.mean_distance.total_cmp(&b.mean_distance))
            .then(a.overlap.a_start.total_cmp(&b.overlap.a_start))
            .then(a.overlap.b_start.total_cmp(&b.overlap.b_start))
    });
    let mut overlaps: Vec<Overlap> = Vec::new();
    for candidate in candidates {
        if stopped() {
            return None;
        }
        let overlap = candidate.overlap;
        if !overlaps
            .iter()
            .any(|other| nearby_alignment(&overlap, other))
        {
            overlaps.push(overlap);
        }
    }
    Some(overlaps)
}

fn sample_distance(a: &[Fingerprint], b: &[Fingerprint], i: usize, j: usize) -> Option<u32> {
    let x = &a[i];
    let y = &b[j];
    if let Some(distance) = x.distance(y) {
        return Some(distance);
    }
    // Near a cut, one frame grid can change one sample before the other.
    // Require a match for both images in the same direction before bridging the cut.
    let shifted = |adjacent_a: Option<usize>, adjacent_b: Option<usize>| {
        let x_match = x.distance(b.get(adjacent_b?)?)?;
        let y_match = y.distance(a.get(adjacent_a?)?)?;
        Some(x_match.max(y_match) + 8)
    };
    shifted(i.checked_sub(1), Some(j + 1))
        .into_iter()
        .chain(shifted(Some(i + 1), j.checked_sub(1)))
        .min()
}

fn add_run(
    candidates: &mut Vec<Candidate>,
    run: &Run,
    offset: isize,
    a_video: (usize, f64),
    b_video: (usize, f64),
    minimum: f64,
) {
    if run.count < 2 || run.informative < 2 {
        return;
    }
    let a_start = run.first as f64 * SAMPLE_SECONDS;
    let b_start = (run.first as isize + offset) as f64 * SAMPLE_SECONDS;
    let available = (a_video.1 - a_start).min(b_video.1 - b_start);
    let matched = (run.last + 1 - run.first) as f64 * SAMPLE_SECONDS;
    let duration = if (available - matched).abs() < SAMPLE_SECONDS / 2.0 {
        available
    } else {
        matched.min(available)
    };
    if duration <= 0.0 {
        return;
    }
    let full_a = a_start == 0.0 && (duration - a_video.1).abs() < SAMPLE_SECONDS / 2.0;
    let full_b = b_start == 0.0 && (duration - b_video.1).abs() < SAMPLE_SECONDS / 2.0;
    let kind = match (full_a, full_b) {
        (true, true) => MatchKind::Exact,
        (true, false) | (false, true) => MatchKind::Contained,
        (false, false) if duration >= minimum => MatchKind::Partial,
        (false, false) => return,
    };
    candidates.push(Candidate {
        overlap: Overlap {
            a: a_video.0,
            b: b_video.0,
            a_start,
            b_start,
            duration,
            kind,
        },
        mean_distance: run.distance as f64 / run.count as f64,
    });
}

fn nearby_alignment(a: &Overlap, b: &Overlap) -> bool {
    let offset_distance = ((a.b_start - a.a_start) - (b.b_start - b.a_start)).abs();
    let both_overlap = a.a_start < b.a_start + b.duration
        && b.a_start < a.a_start + a.duration
        && a.b_start < b.b_start + b.duration
        && b.b_start < a.b_start + a.duration;
    offset_distance <= 2.0 * SAMPLE_SECONDS && both_overlap
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_frames(count: usize) -> Vec<Fingerprint> {
        let mut number = 0x1234_5678_9abc_def0u64;
        (0..count)
            .map(|_| {
                number ^= number << 13;
                number ^= number >> 7;
                number ^= number << 17;
                Fingerprint {
                    structure: number,
                    detail: number.rotate_left(5),
                    luma: 100,
                    red_blue: 10,
                    green: 20,
                    cells: [100; 64],
                }
            })
            .collect()
    }

    #[test]
    fn bridges_a_one_sample_cut_offset_only_if_both_images_are_present() {
        let frames = fixture_frames(4);
        let a = [frames[0], frames[1], frames[2], frames[2]];
        let b = [frames[0], frames[1], frames[1], frames[2]];
        assert!(sample_distance(&a, &b, 2, 2).is_some());
        let b_with_unique_frame = [frames[0], frames[1], frames[3], frames[2]];
        assert!(sample_distance(&a, &b_with_unique_frame, 2, 2).is_none());
    }

    #[test]
    fn partial_detection_respects_user_threshold_and_uses_both_source_times() {
        let frames = fixture_frames(10 * SAMPLE_RATE);
        let a = FrameIndex::new(frames[..7 * SAMPLE_RATE].to_vec());
        let mut transformed = frames[4 * SAMPLE_RATE..].to_vec();
        for frame in &mut transformed {
            frame.structure ^= 0b11;
            frame.detail ^= 0b101;
            frame.luma += 8;
        }
        let b = FrameIndex::new(transformed);
        let found = find_overlaps(&a, &b, (0, 7.0), (1, 6.0), 3.0, &|| false).unwrap();
        assert_eq!(found.len(), 1);
        assert!(matches!(found[0].kind, MatchKind::Partial));
        assert_eq!((found[0].a_start, found[0].b_start), (4.0, 0.0));
        assert_eq!(found[0].duration, 3.0);
        assert!(
            find_overlaps(&a, &b, (0, 7.0), (1, 6.0), 3.01, &|| false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn containment_and_full_matches_do_not_need_the_partial_threshold() {
        let frames = fixture_frames(10 * SAMPLE_RATE);
        let start = 4 * SAMPLE_RATE + SAMPLE_RATE / 4;
        let short = FrameIndex::new(frames[start..start + SAMPLE_RATE].to_vec());
        let long = FrameIndex::new(frames);
        let equal = find_overlaps(&short, &short, (0, 1.0), (1, 1.0), 60.0, &|| false).unwrap();
        assert_eq!(equal.len(), 1);
        assert!(matches!(equal[0].kind, MatchKind::Exact));
        let contained = find_overlaps(&short, &long, (0, 1.0), (1, 10.0), 60.0, &|| false).unwrap();
        assert_eq!(contained.len(), 1);
        assert!(matches!(contained[0].kind, MatchKind::Contained));
        assert_eq!((contained[0].a_start, contained[0].b_start), (0.0, 4.25));
        assert_eq!(contained[0].duration, 1.0);
    }

    #[test]
    fn scan_tree_deduplicates_roots_and_keeps_files_within_selected_folders() {
        let fixture = tempfile::tempdir().unwrap();
        let chosen = fixture.path().join("chosen");
        let nested = chosen.join("nested");
        let external = fixture.path().join("external");
        let archive = chosen.join(QUARANTINE_DIRECTORY);
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&external).unwrap();
        fs::create_dir(&archive).unwrap();
        let wanted = nested.join("movie.MOV");
        fs::write(&wanted, b"").unwrap();
        fs::write(nested.join("notes.txt"), b"").unwrap();
        fs::write(external.join("outside.mp4"), b"").unwrap();
        fs::write(archive.join("archived.mp4"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(external, nested.join("link")).unwrap();

        let mut warnings = Vec::new();
        assert_eq!(
            inventory(
                &[chosen, nested],
                &mut warnings,
                &mut BTreeMap::new(),
                &|| false
            )
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>(),
            vec![wanted.canonicalize().unwrap()],
        );
        assert!(warnings.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn scan_skips_reparse_points_and_keeps_other_videos() {
        let fixture = tempfile::tempdir().unwrap();
        let chosen = fixture.path().join("chosen");
        let other = fixture.path().join("external");
        fs::create_dir(&chosen).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(other.join("outside.mp4"), b"").unwrap();
        let wanted = chosen.join("local.mp4");
        fs::write(&wanted, b"").unwrap();

        // A directory junction needs neither developer mode nor symlink privileges.
        let created = std::process::Command::new("cmd.exe")
            .current_dir(fixture.path())
            .args(["/d", "/c", "mklink", "/J", r"chosen\link", "external"])
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");

        let mut warnings = Vec::new();
        let files = inventory(
            std::slice::from_ref(&chosen),
            &mut warnings,
            &mut BTreeMap::new(),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            files.into_keys().collect::<Vec<_>>(),
            [wanted.canonicalize().unwrap()]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("link"));
        assert!(FileIdentity::read(&chosen.join("link")).is_err());
    }

    #[test]
    fn scan_failure_identifies_the_later_unavailable_folder() {
        let fixture = tempfile::tempdir().unwrap();
        let local = fixture.path().canonicalize().unwrap();
        let unavailable = local.join("unavailable-share");
        let error = inventory(
            &[local, unavailable.clone()],
            &mut Vec::new(),
            &mut BTreeMap::new(),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.path, unavailable);
        assert_eq!(error.cause.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn digest_checks_all_bytes_even_when_size_is_the_same() {
        let fixture = tempfile::tempdir().unwrap();
        let a = fixture.path().join("a.mov");
        let b = fixture.path().join("b.mov");
        let size = 65_543;
        fs::write(&a, vec![0; size]).unwrap();
        fs::copy(&a, &b).unwrap();
        assert_eq!(
            digest(&a, &|| false).unwrap(),
            digest(&b, &|| false).unwrap()
        );
        let mut bytes = vec![0; size];
        bytes[size - 1] = 1;
        fs::write(&b, &bytes).unwrap();
        assert_ne!(
            digest(&a, &|| false).unwrap(),
            digest(&b, &|| false).unwrap()
        );
    }

    #[test]
    fn discovers_a_trimmed_resized_and_branded_recording() {
        if crate::media::check_tools().is_err() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source.mp4");
        let search = fixture.path().join("search");
        fs::create_dir(&search).unwrap();
        let a = search.join("a.mp4");
        let b = search.join("b.mkv");

        let generate = |args: &[&str], dest: &Path| {
            let output = ffmpeg().args(args).arg(dest).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        generate(
            &[
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=360x240:rate=24:duration=10",
                "-c:v",
                "libx264",
                "-g",
                "24",
            ],
            &source,
        );
        generate(
            &[
                "-v",
                "error",
                "-i",
                source.to_str().unwrap(),
                "-t",
                "7",
                "-c:v",
                "libx264",
            ],
            &a,
        );
        generate(
            &[
                "-v",
                "error",
                "-ss",
                "4.09",
                "-i",
                source.to_str().unwrap(),
                "-vf",
                "scale=540:360,drawbox=x=10:y=10:w=65:h=25:color=red:t=fill,drawbox=x=160:y=290:w=220:h=34:color=white@0.7:t=fill",
                "-c:v",
                "libx264",
                "-crf",
                "27",
            ],
            &b,
        );

        let found = crate::search::test_scan(fixture.path(), &search, 2.8);
        assert!(found.warnings.is_empty(), "{:?}", found.warnings);
        assert_eq!(found.matches.len(), 1);
        let overlap = &found.matches[0];
        assert_eq!(
            (overlap.a_start, overlap.b_start, overlap.duration),
            (4.125, 0.0, 2.875)
        );
    }
}
