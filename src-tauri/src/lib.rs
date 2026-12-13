#[cfg(target_os = "linux")]
mod appimage;
mod archive;
mod media;
mod merge;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod operation_dialog;
mod scan;
mod search;
mod search_store;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod update_commands;
pub mod update_policy;

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use archive::{Organization, QuarantinedItem};
use media::Video;
use merge::{Choice, ExportAssessment, ExportResult, Plan};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use operation_dialog::{Action, Operation};
use scan::ScanResult;
use search::{Search, Snapshot};
use serde::Deserialize;
use tauri::{AppHandle, Manager, async_runtime::spawn_blocking};
use tauri_plugin_dialog::DialogExt;
use tempfile::TempDir;
use update_policy::UpdateGate;

#[derive(Default)]
struct Session {
    folders: Option<SearchFolders>,
    destination: Option<PathBuf>,
    plan: Option<PreparedPlan>,
    completed: Option<CompletedExport>,
    #[cfg(not(target_os = "linux"))]
    previews: Vec<PathBuf>,
    preview_directory: Option<TempDir>,
}

#[derive(Clone)]
struct SearchFolders {
    paths: Vec<PathBuf>,
    mounts: Vec<Option<String>>,
}

struct PreparedPlan {
    plan: Plan,
    source_ids: Vec<usize>,
}

struct CompletedExport {
    output: Video,
    originals: HashMap<usize, Video>,
    previewed: bool,
    confirmed: bool,
}

#[derive(Default)]
struct ExportJob(AtomicU8);

impl ExportJob {
    const RUNNING: u8 = 0;
    const CANCELLED: u8 = 1;
    const FINISHING: u8 = 2;

    fn is(&self, phase: u8) -> bool {
        self.0.load(Ordering::Relaxed) == phase
    }

