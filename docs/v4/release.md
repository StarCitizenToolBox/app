# 发布 v4

CI 负责检查和打包，不签名、不上传、不发布。下面按顺序列出需要手动完成的事。

## 一、首次发布前的准备

只做一次，按顺序：

1. **推送 `v4.0` 分支。** 推送后“Checks”自动在 Linux 和 Windows 上运行。这是 v4 第一次在真正的 Windows 上编译和测试，失败的包和测试名直接显示在运行结果页。
2. **试打一次包。** Actions → “Windows Nightly Build” 和 “Linux Nightly Build” → Run workflow → 分支选 `v4.0`，不勾选 “For users”。定时任务只在默认分支上运行，合并到 `main` 之前都要手动触发。
3. **在 Windows 上测试。** 下载产物 `windows-packages`，用 `V<版本>_SETUP.exe` 覆盖安装一份 v3，再按 [elevation.md](elevation.md) 第六节测试权限。商店包的旁加载方法见第三节。
4. **建立插件仓库** `StarCitizenToolBox/plugins`，按其 `docs/maintain.md` 设置分支、团队和环境。
5. **生成签名密钥。** 在自己的电脑上为 `beta` 和 `stable` 各运行一次 `node scripts/keys.mjs`（插件仓库，需要 OpenSSL 3.5）：
   - 公钥填进本仓库的 `crates/plugins/keys.json`；
   - 私钥放进插件仓库对应的环境，再离线保存一份，然后从电脑上删除。
6. **发布第一批正式版插件**：把插件仓库的 `main` 合并到 `stable`，等发布工作流完成。
7. **确定预装插件。** 在 `preinstalled.json` 中列出插件 ID，然后在插件仓库运行：

   ```sh
   node scripts/bundle.mjs --list <本仓库>/preinstalled.json --to <临时目录> --update
   ```

   它会把版本和哈希写入 `preinstalled.json`，提交该文件。在此之前，CI 打的包不带预装插件，并给出警告。

## 二、每次发布

**顺序很重要**：`version.json` 一改，所有用户都会收到更新提示，所以放在最后。

1. 如需更新预装插件，再运行一次上面的 `bundle.mjs --update`。
2. 提高版本号：
   - 根目录 `Cargo.toml` 的 `version`，例如 `4.0.0`；
   - `crates/app/src/update.rs` 的 `CODE`，每次加 1。v3 止于 88，v4 从 89 开始。
3. 依赖有变化时运行 `python3 scripts/notices.py`，提交 `THIRD_PARTY_NOTICES.txt`。
4. 推送，等 “Checks” 通过。
5. 手动运行两个 Nightly 工作流，勾选 **“For users”**。缺少预装插件、签名公钥，或版本号带 `-beta` 一类后缀时会直接失败。
6. 下载产物，核对 `SHA256SUMS.txt`，在干净的 Windows 上安装并启动一次：

   | 产物 | 文件 | 用途 |
   |---|---|---|
   | `windows-packages` | `V<版本>_SETUP.exe` | 安装版，可覆盖 v3 |
   | | `SCToolBox_<版本>_windows_x64.zip` | 便携版 |
   | | `SCToolBox_<版本>_store.msix` | 上传到 Partner Center，见第三节 |
   | `linux` | `SCToolBox_<版本>_linux_x64.tar.gz` | Linux 版，需要 glibc 2.39（Ubuntu 24.04）或更新 |
   | `windows` | 程序文件夹，和 v3 的产物同名 | 测试用 |

