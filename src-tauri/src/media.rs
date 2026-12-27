use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::archive::FileIdentity;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Video {
    pub(crate) id: usize,
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) duration: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: f64,
    pub(crate) bit_rate: u64,
    pub(crate) has_audio: bool,
    pub(crate) video_index: usize,
    pub(crate) audio_index: Option<usize>,
    pub(crate) identity: FileIdentity,
}

#[derive(Deserialize)]
struct Probe {
    format: Option<Format>,
    streams: Vec<Stream>,
}

#[derive(Deserialize)]
struct Format {
    duration: Option<String>,
    bit_rate: Option<String>,
}

#[derive(Deserialize)]
struct Stream {
    index: usize,
    codec_type: String,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    duration: Option<String>,
    disposition: Option<Disposition>,
}

#[derive(Deserialize)]
struct Disposition {
    attached_pic: u8,
    default: u8,
}

fn executable(name: &str) -> Command {
    #[cfg(target_os = "macos")]
    let binary = ["/opt/homebrew/bin", "/usr/local/bin"]
        .into_iter()
        .map(|directory| Path::new(directory).join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(name));
    #[cfg(windows)]
    let binary = {
        let filename = format!("{name}.exe");
        // Only resolve absolute PATH entries, never an executable from the working directory.
        std::env::var_os("PATH")
            .as_deref()
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(&filename))
            .find(|path| path.is_file())
            .unwrap_or_default()
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let binary = name;
    let mut command = Command::new(binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.stdin(Stdio::null());
    command
}

pub(crate) fn ffmpeg() -> Command {
    executable("ffmpeg")
}

pub(crate) fn ffprobe() -> Command {
    executable("ffprobe")
}

pub(crate) fn passthrough_fps_option(
    run: impl FnOnce(&mut Command) -> io::Result<Output>,
) -> io::Result<&'static str> {
    static OPTION: OnceLock<&str> = OnceLock::new();
    if let Some(option) = OPTION.get() {
        return Ok(option);
    }
    // FFmpeg 4.4 uses -vsync. Current releases use -fps_mode.
    let requires_vsync = match run(ffmpeg().args(["-hide_banner", "-h", "long"])) {
        Ok(output) => {
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("-fps_mode"))
        }
        Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
        Err(_) => false,
    };
    Ok(OPTION.get_or_init(|| {
        if requires_vsync {
            "-vsync"
        } else {
            "-fps_mode"
        }
    }))
}

pub(crate) fn input_options(command: &mut Command) -> &mut Command {
    // Limit this to self-contained media, including when an extension conceals a playlist.
    command.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,mpeg,mpegts,mpegtsraw,mpegvideo,mxf,flv,ogg,asf,asf_o,rm,dv",
    ])
}

const TOOL_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
pub(crate) fn check_tools() -> Result<(), String> {
    check_tools_for_search(&|| false)
}

pub(crate) fn check_tools_for_search(stopped: &dyn Fn() -> bool) -> Result<(), String> {
    check_tool("ffmpeg", ffmpeg(), stopped)?;
    check_tool("ffprobe", ffprobe(), stopped)
}

fn check_tool(name: &str, mut command: Command, stopped: &dyn Fn() -> bool) -> Result<(), String> {
    let interrupted = || format!("{name} の起動確認を中断しました。");
    if stopped() {
        return Err(interrupted());
    }
    let missing = || {
        let instructions = if cfg!(target_os = "macos") {
            "Homebrew で brew install ffmpeg を実行してください。"
        } else {
            "FFmpeg と ffprobe をインストールし、PATH に追加してください。"
        };
        format!("{name} が見つかりません。{instructions}")
    };
    // Windows PATH lookup returns an empty program when no absolute match exists.
    if command.get_program().is_empty() {
        return Err(missing());
    }
    let mut child = command
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => missing(),
            _ => format!("{name} を起動できません。{error}"),
        })?;
    let deadline = Instant::now() + TOOL_CHECK_TIMEOUT;
    match wait_interruptible_until(&mut child, stopped, Some(deadline)) {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{name} の起動確認に失敗しました（{status}）。")),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(interrupted()),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(format!(
            "{name} の起動確認が{}秒でタイムアウトしました。",
            TOOL_CHECK_TIMEOUT.as_secs()
        )),
        Err(error) => Err(format!("{name} の終了を確認できません。{error}")),
    }
}

fn best_stream<'a>(streams: &'a [Stream], kind: &str) -> Option<&'a Stream> {
    streams
        .iter()
        .filter(|stream| {
            stream.codec_type == kind
                && stream
                    .disposition
                    .as_ref()
                    .is_none_or(|disposition| disposition.attached_pic == 0)
        })
        .max_by_key(|stream| {
            (
                stream
                    .disposition
                    .as_ref()
                    .map_or(0, |disposition| disposition.default),
                std::cmp::Reverse(stream.index),
            )
        })
}

