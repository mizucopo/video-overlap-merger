//! Optional hardware encoding of H.264 seams. The export plan is immutable here.

use super::{PROFILE_FIELDS, RunCommand, check_status, parse_time, run_output};
use crate::media::{ffmpeg, ffprobe, input_options, interruptible_output};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

pub(super) enum Encoder {
    VideoToolbox,
    Nvenc,
    Vaapi(PathBuf),
}

impl Encoder {
    fn name(&self) -> &'static str {
        match self {
            Self::VideoToolbox => "h264_videotoolbox",
            Self::Nvenc => "h264_nvenc",
            Self::Vaapi(_) => "h264_vaapi",
        }
    }

    pub(super) fn device_options(&self, command: &mut Command) {
        if let Self::Vaapi(device) = self {
            command.arg("-vaapi_device").arg(device);
        }
    }

    pub(super) fn encode_options(&self, command: &mut Command) {
        // Use explicit high-quality modes, never the encoders' default bitrate.
        // Allow B frames to retain decode delay when joining copied GOPs.
        command.args(["-c:v", self.name()]);
        match self {
            Self::VideoToolbox => command.args([
                "-allow_sw",
                "0",
                "-q:v",
                "80",
                "-bf",
                "3",
                "-pix_fmt",
                "yuv420p",
            ]),
            Self::Nvenc => command.args([
                "-rc", "constqp", "-qp", "16", "-bf", "3", "-pix_fmt", "yuv420p",
            ]),
            Self::Vaapi(_) => command.args([
                "-vf",
                "format=nv12,hwupload",
                "-rc_mode",
                "CQP",
                "-qp",
                "16",
                "-bf",
                "2",
            ]),
        };
    }
}

fn candidates(run: &RunCommand<'_>) -> Result<Vec<Encoder>, String> {
    let output = run_output(ffmpeg().args(["-hide_banner", "-encoders"]), run)?;
    let names = String::from_utf8_lossy(&output.stdout);
    let mut encoders = Vec::new();
    if cfg!(target_os = "macos") {
        encoders.push(Encoder::VideoToolbox);
    } else if cfg!(any(target_os = "linux", windows)) {
        encoders.push(Encoder::Nvenc);
    }
    if cfg!(target_os = "linux")
        && let Ok(entries) = std::fs::read_dir("/dev/dri")
    {
        let mut devices: Vec<_> = entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
            .map(|e| e.path())
            .collect();
        devices.sort();
        encoders.extend(devices.into_iter().map(Encoder::Vaapi));
    }
    encoders.retain(|encoder| {
        output.status.success()
            && names
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(encoder.name()))
    });
    Ok(encoders)
}

pub(crate) fn gpu_available() -> bool {
    // Bound the whole startup check, including drivers that hang on init.
    let deadline = Instant::now() + Duration::from_secs(5);
    probe_encoders(&|command| interruptible_output(command, &|| Instant::now() >= deadline))
}

fn probe_encoders(run: &RunCommand<'_>) -> bool {
    // An encoder may be compiled into FFmpeg without a usable driver. Exercise
    // the export options without opening any user media or destination files.
    let Ok(encoders) = candidates(run) else {
        return false;
    };
    encoders.into_iter().any(|encoder| {
        let mut command = ffmpeg();
        encoder.device_options(&mut command);
        command.args([
            "-v",
            "error",
            "-nostdin",
            "-xerror",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=640x360:r=25:d=0.16",
            "-frames:v",
            "4",
        ]);
        encoder.encode_options(&mut command);
        run(command.args(["-f", "h264", "pipe:1"])).is_ok_and(|result| {
            result.status.success() && result.stderr.is_empty() && !result.stdout.is_empty()
        })
    })
}

#[cfg(test)]
pub(super) fn test_status(code: u8) -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(i32::from(code) << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(u32::from(code))
    }
}

#[test]
fn requires_encoded_output_from_a_usable_device() {
    let probe = |encoders: &str, status: u8, bytes: &[u8]| {
        probe_encoders(&|command| {
            let listing = command.get_args().any(|arg| arg == "-encoders");
            Ok(Output {
                status: test_status(if listing { 0 } else { status }),
                stdout: if listing { encoders.as_bytes() } else { bytes }.to_vec(),
                stderr: Vec::new(),
            })
        })
    };
    let hardware = " V..... h264_videotoolbox\n V..... h264_nvenc\n";
    assert!(!probe(" V..... libx264\n", 0, b"video"));
    assert!(!probe(hardware, 1, b"partial"));
    assert!(!probe(hardware, 0, b""));
    assert!(!probe_encoders(&|_| Err(
        std::io::ErrorKind::Interrupted.into()
    )));
    assert!(probe(hardware, 0, b"video"));
}

