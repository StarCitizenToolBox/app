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
- **广告与追踪器**按 [EasyList 与 EasyPrivacy](https://easylist.to) 规则拦截，由 [adblock-rust](https://github.com/brave/adblock-rust) 解析（`filters.rs`）。仅使用请求规则，不隐藏页面元素。
  - Windows：WebView2 发起请求时逐条判断，框架在打开前判断。早于 2024 年的 WebView2 不提供第三方框架内部的请求。
  - Linux：规则转换为 WebKit 内容过滤器。每个版本由 WebKit 编译一次，约需 4 秒与 500 MB 内存，结果在 `web/filters` 中占用 40 MB。同站框架不检查。
  - 规则就绪后才打开页面。
  - 规则表位于 `crates/web-window/filters`，使用 `python3 scripts/filters.py` 更新；程序不会自行下载。
- **页面无法下达指令。** 页面只能发送“已就绪”，网址从引擎读取。
- **数据**：Cookie 与登录状态位于程序数据目录的 `web` 中。
- **测试**：`cargo test -p sctoolbox-web-window` 使用本地页面打开真实窗口。在 Linux 上需要显示环境，例如 `xvfb-run`。
