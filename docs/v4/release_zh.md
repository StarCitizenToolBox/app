# 发布 v4

[English](release.md) | 中文

CI 负责检查和打包，不签名、不上传、不发布。以下步骤需手动完成。

## 首次发布前的准备

仅需一次，按顺序进行：

1. **查看 “Checks” 的结果。** 每次推送 `main` 和每个 PR 都会在 Linux 和 Windows 上运行。失败的包和测试显示在运行结果页。
2. **试打包。** “Windows Nightly Build” 和 “Linux Nightly Build” 每天运行，也可手动运行。未勾选 “A final version for users” 时构建测试版。
3. **在 Windows 上测试。** 用 `windows-packages` 中的 `V<版本>_SETUP.exe` 覆盖安装 v3，再进行[权限测试](elevation_zh.md#测试)。商店包见[微软商店版](#微软商店版)。
4. **设置插件仓库的分支规则和团队**：见 `StarCitizenToolBox/plugins` 的 `docs/maintain.md`。仓库及 `beta`、`stable` 环境已建立。
5. **保管签名密钥。** 公钥 `beta-2027`、`stable-2027` 位于 `crates/plugins/keys.json`，私钥位于插件仓库的环境。离线保存一份私钥，并从电脑上删除。
6. **发布首批正式版插件**（测试版不需要）：将插件仓库的 `main` 合并到 `stable`，等待发布工作流完成。
7. **固定预装插件的版本。** `preinstalled.json` 已列出插件 ID。在插件仓库运行：

   ```sh
   node scripts/bundle.mjs --list <本仓库>/preinstalled.json --to <临时目录> --update
   ```

   版本和哈希会写入 `preinstalled.json`，提交该文件。在此之前只能打包测试版，内含最新的测试版插件。

## 版本类型

| | MSE | DEV |
|---|---|---|
| 分发方式 | 微软商店 | 安装版、便携版、Linux 包 |
| 标题与快捷方式 | SC汉化盒子 | SC汉化盒子 DEV |
| 数据目录 | `%LOCALAPPDATA%\Packages\<包名>\LocalState\SCToolBox` | `%APPDATA%\SCToolBox`；Linux 为 `~/.local/share/sctoolbox` |
| 更新 | `version.json` 的 `MSE_*`，打开商店 | `lastVersion`，运行安装程序；Linux 打开 GitHub Releases |
| User-Agent | `SCToolBox/<版本>` | `SCToolBox/<版本> DEV` |

两者使用同一个程序，运行时识别是否为商店包（`crates/core/src/edition.rs`），不再像 v3 那样使用编译参数。MSE 与 DEV 可同时安装和运行，并各自优先导入 v3 同类型版本的设置。版本类型与频道无关：测试版和正式版均有 MSE 和 DEV。

## 每次发布

**必须按顺序**：修改 `version.json` 会通知所有用户，因此放在最后。

1. 更新预装插件时，再次运行 `bundle.mjs --update`。
2. 提高版本号：
   - 根目录 `Cargo.toml` 的 `version`，如 `4.0.0`；两次发布之间以 `-beta.<数字>` 结尾；
   - `crates/app/src/update.rs` 的 `CODE`，加 1。v3 止于 88，v4 从 89 开始。
3. 推送，等待 “Checks” 通过。
4. 手动运行两个 Nightly 工作流，勾选 **“A final version for users”**，以使用正式频道。缺少预装插件或公钥，或版本号带 `-beta` 等后缀时会失败。
5. 下载产物，核对 `SHA256SUMS.txt`，在干净的 Windows 上安装并启动：

   | 产物 | 文件 | 用途 |
   |---|---|---|
   | `windows-packages` | `V<版本>_SETUP.exe` | 安装版，替换 v3 |
   | | `SCToolBox_<版本>_windows_x64.zip` | 便携版 |
   | | `SCToolBox_<版本>_store.msix` | 上传到 Partner Center，见[微软商店版](#微软商店版) |
   | `linux` | `SCToolBox_<版本>_linux_x64.tar.gz` | Linux，需要 glibc 2.39（Ubuntu 24.04）或更新版本 |
   | `windows` | 程序文件夹 | 测试用 |

6. 有代码签名证书时，在此签名并重新计算 `SHA256SUMS.txt`。
7. 将文件上传到各下载站。**Linux 包必须发布到 [GitHub Releases](https://github.com/StarCitizenToolBox/app/releases)**，Linux 上的更新按钮会打开该页面。
8. 在 git 站的 `SCToolBox/Release` 仓库新建 Release：
   - 标签必须为 `V<版本>`，如 `V4.0.0`，盒子按此名称读取更新说明；
   - 正文包含更新说明和下载链接；
   - **附件必须包含 `V<版本>_SETUP.exe`**。v3 和 v4 查找以 `SETUP.exe` 结尾的附件，并以 `/SILENT` 运行；缺少时安装版无法更新。
9. 打开 Release 页面，测试下载。
10. **最后**修改 `SCToolBox/Api` 仓库的 `sc_doctor/version.json`：

    | 字段 | 值 | 读取方 |
    |---|---|---|
    | `lastVersion` | `V4.0.0` | v3 和 v4 |
    | `lastVersionCode` | `89` | 仅 v3，用于判断新版本 |
    | `minVersionCode` | 低于该值的版本必须更新，通常不变 | v3 和 v4 |
    | `MSE_*` | 商店版的同名字段，**商店上架后再修改** | 商店版 |

禁止在 `version.json` 中填写测试版。正式版发布后，v4 测试版会收到通知。

发现严重问题时，将 `version.json` 恢复为上一版，通知立即停止。已更新的用户不会回退，须发布更高的版本。

## 微软商店版

1. 在 Partner Center 打开应用（`9NF3SWFWNKL1`），新建提交并上传 `.msix`。包未签名，由商店签名。
2. `packaging/windows/store.toml` 中的名称、发布者和应用 ID 与 v3 相同，因此作为更新安装。禁止修改。
3. 商店要求版本号第四位为 0（`4.0.0.0`），且每次提高。`4.0.0-beta.1` 同样得到 `4.0.0.0`：**禁止上传测试版**。
4. `allowElevation` 已关闭。需声明时，在 `store.toml` 中设置 `allow_elevation = true`，并按 [elevation_zh.md](elevation_zh.md#partner-center) 填写理由。
5. 仅声明 `zh-cn`，与 v3 相同。增加语言时，须在 `store.toml` 的 `languages` 中添加，并在 Partner Center 增加商店页面。

**旁加载**无需证书：启用 Windows 开发者模式，用 `makeappx unpack /p <文件>.msix /d <文件夹>` 解包，再运行 `Add-AppxPackage -Register <文件夹>\AppxManifest.xml`。须先卸载商店版，两者为同一应用。

## 安装版

`packaging/windows/setup.iss`（Inno Setup）保留 v3 的 AppId（`9702FDC1-619A-4A3B-9C3A-0F2F6F3A4AC5`）、目录、快捷方式和文件名，因此原地替换 v3。

- 按名称删除 v3 的程序文件，目录中的其他文件保留。
- 程序由 `starcitizen_doctor.exe` 改名为 `SCToolBox.exe`。桌面和开始菜单的快捷方式会更新；**固定在任务栏上的 v3 图标会失效**，须重新固定。
- v3 以管理员身份运行安装程序，因此自动更新后 v4 首次启动可能仍带管理员权限，下次启动后恢复。
- v4 下载以 `SETUP.exe` 结尾的附件，经 UAC 确认后以 `/SILENT` 运行。正文中文字以 `_SETUP.exe` 结尾的 https 链接优先，失败后使用附件。两处须为同一文件：大小不同会被拒绝。不检查签名。
- 仅安装版自动更新。便携版打开发布页，商店版打开商店，Linux 版打开 [GitHub Releases](https://github.com/StarCitizenToolBox/app/releases)。

所有文件均未签名：首次启动时 SmartScreen 可能警告，UAC 显示“未知发布者”。

## 待决定

1. 首次提交商店时是否声明 `allowElevation`。
2. 是否购买代码签名证书。
3. 是否发布便携版。CI 已构建，v3 没有。

## CI 文件

| 文件 | 用途 |
|---|---|
| `.github/workflows/checks.yml` | 格式、第三方声明、脚本测试；逐个包运行 clippy 和测试 |
| `.github/workflows/windows_nightly.yml`、`linux_nightly.yml` | 打包。README 的徽章使用其文件名 |
| `.github/actions/setup/action.yml` | Rust、protoc 等的版本，仅在此设置 |
| `scripts/checks.py` | 逐个包检查并汇总失败原因，可在本地运行 |
| `scripts/package.py` | 打包。在 Windows 上检查程序所需的每个 DLL，并列出缺少的 |
| `scripts/fetch.py` | 构建所需的外部文件，按 SHA-256 固定 |
| `packaging/` | 商店清单、图片、安装脚本、Linux 桌面文件 |

- 检查和打包在自托管 runner 上运行，编译缓存保留在其磁盘上，每次任务后清理。来自 fork 的 PR 在 GitHub 的 runner 上运行，那里没有写入缓存。
- 第三方 Action 固定到提交，由 Dependabot 每月提出更新。rune 固定到提交，手动更新。
