use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::archive::{FileIdentity, network_mount};
use crate::media::{self, Video};
use crate::scan::{self, FrameIndex, MatchKind, Overlap, ScanResult};
use crate::search_store::{Analysis, PairWrite, Run, Stage, Store};

const UPDATE_INTERVAL: Duration = Duration::from_millis(350);
const INDEX_CACHE_LIMIT: usize = 128 * 1024 * 1024;
const PAIRS_PER_COMMIT: usize = 128;

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Phase {
    Idle,
    Running,
    Pausing,
    Paused,
    Cancelling,
    Waiting,
    Failed,
    Complete,
}

impl Phase {
    fn working(self) -> bool {
        matches!(self, Self::Running | Self::Pausing | Self::Cancelling)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    revision: u64,
    running_attempt: Option<u64>,
    phase: Phase,
    stage: Stage,
    done: usize,
    total: usize,
    folders: Vec<PathBuf>,
    minimum: Option<f64>,
    completed_at: Option<u64>,
    message: Option<String>,
    result: ScanResult,
}

type View = (Phase, Option<Run>, ScanResult);

struct State {
    revision: u64,
    attempt: u64,
    phase: Phase,
    run: Option<Run>,
    message: Option<String>,
    retry_mount: bool,
    cancelled_view: Option<View>,
    result: Arc<ScanResult>,
}

impl State {
    fn running_attempt(&self) -> Option<u64> {
        (self.phase == Phase::Running).then_some(self.attempt)
    }

