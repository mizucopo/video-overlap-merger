use std::cell::Cell;

use block2::RcBlock;
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSModalResponse, NSWindow};
use objc2_foundation::NSString;
use tauri::WebviewWindow;

use super::{Action, Operation};

pub(super) fn show(
    window: &WebviewWindow,
    operation: Operation,
    respond: impl FnOnce(Option<Action>) + 'static,
) -> Result<impl FnOnce() + 'static, String> {
    let main = MainThreadMarker::new().ok_or("ダイアログを表示できません。")?;
    let raw = window.ns_window().map_err(|error| error.to_string())?;
    // Tauri supplies this live NSWindow pointer on the AppKit thread.
    let parent = unsafe { Retained::retain(raw.cast::<NSWindow>()) }
        .ok_or("ダイアログの親ウィンドウがありません。")?;
    if parent.attachedSheet().is_some() {
        return Err("別のダイアログが開いています。".into());
    }

    let alert = NSAlert::new(main);
    let (title, message) = operation.text();
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    // An AppKit alert sheet has no close button. Only its safe button gets a key equivalent.
    let dismiss = alert.addButtonWithTitle(&NSString::from_str("キャンセル"));
    dismiss.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    let can_pause = matches!(operation, Operation::Search);
    if can_pause {
        alert.addButtonWithTitle(&NSString::from_str("一時停止"));
    }
    alert.addButtonWithTitle(&NSString::from_str("中止"));
    let respond = Cell::new(Some(respond));
    let completion = RcBlock::new(move |code: NSModalResponse| {
        let action = match code - NSAlertFirstButtonReturn {
            1 if can_pause => Some(Action::Pause),
            1 | 2 => Some(Action::Cancel),
            _ => None,
        };
        if let Some(respond) = respond.take() {
            respond(action);
        }
    });
    alert.beginSheetModalForWindow_completionHandler(&parent, Some(&completion));
    let sheet = alert.window();
    Ok(move || {
        if parent.attachedSheet().is_some_and(|active| active == sheet) {
            parent.endSheet(&sheet);
        }
    })
}
