//! Reloads the page when WebKitGTK's web process dies.
//!
//! The page runs in a process of its own. When that crashes, Obtainintosh
//! keeps running, but its window shows the last picture and ignores all input.
//! A reload starts a new process, and the page then reads the stored programs
//! and checks them, as it does at launch. So a program saved just before the
//! crash is listed, and nothing that was already done is repeated.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use tauri::{Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use webkit2gtk::WebViewExt;

/// How many crashes within `CRASH_PERIOD` are answered with a reload. A page
/// that crashes as soon as it loads would otherwise reload forever.
const MAX_RELOADS: usize = 3;
const CRASH_PERIOD: Duration = Duration::from_secs(60);

/// Reloads the page of `window` whenever its web process dies, and asks first
/// once that keeps happening.
pub(crate) fn watch(window: &WebviewWindow) -> tauri::Result<()> {
    let crashed = window.clone();
    window.with_webview(move |webview| {
        let crashes = RefCell::new(RecentCrashes::default());
        webview
            .inner()
            .connect_web_process_terminated(move |view, reason| {
                log::error!("The web process ended: {reason:?}");
                match crashes.borrow_mut().record(Instant::now()) {
                    Response::Reload => view.reload(),
                    Response::Ask => ask_to_reload(&crashed),
                }
            });
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Response {
    Reload,
    Ask,
}

/// The crashes of the last `CRASH_PERIOD`.
#[derive(Default)]
struct RecentCrashes(Vec<Instant>);

impl RecentCrashes {
    fn record(&mut self, now: Instant) -> Response {
        self.0
            .retain(|crash| now.duration_since(*crash) < CRASH_PERIOD);
        self.0.push(now);

        if self.0.len() > MAX_RELOADS {
            Response::Ask
        } else {
            Response::Reload
        }
    }
}

/// A native dialog, because the page cannot show one.
fn ask_to_reload(window: &WebviewWindow) {
    let window = window.clone();
    window
        .dialog()
        .message(
            "The window crashed several times within a minute. \
             Your list of programs is saved.",
        )
        // GTK shows the title as the dialog's heading, too.
        .title("Obtainintosh keeps crashing")
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Reload Window".into(),
            "Quit".into(),
        ))
        .parent(&window)
        .show(move |reload| {
            if !reload {
                window.app_handle().exit(0);
                return;
            }

            if let Err(error) = window.reload() {
                log::error!("Failed to reload the window: {error}");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn responses(seconds: &[u64]) -> Vec<Response> {
        let start = Instant::now();
        let mut crashes = RecentCrashes::default();
        seconds
            .iter()
            .map(|second| crashes.record(start + Duration::from_secs(*second)))
            .collect()
    }

    #[test]
    fn stops_reloading_a_page_that_keeps_crashing() {
        use Response::{Ask, Reload};

        // The fifth crash follows a reload the user asked for.
        assert_eq!(
            responses(&[0, 1, 2, 3, 4]),
            [Reload, Reload, Reload, Ask, Ask]
        );
    }

    #[test]
    fn reloads_after_crashes_that_are_far_apart() {
        assert!(responses(&[0, 30, 60, 90, 120, 150])
            .iter()
            .all(|response| *response == Response::Reload));
    }
}
