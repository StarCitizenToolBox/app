use super::{Area, GameWindow, Keys, is_title};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, GetClientRect, GetForegroundWindow, GetWindowTextW, IsIconic, IsWindowVisible,
};
use windows::core::{PCWSTR, w};

const CLASS: PCWSTR = w!("CryENGINE");

#[derive(Default)]
pub struct Finder;

impl Finder {
    /// Whether a window may be transparent.
    pub fn blends(&mut self) -> bool {
        true
    }

    /// The one in front, or the first that isn't minimized.
    pub fn find(&mut self) -> Option<GameWindow> {
        let front = unsafe { GetForegroundWindow() };
        if let Some(area) = area(front).filter(|_| is_game(front)) {
            return Some(GameWindow { area, front: true, monitor: None });
        }
        let mut last = None;
        // Windows that come and go meanwhile must not keep this going.
        for _ in 0..64 {
            let window = unsafe { FindWindowExW(None, last, CLASS, None) }.ok()?;
            let seen = unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() };
            if let Some(area) = area(window).filter(|_| seen && is_game(window)) {
                return Some(GameWindow { area, front: false, monitor: None });
            }
            last = Some(window);
        }
        None
    }
}

fn is_game(window: HWND) -> bool {
    let (mut class, mut title) = ([0u16; 32], [0u16; 128]);
    let class = unsafe {
        let length = GetClassNameW(window, &mut class);
        String::from_utf16_lossy(&class[..usize::try_from(length).unwrap_or_default()])
    };
    if class != "CryENGINE" {
        return false;
    }
    let length = unsafe { GetWindowTextW(window, &mut title) };
    is_title(&String::from_utf16_lossy(&title[..usize::try_from(length).unwrap_or_default()]))
}

fn area(window: HWND) -> Option<Area> {
    if window.is_invalid() {
        return None;
    }
    let (mut rect, mut corner) = (RECT::default(), POINT::default());
    unsafe {
        GetClientRect(window, &mut rect).ok()?;
        ClientToScreen(window, &mut corner).ok().ok()?;
    }
    let area = Area { x: corner.x, y: corner.y, width: rect.right, height: rect.bottom };
    (area.width > 0 && area.height > 0).then_some(area)
}

/// Ends with it.
pub struct Watch(Arc<AtomicBool>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Calls `pressed` each time these keys go down while the game is in front. The
/// game turns registered hotkeys off for itself, so their state is looked at:
/// of these keys only, and only then. Nothing is kept from the game.
pub fn watch(keys: Keys, pressed: impl Fn() + Send + 'static) -> Option<Watch> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || {
            let mut held = true;
            while !stopped.load(Ordering::Relaxed) {
                if !is_game(unsafe { GetForegroundWindow() }) {
                    // What is down when the game comes to the front was for
                    // another window.
                    held = true;
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
                let down = |key: u16| unsafe { GetAsyncKeyState(i32::from(key)) } < 0;
                let now = down(keys.key)
                    && [(keys.ctrl, VK_CONTROL), (keys.alt, VK_MENU), (keys.shift, VK_SHIFT)]
                        .iter()
                        .all(|(wanted, key)| down(key.0) == *wanted);
                if now && !held {
                    pressed();
                }
                held = now;
                std::thread::sleep(Duration::from_millis(16));
            }
        })
        .ok()?;
    Some(Watch(stop))
}
