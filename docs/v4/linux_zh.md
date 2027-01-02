# Linux：Wine / Proton 前缀

[English](linux.md) | 中文

游戏的 Windows 部分（启动器及其日志、着色器缓存、EAC 数据）位于 Wine 前缀，游戏本体可位于前缀外。代码：`crates/core/src/wine.rs`，界面：`crates/app/src/wine.rs`。Windows 上不显示这些设置。

## 设置

| 设置 | 含义 | 自动识别 |
| --- | --- | --- |
| Wine 前缀 | 含 `drive_c` 的文件夹。也接受 `drive_c` 内的文件夹、Steam 的 `compatdata/<id>`（`pfx`）、nix-citizen 的外层文件夹（`prefix`） | 见下文 |
| 前缀内的用户文件夹 | `drive_c/users/<名字>`，Proton 为 `steamuser` | 启动器日志最新的用户，其次为 `steamuser`、系统用户名 |
| 启动命令 | 通过 `sh -c` 启动 RSI 启动器 | 按创建前缀的工具 |

## 前缀的识别

1. 设置中选择的前缀，须仍存在。
2. 所选启动器目录所在的前缀，其次为所选游戏目录所在的前缀。
3. 下列位置中装有启动器的前缀：优先取启动器日志提到所选游戏的，其次取最近使用的。
   - `$WINEPREFIX`
   - LUG Helper：`~/.config/starcitizen-lug/winedir.conf`
   - RSI Launcher Flatpak（`io.github.mactan_sc.RSILauncher`）
   - Lutris、Heroic、Faugus 游戏配置中的前缀，含 Flatpak 版
   - `~/Games/*`（LUG Helper、nix-citizen）、`~/Games/umu/*`，以及 Heroic、Faugus、Bottles 的默认目录
   - 所有 Steam 库的 `steamapps/compatdata/*/pfx`，含 Flatpak 版
   - `~/.wine`

日志中的路径会换算：`C:` 为 `drive_c`，`Z:` 为 `/`，其余盘符经 `dosdevices`，忽略大小写。

## 启动器的启动

依次为：`sc-launch.sh`（LUG Helper）、`flatpak run`、`rsi-launcher` / `star-citizen`（nix-citizen）、`steam://rungameid/…`、`umu-run`。均不适用时须填写命令。用 `taskset` 排除能效核心，对已运行的 Steam 无效。

## 网站

网站由 `sctoolbox-web` 显示，需要 WebKitGTK 4.1。缺少时可改用浏览器打开。

| 发行版 | 软件包 |
| --- | --- |
| Debian、Ubuntu | `libwebkit2gtk-4.1-0` |
| Fedora | `webkit2gtk4.1` |
| Arch | `webkit2gtk-4.1` |

播放视频需要 GStreamer 插件（`good`、`bad`、`libav`）。窗口启动失败时，会使用 `WEBKIT_DISABLE_DMABUF_RENDERER=1` 重试一次，可解决部分 NVIDIA 驱动的问题。见[网站](web_zh.md)。

## 功能

- 可用：汉化、启动器汉化、下载、P4K、一键诊断、游戏修复（着色器缓存、EAC 文件、启动启动器），以及性能优化等只使用游戏目录的插件。
- 一键诊断另外检查 `vm.max_map_count ≥ 1048576` 和打开文件数硬限制 ≥ 524288。
- 仅 Windows：NVMe 补丁、EAC 服务安装、Hosts 加速。

来源：[lug-helper](https://github.com/starcitizen-lug/lug-helper)、[LUG wiki](https://github.com/starcitizen-lug/knowledge-base)、[nix-citizen](https://github.com/LovingMelody/nix-citizen)、[umu-launcher](https://github.com/Open-Wine-Components/umu-launcher)、[rsilauncher Flatpak](https://github.com/mactan-sc/rsilauncher)、[faugus-launcher](https://github.com/Faugus/faugus-launcher)。