7. 如果购买了代码签名证书，在这一步签名（见第四节），并重新计算 `SHA256SUMS.txt`。
8. 把文件传到各下载站。**Linux 包必须发布到 [GitHub Releases](https://github.com/StarCitizenToolBox/app/releases)**，Linux 用户点“立即更新”后打开的就是这里。
9. 在 git 站的 `SCToolBox/Release` 仓库新建 Release：
   - 标签必须是 `V<版本>`，例如 `V4.0.0`，盒子按这个名字读取更新说明；
   - 正文写更新说明和下载链接；
   - **附件必须包含 `V<版本>_SETUP.exe`**。v3 和 v4 在附件中查找以 `SETUP.exe` 结尾的文件，下载后以 `/SILENT` 运行；没有它，安装版用户无法自动更新。
10. 打开这个 Release 的页面，实际下载一次。
11. **最后**修改 `SCToolBox/Api` 仓库的 `sc_doctor/version.json`：

    | 字段 | 填什么 | 谁在用 |
    |---|---|---|
    | `lastVersion` | `V4.0.0` | v3 和 v4 |
    | `lastVersionCode` | `89` | 只有 v3，靠它判断有没有新版本 |
    | `minVersionCode` | 低于它的版本必须更新，平时不动 | v3 和 v4 |
    | `MSE_*` | 商店版的同名字段，**等商店上架后再改** | 商店版 |

`version.json` 里不要写测试版。v4 测试版的用户在正式版发布后会收到提示。

发现严重问题时，先把 `version.json` 改回上一版，新的提示会立即停止。已经更新的用户不会退回，需要再发一个更高的版本。

## 三、微软商店版

1. 在 Partner Center 打开现有应用（`9NF3SWFWNKL1`），新建提交，上传 `.msix`。包没有签名，由商店签名。
2. 包的名称、发布者和应用 ID 与 v3 相同（`packaging/windows/store.toml`），所以会作为 v3 的更新安装。不要修改这些值。
3. 商店要求版本号第四位为 0，包的版本是 `4.0.0.0` 这样的形式，并且每次都要提高。测试版 `4.0.0-beta.1` 也会得到 `4.0.0.0`，**不要上传测试版**。
4. `allowElevation` 默认关闭。要声明它，把 `store.toml` 的 `allow_elevation` 改为 `true`，并按 [elevation.md](elevation.md) 填写理由。
5. 目前只声明了 `zh-cn`，与 v3 相同。增加语言要改 `store.toml` 的 `languages`，并在 Partner Center 补上对应的商店页面。

**旁加载测试**不需要证书：打开 Windows 的开发者模式，用 `makeappx unpack /p <文件>.msix /d <文件夹>` 解开，再运行 `Add-AppxPackage -Register <文件夹>\AppxManifest.xml`。电脑上已装商店版时要先卸载，它和测试包是同一个应用。

## 四、安装版

v3 的安装程序由 Inno Setup 制作，脚本 `SCToolBox.iss` 在维护者的电脑上，不在仓库里。v4 的脚本是 `packaging/windows/setup.iss`，保留了同样的 AppId（`9702FDC1-619A-4A3B-9C3A-0F2F6F3A4AC5`）、安装目录、快捷方式和文件名，因此会原地替换 v3。

- v3 的程序文件按名字逐个删除，用户放进目录的其他文件会保留。
- 程序从 `starcitizen_doctor.exe` 改名为 `SCToolBox.exe`。桌面和开始菜单的快捷方式会更新，**固定在任务栏上的 v3 图标会失效**，用户需要重新固定。
- v3 以管理员身份运行安装程序，所以自动更新后 v4 的第一次启动可能仍带管理员权限，重新打开后恢复正常。
- 自动更新沿用 v3 的做法：安装版下载 Release 附件中以 `SETUP.exe` 结尾的文件，以 `/SILENT` 运行，运行前由 Windows 询问管理员权限。正文中如有文字以 `_SETUP.exe` 结尾的 https 链接，优先从那里下载，失败再用附件；两处的文件必须是同一个，大小不一致会被拒绝。除此之外不检查签名。自动下载和安装只在 Windows 上提供：便携版打开发布页，商店版打开商店；Linux 版点“立即更新”后打开 [GitHub Releases](https://github.com/StarCitizenToolBox/app/releases)。

所有文件都没有代码签名，首次运行可能出现 SmartScreen 提示，UAC 显示“未知发布者”。

## 五、待决定

1. 首次提交商店时是否声明 `allowElevation`。
2. 预装哪些插件。
3. 是否购买代码签名证书。
4. 安装版是否继续叫“SC汉化盒子 DEV”。改名时要在 `setup.iss` 中删除旧快捷方式。
5. 是否提供便携版。v3 没有。

## 六、CI 文件

| 文件 | 作用 |
|---|---|
| `.github/workflows/checks.yml` | 格式、第三方声明、脚本测试；逐个包运行 clippy 和测试 |
| `.github/workflows/windows_nightly.yml`、`linux_nightly.yml` | 打包。文件名和产物名沿用 v3，README 的徽章继续有效 |
| `.github/actions/setup/action.yml` | Rust、protoc 等的版本，只在这里修改 |
| `scripts/checks.py` | 逐个包检查，汇总失败原因，本地也能运行 |
| `scripts/package.py` | 打包。Windows 上会检查程序依赖的每个 DLL，缺少时指出名字 |
| `scripts/fetch.py` | 构建所需的外部文件，按 SHA-256 固定 |
| `packaging/` | 商店清单、图片、安装脚本、Linux 桌面文件 |

- `flutter_test.yml` 和 `rust_test.yml` 检查的是 Flutter 版，在 v4 分支上无法工作，由 `checks.yml` 取代。
- 只有检查工作流使用缓存，并且只在推送时写入。GitHub 会删除一周未用的缓存，总量上限 10 GB。给用户的包不使用缓存。
- 第三方 Action 都固定到提交，由 Dependabot 每月提出更新。rune 也固定到提交，需要手动更新。
