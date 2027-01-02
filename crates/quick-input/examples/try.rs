//! Quick input without the app and the game: a window that stands for the
//! chat, and answers with the text in brackets. Named `StarCitizen.exe` it is
//! the game to us. Prints what happens; ends with the window.
//!
//! `cargo run -p sctoolbox-quick-input --example try [anywhere] [stay] [fail] [capture]`

#[cfg(not(windows))]
fn main() {
    println!("only for Windows");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use sctoolbox_quick_input::{Config, Event, Hotkey, capture, send, show_message, start, stop};
    use std::io::Write;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    let wants = |what: &str| std::env::args().any(|arg| arg == what);
    let say = |what: String| {
        println!("{what}");
        let _ = std::io::stdout().flush();
    };
    let config = Config {
        hotkey: Hotkey::default(),
        game_only: !wants("anywhere"),
        open_chat: !wants("stay"),
        send: true,
        reopen_chat: wants("stay"),
        position: None,
        hint: "Enter 发送 · Esc 取消 · 拖动空白处移动".into(),
        sending: "正在发送…".into(),
    };
    let fail = wants("fail");
    start(config, move |event| {
        say(format!("{event:?}"));
        match event {
            Event::Submit { id, .. } if fail => {
                show_message(id, "以下字符无法转换，将替换为空格：😀".into(), true, false)
            }
            Event::Submit { id, text } => send(id, format!("[{text}]")),
            _ => {}
        }
    })?;
    if wants("capture") {
        capture();
    }
    unsafe {
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL) as u32);
        let chat = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!("Chat"),
            style,
            40,
            40,
            700,
            300,
            None,
            None,
            None,
            None,
        )?;
        let _ = SetForegroundWindow(chat);
        let _ = SetFocus(Some(chat));
        let mut msg = MSG::default();
        let mut last = String::new();
        SetTimer(Some(chat), 1, 200, None);
        while IsWindow(Some(chat)).as_bool() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message != WM_TIMER {
                let _ = TranslateMessage(&msg);
            }
            DispatchMessageW(&msg);
            let mut text = [0; 4096];
            let length = GetWindowTextW(chat, &mut text).max(0) as usize;
            let text = String::from_utf16_lossy(&text[..length]);
            if text != last {
                say(format!("chat: {text:?}"));
                last = text;
            }
        }
    }
    stop();
    Ok(())
}
