//! Messages of the system, for what happens while the player looks elsewhere.

use crate::state::{Main, Tab};
use rune::AppHandle;
use rune_notify::{Identity, Notification};
use sctoolbox_core::settings;
use sctoolbox_ui::i18n::t;

/// Ids of messages about localizations begin so; a click opens their dialog.
const LOCALIZATION: &str = "localization-";

/// Once, before the first [`show`].
pub fn start(handle: AppHandle<Main>) {
    if rune::is_headless() {
        return;
    }
    let mut identity = Identity::new(app_id().unwrap_or_else(|| crate::ID.into()), t::common::app_name());
    match icon() {
        Ok(icon) => identity = identity.icon(icon),
        Err(error) => tracing::warn!("messages have no picture: {error:#}"),
    }
    // The Store's package has its name registered already.
    let packaged = sctoolbox_elevate::is_packaged();
    let named = if packaged { rune_notify::adopt(&identity) } else { rune_notify::register(&identity) };
    if let Err(error) = named {
        tracing::warn!("no messages of the system: {error}");
    }
    rune_notify::on_click(move |click| {
        match click.activation_token() {
            Some(token) => handle.activate(token),
            None => rune_notify::bring_to_front(),
        }
        if click.id.starts_with(LOCALIZATION) {
            handle.update(|app, _| app.show_localization());
        }
    });
}

/// Whether the system took it. A later one with the same id replaces it.
pub fn show(id: &str, title: &str, body: &str) -> bool {
    !rune::is_headless() && rune_notify::post(&Notification::new(id, title).body(body))
}

/// The system wants a file.
fn icon() -> anyhow::Result<std::path::PathBuf> {
    let path = settings::folder().ok_or_else(|| anyhow::anyhow!("no folder"))?.join("icon.png");
    let picture = include_bytes!("../../../assets/app_logo.png");
    if std::fs::metadata(&path).is_ok_and(|file| file.len() == picture.len() as u64) {
        return Ok(path);
    }
    sctoolbox_core::files::write_atomic(&path, picture)?;
    Ok(path)
}

/// The name the Store's package is registered under.
#[cfg(windows)]
fn app_id() -> Option<String> {
    use windows::Win32::Storage::Packaging::Appx::GetCurrentApplicationUserModelId;
    use windows::core::PWSTR;
    let mut name = [0u16; 130];
    let mut length = name.len() as u32;
    // SAFETY: `name` has room for `length` units and outlives the call.
    let result = unsafe { GetCurrentApplicationUserModelId(&mut length, Some(PWSTR(name.as_mut_ptr()))) };
    result.is_ok().then(|| String::from_utf16_lossy(&name[..(length as usize).saturating_sub(1)]))
}

#[cfg(not(windows))]
fn app_id() -> Option<String> {
    None
}

impl Main {
    /// Says what is new with the localizations, each thing once a run.
    pub fn tell_news(&mut self, news: Vec<(&'static str, String, String)>) {
        for (kind, title, body) in news {
            if self.told.insert(body.clone()) {
                show(&format!("{LOCALIZATION}{kind}"), &title, &body);
            }
        }
    }

    fn show_localization(&mut self) {
        if !self.localization.open {
            self.open(Tab::Home);
            self.open_localization();
        }
    }
}
