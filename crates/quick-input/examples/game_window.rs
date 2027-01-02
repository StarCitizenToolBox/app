//! A window on X11 that passes for the game's, to try what lies over it:
//!
//! ```sh
//! DISPLAY=:97 cargo run -p sctoolbox-quick-input --example game_window -- 100 60 1280 720
//! ```
//!
//! For a server without a window manager, such as Xvfb: it says itself which
//! window is in front. It reads `front`, `behind`, `gone` and `move x y w h`
//! from its input, and prints what the finder makes of it.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use rune_x11::xproto::{ConfigureWindowAux, CreateWindowAux, PropMode, WindowClass};
    use sctoolbox_quick_input::game::Finder;

    let place: Vec<i32> = std::env::args().skip(1).map_while(|number| number.parse().ok()).collect();
    let &[x, y, width, height] = place.as_slice() else { return Err("x y width height".into()) };
    let (connection, screen) = rune_x11::connect(None)?;
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id()?;
    let look = CreateWindowAux::new().background_pixel(0x0020_3A55);
    let size = (width as u16, height as u16);
    connection.create_window(
        0,
        window,
        root,
        x as i16,
        y as i16,
        size.0,
        size.1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &look,
    )?;
    let atom = |name: &str| -> Result<u32, Box<dyn std::error::Error>> {
        Ok(connection.intern_atom(false, name.as_bytes())?.reply()?.atom)
    };
    let text = |name: &str, value: &[u8]| -> Result<(), Box<dyn std::error::Error>> {
        let (name, kind) = (atom(name)?, atom("STRING")?);
        connection.change_property(PropMode::REPLACE, window, name, kind, 8, value.len() as u32, value)?;
        Ok(())
    };
    text("WM_CLASS", b"starcitizen.exe\0starcitizen.exe\0")?;
    text("_NET_WM_NAME", b"Star Citizen ")?;
    connection.map_window(window)?;
    let windows = |name: &str, windows: &[u32]| -> Result<(), Box<dyn std::error::Error>> {
        let bytes: Vec<u8> = windows.iter().flat_map(|window| window.to_ne_bytes()).collect();
        let (name, kind) = (atom(name)?, atom("WINDOW")?);
        connection.change_property(PropMode::REPLACE, root, name, kind, 32, windows.len() as u32, &bytes)?;
        connection.sync()?;
        Ok(())
    };
    windows("_NET_CLIENT_LIST", &[window])?;
    windows("_NET_ACTIVE_WINDOW", &[window])?;
    // As if its screen were composed.
    connection.set_selection_owner(window, atom(&format!("_NET_WM_CM_S{screen}"))?, 0u32)?;
    connection.sync()?;
    let mut finder = Finder::default();
    println!("{:?}", finder.find());
    for line in std::io::stdin().lines() {
        let line = line?;
        match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["front"] => windows("_NET_ACTIVE_WINDOW", &[window])?,
            ["behind"] => windows("_NET_ACTIVE_WINDOW", &[root])?,
            ["gone"] => {
                windows("_NET_ACTIVE_WINDOW", &[])?;
                windows("_NET_CLIENT_LIST", &[])?;
            }
            ["move", x, y, width, height] => {
                let place = ConfigureWindowAux::new().x(x.parse()?).y(y.parse()?);
                connection.configure_window(window, &place.width(width.parse()?).height(height.parse()?))?;
                connection.sync()?;
            }
            _ => eprintln!("front, behind, gone, move x y w h"),
        }
        println!("{:?}", finder.find());
    }
    Ok(())
}
