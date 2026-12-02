use std::{cell::Cell, rc::Rc};

use gtk::{
    HeaderBar, MessageDialog, MessageType, ResponseType, WindowPosition,
    gdk::keys::constants::Escape, glib::Propagation, prelude::*,
};

use super::{Action, Operation};

pub(super) fn show(
    window: &tauri::WebviewWindow,
    operation: Operation,
    respond: impl FnOnce(Option<Action>) + 'static,
) -> Result<impl FnOnce() + 'static, String> {
    let parent = window.gtk_window().map_err(|error| error.to_string())?;
    let (title, message) = operation.text();
    let dialog = MessageDialog::builder()
        .title(title)
        .transient_for(&parent)
        .modal(true)
        .destroy_with_parent(true)
        .window_position(WindowPosition::CenterOnParent)
        .resizable(false)
        .use_header_bar(0)
        .message_type(MessageType::Question)
        .text(message)
        .build();

    // Use GTK's close button even on desktops without window-manager decorations.
    let titlebar = HeaderBar::builder()
        .title(title)
        .show_close_button(true)
        .decoration_layout(":close")
        .build();
    dialog.set_titlebar(Some(&titlebar));
    titlebar.show();

    const PAUSE: ResponseType = ResponseType::Other(1);
    const CANCEL: ResponseType = ResponseType::Other(2);
    if matches!(operation, Operation::Search) {
        dialog.add_button("一時停止", PAUSE);
    }
    dialog.add_button("中止", CANCEL);
    // GTK otherwise focuses the first action, where Return activates it.
    dialog.set_default(None::<&gtk::Widget>);
    let message_area = dialog.message_area();
    message_area.set_can_focus(true);
    dialog.set_focus(Some(&message_area));

    // Consume GTK's Escape keydown binding and close only when the key is released.
    dialog.connect_key_press_event(|_, event| (event.keyval() == Escape).into());
    dialog.connect_key_release_event(|dialog, event| {
        if event.keyval() == Escape {
            dialog.close();
            Propagation::Stop
        } else {
            Propagation::Proceed
        }
    });

    let respond = Rc::new(Cell::new(Some(respond)));
    let on_response = Rc::clone(&respond);
    dialog.connect_response(move |dialog, response| {
        if let Some(respond) = on_response.take() {
            let action = match response {
                PAUSE => Some(Action::Pause),
                CANCEL => Some(Action::Cancel),
                _ => None,
            };
            if action.is_some() {
                dialog.close();
            }
            respond(action);
        }
    });
    dialog.connect_destroy(move |_| {
        if let Some(respond) = respond.take() {
            respond(None);
        }
    });

    dialog.show();
    let dialog = dialog.downgrade();
    Ok(move || {
        if let Some(dialog) = dialog.upgrade() {
            dialog.close();
        }
    })
}
