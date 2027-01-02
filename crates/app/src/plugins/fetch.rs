//! A plugin's download as the cards show it: how far it is, and the way to end
//! it.

use crate::state::{Main, Page};
use rune::{El, Tx, row};
use sctoolbox_core::files;
use sctoolbox_plugins::download::Progress;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, SMALL};
use sctoolbox_ui::widgets::{self, Action, line};
use std::sync::Arc;
use std::time::Duration;

/// How often a download is drawn anew.
const OFTEN: Duration = Duration::from_millis(100);

impl Main {
    /// Draws the window again while something of it changes. Ends with what
    /// fetches: that has the other handle.
    pub(super) fn watch_download(&self, progress: &Arc<Progress>) {
        let Some(handle) = self.handle.clone() else { return };
        let progress = Arc::downgrade(progress);
        std::thread::spawn(move || {
            let mut drawn = (0, 0);
            while let Some(progress) = progress.upgrade() {
                let now = progress.bytes();
                drop(progress);
                if now != drawn {
                    drawn = now;
                    handle.update(|_, _| ());
                }
                std::thread::sleep(OFTEN);
            }
        });
    }
}

/// In place of what there is to press, while something is done with the plugin.
pub(super) fn working(app: &Main, page: &Page, id: &str) -> Option<El> {
    let progress = app.plugins.busy.get(id)?;
    let (done, total) = progress.bytes();
    let frame = row().key("busy").w_full().h(32.0).center_y().gap(8.0);
    // Before and after the download itself.
    if total == 0 || done == total || progress.is_cancelled() {
        return Some(frame.justify_end().child(row().w(56.0).center().child(widgets::busy(page.k, 20.0))));
    }
    let bar = widgets::progress(page.k, progress.share()).grow(1.0).min_w(0.0);
    let text = format!("{} / {}", files::size(done), files::size(total));
    let own = progress.clone();
    let cancel = move |_: &mut Main, _: &mut Tx| own.cancel();
    let cancel = Action::new("cancel", t::common::cancel(), cancel).small().build(page.k);
    let text = line(text, SMALL, theme::muted()).key("amount").shrink_by(0.0);
    Some(frame.child(bar).child(text).child(cancel.shrink_by(0.0)))
}
