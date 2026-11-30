mod archive;
mod media;
mod merge;
mod scan;

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use archive::{Organization, QuarantinedItem};
use media::Video;
use merge::{Choice, ExportAssessment, ExportResult, Plan};
use scan::ScanResult;
use serde::Deserialize;
use tauri::{AppHandle, Manager, async_runtime::spawn_blocking};
use tauri_plugin_dialog::DialogExt;
use tempfile::TempDir;

#[derive(Default)]
struct Session {
    folders: Vec<PathBuf>,
    destination: Option<PathBuf>,
    scan: Option<ScanResult>,
    plan: Option<PreparedPlan>,
    completed: Option<CompletedExport>,
    previews: Vec<PathBuf>,
    preview_directory: Option<TempDir>,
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
    spawn_blocking(move || {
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

#[tauri::command]
async fn pick_folders(app: AppHandle) -> Result<Vec<PathBuf>, String> {
    with_session(app, |app, session| {
        if let Some(paths) = app.dialog().file().blocking_pick_folders() {
            let folders = paths
                .into_iter()
                .map(|path| directory(&path.into_path().map_err(|error| error.to_string())?))
                .collect::<Result<Vec<_>, _>>()?;
            session.folders = folders;
        }
        Ok(session.folders.clone())
    })
    .await
}

#[tauri::command]
async fn search(app: AppHandle, minimum: f64) -> Result<ScanResult, String> {
    with_session(app, move |_, session| {
        if session.folders.is_empty() {
            return Err("検索するフォルダを選択してください。".into());
        }
        if !minimum.is_finite() || minimum <= 0.0 {
            return Err("最短重複時間を正の秒数で入力してください。".into());
        }
        media::check_tools()?;
        let result = scan::scan(session.folders.clone(), minimum)?;
        session.plan = None;
        session.scan = Some(result.clone());
        Ok(result)
    })
    .await
}

#[tauri::command]
async fn prepare_plan(app: AppHandle, request: PlanRequest) -> Result<Plan, String> {
    with_session(app, move |_, session| {
        session.plan = None;
        let scan = session
            .scan
            .as_ref()
            .ok_or("先に動画を検索してください。")?;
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

fn source(scan: Option<&ScanResult>, id: usize) -> Result<&Video, String> {
    scan.and_then(|scan| scan.videos.iter().find(|video| video.id == id))
        .ok_or_else(|| "検索結果にその動画がありません。".into())
}

fn prepared(session: &Session) -> Result<(&ScanResult, &PreparedPlan), String> {
    let scan = session
        .scan
        .as_ref()
        .ok_or("先に動画を検索してください。")?;
    let plan = session
        .plan
        .as_ref()
        .ok_or("結合する候補を選択してください。")?;
    Ok((scan, plan))
}

fn default_destination(session: &Session, basis_id: usize) -> Result<&Path, String> {
    source(session.scan.as_ref(), basis_id)?
        .path
        .parent()
        .ok_or_else(|| "基準動画のフォルダを取得できません。".into())
}

#[tauri::command]
async fn pick_destination(app: AppHandle, basis_id: usize) -> Result<Option<PathBuf>, String> {
    with_session(app, move |app, session| {
        let mut dialog = app.dialog().file();
        if let Ok(initial) = default_destination(session, basis_id) {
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
async fn assess_export(app: AppHandle, choices: Vec<Choice>) -> Result<ExportAssessment, String> {
    with_session(app, move |_, session| {
        let (scan, prepared) = prepared(session)?;
        merge::analyze(&scan.videos, &prepared.plan, &choices)
    })
    .await
}

fn output_name(name: &str) -> Result<&Path, String> {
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
) -> Result<ExportResult, String> {
    with_session(app, move |_, session| {
        let output_name = output_name(&name)?;
        let (scan, prepared) = prepared(session)?;
        if !prepared.source_ids.contains(&basis_id) {
            return Err("基準動画は結合候補から選択してください。".into());
        }
        let parent = session
            .destination
            .as_deref()
            .unwrap_or(default_destination(session, basis_id)?);
        let destination = directory(parent)?.join(output_name);
        let originals = prepared
            .source_ids
            .iter()
            .map(|id| {
                let video = source(Some(scan), *id)?;
                video.identity.verify(&video.path).map_err(|error| {
                    format!("元動画の状態が変わりました。{}: {error}", video.name)
                })?;
                Ok((*id, video.clone()))
            })
            .collect::<Result<HashMap<_, _>, String>>()?;
        let result = merge::export(&scan.videos, &prepared.plan, &choices, &destination)?;
        let output = media::probe(&destination, 0)?;
        session.completed = Some(CompletedExport {
            output,
            originals,
            previewed: false,
            confirmed: false,
        });
        Ok(result)
    })
    .await
}

fn create_preview(
    app: &AppHandle,
    session: &mut Session,
    video: &Video,
    start: f64,
    length: f64,
) -> Result<PathBuf, String> {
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
) -> Result<PathBuf, String> {
    with_session(app, move |app, session| {
        let video = source(session.scan.as_ref(), id)?.clone();
        create_preview(app, session, &video, start, duration)
    })
    .await
}

#[tauri::command]
async fn preview_output(app: AppHandle, start: f64) -> Result<PathBuf, String> {
    with_session(app, move |app, session| {
        let output = session
            .completed
            .as_ref()
            .ok_or("書き出し済みの動画がありません。")?
            .output
            .clone();
        let path = create_preview(app, session, &output, start, 30.0)?;
        if let Some(completed) = session.completed.as_mut() {
            completed.previewed = true;
        }
        Ok(path)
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
async fn confirm_output(app: AppHandle) -> Result<(), String> {
    with_session(app, |_, session| {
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
        archive::delete(&archive_root(app)?, &id, &confirmation)
    })
    .await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Mutex::new(Session::default()))
        .invoke_handler(tauri::generate_handler![
            pick_folders,
            search,
            prepare_plan,
            pick_destination,
            reset_destination,
            assess_export,
            write_export,
            preview_source,
            preview_output,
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
    use super::output_name;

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
