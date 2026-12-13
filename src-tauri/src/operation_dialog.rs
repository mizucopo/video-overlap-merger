#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::choose;

#[cfg(unix)]
use std::{
    cell::RefCell,
    sync::{Arc, mpsc},
    time::Duration,
};

#[cfg(unix)]
use tauri::{WebviewWindow, async_runtime::spawn_blocking};

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Search,
    Export,
}

impl Operation {
    fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::Search => (
                "検索中",
                "検索を一時停止するか、中止できます。中止すると今回の途中結果を破棄し、前回の完了結果を保持します。",
            ),
            Self::Export => ("書き出し中", "動画の書き出しを中止できます。"),
        }
    }
}

pub(crate) enum Action {
    Pause,
    Cancel,
}

#[cfg(unix)]
struct OpenDialog {
    token: Arc<()>,
    close: Box<dyn FnOnce()>,
}

#[cfg(unix)]
thread_local! {
    static OPEN: RefCell<Option<OpenDialog>> = const { RefCell::new(None) };
}

#[cfg(unix)]
fn take_dialog(token: &Arc<()>) -> Option<OpenDialog> {
    OPEN.with_borrow_mut(|open| {
        if open
            .as_ref()
            .is_some_and(|open| Arc::ptr_eq(&open.token, token))
        {
            open.take()
        } else {
            None
        }
    })
}

#[cfg(unix)]
pub(crate) async fn choose(
    window: WebviewWindow,
    operation: Operation,
    active: impl Fn() -> bool + Send + 'static,
    accept: impl FnOnce(&Action) -> bool + Send + 'static,
) -> Result<Option<Action>, String> {
    spawn_blocking(move || {
        if !active() {
            return Ok(None);
        }
        let (send, receive) = mpsc::channel();
        let token = Arc::new(());
        let open_window = window.clone();
        let open_token = Arc::clone(&token);
        window
            .run_on_main_thread(move || {
                if OPEN.with_borrow(Option::is_some) {
                    let _ = send.send(Ok(None));
                    return;
                }
                let response = send.clone();
                let response_token = Arc::clone(&open_token);
                match platform::show(&open_window, operation, move |action| {
                    let action = action.filter(accept);
                    take_dialog(&response_token);
                    let _ = response.send(Ok(action));
                }) {
                    Ok(close) => OPEN.with_borrow_mut(|open| {
                        *open = Some(OpenDialog {
                            token: open_token,
                            close: Box::new(close),
                        });
                    }),
                    Err(error) => {
                        let _ = send.send(Err(error));
                    }
                }
            })
            .map_err(|error| error.to_string())?;

        loop {
            match receive.recv_timeout(Duration::from_millis(50)) {
                Ok(response) => return response,
                Err(mpsc::RecvTimeoutError::Timeout) if active() => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    window
                        .run_on_main_thread(move || {
                            if let Some(dialog) = take_dialog(&token) {
                                (dialog.close)();
                            }
                        })
                        .map_err(|error| error.to_string())?;
                    return receive.recv().map_err(|error| error.to_string())?;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    })
    .await
    .map_err(|error| error.to_string())?
}
