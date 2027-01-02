# Websites

English | [中文](web_zh.md)

The RSI website, its server status, UEX and Erkul open in windows of their own. For Chinese interfaces they are translated with the community's [lists](https://git.scbox.xkeyc.cn/SCToolBox/ScWeb_Chinese_Translate); other languages get the original.

| Part | Purpose |
| --- | --- |
| `crates/app/src/web.rs` | Starts `sctoolbox-web`, the notice before the first use, the way to the browser when a window fails |
| `crates/web` | The protocol between both, and which words a page gets |
| `crates/web-window` | `sctoolbox-web`: [wry](https://github.com/tauri-apps/wry) with WebView2 on Windows and WebKitGTK on Linux |
| `crates/core/src/web.rs` | The lists, and the addresses each is for |

- **A program of its own.** Linked with WebKitGTK, the main program would not start on a system without it. It also keeps crashes of the web engine apart. One process has all windows; it ends with the last one or with the main program.
- **No scripts from elsewhere.** Pages get only `page.js` from the program itself. v3 loaded one from a public CDN into pages with sign-ins.
- **Advertisers and trackers are blocked** by [EasyList and EasyPrivacy](https://easylist.to), read with [adblock-rust](https://github.com/brave/adblock-rust) (`filters.rs`). Only rules for requests are used; elements of a page are not hidden.
  - Windows: each request is checked when WebView2 asks, and each frame before it opens. WebView2 older than 2024 does not report what frames of other sites load.
  - Linux: the rules are translated to WebKit's content filters. WebKit compiles them once per version, which takes about 4 seconds and 500 MB of memory, and keeps 40 MB in `web/filters`. Frames of the same site are not checked.
  - A page opens only after the rules are in place.
  - The lists are in `crates/web-window/filters`. `python3 scripts/filters.py` updates them; the program does not download any.
- **Pages can't give orders.** The only message from a page says that it is ready; the address is read from the engine.
- **Data**: cookies and sign-ins are in `web` in the program's data folder.
- **Test**: `cargo test -p sctoolbox-web-window` opens a real window with a local page. On Linux it needs a display, such as `xvfb-run`.
