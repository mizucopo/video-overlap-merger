use super::*;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    Supported,
    Unavailable,
    DeviceFailure,
    WrongColor,
    MissingFrame,
    Cancelled,
    DiskFull,
    WriteErrorOnSuccess,
}

// Exercise the real copy, mux, probe, decode and publication paths even on
// hosts without a GPU. Only the hardware encoder and injected faults are fake.
fn simulate(command: &mut Command, scenario: Scenario) -> io::Result<Output> {
    let args = command.get_args().collect::<Vec<_>>();
    if args.iter().any(|arg| *arg == "-encoders") {
        return Ok(Output {
            status: gpu::test_status(0),
            stdout: if scenario == Scenario::Unavailable {
                b" V..... libx264\n".to_vec()
            } else {
                b" V..... h264_videotoolbox\n V..... h264_nvenc\n".to_vec()
            },
            stderr: vec![],
        });
    }
    if args
        .iter()
        .any(|arg| arg.to_string_lossy().starts_with("h264_"))
    {
        let output = Path::new(args.last().unwrap());
        let failure = match scenario {
            Scenario::Cancelled => return Err(io::ErrorKind::Interrupted.into()),
            Scenario::DeviceFailure => Some((
                1,
                "Error while opening encoder\nError while filtering: Operation not permitted",
            )),
            Scenario::DiskFull => Some((1, "Error writing trailer: No space left on device")),
            Scenario::WriteErrorOnSuccess => Some((0, "Error closing file: Input/output error")),
            _ => None,
        };
        if let Some((code, message)) = failure {
            fs::write(output, b"partial encoding")?;
            return Ok(Output {
                status: gpu::test_status(code),
                stdout: vec![],
                stderr: message.as_bytes().to_vec(),
            });
        }
        let mut software = ffmpeg();
        software.args(command.get_args().take_while(|arg| *arg != "-c:v"));
        software.args([
            "-c:v",
            "libx264",
            "-crf",
            "18",
            "-video_track_timescale",
            "90000",
        ]);
        if scenario == Scenario::WrongColor {
            software.args([
                "-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709",
            ]);
        }
        return software.arg(output).output();
    }
    let mut output = command.output()?;
    if scenario == Scenario::MissingFrame && command.get_args().any(|arg| arg == "-progress") {
        output.stdout = b"frame=69\nprogress=end\n".to_vec();
    }
    Ok(output)
}

#[test]
fn retries_only_hardware_failures_and_never_publishes_unverified_files() {
    if check_tools().is_err() {
        return;
    }
    let work = working_directory(&std::env::temp_dir()).unwrap();
    let videos = [
        media(work.path(), 0, "128x96", 6, 20, 440),
        media(work.path(), 1, "128x96", 4, 20, 880),
    ];
    let plan = plan(&videos, &[overlap(0, 1, 3.0, 0.0, 3.0)], &[0, 1], false).unwrap();
    let choices = [Choice {
        segment_id: 1,
        video_id: Some(0),
        audio_id: Some(1),
    }];
    for scenario in [
        Scenario::Supported,
        Scenario::Unavailable,
        Scenario::DeviceFailure,
        Scenario::WrongColor,
        Scenario::MissingFrame,
        Scenario::Cancelled,
        Scenario::DiskFull,
        Scenario::WriteErrorOnSuccess,
    ] {
        let output = work.path().join(format!("{scenario:?}.mkv"));
        let cpu = Cell::new(0);
        let copies = Cell::new(0);
        let staged = stage_export(&videos, &plan, &choices, &output, true, &|command| {
            if command.get_args().any(|arg| arg == "libx264") {
                cpu.set(cpu.get() + 1);
            }
            if command.get_args().any(|arg| arg == "-frames:v") {
                copies.set(copies.get() + 1);
            }
            simulate(command, scenario)
        });
        assert!(!output.exists());
        assert_eq!(copies.get(), 1);
        if matches!(
            scenario,
            Scenario::Cancelled | Scenario::DiskFull | Scenario::WriteErrorOnSuccess
        ) {
            assert!(staged.is_err());
            assert_eq!(cpu.get(), 0);
            continue;
        }
        let (result, _) = staged.unwrap().publish().unwrap();
        let encoder = result.encoder.as_deref().unwrap();
        let reason = match scenario {
            Scenario::Supported => "GPU（",
            Scenario::Unavailable => "ハードウェアエンコーダーがありません",
            Scenario::DeviceFailure => "初期化",
            Scenario::WrongColor => "色設定",
            Scenario::MissingFrame => "結合後のフレーム数",
            _ => unreachable!(),
        };
        assert!(encoder.contains(reason), "{scenario:?}: {encoder}");
        assert_eq!(cpu.get(), usize::from(scenario != Scenario::Supported));
        assert_export_length(&result, 7.0);
        assert_eq!(frame_hashes(&output).len(), 70);
        assert!((215..=225).contains(&tone_crossings(&output, 4.0)));
    }
    assert!(
        videos
            .iter()
            .all(|video| video.identity.verify(&video.path).is_ok())
    );
    assert!(
        work.path()
            .read_dir()
            .unwrap()
            .all(|entry| entry.unwrap().path().is_file())
    );
}