#[derive(Debug)]
pub(super) enum AttemptError {
    Fatal(String),
    Incompatible(String),
}

impl From<String> for AttemptError {
    fn from(error: String) -> Self {
        Self::Fatal(error)
    }
}

impl From<AttemptError> for String {
    fn from(error: AttemptError) -> String {
        match error {
            AttemptError::Fatal(message) | AttemptError::Incompatible(message) => message,
        }
    }
}

pub(super) fn render(
    enabled: bool,
    profile: &Value,
    run: &RunCommand<'_>,
    attempt: impl Fn(Option<&Encoder>) -> Result<f64, AttemptError>,
    discard: impl Fn() -> Result<(), String>,
) -> Result<(f64, String), String> {
    let cpu = "CPU（libx264）";
    if !enabled {
        return Ok((attempt(None)?, cpu.into()));
    }
    // prepare already requires progressive H.264 4:2:0 without rotation or
    // side data. Leave HDR and full-range conversions to the existing path.
    let mut reason = "この映像の色設定は GPU 支援の対象外です。".to_string();
    if matches!(
        profile["color_range"].as_str(),
        None | Some("tv" | "unknown")
    ) && !matches!(
        profile["color_transfer"].as_str(),
        Some("smpte2084" | "arib-std-b67")
    ) {
        reason =
            "この FFmpeg とデバイスで使える H.264 ハードウェアエンコーダーがありません。".into();
        // The list only identifies candidates. Encode the actual selected seam
        // to exercise the device, dimensions, quality controls and timestamps.
        for encoder in candidates(run)? {
            match attempt(Some(&encoder)) {
                Ok(duration) => return Ok((duration, format!("GPU（{}）", encoder.name()))),
                Err(AttemptError::Fatal(error)) => return Err(error),
                Err(AttemptError::Incompatible(message)) => {
                    reason = format!("{} で{message}", encoder.name());
                    discard()?;
                }
            }
        }
    }
    Ok((attempt(None)?, format!("{cpu}に切り替えました。{reason}")))
}

#[derive(Clone, Copy)]
pub(super) enum Step {
    Encode,
    Mux,
    Verify,
}

enum Diagnostic {
    Storage,
    Incompatible,
    Other,
}

fn encoder_failure(line: &str) -> bool {
    [
        "device creation failed",
        "failed to initialise vaapi connection",
        "for option 'vaapi_device'",
        "cannot load libcuda",
        "cannot load nvcuda.dll",
        "cannot load nvencodeapi64.dll",
        "error while opening encoder",
        "error submitting video frame to the encoder",
        "error encoding a frame:",
        "error flushing encoder:",
        "video encoding failed",
        "cannot create compression session",
        "no va display",
        "unknown encoder",
        "unrecognized option",
        "error selecting an encoder",
    ]
    .iter()
    .any(|s| line.contains(s))
}

// Only retry positive encoder/bitstream diagnostics. FFmpeg may append a
// generic errno to a device error, or print a filename containing encoder text.
fn diagnostic(step: Step, stderr: &str) -> Diagnostic {
    let message = stderr.to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|s| message.contains(s));
    let opening_file = |line: &str| {
        line.contains("error opening output")
            || line.contains("error opening file")
            // FFmpeg 4.4 can print just "<absolute path>: <errno>".
            || (matches!(step, Step::Encode) && Path::new(line).has_root())
    };
    let open_failed = message.lines().any(opening_file);
    let io_error = has(&[
        "input/output error",
        "permission denied",
        "operation not permitted",
        "no such file or directory",
        "stale file handle",
    ]);
    let mux_error = has(&[
        "error muxing a packet",
        "error submitting a packet to the muxer",
        "av_interleaved_write_frame",
    ]);
    if has(&[
        "no space left",
        "disk quota",
        "read-only file system",
        "file too large",
        "error writing",
        "error closing",
        "could not write header",
        "file exists",
        "not overwriting",
    ]) || (io_error && (open_failed || mux_error))
    {
        return Diagnostic::Storage;
    }
    if matches!(step, Step::Encode) && has(&["error opening input"]) {
        return Diagnostic::Other;
    }
    // FFmpeg can also report an output-open failure after an unknown encoder.
    // Trust only an independent encoder diagnostic, even for EIO or EACCES.
    if matches!(step, Step::Encode)
        && message
            .lines()
            .filter(|line| !opening_file(line))
            .any(encoder_failure)
    {
        return Diagnostic::Incompatible;
    }
    if open_failed {
        return Diagnostic::Storage;
    }
    if io_error
        || has(&[
            // The final mux maps video to stream 0:0 and copied audio to 0:1.
            "output stream 0:1",
            "[aost#",
            "[aist#",
            "decoding stream #0:1",
        ])
    {
        return Diagnostic::Other;
    }
    let incompatible = match step {
        Step::Encode => has(&[
            "[h264_videotoolbox @",
            "[h264_nvenc @",
            "[h264_vaapi @",
            "error setting option",
            "error initializing output stream",
            "error encoding",
            "failed to initialise vaapi",
            "hwupload @",
            "no capable devices",
        ]),
        Step::Mux | Step::Verify => has(&[
            "non-monotonous dts", // FFmpeg 4.4 on Ubuntu 22.04
            "non-monotonic dts",
            "non monotonically increasing",
            "invalid dts",
            "invalid data found when processing input",
            "moov atom not found",
            "error while decoding stream #0:0",
            "error submitting packet to decoder",
            "h264 @",
            "h264_mp4toannexb @",
        ]),
    };
    if incompatible {
        Diagnostic::Incompatible
    } else {
        Diagnostic::Other
    }
}