fn frame_rate(value: &str) -> Option<f64> {
    let (numerator, denominator) = value.split_once('/')?;
    let fps = numerator.parse::<f64>().ok()? / denominator.parse::<f64>().ok()?;
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

pub(crate) fn wait_interruptible(
    child: &mut Child,
    stopped: &dyn Fn() -> bool,
) -> io::Result<ExitStatus> {
    wait_interruptible_until(child, stopped, None)
}

fn wait_interruptible_until(
    child: &mut Child,
    stopped: &dyn Fn() -> bool,
    deadline: Option<Instant>,
) -> io::Result<ExitStatus> {
    let result = loop {
        if stopped() {
            break Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "処理を停止しています。",
            ));
        }
        match child.try_wait() {
            Ok(None) if deadline.is_some_and(|limit| Instant::now() >= limit) => {
                break Err(io::ErrorKind::TimedOut.into());
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            result => break result.map(|status| status.expect("child exited")),
        }
    };
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub(crate) fn interruptible_output(
    command: &mut Command,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Output> {
    if stopped() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes)?;
            Ok::<_, io::Error>(bytes)
        });
        let errors = scope.spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes)?;
            Ok::<_, io::Error>(bytes)
        });
        let status = wait_interruptible(&mut child, stopped)?;
        let stdout = reader.join().expect("probe reader")?;
        let stderr = errors.join().expect("probe diagnostics")?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
}

#[cfg(test)]
pub(crate) fn probe(path: &Path, id: usize) -> Result<Video, String> {
    probe_with(path, id, Command::output)
}

pub(crate) fn probe_for_search(path: &Path, stopped: &impl Fn() -> bool) -> Result<Video, String> {
    probe_with(path, 0, |command| {
        interruptible_output(command.env("LC_ALL", "C"), stopped)
    })
}

pub(crate) fn probe_with(
    path: &Path,
    id: usize,
    get_output: impl FnOnce(&mut Command) -> io::Result<Output>,
) -> Result<Video, String> {
    let identity = FileIdentity::read(path).map_err(|error| error.to_string())?;
    let mut command = ffprobe();
    let output = get_output(
        input_options(command.args(["-v", "error"]))
            .args(["-show_format", "-show_streams", "-of", "json", "-i"])
            .arg(path),
    )
    .map_err(|error| format!("ffprobe を起動できません: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let data: Probe = serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    let stream = best_stream(&data.streams, "video").ok_or("映像トラックがありません。")?;
    let audio_index = best_stream(&data.streams, "audio").map(|audio| audio.index);
    let format = data.format.ok_or("動画の形式を取得できません。")?;
    let duration = [stream.duration.as_deref(), format.duration.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|value| value.parse::<f64>().ok())
        .find(|value| *value > 0.0 && Duration::try_from_secs_f64(*value).is_ok())
        .ok_or("動画の長さを取得できません。")?;
    let name = path
        .file_name()
        .ok_or("動画のファイル名を取得できません。")?
        .to_string_lossy()
        .into_owned();
    identity.verify(path).map_err(|error| error.to_string())?;
    Ok(Video {
        id,
        path: path.to_path_buf(),
        name,
        duration,
        width: stream.width.unwrap_or(0),
        height: stream.height.unwrap_or(0),
        fps: stream
            .avg_frame_rate
            .as_deref()
            .and_then(frame_rate)
            .unwrap_or(0.0),
        bit_rate: format
            .bit_rate
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        has_audio: audio_index.is_some(),
        video_index: stream.index,
        audio_index,
        identity,
    })
}

pub(crate) fn preview(
    video: &Video,
    start: f64,
    length: f64,
    destination: &Path,
) -> Result<(), String> {
    video
        .identity
        .verify(&video.path)
        .map_err(|error| error.to_string())?;
    if !start.is_finite()
        || start < 0.0
        || start >= video.duration
        || !length.is_finite()
        || length <= 0.0
    {
        return Err("プレビューの範囲が動画の長さを超えています。".into());
    }
    let mut command = ffmpeg();
    input_options(command.args(["-v", "error", "-nostdin", "-y"]))
        .arg("-ss")
        .arg(format!("{start:.6}"))
        .arg("-i")
        .arg(&video.path)
        .arg("-t")
        .arg(format!(
            "{:.6}",
            length.min(video.duration - start).min(30.0)
        ))
        .arg("-map")
        .arg(format!("0:{}", video.video_index));
    if let Some(index) = video.audio_index {
        command.arg("-map").arg(format!("0:{index}"));
    }
    let output = command
        .args([
            "-vf",
            "scale=w='min(iw,960)':h=540:force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(destination)
        .output()
        .map_err(|error| format!("プレビューを作成できません: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "プレビューを作成できません: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    video
        .identity
        .verify(&video.path)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tool_checks;

#[cfg(test)]
#[test]
fn interruptible_output_stops_running_process() {
    let started = std::time::Instant::now();
    let checked_before_spawn = std::cell::Cell::new(false);
    let stopped = || checked_before_spawn.replace(true);
    let mut process = ffmpeg();
    process.args(["-re", "-f", "lavfi", "-i", "color=d=30", "-f", "null", "-"]);
    let error = interruptible_output(&mut process, &stopped).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(started.elapsed() < Duration::from_secs(10));
}