    fn finish_as(&self, phase: u8) -> bool {
        self.0
            .compare_exchange(Self::RUNNING, phase, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
}

#[derive(Default)]
struct ExportSlot(Mutex<Option<Arc<ExportJob>>>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanRequest {
    ordered_ids: Vec<usize>,
    pair_indexes: Vec<usize>,
    manual_order: bool,
}

async fn with_session<T, F>(app: AppHandle, operation: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppHandle, &mut Session) -> Result<T, String> + Send + 'static,
{
    let work = app.state::<UpdateGate>().begin_work()?;
    spawn_blocking(move || {
        let _work = work;
        let state = app.state::<Mutex<Session>>();
        let mut session = state.lock().map_err(|error| error.to_string())?;
        operation(&app, &mut session)
    })
    .await
    .map_err(|error| error.to_string())?
}

fn directory(path: &Path) -> Result<PathBuf, String> {
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    if !path.is_dir() || path.to_str().is_none() {
        return Err("選択したフォルダを利用できません。".into());
    }
    Ok(path)
}

type SearchState = Result<Arc<Search>, String>;

// The search can outlive its command or resume on a reconnected volume.
fn spawn_search(search: Arc<Search>, run: search_store::Run, work: impl Send + 'static) {
    spawn_blocking(move || {
        let _work = work;
        search.work(run);
    });
}

fn get_search(app: &AppHandle) -> SearchState {
    app.state::<SearchState>().inner().clone()
}

#[tauri::command]
async fn pick_folders(app: AppHandle) -> Result<Vec<PathBuf>, String> {
    with_session(app, |app, session| {
        let search = get_search(app)?;
        search.allow_folder_changes()?;
        if let Some(paths) = app.dialog().file().blocking_pick_folders() {
            let folders = paths
                .into_iter()
                .map(|path| directory(&path.into_path().map_err(|error| error.to_string())?))
                .collect::<Result<Vec<_>, _>>()?;
            let mounts = folders
                .iter()
                .map(|folder| {
                    archive::network_mount(folder)
                        .map_err(|error| format!("{}: {error}", folder.display()))
                })
                .collect::<Result<_, _>>()?;
            session.folders = Some(SearchFolders {
                paths: folders,
                mounts,
            });
        }
        Ok(session
            .folders
            .as_ref()
            .map_or_else(|| search.folders(), |folders| folders.paths.clone()))
    })
    .await
}

#[tauri::command]
fn search_state(app: AppHandle, since: Option<u64>) -> Result<Option<Snapshot>, String> {
    Ok(get_search(&app)?.snapshot(since))
}

#[tauri::command]
async fn search_start(app: AppHandle, minimum: f64) -> Result<(), String> {
    with_session(app, move |app, session| {
        let search = get_search(app)?;
        let (folders, mounts) = session.folders.clone().map_or_else(
            || (search.folders(), None),
            |folders| (folders.paths, Some(folders.mounts)),
        );
        let work = app.state::<UpdateGate>().begin_work()?;
        let run = search.start(&folders, minimum, mounts)?;
        session.folders = None;
        session.plan = None;
        spawn_search(search, run, work);
        Ok(())
    })
    .await
}

#[tauri::command]
async fn search_resume(app: AppHandle) -> Result<(), String> {
    with_session(app, |app, session| {
        let search = get_search(app)?;
        let work = app.state::<UpdateGate>().begin_work()?;
        let run = search.resume()?;
        session.plan = None;
        spawn_search(search, run, work);
        Ok(())
    })
    .await
}

#[tauri::command]
fn search_pause(app: AppHandle) -> Result<(), String> {
    let _work = app.state::<UpdateGate>().begin_work()?;
    get_search(&app)?.pause(None).map(|_| ())
}

#[tauri::command]
async fn search_cancel(app: AppHandle) -> Result<(), String> {
    let work = app.state::<UpdateGate>().begin_work()?;
    spawn_blocking(move || {
        let _work = work;
        get_search(&app)?.cancel(None).map(|_| ())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[tauri::command]
async fn show_operation_dialog(
    app: AppHandle,
    window: tauri::WebviewWindow,
    search_attempt: Option<u64>,
) -> Result<bool, String> {
    let work = app.state::<UpdateGate>().begin_work()?;
    if let Some(attempt) = search_attempt {
        let search = get_search(&app)?;
        let active = Arc::clone(&search);
        let action = operation_dialog::choose(
            window,
            Operation::Search,
            move || active.is_running(attempt),
            |_| true,
        )
        .await?;
        return spawn_blocking(move || {
            let _work = work;
            match action {
                Some(Action::Pause) => search.pause(Some(attempt)),
                Some(Action::Cancel) => search.cancel(Some(attempt)),
                None => Ok(false),
            }
        })
        .await
        .map_err(|error| error.to_string())?;
    }

    let slot = app.state::<ExportSlot>();
    let job = slot.0.lock().map_err(|error| error.to_string())?.clone();
    if let Some(job) = job {
        let active = Arc::clone(&job);
        let action = operation_dialog::choose(
            window,
            Operation::Export,
            move || active.is(ExportJob::RUNNING),
            move |action| matches!(action, Action::Cancel) && job.finish_as(ExportJob::CANCELLED),
        )
        .await?;
        return Ok(action.is_some());
    }
    Ok(false)
}

#[tauri::command]
async fn prepare_plan(app: AppHandle, request: PlanRequest) -> Result<Plan, String> {
    with_session(app, move |app, session| {
        session.plan = None;
        let scan = get_search(app)?.complete_result()?;
        let matches = request
            .pair_indexes
            .iter()
            .map(|&index| {
                scan.matches
                    .get(index)
                    .cloned()
                    .ok_or("一致区間が見つかりません。")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let plan = merge::plan(
            &scan.videos,
            &matches,
            &request.ordered_ids,
            request.manual_order,
        )?;
        session.plan = Some(PreparedPlan {
            plan: plan.clone(),
            source_ids: request.ordered_ids,
        });
        Ok(plan)
    })
    .await
}

fn source(scan: &ScanResult, id: usize) -> Result<&Video, String> {
    scan.videos
        .iter()
        .find(|video| video.id == id)
        .ok_or_else(|| "検索結果にその動画がありません。".into())
}

fn prepared<'a>(
    app: &AppHandle,
    session: &'a Session,
) -> Result<(Arc<ScanResult>, &'a PreparedPlan), String> {
    let scan = get_search(app)?.complete_result()?;
    let plan = session
        .plan
        .as_ref()
        .ok_or("結合する候補を選択してください。")?;
    Ok((scan, plan))
}

fn default_destination(scan: &ScanResult, basis_id: usize) -> Result<&Path, String> {
    source(scan, basis_id)?
        .path
        .parent()
        .ok_or_else(|| "基準動画のフォルダを取得できません。".into())
}

#[tauri::command]
async fn pick_destination(app: AppHandle, basis_id: usize) -> Result<Option<PathBuf>, String> {
    with_session(app, move |app, session| {
        let mut dialog = app.dialog().file();
        let scan = get_search(app)?.complete_result()?;
        if let Ok(initial) = default_destination(&scan, basis_id) {
            dialog = dialog.set_directory(session.destination.as_deref().unwrap_or(initial));
        }
        if let Some(path) = dialog.blocking_pick_folder() {
            session.destination = Some(directory(
                &path.into_path().map_err(|error| error.to_string())?,
            )?);
        }
        Ok(session.destination.clone())
    })
    .await
}

#[tauri::command]
async fn reset_destination(app: AppHandle) -> Result<(), String> {
    with_session(app, |_, session| {
        session.destination = None;
        Ok(())
    })
    .await
}

#[tauri::command]
async fn gpu_available(app: AppHandle) -> bool {
    let Ok(work) = app.state::<UpdateGate>().begin_work() else {
        return false;
    };
    spawn_blocking(move || {
        let _work = work;
        merge::gpu_available()
    })
    .await
    .unwrap_or(false)
}

#[tauri::command]
async fn assess_export(app: AppHandle, choices: Vec<Choice>) -> Result<ExportAssessment, String> {
    with_session(app, move |app, session| {
        let (scan, prepared) = prepared(app, session)?;
        merge::analyze(&scan.videos, &prepared.plan, &choices)
    })
    .await
}

#[cfg(windows)]
fn invalid_windows_name(name: &str) -> bool {
    // The NTFS stream separator and Win32 device aliases are not ordinary files.
    if name.contains(['<', '>', ':', '"', '|', '?', '*']) || name.chars().any(|c| c < ' ') {
        return true;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "AUX" | "CON" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn output_name(name: &str) -> Result<&Path, String> {
    #[cfg(windows)]
    if invalid_windows_name(name) {
        return Err("Windows で使用できるファイル名を指定してください。".into());
    }
    let path = Path::new(name);
    if name.trim() != name
        || path.file_name().and_then(|value| value.to_str()) != Some(name)
        || path.extension().and_then(|value| value.to_str()) != Some("mkv")
        || name.contains(['\0', '\n', '\r'])
    {
        return Err("出力名にはフォルダを含めず、拡張子を .mkv にしてください。".into());
    }
    Ok(path)
}

#[tauri::command]
async fn write_export(
    app: AppHandle,
    choices: Vec<Choice>,
    basis_id: usize,
    name: String,
    use_gpu: Option<bool>,
) -> Result<Option<ExportResult>, String> {
    let slot = app.state::<ExportSlot>();
    let job = {
        let mut active = slot.0.lock().map_err(|error| error.to_string())?;
        if active.is_some() {
            return Err("書き出しはすでに実行中です。".into());
        }
        Arc::clone(active.insert(Arc::new(ExportJob::default())))
    };
    let result = with_session(app.clone(), move |app, session| {
        let staged = stage_export(
            app,
            session,
            choices,
            basis_id,
            &name,
            use_gpu.unwrap_or(false),
            &job,
        );
        // Cancellation and the decision to publish are mutually exclusive.
        if !job.finish_as(ExportJob::FINISHING) {
            session.completed = None;
            return Ok(None);
        }
        let (staged, originals) = staged?;
        let (result, output) = staged.publish()?;
        session.completed = Some(CompletedExport {
            output,
            originals,
            previewed: false,
            confirmed: false,
        });
        Ok(Some(result))
    })
    .await;
    *slot.0.lock().map_err(|error| error.to_string())? = None;
    result
}

fn stage_export(
    app: &AppHandle,
    session: &Session,
    choices: Vec<Choice>,
    basis_id: usize,
    name: &str,
    use_gpu: bool,
    job: &ExportJob,
) -> Result<(merge::StagedExport, HashMap<usize, Video>), String> {
    let output_name = output_name(name)?;
    let (scan, prepared) = prepared(app, session)?;
    if !prepared.source_ids.contains(&basis_id) {
        return Err("基準動画は結合候補から選択してください。".into());
    }
    let parent = session
        .destination
        .as_deref()
        .unwrap_or(default_destination(&scan, basis_id)?);
    let destination = directory(parent)?.join(output_name);
    let originals = prepared
        .source_ids
        .iter()
        .map(|id| {
            let video = source(&scan, *id)?;
            video
                .identity
                .verify(&video.path)
                .map_err(|error| format!("元動画の状態が変わりました。{}: {error}", video.name))?;
            Ok((*id, video.clone()))
        })
        .collect::<Result<HashMap<_, _>, String>>()?;
    let staged = merge::stage_export(
        &scan.videos,
        &prepared.plan,
        &choices,
        &destination,
        use_gpu,
        &|command| media::interruptible_output(command, &|| job.is(ExportJob::CANCELLED)),
    )?;
    Ok((staged, originals))
}

#[cfg(target_os = "linux")]
type PreviewContent = tauri::ipc::Response;
#[cfg(not(target_os = "linux"))]
type PreviewContent = PathBuf;

fn create_preview(
    app: &AppHandle,
    session: &mut Session,
    video: &Video,
    start: f64,
    length: f64,
) -> Result<PreviewContent, String> {
    if session.preview_directory.is_none() {
        session.preview_directory = Some(
            tempfile::Builder::new()
                .prefix("video-overlap-preview-")
                .tempdir()
                .map_err(|error| error.to_string())?,
        );
    }
    let directory = session
        .preview_directory
        .as_ref()
        .ok_or("一時フォルダがありません。")?;
    let file = tempfile::Builder::new()
        .suffix(".mp4")
        .tempfile_in(directory.path())
        .map_err(|error| error.to_string())?;
    media::preview(video, start, length, file.path())?;
    preview_response(app, session, file)
}

#[cfg(target_os = "linux")]
fn preview_response(
    _: &AppHandle,
    _: &mut Session,
    file: tempfile::NamedTempFile,
) -> Result<PreviewContent, String> {
    // The standalone WebKitGTK build needs a Blob to play local preview media.
    fs::read(file.path())
        .map(tauri::ipc::Response::new)
        .map_err(|error| error.to_string())
}

#[cfg(not(target_os = "linux"))]
fn preview_response(
    app: &AppHandle,
    session: &mut Session,
    file: tempfile::NamedTempFile,
) -> Result<PreviewContent, String> {
    let path = file
        .path()
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let scope = app.asset_protocol_scope();
    scope.allow_file(&path).map_err(|error| error.to_string())?;
    if let Err(error) = file.keep() {
        let _ = scope.forbid_file(&path);
        return Err(error.to_string());
    }
    session.previews.push(path.clone());
    if session.previews.len() > 8 {
        let outdated = session.previews.remove(0);
        let _ = scope.forbid_file(&outdated);
        let _ = fs::remove_file(outdated);
    }
    Ok(path)
}

#[tauri::command]
async fn preview_source(
    app: AppHandle,
    id: usize,
    start: f64,
    duration: f64,
) -> Result<PreviewContent, String> {
    with_session(app, move |app, session| {
        let scan = get_search(app)?.result();
        let video = source(&scan, id)?;
        create_preview(app, session, video, start, duration)
    })
    .await
}

#[tauri::command]
async fn preview_output(app: AppHandle, start: f64) -> Result<PreviewContent, String> {
    with_session(app, move |app, session| {
        let output = session
            .completed
            .as_ref()
            .ok_or("書き出し済みの動画がありません。")?
            .output
            .clone();
        let preview = create_preview(app, session, &output, start, 30.0)?;
        if let Some(completed) = session.completed.as_mut() {
            completed.previewed = true;
        }
        Ok(preview)
    })
    .await
}

fn verified_export(session: &mut Session) -> Result<&mut CompletedExport, String> {
    let completed = session
        .completed
        .as_mut()
        .ok_or("書き出し済みの動画がありません。")?;
    completed
        .output
        .identity
        .verify(&completed.output.path)
        .map_err(|error| format!("書き出し済みの動画を確認できません: {error}"))?;
    Ok(completed)
}

#[tauri::command]
fn organization_available() -> bool {
    cfg!(target_os = "macos")
}

#[tauri::command]
async fn confirm_output(app: AppHandle) -> Result<(), String> {
    with_session(app, |app, session| {
        get_search(app)?.complete_result()?;
        let completed = verified_export(session)?;
        if !completed.previewed {
            return Err("書き出した動画を先にプレビューしてください。".into());
        }
        completed.confirmed = true;
        Ok(())
    })
    .await
}

fn archive_root(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_local_data_dir()
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn organize_original(
    app: AppHandle,
    id: usize,
    allow_nas_quarantine: bool,
) -> Result<Organization, String> {
    with_session(app, move |app, session| {
        get_search(app)?.complete_result()?;
        let completed = verified_export(session)?;
        if !completed.confirmed {
            return Err("書き出した動画を確認してから元動画を整理してください。".into());
        }
        let video = completed
            .originals
            .get(&id)
            .ok_or("この書き出しの元動画ではありません。")?;
        let result = archive::organize(
            &archive_root(app)?,
            &video.path,
            &video.identity,
            allow_nas_quarantine,
        )?;
        if !matches!(result, Organization::QuarantineAvailable { .. }) {
            completed.originals.remove(&id);
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
async fn list_quarantine(app: AppHandle) -> Result<Vec<QuarantinedItem>, String> {
    with_session(app, |app, _| archive::list(&archive_root(app)?)).await
}

#[tauri::command]
async fn restore_quarantine(app: AppHandle, id: String) -> Result<(), String> {
    with_session(app, move |app, _| {
        archive::restore(&archive_root(app)?, &id)
    })
    .await
}

#[tauri::command]
async fn delete_quarantine(app: AppHandle, id: String, confirmation: String) -> Result<(), String> {
    with_session(app, move |app, _| {
        get_search(app)?.allow_folder_changes()?;
        archive::delete(&archive_root(app)?, &id, &confirmation)
    })
    .await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .manage(UpdateGate::default())
        .plugin(tauri_plugin_dialog::init());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    builder
        .on_window_event(|window, event| {
            // On Linux a desktop portal update can override the initial GTK theme.
            if matches!(event, tauri::WindowEvent::ThemeChanged(tauri::Theme::Dark)) {
                window.app_handle().set_theme(Some(tauri::Theme::Light));
            }
        })
        .manage(Mutex::new(Session::default()))
        .manage(ExportSlot::default())
        .setup(|app| {
            let search = archive_root(app.handle())
                .and_then(|path| Search::open(path.join("search.sqlite3")))
                .map(Arc::new);
            if let Ok(search) = &search {
                let app = app.handle().clone();
                let search = Arc::clone(search);
                thread::spawn(move || {
                    let maintenance_interval = Duration::from_secs(5 * 60);
                    let mut next_maintenance = Instant::now();
                    loop {
                        let gate = app.state::<UpdateGate>();
                        if let Ok(work) = gate.begin_work()
                            && let Some(run) = search.resume_if_connected()
                        {
                            spawn_search(Arc::clone(&search), run, work);
                        }
                        let session = app.state::<Mutex<Session>>();
                        if Instant::now() >= next_maintenance
                            && let Ok(_work) = gate.begin_work()
                            && let Ok(_idle) = session.try_lock()
                        {
                            if let Err(error) = search.maintain() {
                                eprintln!("検索データを整理できません: {error}");
                            }
                            next_maintenance = Instant::now() + maintenance_interval;
                        }
                        thread::sleep(Duration::from_secs(5));
                    }
                });
            }
            app.manage(search);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            update_commands::should_offer_update,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            update_commands::skip_update,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            update_commands::download_update,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            update_commands::install_update,
            pick_folders,
            search_state,
            search_start,
            search_resume,
            search_pause,
            search_cancel,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            show_operation_dialog,
            prepare_plan,
            pick_destination,
            reset_destination,
            gpu_available,
            assess_export,
            write_export,
            preview_source,
            preview_output,
            organization_available,
            confirm_output,
            organize_original,
            list_quarantine,
            restore_quarantine,
            delete_quarantine,
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Tauri application");
}

#[cfg(test)]
mod tests {
    use super::{ExportJob, output_name};

    #[test]
    fn cancellation_and_final_publication_exclude_each_other() {
        let cancelled = ExportJob::default();
        assert!(cancelled.finish_as(ExportJob::CANCELLED));
        assert!(!cancelled.finish_as(ExportJob::FINISHING));

        let finishing = ExportJob::default();
        assert!(finishing.finish_as(ExportJob::FINISHING));
        assert!(!finishing.finish_as(ExportJob::CANCELLED));
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_reserved_names_and_alternate_streams() {
        for name in [
            r"C:\film.mkv",
            r"folder\film.mkv",
            "film:movie.mkv",
            "NUL.mkv",
            "con.test.mkv",
            "LPT1.mkv",
            "com9.mkv",
            "name?.mkv",
        ] {
            assert!(output_name(name).is_err(), "{name}");
        }
        assert!(output_name("COM10.mkv").is_ok());
    }

    #[test]
    fn output_filename_is_a_single_matroska_basename() {
        assert!(output_name("旅の記録.mkv").is_ok());
        for bad in [
            "",
            "../merged.mkv",
            "film/merged.mkv",
            "/film.mkv",
            "merged.mp4",
        ] {
            assert!(output_name(bad).is_err(), "{bad}");
        }
    }
}