#[test]
fn distinguishes_hardware_and_bitstream_failures_from_io_failures() {
    let incompatible =
        |step, stderr: &str| matches!(diagnostic(step, stderr), Diagnostic::Incompatible);
    assert!(!incompatible(
        Step::Encode,
        "/tmp/unknown encoder/video-1.mp4: Permission denied"
    ));
    assert!(!incompatible(
        Step::Encode,
        "Error opening output file /tmp/unknown encoder/video-1.mp4: Permission denied"
    ));
    assert!(!incompatible(
        Step::Encode,
        "[out#0/mp4 @ 0x1] Error opening output /tmp/unknown encoder/video-1.mp4: Not a directory\n\
         Error opening output file /tmp/unknown encoder/video-1.mp4.\n\
         Error opening output files: Not a directory"
    ));
    assert!(incompatible(
        Step::Encode,
        "[h264_videotoolbox @ 0x1] Cannot create compression session\nError while filtering: Input/output error"
    ));
    assert!(incompatible(
        Step::Encode,
        "[h264_vaapi @ 0x1] Failed to sync to picture completion: 1\n\
         [vost#0:0/h264_vaapi @ 0x2] Error encoding a frame: Input/output error"
    ));
    assert!(!incompatible(
        Step::Encode,
        "Error muxing a packet: Input/output error\nError flushing encoder: Input/output error"
    ));
    assert!(incompatible(
        Step::Encode,
        "[h264_nvenc @ 0x1] Cannot load nvcuda.dll: No such file or directory"
    ));
    assert!(incompatible(
        Step::Encode,
        "[h264_nvenc @ 0x1] Cannot load nvEncodeAPI64.dll: No such file or directory"
    ));
    assert!(incompatible(
        Step::Encode,
        "[h264_nvenc @ 0x1] Cannot load libcuda.so.1"
    ));
    assert!(incompatible(
        Step::Encode,
        "Device creation failed: Permission denied"
    ));
    assert!(incompatible(
        Step::Encode,
        "Device creation failed: -5.\nFailed to set value '/dev/dri/renderD128' for option 'vaapi_device': Input/output error"
    ));
    assert!(!incompatible(
        Step::Encode,
        "[h264_vaapi @ 0x1] Error writing trailer: Input/output error"
    ));
    assert!(incompatible(
        Step::Encode,
        "Unknown encoder 'h264_vaapi'\nError opening output file video-1.mp4.\nError opening output files: Encoder not found"
    ));
    assert!(incompatible(
        Step::Mux,
        "Non-monotonic DTS; previous: 2900, current: 2800"
    ));
    assert!(incompatible(
        Step::Mux,
        "Non-monotonous DTS in output stream 0:0; previous: 2900, current: 2800; aborting."
    ));
    assert!(!incompatible(
        Step::Mux,
        "Non-monotonous DTS in output stream 0:1; previous: 2900, current: 2800; aborting."
    ));
    assert!(!incompatible(
        Step::Mux,
        "[aost#0:1/copy @ 0x1] Non-monotonic DTS; previous: 2900, current: 2800"
    ));
    assert!(incompatible(
        Step::Verify,
        "[h264 @ 0x1] non-existing PPS 0 referenced"
    ));
    assert!(!incompatible(
        Step::Encode,
        "[h264_nvenc @ 0x1] Error writing trailer: No space left on device"
    ));
    assert!(!incompatible(
        Step::Mux,
        "Error opening output file: Permission denied"
    ));
    assert!(!incompatible(
        Step::Encode,
        "Invalid data found when processing input"
    ));
}

