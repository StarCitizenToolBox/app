//! The game runs in Wine, which has its windows on X11: on Wayland that is
//! Xwayland, where the same questions work.

use super::{Area, GameWindow, Keys, is_title};
use rune_x11::XcbConn;
use rune_x11::xproto::{Atom, Window};
use std::time::{Duration, Instant};

/// After a failed connection.
const AGAIN: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Finder {
    display: Option<Display>,
    failed: Option<Instant>,
}

struct Display {
    connection: XcbConn,
    root: Window,
    screen: usize,
    clients: Atom,
    active: Atom,
    name: Atom,
    class: Atom,
    old_name: Atom,
}

impl Finder {
    pub fn find(&mut self) -> Option<GameWindow> {
        if self.display.is_none() && self.failed.is_none_or(|failed| failed.elapsed() > AGAIN) {
            self.display = Display::open();
            self.failed = self.display.is_none().then(Instant::now);
        }
        let display = self.display.as_ref()?;
        match display.find() {
            Some(found) => found,
            None => {
                // The X server ended, as Xwayland does without windows.
                (self.display, self.failed) = (None, Some(Instant::now()));
                None
            }
        }
    }
}

impl Finder {
    /// Whether a window may be transparent: on X11 only while some program
    /// composes the screen. Without, it would be black.
    pub fn blends(&mut self) -> bool {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return true;
        }
        let Some(Display { connection, screen, .. }) = &self.display else { return true };
        let owner = || {
            let name = format!("_NET_WM_CM_S{screen}");
            let name = connection.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom;
            Some(connection.get_selection_owner(name).ok()?.reply().ok()?.owner)
        };
        owner() != Some(0)
    }
}

impl Display {
    fn open() -> Option<Self> {
        let (connection, screen) = rune_x11::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        let atom = |name: &str| Some(connection.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom);
        let [clients, active, name] = ["_NET_CLIENT_LIST", "_NET_ACTIVE_WINDOW", "_NET_WM_NAME"].map(atom);
        let [class, old_name] = ["WM_CLASS", "WM_NAME"].map(atom);
        let (clients, active, name, class, old_name) = (clients?, active?, name?, class?, old_name?);
        Some(Self { connection, root, screen, clients, active, name, class, old_name })
    }

    fn property(&self, window: Window, name: Atom) -> Option<Vec<u8>> {
        const ANY: Atom = 0;
        let reply = self.connection.get_property(false, window, name, ANY, 0, 1024).ok()?.reply().ok()?;
        Some(reply.value)
    }

    fn windows(&self, name: Atom) -> Option<Vec<Window>> {
        let bytes = self.property(self.root, name)?;
        Some(bytes.as_chunks::<4>().0.iter().map(|four| Window::from_ne_bytes(*four)).collect())
    }

    /// `None` when the server is gone.
    fn find(&self) -> Option<Option<GameWindow>> {
        let (clients, active) = (self.windows(self.clients)?, self.windows(self.active)?);
        let active = active.first().copied().unwrap_or_default();
        let game = |window: &&Window| self.is_game(**window);
        let window = [active].iter().filter(|window| **window != 0).chain(&clients).find(game).copied();
        Some(window.and_then(|window| {
            let area = self.area(window)?;
            Some(GameWindow { area, front: window == active, monitor: self.monitor(area) })
        }))
    }

    /// By its class as well: a browser with the game's page has the same title.
    /// Wine's is the program, Steam's its number there.
    fn is_game(&self, window: Window) -> bool {
        let class = self.property(window, self.class).unwrap_or_default();
        let class = String::from_utf8_lossy(&class).to_lowercase();
        let wine = class.split('\0').any(|part| part == "starcitizen.exe" || part.starts_with("steam_app_"));
        let named = |name| self.property(window, name).is_some_and(|title| is_title(&String::from_utf8_lossy(&title)));
        wine && (named(self.name) || named(self.old_name))
    }

    fn area(&self, window: Window) -> Option<Area> {
        let size = self.connection.get_geometry(window).ok()?.reply().ok()?;
        let corner = self.connection.translate_coordinates(window, self.root, 0, 0).ok()?.reply().ok()?;
        let (width, height) = (size.width.into(), size.height.into());
        Some(Area { x: corner.dst_x.into(), y: corner.dst_y.into(), width, height })
    }

    fn monitor(&self, area: Area) -> Option<(String, Area)> {
        let monitors = self.connection.randr_get_monitors(self.root, true).ok()?.reply().ok()?.monitors;
        let all = monitors.into_iter().map(|monitor| {
            let (width, height) = (monitor.width.into(), monitor.height.into());
            (monitor.name, Area { x: monitor.x.into(), y: monitor.y.into(), width, height })
        });
        let (name, place) = all.max_by_key(|(_, place)| place.shared(area))?;
        let name = self.connection.get_atom_name(name).ok()?.reply().ok()?.name;
        Some((String::from_utf8_lossy(&name).into_owned(), place))
    }
}

/// The desktop's own shortcuts are used here instead.
pub struct Watch;

pub fn watch(_keys: Keys, _pressed: impl Fn() + Send + 'static) -> Option<Watch> {
    None
}
