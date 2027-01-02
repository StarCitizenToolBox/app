//! A shortcut to the program on the desktop. Only Windows has one: elsewhere
//! what installs the program puts it into the menus.

use crate::edition;
use crate::state::Main;
use rune::Tx;
use sctoolbox_ui::i18n::t;

impl Main {
    pub fn make_shortcut(&mut self, _: &mut Tx) {
        // A packaged program can't be started by its file.
        if edition::is_store() {
            self.notice = Some(t::settings::shortcut_by_hand().into());
            self.run(show_apps, |_, shown, _| {
                if let Err(error) = shown {
                    tracing::warn!("apps not shown: {error:#}");
                }
            });
            return;
        }
        let name = edition::name();
        self.run(
            move || create(&name),
            |app, made, _| {
                app.notice = Some(match made {
                    Ok(()) => t::settings::shortcut_made().into(),
                    Err(error) => {
                        tracing::error!("no shortcut: {error:#}");
                        t::settings::shortcut_failed(format!("{error:#}"))
                    }
                });
            },
        );
    }
}

fn show_apps() -> anyhow::Result<()> {
    std::process::Command::new("explorer.exe").arg("shell:AppsFolder").spawn()?;
    Ok(())
}

#[cfg(windows)]
fn create(name: &str) -> anyhow::Result<()> {
    use std::path::PathBuf;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, IShellLinkW, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath, ShellLink,
    };
    use windows::core::{HSTRING, Interface};

    /// Ends what it began on this thread, after all objects are gone.
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: one for each `CoInitializeEx` that worked.
            unsafe { CoUninitialize() };
        }
    }

    let program = std::env::current_exe()?;
    // SAFETY: COM is there on this thread as long as `_com`; the texts live
    // through their calls, and the folder's name is freed once.
    unsafe {
        let _com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok().then_some(Com);
        let folder = SHGetKnownFolderPath(&FOLDERID_Desktop, KNOWN_FOLDER_FLAG(0), None)?;
        let desktop = folder.to_string();
        CoTaskMemFree(Some(folder.0.cast()));
        let file = PathBuf::from(desktop?).join(format!("{name}.lnk"));
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(program.as_path()))?;
        if let Some(folder) = program.parent() {
            link.SetWorkingDirectory(&HSTRING::from(folder))?;
        }
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(file.as_path()), true)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn create(_: &str) -> anyhow::Result<()> {
    anyhow::bail!("only Windows has shortcuts")
}