pub(super) fn checked(
    command: &mut Command,
    run: &RunCommand<'_>,
    step: Option<Step>,
) -> Result<Output, AttemptError> {
    let output = run_output(command, run)?;
    if let Some(step) = step
        && !output.stderr.is_empty()
    {
        // At -v error an explicit write error invalidates even a zero exit.
        // Stop here before probing a truncated file could trigger a retry.
        match diagnostic(step, &String::from_utf8_lossy(&output.stderr)) {
            Diagnostic::Storage => return Err(super::command_error(command, &output).into()),
            Diagnostic::Other => return Ok(check_status(command, output)?),
            Diagnostic::Incompatible => {}
        }
        let reason = match step {
            Step::Encode => "エンコーダーを初期化できないか、映像の処理に失敗しました。",
            Step::Mux => "コピー区間とつなぎ目を結合できませんでした。",
            Step::Verify => "映像を正常に読み取れませんでした。",
        };
        return Err(AttemptError::Incompatible(reason.into()));
    }
    Ok(check_status(command, output)?)
}

pub(super) fn verify_seam(
    path: &Path,
    source: &Value,
    expected_pts: &[f64],
    run: &RunCommand<'_>,
) -> Result<(), AttemptError> {
    let result = checked(
        input_options(ffprobe().args(["-v", "error"]))
            .args([
                "-select_streams",
                "v:0",
                "-show_streams",
                "-show_frames",
                "-show_entries",
                &format!("{PROFILE_FIELDS}:frame=key_frame,pts_time,pkt_pts_time,interlaced_frame"),
                "-of",
                "json",
            ])
            .arg(path),
        run,
        Some(Step::Verify),
    )?;
    let data: Value = serde_json::from_slice(&result.stdout)
        .map_err(|_| AttemptError::Incompatible("つなぎ目の映像を検証できません。".into()))?;
    validate_seam(&data, source, expected_pts)
}

fn validate_seam(data: &Value, source: &Value, expected_pts: &[f64]) -> Result<(), AttemptError> {
    let stream = &data["streams"][0];
    // ffprobe 4.4 can omit field_order even on progressive H.264. Check
    // every decoded frame, including when stream metadata is unavailable.
    let frames = data["frames"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    // SPS/PPS and level can legitimately differ between independently encoded
    // GOPs. The decoded picture and its display metadata must agree.
    if [
        "codec_name",
        "width",
        "height",
        "pix_fmt",
        "sample_aspect_ratio",
        "color_range",
        "color_space",
        "color_transfer",
        "color_primaries",
    ]
    .iter()
    .any(|field| stream[field] != source[field])
        || !matches!(
            stream["field_order"].as_str(),
            None | Some("progressive" | "unknown")
        )
        || frames.iter().any(|frame| frame["interlaced_frame"] != 0)
        || stream.get("side_data_list").is_some()
    {
        return Err(AttemptError::Incompatible(
            "つなぎ目の映像形式や色設定が元動画と一致しません。".into(),
        ));
    }
    // Decoded frames are in presentation order. Older ffprobe calls the
    // timestamp pkt_pts_time, newer versions use pts_time.
    if frames.first().is_none_or(|f| f["key_frame"] != 1)
        || frames.len() != expected_pts.len()
        || frames.iter().zip(expected_pts).any(|(frame, expected)| {
            let pts = frame.get("pts_time").unwrap_or(&frame["pkt_pts_time"]);
            parse_time(pts.as_str()).is_none_or(|t| (t - expected).abs() > 0.001)
        })
    {
        return Err(AttemptError::Incompatible(
            "つなぎ目のフレーム数または時刻が一致しません。".into(),
        ));
    }
    Ok(())
}

#[test]
fn checks_decoded_frames_when_ffprobe_omits_field_order() {
    let source = serde_json::json!({"codec_name":"h264", "pix_fmt":"yuv420p"});
    let mut data = serde_json::json!({
        "streams": [source],
        "frames": [
            {"key_frame":1, "pkt_pts_time":"0.000000", "interlaced_frame":0},
            {"key_frame":0, "pkt_pts_time":"0.100000", "interlaced_frame":0}
        ]
    });
    let verify = |data: &Value| validate_seam(data, &source, &[0.0, 0.1]);
    verify(&data).unwrap();
    data["frames"][1]["interlaced_frame"] = 1.into();
    assert!(verify(&data).is_err());
    data["frames"][1]["interlaced_frame"] = 0.into();
    data["frames"][1]["pkt_pts_time"] = "0.150000".into();
    assert!(verify(&data).is_err());
}
