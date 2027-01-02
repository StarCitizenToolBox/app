# 网站

[English](web.md) | 中文

星际公民官网、服务器状态、UEX 与 Erkul 在独立窗口中打开。界面语言为中文时，使用社区[词典](https://git.scbox.xkeyc.cn/SCToolBox/ScWeb_Chinese_Translate)汉化；其他语言显示原文。

| 部分 | 用途 |
| --- | --- |
| `crates/app/src/web.rs` | 启动 `sctoolbox-web`、首次使用提示，以及窗口失败时改用浏览器 |
| `crates/web` | 两个程序之间的协议，以及页面对应的词条 |
| `crates/web-window` | `sctoolbox-web`：基于 [wry](https://github.com/tauri-apps/wry)，Windows 使用 WebView2，Linux 使用 WebKitGTK |
| `crates/core/src/web.rs` | 词典及其对应的网址 |

- **独立程序。** 主程序若链接 WebKitGTK，在缺少它的系统上将无法启动。独立运行也可隔离网页引擎的崩溃。所有窗口共用一个进程，最后一个窗口或主程序关闭时结束。
- **不加载外部脚本。** 页面只注入程序自带的 `page.js`。v3 会从公共 CDN 向含登录的页面加载脚本。
- **广告由引擎拦截**（`blocked.rs`）：WebKitGTK 使用内容过滤器，WebView2 使用请求过滤器。v3 则替换页面函数，页面可检测到。
- **页面无法下达指令。** 页面只能发送“已就绪”，网址从引擎读取。
- **数据**：Cookie 与登录状态位于程序数据目录的 `web` 中。
- **测试**：`cargo test -p sctoolbox-web-window` 使用本地页面打开真实窗口。在 Linux 上需要显示环境，例如 `xvfb-run`。