    fn update(&mut self, phase: Phase, run: Option<Run>, result: ScanResult) {
        self.revision += 1;
        self.phase = phase;
        self.run = run;
        self.message = None;
        self.retry_mount = false;
        self.result = Arc::new(result);
    }
}

pub(crate) struct Search {
    database: PathBuf,
    lock: File,
    state: Mutex<State>,
    stop: AtomicBool,
}

impl Drop for Search {
    fn drop(&mut self) {
        // On Unix, a child can briefly keep the descriptor open until exec.
        let _ = self.lock.unlock();
    }
}

impl Search {
    pub(crate) fn open(database: PathBuf) -> Result<Self, String> {
        let directory = database
            .parent()
            .ok_or("検索データの保存先がありません。")?;
        fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(database.with_extension("lock"))
            .map_err(|error| error.to_string())?;
        lock.try_lock().map_err(|error| format!("検索データを開けません。別のウィンドウでアプリを開いている場合は閉じてください。{error}"))?;
        let store = Store::open(&database)?;
        let (phase, run, result) = match store.pending()? {
            Some(run) => {
                let result = store.result(&run)?;
                (Phase::Paused, Some(run), result)
            }
            None => completed_view(&store)?,
        };
        Ok(Self {
            database,
            lock,
            state: Mutex::new(State {
                revision: 1,
                attempt: 0,
                phase,
                run,
                message: None,
                retry_mount: false,
                cancelled_view: None,
                result: Arc::new(result),
            }),
            stop: AtomicBool::new(false),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn snapshot(&self, since: Option<u64>) -> Option<Snapshot> {
        let state = self.state();
        if since == Some(state.revision) {
            return None;
        }
        let run = state.run.as_ref();
        Some(Snapshot {
            revision: state.revision,
            running_attempt: state.running_attempt(),
            phase: state.phase,
            stage: run.map_or(Stage::Walking, |run| run.stage),
            done: run.map_or(0, |run| run.done),
            total: run.map_or(0, |run| run.total),
            folders: run.map_or_else(Vec::new, |run| run.folders.clone()),
            minimum: run.map(|run| run.minimum),
            completed_at: run.and_then(|run| run.completed_at),
            message: state.message.clone(),
            result: (*state.result).clone(),
        })
    }

    pub(crate) fn folders(&self) -> Vec<PathBuf> {
        self.state()
            .run
            .as_ref()
            .map_or_else(Vec::new, |run| run.folders.clone())
    }

    pub(crate) fn result(&self) -> Arc<ScanResult> {
        Arc::clone(&self.state().result)
    }

    pub(crate) fn complete_result(&self) -> Result<Arc<ScanResult>, String> {
        let state = self.state();
        if state.phase != Phase::Complete {
            return Err("検索が完了してから結合や元動画の整理を行ってください。".into());
        }
        Ok(Arc::clone(&state.result))
    }

    pub(crate) fn allow_folder_changes(&self) -> Result<(), String> {
        if matches!(self.state().phase, Phase::Idle | Phase::Complete) {
            Ok(())
        } else {
            Err("進行中の検索を完了または中止してください。".into())
        }
    }

    pub(crate) fn start(
        &self,
        folders: &[PathBuf],
        minimum: f64,
        selected_mounts: Option<Vec<Option<String>>>,
    ) -> Result<Run, String> {
        if folders.is_empty() {
            return Err("検索するフォルダを選択してください。".into());
        }
        if !minimum.is_finite() || minimum <= 0.0 {
            return Err("最短重複時間を正の秒数で入力してください。".into());
        }

        let mut state = self.state();
        if !matches!(state.phase, Phase::Idle | Phase::Complete) {
            return Err("進行中の検索を完了または中止してください。".into());
        }
        let store = Store::open(&self.database)?;
        // A new search of the same roots must also detect a missing mount.
        let previous = state.run.as_ref().filter(|run| {
            run.folders.len() == folders.len()
                && folders.iter().all(|folder| run.folders.contains(folder))
        });
        let expected_mounts = selected_mounts.or_else(|| {
            previous
                .filter(|run| run.folders == folders)?
                .mounts
                .clone()
        });
        let nested_mounts = previous.map_or_else(BTreeMap::new, |run| run.nested_mounts.clone());
        let run = store.start(folders, minimum, expected_mounts, nested_mounts)?;
        self.stop.store(false, Ordering::Relaxed);
        state.update(Phase::Running, Some(run.clone()), ScanResult::default());
        state.attempt = state.revision;
        Ok(run)
    }

    pub(crate) fn resume(&self) -> Result<Run, String> {
        let mut state = self.state();
        if !matches!(state.phase, Phase::Paused | Phase::Waiting | Phase::Failed) {
            return Err("再開できる検索はありません。".into());
        }
        self.resume_run(&mut state)
            .ok_or_else(|| "再開できる検索はありません。".into())
    }

    fn resume_run(&self, state: &mut State) -> Option<Run> {
        let run = state.run.clone()?;
        self.stop.store(false, Ordering::Relaxed);
        state.phase = Phase::Running;
        state.message = None;
        state.retry_mount = false;
        state.revision += 1;
        state.attempt = state.revision;
        Some(run)
    }

    pub(crate) fn resume_if_connected(&self) -> Option<Run> {
        let (revision, run) = {
            let state = self.state();
            if !state.retry_mount {
                return None;
            }
            (state.revision, state.run.clone()?)
        };
        mounts(&run).ok()?;
        let mut state = self.state();
        if state.revision != revision {
            return None;
        }
        self.resume_run(&mut state)
    }

    pub(crate) fn pause(&self, attempt: Option<u64>) -> Result<bool, String> {
        let mut state = self.state();
        if attempt.is_some() && attempt != state.running_attempt() {
            return Ok(false);
        }
        if state.phase != Phase::Running {
            return Err("一時停止できる検索はありません。".into());
        }
        self.stop.store(true, Ordering::Relaxed);
        state.phase = Phase::Pausing;
        state.revision += 1;
        Ok(true)
    }

    pub(crate) fn cancel(&self, attempt: Option<u64>) -> Result<bool, String> {
        let mut state = self.state();
        if attempt.is_some() && attempt != state.running_attempt() {
            return Ok(false);
        }
        if matches!(
            state.phase,
            Phase::Idle | Phase::Complete | Phase::Cancelling
        ) {
            return Err("中止できる検索はありません。".into());
        }
        let store = Store::open(&self.database)?;
        let run = state.run.as_ref().ok_or("中止できる検索はありません。")?;
        let view = completed_view(&store)?;
        // Commit cancellation before replying, even if the worker is blocked on NAS I/O.
        store.cancel(run)?;
        if state.phase.working() {
            self.stop.store(true, Ordering::Relaxed);
            state.phase = Phase::Cancelling;
            state.cancelled_view = Some(view);
            state.revision += 1;
        } else {
            let (phase, previous, result) = view;
            state.update(phase, previous, result);
        }
        Ok(true)
    }

    pub(crate) fn work(&self, mut run: Run) {
        let store = Store::open(&self.database);
        let outcome = store
            .as_ref()
            .map_err(Clone::clone)
            .map_err(Failure::Failed)
            .and_then(|store| {
                let stopped = || self.stop.load(Ordering::Relaxed);
                process(store, &mut run, &stopped, |run, result| {
                    let mut state = self.state();
                    if state.phase == Phase::Cancelling {
                        return;
                    }
                    state.run = Some(run.clone());
                    if let Some(result) = result {
                        state.result = Arc::new(result);
                    }
                    state.revision += 1;
                })
            });

        let mut state = self.state();
        if let Some((phase, previous, result)) = state.cancelled_view.take() {
            state.update(phase, previous, result);
            return;
        }
        state.run = Some(run.clone());
        let result = match store {
            Ok(store) => Self::finish(&store, &mut state, run, outcome),
            Err(error) => Err(Failure::Failed(error)),
        };
        match result {
            Ok(()) => {}
            Err(Failure::Interrupted) => state.phase = Phase::Paused,
            Err(Failure::Waiting(error)) => {
                state.phase = Phase::Waiting;
                state.message = Some(error);
            }
            Err(Failure::Disconnected(error)) => {
                state.phase = Phase::Waiting;
                state.message = Some(error);
                state.retry_mount = true;
            }
            Err(Failure::Failed(error)) => {
                state.phase = Phase::Failed;
                state.message = Some(error);
            }
        }
        state.revision += 1;
    }

    fn finish(
        store: &Store,
        state: &mut State,
        mut run: Run,
        outcome: Result<(), Failure>,
    ) -> Result<(), Failure> {
        if matches!(outcome, Err(Failure::Failed(_))) {
            return outcome;
        }
        if state.phase == Phase::Pausing || matches!(outcome, Err(Failure::Interrupted)) {
            store.set_progress(&run)?;
            state.result = Arc::new(store.result(&run)?);
            return Err(Failure::Interrupted);
        }
        if matches!(outcome, Err(Failure::Waiting(_) | Failure::Disconnected(_))) {
            store.set_progress(&run)?;
            state.result = Arc::new(store.result(&run)?);
        }
        outcome?;
        let result = store.result(&run)?;
        let now = unix_time();
        store.complete(&run, now)?;
        run.completed_at = Some(now);
        state.update(Phase::Complete, Some(run), result);
        Ok(())
    }

    pub(crate) fn maintain(&self) -> Result<(), String> {
        if !self.state().phase.working() {
            Store::open(&self.database)?.maintain(unix_time())?;
        }
        Ok(())
    }
}

fn completed_view(store: &Store) -> Result<View, String> {
    match store.completed()? {
        Some(run) => {
            let result = store.result(&run)?;
            Ok((Phase::Complete, Some(run), result))
        }
        None => Ok((Phase::Idle, None, ScanResult::default())),
    }
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug)]
enum Failure {
    Interrupted,
    Waiting(String),
    Disconnected(String),
    Failed(String),
}

impl From<String> for Failure {
    fn from(value: String) -> Self {
        Self::Failed(value)
    }
}

fn check_stop(stopped: &impl Fn() -> bool) -> Result<(), Failure> {
    if stopped() {
        return Err(Failure::Interrupted);
    }
    Ok(())
}

fn file_error(run: &Run, path: &Path, error: io::Error, stopped: &impl Fn() -> bool) -> Failure {
    if stopped() {
        return Failure::Interrupted;
    }
    if let Err(failure) = mounts(run) {
        return failure;
    }
    let message = format!("{}: {error}", path.display());
    let connection_error = matches!(
        error.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::StaleNetworkFileHandle
    );
    #[cfg(target_os = "macos")]
    let connection_error = connection_error || error.raw_os_error() == Some(libc::EIO);
    if connection_error && network_source(run, path) {
        Failure::Disconnected(message)
    } else {
        Failure::Waiting(message)
    }
}

fn network_source(run: &Run, path: &Path) -> bool {
    run.nested_mounts.keys().any(|root| path.starts_with(root))
        || run.mounts.as_ref().is_some_and(|mounts| {
            run.folders
                .iter()
                .zip(mounts)
                .any(|(root, signature)| signature.is_some() && path.starts_with(root))
        })
}

fn mounts(run: &Run) -> Result<Vec<Option<String>>, Failure> {
    let current = run
        .folders
        .iter()
        .enumerate()
        .map(|(index, folder)| {
            network_mount(folder).map_err(|error| {
                let message = format!("{}: {error}", folder.display());
                let selected_share = run
                    .mounts
                    .as_ref()
                    .and_then(|signatures| signatures.get(index))
                    .is_some_and(Option::is_some);
                if selected_share || folder.starts_with("/Volumes") {
                    Failure::Disconnected(message)
                } else {
                    Failure::Waiting(message)
                }
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if run
        .mounts
        .as_ref()
        .is_some_and(|expected| *expected != current)
    {
        return Err(Failure::Disconnected(
            "検索対象の共有が接続されていません。".into(),
        ));
    }
    for (path, expected) in &run.nested_mounts {
        let connected = network_mount(path)
            .map_err(|error| Failure::Disconnected(format!("{}: {error}", path.display())))?;
        if connected.as_ref() != Some(expected) {
            return Err(Failure::Disconnected(format!(
                "共有が接続されていません。{}",
                path.display()
            )));
        }
    }
    Ok(current)
}

fn process(
    store: &Store,
    run: &mut Run,
    stopped: &impl Fn() -> bool,
    mut publish: impl FnMut(&Run, Option<ScanResult>),
) -> Result<(), Failure> {
    check_stop(stopped)?;
    let tools = media::check_tools_for_search(stopped);
    check_stop(stopped)?;
    tools?;

    let mut walking = run.clone();
    walking.stage = Stage::Walking;
    walking.done = 0;
    walking.total = 0;
    publish(&walking, None);
    run.mounts = Some(mounts(run)?);
    store.set_progress(run)?;

    let mut warnings = Vec::new();
    let mut nested_mounts = BTreeMap::new();
    let inventory = scan::inventory(&run.folders, &mut warnings, &mut nested_mounts, stopped);
    for (path, signature) in nested_mounts {
        run.nested_mounts.entry(path).or_insert(signature);
    }
    let inventory =
        inventory.map_err(|error| file_error(run, &error.path, error.cause, stopped))?;
    mounts(run)?;
    check_stop(stopped)?;
    run.stage = Stage::Analyzing;
    run.done = 0;
    run.total = inventory.len();
    store.reconcile(run, &inventory, &warnings)?;
    publish(run, Some(store.result(run)?));

    let mut last = Instant::now();
    let mut analyses = Vec::with_capacity(inventory.len());
    for (path, identity) in &inventory {
        check_stop(stopped)?;
        let analysis = match store.find_analysis(run, path, identity)? {
            Some(cached) => Some(cached),
            None => analyze(store, run, path, identity, stopped)?,
        };
        if let Some(analysis) = analysis {
            store.link_analysis(run, analysis.video.id)?;
            analyses.push(analysis);
        }
        run.done += 1;
        if last.elapsed() >= UPDATE_INTERVAL {
            checkpoint(store, run, &mut publish)?;
            last = Instant::now();
        }
    }

    check_stop(stopped)?;
    run.stage = Stage::Comparing;
    run.total = analyses
        .len()
        .saturating_mul(analyses.len().saturating_sub(1))
        / 2;
    run.done = store.pair_count(run)?;
    checkpoint(store, run, &mut publish)?;
    last = Instant::now();

    let mut indexes = IndexCache::default();
    let mut batch = Vec::with_capacity(PAIRS_PER_COMMIT);
    let comparison = (|| {
        for (index, a) in analyses.iter().enumerate() {
            for b in &analyses[index + 1..] {
                check_stop(stopped)?;
                if !store.has_pair(run, a.video.id, b.video.id)? {
                    let overlaps = match store.find_pair(run, a.video.id, b.video.id)? {
                        Some(overlaps) => overlaps,
                        None => compare(store, &mut indexes, a, b, run.minimum, stopped)?,
                    };
                    batch.push(PairWrite {
                        a: a.video.id,
                        b: b.video.id,
                        overlaps,
                    });
                }
                if batch.len() >= PAIRS_PER_COMMIT {
                    save_batch(store, run, &mut batch)?;
                }
                if last.elapsed() >= UPDATE_INTERVAL {
                    save_batch(store, run, &mut batch)?;
                    checkpoint(store, run, &mut publish)?;
                    last = Instant::now();
                }
            }
        }
        Ok::<(), Failure>(())
    })();
    save_batch(store, run, &mut batch)?;
    comparison?;
    // Never finalize a cached result if a source or mount vanished during this run.
    for (path, identity) in inventory {
        check_stop(stopped)?;
        identity
            .verify(&path)
            .map_err(|error| file_error(run, &path, error, stopped))?;
    }
    checkpoint(store, run, &mut publish)?;
    check_stop(stopped)
}

fn save_batch(store: &Store, run: &mut Run, pairs: &mut Vec<PairWrite>) -> Result<(), Failure> {
    if !pairs.is_empty() {
        store.save_pairs(run, pairs)?;
        run.done += pairs.len();
        pairs.clear();
    }
    Ok(())
}

fn checkpoint(
    store: &Store,
    run: &Run,
    publish: &mut impl FnMut(&Run, Option<ScanResult>),
) -> Result<(), Failure> {
    store.set_progress(run)?;
    publish(run, Some(store.result(run)?));
    mounts(run)?;
    Ok(())
}

fn check_media_error(run: &Run, path: &Path, error: &str) -> Result<(), Failure> {
    mounts(run)?;
    if error.contains("を起動できません") {
        return Err(Failure::Failed(error.to_owned()));
    }
    // FFmpeg reports OS read failures in stderr even when the mount itself is still present.
    let diagnostic = error.to_ascii_lowercase();
    let connection_failed = [
        "input/output error",
        "timed out",
        "connection reset",
        "connection aborted",
        "not connected",
        "network is down",
        "network is unreachable",
        "host is down",
        "stale file handle",
        "device not configured",
        "broken pipe",
        "resource temporarily unavailable",
    ]
    .iter()
    .any(|reason| diagnostic.contains(reason));
    if connection_failed {
        let message = format!("{}: {error}", path.display());
        return Err(if network_source(run, path) {
            Failure::Disconnected(message)
        } else {
            Failure::Waiting(message)
        });
    }
    if diagnostic.contains("permission denied") || diagnostic.contains("no such file or directory")
    {
        return Err(Failure::Waiting(format!("{}: {error}", path.display())));
    }
    Ok(())
}

fn analyze(
    store: &Store,
    run: &Run,
    path: &Path,
    identity: &FileIdentity,
    stopped: &impl Fn() -> bool,
) -> Result<Option<Analysis>, Failure> {
    let digest =
        scan::digest(path, stopped).map_err(|error| file_error(run, path, error, stopped))?;
    if let Some(mut cached) = store.find_content(&digest)? {
        check_stop(stopped)?;
        identity
            .verify(path)
            .map_err(|error| file_error(run, path, error, stopped))?;
        let frames = store.frames(cached.video.id)?;
        cached.video.path = path.to_path_buf();
        cached.video.name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        cached.video.identity = identity.clone();
        return Ok(Some(store.save_analysis(
            run,
            &cached.video,
            &digest,
            &frames,
            None,
        )?));
    }
    let probed = media::probe_for_search(path, stopped);
    check_stop(stopped)?;
    identity
        .verify(path)
        .map_err(|error| file_error(run, path, error, stopped))?;
    let video = match probed {
        Ok(video) => video,
        Err(error) => {
            check_media_error(run, path, &error)?;
            store.warn(run, &format!("{}: {error}", path.display()))?;
            return Ok(None);
        }
    };

    let fingerprints = scan::fingerprints(&video, stopped);
    check_stop(stopped)?;
    identity
        .verify(path)
        .map_err(|error| file_error(run, path, error, stopped))?;
    let (frames, warning) = match fingerprints {
        Ok(frames) => (frames, None),
        Err(error) => {
            check_media_error(run, path, &error)?;
            (Vec::new(), Some(format!("{}: {error}", path.display())))
        }
    };
    Ok(Some(store.save_analysis(
        run,
        &video,
        &digest,
        &frames,
        warning.as_deref(),
    )?))
}

#[derive(Default)]
struct IndexCache {
    entries: VecDeque<(usize, Arc<FrameIndex>, usize)>,
    bytes: usize,
}

impl IndexCache {
    fn get(&mut self, store: &Store, id: usize) -> Result<Arc<FrameIndex>, Failure> {
        if let Some(position) = self.entries.iter().position(|(key, _, _)| *key == id) {
            let entry = self.entries.remove(position).expect("known position");
            let index = Arc::clone(&entry.1);
            self.entries.push_back(entry);
            return Ok(index);
        }
        let index = Arc::new(FrameIndex::from_bytes(&store.frames(id)?)?);
        let bytes = index.size();
        if bytes <= INDEX_CACHE_LIMIT {
            while self.bytes + bytes > INDEX_CACHE_LIMIT {
                if let Some((_, _, evicted)) = self.entries.pop_front() {
                    self.bytes -= evicted;
                }
            }
            self.entries.push_back((id, Arc::clone(&index), bytes));
            self.bytes += bytes;
        }
        Ok(index)
    }
}

fn compare(
    store: &Store,
    indexes: &mut IndexCache,
    a: &Analysis,
    b: &Analysis,
    minimum: f64,
    stopped: &impl Fn() -> bool,
) -> Result<Vec<Overlap>, Failure> {
    let pair = |video: &Video| (video.id, video.duration);
    if a.digest == b.digest {
        return Ok(vec![Overlap {
            a: a.video.id,
            b: b.video.id,
            a_start: 0.0,
            b_start: 0.0,
            duration: a.video.duration.min(b.video.duration),
            kind: MatchKind::Exact,
        }]);
    }
    let a_index = indexes.get(store, a.video.id)?;
    let b_index = indexes.get(store, b.video.id)?;
    scan::find_overlaps(
        &a_index,
        &b_index,
        pair(&a.video),
        pair(&b.video),
        minimum,
        stopped,
    )
    .ok_or(Failure::Interrupted)
}

#[cfg(test)]
pub(crate) fn test_scan(database_dir: &Path, folder: &Path, minimum: f64) -> ScanResult {
    let store = Store::open(&database_dir.join("search.sqlite3")).unwrap();
    let mut run = store
        .start(&[folder.to_path_buf()], minimum, None, BTreeMap::new())
        .unwrap();
    process(&store, &mut run, &|| false, |_, _| {}).unwrap();
    store.result(&run).unwrap()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn stopping_during_tool_checks_interrupts_before_walking() {
        let fixture = tempfile::tempdir().unwrap();
        let store = Store::open(&fixture.path().join("search.sqlite3")).unwrap();
        let mut run = store
            .start(&[fixture.path().into()], 1.0, None, BTreeMap::new())
            .unwrap();
        let started = Cell::new(false);
        let result = process(&store, &mut run, &|| started.replace(true), |_, _| {
            panic!("search started walking after a stop request")
        });
        assert!(matches!(result, Err(Failure::Interrupted)));
    }

    #[test]
    fn a_dialog_can_only_stop_the_search_attempt_it_opened_for() {
        if media::check_tools().is_err() {
            return;
        }
        let app_data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let search = Search::open(app_data.path().join("search.sqlite3")).unwrap();
        let run = search.start(&[folder.path().into()], 1.0, None).unwrap();
        let first = search.snapshot(None).unwrap().running_attempt.unwrap();
        assert!(search.pause(Some(first)).unwrap());
        search.work(run);
        assert!(search.snapshot(None).unwrap().phase == Phase::Paused);

        let resumed = search.resume().unwrap();
        let second = search.snapshot(None).unwrap().running_attempt.unwrap();
        assert_ne!(second, first);
        assert!(!search.cancel(Some(first)).unwrap());
        assert!(!search.pause(Some(first)).unwrap());
        assert_eq!(search.snapshot(None).unwrap().running_attempt, Some(second));
        search.work(resumed);

        assert!(!search.cancel(Some(second)).unwrap());
        assert!(search.snapshot(None).unwrap().phase == Phase::Complete);
    }

    #[test]
    fn opens_paused_and_preserves_the_previous_empty_result_on_cancel() {
        if media::check_tools().is_err() {
            return;
        }
        let app_data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let database = app_data.path().join("search.sqlite3");
        let folders = [folder.path().canonicalize().unwrap()];
        let search = Search::open(database.clone()).unwrap();
        assert!(Search::open(database.clone()).is_err());

        search.work(search.start(&folders, 1.0, None).unwrap());
        let complete = search.snapshot(None).unwrap();
        assert!(complete.phase == Phase::Complete);
        assert!(complete.result.matches.is_empty());
        assert!(complete.completed_at.is_some());

        let pending = search.start(&folders, 2.0, None).unwrap();
        assert!(search.complete_result().is_err());
        search.pause(None).unwrap();
        search.work(pending);
        drop(search);

        let reopened = Search::open(database.clone()).unwrap();
        let paused = reopened.snapshot(None).unwrap();
        assert!(paused.phase == Phase::Paused);
        assert_eq!(paused.minimum, Some(2.0));
        assert!(reopened.snapshot(Some(paused.revision)).is_none());
        reopened.cancel(None).unwrap();
        let restored = reopened.snapshot(None).unwrap();
        assert!(restored.phase == Phase::Complete);
        assert_eq!(restored.completed_at, complete.completed_at);
        assert_eq!(restored.minimum, complete.minimum);

        reopened.start(&folders, 3.0, None).unwrap();
        reopened.cancel(None).unwrap();
        assert!(reopened.snapshot(None).unwrap().phase == Phase::Cancelling);
        drop(reopened);
        let restored = Search::open(database).unwrap().snapshot(None).unwrap();
        assert!(restored.phase == Phase::Complete);
        assert!(restored.result.matches.is_empty());
    }

    #[test]
    fn an_unmounted_child_volume_is_kept_pending_even_if_its_directory_exists() {
        if media::check_tools().is_err() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().canonicalize().unwrap();
        let empty_mountpoint = folder.join("shared");
        fs::create_dir(&empty_mountpoint).unwrap();
        let database = folder.join("search.sqlite3");
        let store = Store::open(&database).unwrap();
        let run = store
            .start(
                &[folder],
                1.0,
                Some(vec![None]),
                BTreeMap::from([(empty_mountpoint, "saved network volume".into())]),
            )
            .unwrap();
        drop(store);

        let search = Search::open(database).unwrap();
        assert!(search.resume_if_connected().is_none());
        search.work(search.resume().unwrap());
        assert!(search.snapshot(None).unwrap().phase == Phase::Waiting);
        assert!(search.resume_if_connected().is_none());
        assert_eq!(search.state().run.as_ref().unwrap().id, run.id);
        assert!(search.complete_result().is_err());
    }

    #[test]
    fn resumes_saved_work_and_handles_added_replaced_and_deleted_sources() {
        if media::check_tools().is_err() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let database = fixture.path().join("search.sqlite3");
        let folder = fixture.path().canonicalize().unwrap().join("media");
        fs::create_dir(&folder).unwrap();
        let a = folder.join("a.mp4");
        let b = folder.join("b.mp4");
        let c = folder.join("c.mp4");
        let d = folder.join("d.mp4");
        let output = media::ffmpeg()
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=24:duration=1",
                "-c:v",
                "libx264",
            ])
            .arg(&a)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        fs::copy(&a, &b).unwrap();
        fs::copy(&a, &c).unwrap();

        let store = Store::open(&database).unwrap();
        let mut run = store
            .start(std::slice::from_ref(&folder), 2.0, None, BTreeMap::new())
            .unwrap();
        let stop = Cell::new(false);
        let paused = process(&store, &mut run, &|| stop.get(), |run, _| {
            if run.stage == Stage::Comparing {
                stop.set(true);
            }
        });
        assert!(matches!(paused, Err(Failure::Interrupted)));
        assert_eq!(run.stage, Stage::Comparing);
        let ready = store.result(&run).unwrap();
        assert_eq!(ready.videos.len(), 3);
        let a_id = ready.videos[0].id;
        let b_id = ready.videos[1].id;
        let c_id = ready.videos[2].id;
        store
            .save_pairs(
                &run,
                &[PairWrite {
                    a: a_id,
                    b: b_id,
                    overlaps: vec![Overlap {
                        a: a_id,
                        b: b_id,
                        a_start: 0.0,
                        b_start: 0.0,
                        duration: 1.0,
                        kind: MatchKind::Exact,
                    }],
                }],
            )
            .unwrap();
        run.done = 1;
        store.set_progress(&run).unwrap();
        drop(store);

        let search = Search::open(database.clone()).unwrap();
        let resumed = search.snapshot(None).unwrap();
        assert!(resumed.phase == Phase::Paused);
        assert_eq!((resumed.done, resumed.total), (1, 3));
        assert_eq!(resumed.result.matches.len(), 1);
        assert!(search.complete_result().is_err());

        let disconnected = fixture.path().join("disconnected");
        fs::rename(&folder, &disconnected).unwrap();
        search.work(search.resume().unwrap());
        let waiting = search.snapshot(None).unwrap();
        assert!(waiting.phase == Phase::Waiting);
        assert_eq!(waiting.result.matches.len(), 1);

        fs::rename(disconnected, &folder).unwrap();
        fs::remove_file(&c).unwrap();
        fs::copy(&a, &d).unwrap();
        search.work(search.resume().unwrap());
        let result = search.complete_result().unwrap();
        assert_eq!(result.videos.len(), 3);
        assert_eq!(result.matches.len(), 3);
        assert_eq!((result.matches[0].a, result.matches[0].b), (a_id, b_id));
        assert!(result.videos.iter().all(|video| video.id != c_id));

        // A replacement with different bytes must invalidate pairs even if it has the same size.
        let bytes = vec![0; fs::metadata(&b).unwrap().len() as usize];
        fs::write(&b, bytes).unwrap();
        search.work(
            search
                .start(std::slice::from_ref(&folder), 2.0, None)
                .unwrap(),
        );
        let result = search.complete_result().unwrap();
        assert_eq!(result.videos.len(), 2);
        assert_eq!(result.matches.len(), 1);
        assert!(result.videos.iter().all(|video| video.id != b_id));
        assert!(!result.warnings.is_empty());

        drop(search);
        let restored = Search::open(database).unwrap();
        assert_eq!(restored.complete_result().unwrap().matches.len(), 1);
    }
}
