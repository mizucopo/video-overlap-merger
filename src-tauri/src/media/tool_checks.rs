use std::fs::{self, File};

use super::*;

// Run only this test in a child process, leaving the parent and its PATH untouched.
fn mock_tool(directory: &Path, mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .current_dir(directory)
        .env("MOCK_TOOL_MODE", mode)
        .args([
            "--exact",
            "media::tool_checks::mock_version",
            "--ignored",
            "--",
        ]);
    command
}

#[test]
#[ignore = "invoked as a child process by mock_tool"]
fn mock_version() {
    assert_eq!(std::env::args().next_back().unwrap(), "-version");
    match std::env::var("MOCK_TOOL_MODE").unwrap().as_str() {
        "ok" => fs::write("success", []).unwrap(),
        "fail" => std::process::exit(1),
        "hang" => {
            let lock = File::create("lock").unwrap();
            lock.lock().unwrap();
            fs::write("ready", []).unwrap();
            thread::sleep(Duration::from_secs(30));
        }
        _ => unreachable!(),
    }
}

#[test]
fn distinguishes_missing_binaries_launch_errors_and_unsuccessful_exits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ffmpeg.exe");
    let error = |command| check_tool("ffmpeg", command, &|| false).unwrap_err();
    let missing = error(Command::new(&path));
    assert!(missing.contains("ffmpeg が見つかりません"), "{missing}");
    assert_eq!(error(Command::new("")), missing);

    fs::write(&path, []).unwrap();
    let invalid = error(Command::new(path));
    assert!(invalid.contains("ffmpeg を起動できません"), "{invalid}");

    let failed = error(mock_tool(dir.path(), "fail"));
    assert!(failed.contains("ffmpeg の起動確認に失敗"), "{failed}");
}

#[test]
fn hanging_tool_times_out_or_stops_and_can_be_retried() {
    for interrupt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let stopped = || interrupt && ready.exists();
        let started = Instant::now();
        let error = check_tool("ffprobe", mock_tool(dir.path(), "hang"), &stopped).unwrap_err();
        let expected = if interrupt {
            "中断"
        } else {
            assert!(started.elapsed() >= TOOL_CHECK_TIMEOUT);
            "タイムアウト"
        };
        assert!(
            error.contains("ffprobe") && error.contains(expected),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(ready.exists());
        let lock = File::options()
            .write(true)
            .open(dir.path().join("lock"))
            .unwrap();
        lock.try_lock().unwrap();

        check_tool("ffprobe", mock_tool(dir.path(), "ok"), &|| false).unwrap();
        assert!(dir.path().join("success").exists());
    }
}
