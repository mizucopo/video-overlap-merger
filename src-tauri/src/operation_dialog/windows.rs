use std::{ptr, sync::Mutex};

use tauri::{WebviewWindow, async_runtime::spawn_blocking};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::{
            Controls::{
                TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_CANCEL_BUTTON,
                TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER, TDF_POSITION_RELATIVE_TO_WINDOW,
                TDM_CLICK_BUTTON, TDN_TIMER, TaskDialogIndirect,
            },
            WindowsAndMessaging::{IDCANCEL, PostMessageW},
        },
    },
    core::w,
};

use super::{Action, Operation};

const PAUSE: i32 = 101;
const STOP: i32 = 102;

fn action(operation: Operation, button: i32) -> Option<Action> {
    match button {
        PAUSE if matches!(operation, Operation::Search) => Some(Action::Pause),
        STOP => Some(Action::Cancel),
        _ => None,
    }
}

unsafe extern "system" fn poll<F: Fn() -> bool>(
    dialog: HWND,
    notification: u32,
    _: WPARAM,
    _: LPARAM,
    data: isize,
) -> i32 {
    if notification == TDN_TIMER as u32 {
        // TaskDialogIndirect calls us synchronously while the activity check is borrowed.
        let active = unsafe { &*(data as *const F) };
        if !std::panic::catch_unwind(std::panic::AssertUnwindSafe(active)).unwrap_or(false) {
            // Dismiss without applying a choice to a finished or superseded operation.
            unsafe { PostMessageW(dialog, TDM_CLICK_BUTTON as u32, IDCANCEL as usize, 0) };
        }
    }
    0
}

fn show<F: Fn() -> bool>(
    parent: HWND,
    operation: Operation,
    active: &F,
) -> Result<Option<Action>, String> {
    let (title, message) = operation.text();
    let message = message.encode_utf16().chain([0]).collect::<Vec<_>>();
    let title = title.encode_utf16().chain([0]).collect::<Vec<_>>();
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: PAUSE,
            pszButtonText: w!("一時停止"),
        },
        TASKDIALOG_BUTTON {
            nButtonID: STOP,
            pszButtonText: w!("中止"),
        },
    ];
    let choices = match operation {
        Operation::Search => &buttons[..],
        Operation::Export => &buttons[1..],
    };
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: parent,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION
            | TDF_CALLBACK_TIMER
            | TDF_POSITION_RELATIVE_TO_WINDOW,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: w!("Video Overlap Merger"),
        pszMainInstruction: title.as_ptr(),
        pszContent: message.as_ptr(),
        cButtons: choices.len() as u32,
        pButtons: choices.as_ptr(),
        nDefaultButton: IDCANCEL,
        pfCallback: Some(poll::<F>),
        lpCallbackData: ptr::from_ref(active) as isize,
        ..Default::default()
    };
    let mut button = IDCANCEL;
    // All pointers in the configuration stay live until the modal call returns.
    let status =
        unsafe { TaskDialogIndirect(&config, &mut button, ptr::null_mut(), ptr::null_mut()) };
    if status < 0 {
        return Err(format!("ダイアログを表示できません。HRESULT {status:#x}"));
    }
    Ok(action(operation, button))
}

pub(crate) async fn choose(
    window: WebviewWindow,
    operation: Operation,
    active: impl Fn() -> bool + Send + 'static,
    accept: impl FnOnce(&Action) -> bool + Send + 'static,
) -> Result<Option<Action>, String> {
    static OPEN: Mutex<()> = Mutex::new(());
    // Keep the Tauri event loop available during the native modal message loop.
    spawn_blocking(move || {
        let Ok(_open) = OPEN.try_lock() else {
            return Ok(None);
        };
        if !active() {
            return Ok(None);
        }
        let parent = window.hwnd().map_err(|error| error.to_string())?;
        let selected = show(parent.0, operation, &active)?;
        Ok(selected.filter(|choice| active() && accept(choice)))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[test]
fn only_explicit_actions_interrupt_the_active_operation() {
    for operation in [Operation::Search, Operation::Export] {
        assert!(action(operation, IDCANCEL).is_none());
        assert!(matches!(action(operation, STOP), Some(Action::Cancel)));
    }
    assert!(matches!(
        action(Operation::Search, PAUSE),
        Some(Action::Pause)
    ));
    assert!(action(Operation::Export, PAUSE).is_none());
}
