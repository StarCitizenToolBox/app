# Linux：Wine / Proton 前缀

游戏的 Windows 一侧（启动器、启动器日志、着色器缓存、EAC 数据）在 Wine 前缀里，游戏本体可以在前缀外。实现在 `crates/core/src/wine.rs`，界面在 `crates/app/src/wine.rs`；Windows 上不显示这些设置。

## 设置

| 设置 | 含义 | 自动识别 |
| --- | --- | --- |
| Wine 前缀 | 含 `drive_c` 的文件夹。选 `drive_c` 里面、Steam 的 `compatdata/<id>`（`pfx`）或 nix-citizen 的外层（`prefix`）也认 | 见下 |
| 前缀内的用户文件夹 | `drive_c/users/<名字>`，Proton 下是 `steamuser` | 启动器日志最新的那个用户，其次 `steamuser`、系统用户名 |
| 启动命令 | 盒子启动 RSI Launcher 时用 `sh -c` 执行 | 按创建前缀的工具 |

## 前缀的识别顺序

1. 设置里选的；已不存在则当作没选。
2. 手动选择的启动器位置、游戏位置所在的前缀。
3. 下列位置中装有启动器的：先取启动器日志提到所选游戏的，再取最近使用的。
   - `$WINEPREFIX`
   - LUG Helper 的 `~/.config/starcitizen-lug/winedir.conf`
   - RSI Launcher Flatpak（`io.github.mactan_sc.RSILauncher`）
   - Lutris、Heroic、Faugus 的游戏配置里写的前缀（含 Flatpak 版）
   - `~/Games/*`（LUG Helper、nix-citizen）、`~/Games/umu/*`、Heroic / Faugus / Bottles 的默认目录
   - Steam 各个库的 `steamapps/compatdata/*/pfx`（含 Flatpak 版）
   - `~/.wine`

日志里的路径按前缀换算：`C:` → `drive_c`，`Z:` → `/`，其余盘符走 `dosdevices`；大小写不一致也能找到。

## 启动方式

`sc-launch.sh`（LUG Helper）→ `flatpak run` → nix-citizen 的 `rsi-launcher` / `star-citizen` → `steam://rungameid/…` → `umu-run`。都认不出时请用户填写命令。忽略能效核心用 `taskset`；已在运行的 Steam 不受它影响。

## 各功能在 Linux 上

- 可用：汉化、启动器汉化、下载、P4K、一键诊断、游戏修复工具（着色器、EAC、启动启动器）、性能优化等只碰游戏目录的插件。
- 一键诊断多两项：`vm.max_map_count ≥ 1048576`、打开文件数硬限制 ≥ 524288。
- 仅 Windows：NVMe 补丁、EAC 服务安装、Hosts 加速。

来源：[lug-helper](https://github.com/starcitizen-lug/lug-helper)、[LUG wiki](https://github.com/starcitizen-lug/knowledge-base)、[nix-citizen](https://github.com/LovingMelody/nix-citizen)、[umu-launcher](https://github.com/Open-Wine-Components/umu-launcher)、[rsilauncher Flatpak](https://github.com/mactan-sc/rsilauncher)、[faugus-launcher](https://github.com/Faugus/faugus-launcher)。
