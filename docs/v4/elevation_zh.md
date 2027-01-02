# 管理员权限

[English](elevation.md) | 中文

v4 以普通权限启动，功能需要管理员权限时弹出一次 UAC。本文涵盖微软商店版（MSIX）、安装版和 `crates/elevate`。

依据（截至 2027 年 1 月）：**[文档]** 微软文档；**[答复]** 微软外部支持人员在 Q&A 的答复，不是文档；**[实测]** 其他项目报告的结果；**[推断]** 项目自身的判断。尚未在真实 Windows 上测试。

## 结论

1. 去掉 `requireAdministrator` 不妨碍上架，且更符合商店要求。
2. 商店版按需提权（对自身 exe 执行 `ShellExecuteEx` + `runas`）很可能可行。已有上架应用仅用 `runFullTrust`、未声明 `allowElevation` 实现。没有文档保证。
3. 审核结果不确定。文档排除任何功能需要提权的应用，但 v3 声明 `allowElevation` 后已上架，也有同类应用在架。
4. 建议首次提交声明 `allowElevation` 并改写理由，同时旁加载测试未声明的包。测试通过后，若审核拒绝，可去掉该能力。`packaging/windows/store.toml` 的开关 `allow_elevation` 目前为 `false`，见[待决定](#待决定)。

## 商店版（MSIX）

### `allowElevation`

- [文档] 受限能力，供“微软合作伙伴或企业”依赖提权的桌面应用使用，无论在启动时还是运行中。商店按严格标准审批，旁加载无需审批。[能力声明](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations)
- [文档] 商店不接受任何功能需要提权的应用。[打包前的准备](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-prepare)
- [答复] exe 清单含 `requireAdministrator` 时必须声明；强制提权不太可能获批。[Q&A 5907620](https://learn.microsoft.com/en-us/answers/questions/5907620/run-msix-packaged-app-as-admin)
- [答复] 按需提权的助手也应声明，并在认证说明中解释。[Q&A 5944062](https://learn.microsoft.com/en-gb/answers/questions/5944062/msix-win32-app-reading-raw-c-mft-only-when-run-as)
- [实测] 与上一条不一致：Symlinker 的 `allowElevation` 被拒绝后，仅用 `runFullTrust` 对自身 exe 执行 `runas`，UAC 正常，该版本已上架。[Symlinker #44](https://github.com/amd989/Symlinker/pull/44)

### 无 `requireAdministrator` 时 `runas` 的目标

| 目标 | 结果 | 依据 |
|---|---|---|
| 包内自身的 exe，按路径 | 可以 | [实测] Symlinker |
| 同上，按执行别名 | 可以；保留包标识，写入真实的 HKLM | [实测] [PowerToys 分支](https://github.com/crutkas/autoUpgradeAttempt/pull/23)，未声明 `allowElevation` |
| 包内其他 exe | 可以 | [实测] [Windows Terminal](https://github.com/microsoft/terminal) 的 `elevate-shim.exe`，由微软签名，参考价值有限 |
| 包外的 exe、系统工具 | 应当可以，等同于普通 `ShellExecute` | [推断] |

若干项目的注释称缺少 `allowElevation` 时 `runas` 会被拦截，均未给出测试。

### 提权后的进程

- **包标识**：经执行别名启动时保留 [实测]，按路径启动时可能缺失。两种情况助手均可工作 [推断]。盒子目前按路径启动，可改用 `Elevator::execution_alias`。
- **运行库**：按路径启动时找不到框架包中的 DLL，干净的系统缺少 `vcruntime140.dll` [[实测](https://github.com/microsoft/terminal/issues/14501)]。因此 `scripts/package.py` 将 Visual C++ 运行库放在 exe 旁。
- **文件** [[文档](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-behind-the-scenes)]：AppData 中的新文件进入应用私有目录；包外路径（hosts、游戏目录）只取决于访问权限；包自身只读。
- **注册表** [文档，同上]：HKCU 的写入进入私有副本，其他程序不可见；HKLM 的包外写入只取决于访问权限。
- **使用其他管理员的密码**：助手以该账户运行，使用其 HKCU 和 AppData。启用 Windows 11 的[管理员保护](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/administrator-protection/)（默认关闭）时，所有用户均如此 [文档]。因此助手**不访问任何“当前用户”的位置**。标准用户在打包应用中提权曾有[失败报告](https://github.com/microsoft/WindowsAppSDK/issues/2371)，需要测试。

### 更新已上架的应用

- [文档] 能力获批后，除非新增能力，否则无需重新申请。未获批时该次提交失败，可去掉后重新提交。[提交选项](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/manage-submission-options)
- [推断] 去掉 `requireAdministrator` 或该能力都不影响现有用户更新。去掉的能力须重新审批，而其他项目多次被拒（Symlinker；[arbol #10](https://github.com/tokitaari/arbol/issues/10)）。这是首次提交保留该能力的主要原因。
- [推断] 曾用其他管理员的密码运行 v3 时，设置保存在该账户中，v4 无法找到。

### 清单

`packaging/windows/AppxManifest.xml`，由 `scripts/package.py` 按 `store.toml` 填写：`runFullTrust`、仅在开关启用时声明的 `allowElevation`，以及执行别名 `SCToolBox.exe`。标识和发布者须与已上架应用一致，版本号须高于 3.x。各版本的 exe 清单均请求 `asInvoker`。

### Partner Center

1. 上传声明了 `allowElevation` 的包后，在 **Submission options** 填写理由：

   > SCToolBox starts and runs without administrator rights. A few optional features change machine-wide settings or files that only administrators can write: RSI host entries in the hosts file, one fixed stornvme registry value that lets the game run on some NVMe drives, the game's own Easy Anti-Cheat setup, and game folders the user has no write access to. Only when the user chooses such a feature, the app explains what will change and starts its own executable through the standard UAC prompt. That process can only perform a fixed list of operations, validates every parameter itself, cannot run arbitrary commands or write arbitrary files or registry values, and exits when done. No service, driver, scheduled task or background process is installed. Declining the prompt leaves everything else working. Earlier versions required elevation at launch; this version removes that.

   提交前补充 [`crates/elevate`](#crateselevate) 的其余操作：以管理员身份启动 RSI 启动器，以及修改其 `app.asar` 中的一个脚本。
2. 在 **Notes for certification** 写明触发提权的步骤，以及未安装游戏时的测试方法（hosts 功能不需要游戏）。
3. 可提前咨询 reportapp@microsoft.com（[答复]）。
4. 认证因该能力失败时，去掉后重新提交，前提是下述测试已通过。

[商店政策](https://learn.microsoft.com/en-us/windows/apps/publish/store-policies) 10.2.8 要求修改系统设置前征得同意：界面必须在 UAC 弹出前说明改动。

### 未采用的方案

| 方案 | 原因 |
|---|---|
| COM 提权名字对象 | [文档] 类必须[注册在 HKLM](https://learn.microsoft.com/en-us/windows/win32/com/the-com-elevation-moniker)，MSIX 无法做到；[实测] 在打包应用中[声明能力后仍失败](https://github.com/microsoft/WindowsAppSDK/issues/3092) |
| 打包服务（`packagedServices`、`localSystemServices`） | [文档] 很少获批；会常驻 SYSTEM 进程 |
| 最高权限的计划任务 | 创建时需要提权；之后同用户的任何程序都可无提示启动，等于绕过 UAC [推断] |
| 单独的小型 exe | 没有证据表明 MSIX 需要；增加一个需要签名和更新的文件 |

## 安装版

- 按需提权没有额外限制。UAC 显示代码签名中的发布者，未签名时显示“未知发布者”。
- exe 位于用户可写的目录时，恶意程序可在用户同意 UAC 之前替换它。`packaging/windows/setup.iss` 安装到 Program Files，并要求管理员权限。程序尚未签名。
- 更新：需要管理员权限的安装程序用 `CreateProcess` 启动会报错 740，因此 `start_program` 使用 `ShellExecute`。

## RSI 目录的写入权限

RSI 没有公开说明。以下来自已安装的启动器（2026 年 12 月的文件）：

- 启动器以 `asInvoker` 运行。创建游戏库时提权运行 `LauncherSupport.exe create-directory` / `fix-permission`，并**忽略失败**。授予的具体权限未能确定。
- **游戏目录**：新安装的通常可写，包括在 Program Files 中；旧安装、手动复制或失败过的不一定 [推断]。
- **启动器目录**（`resources\app.asar`）：未发现类似处理，按不可写对待。

因此先直接写入，**失败后提权重试一次**，不区分目录和错误。提权无效的情况除外（`rights_may_help`）：磁盘已满、超出配额、文件损坏、启动器文件不存在。开放整个目录（`GrantGameAccess`）仅在“拒绝访问”后进行。用户拒绝 UAC 时显示首次的错误，不再弹出。

## v3 的功能

v3 整个程序都要求管理员权限。代码在 `legacy` 分支。

| 功能 | 需要管理员 | v4 |
|---|---|---|
| hosts 文件，写入 | **是** | `SetHosts` |
| hosts 文件，查看 | 否 | 在文件管理器中显示 |
| NVMe 补丁，写入 / 删除 | **是** | `SetNvmeSectorSize` |
| NVMe 补丁，检查；扇区大小 | 否 | 直接读取 |
| EAC 注册 | **是** | `InstallAntiCheat` |
| EAC 的 HKCU 标记 | 否 | 由盒子写入。商店版写入私有副本，启动器不可见 |
| 重装 EAC：`%appdata%` 和游戏中的文件 | 取决于访问权限 | 直接删除；“拒绝访问”时先 `GrantGameAccess` 再重试 |
| 以管理员身份启动 RSI 启动器，含核心选择和高优先级 | **是** | `LaunchRsiLauncher`；同意 UAC 后关闭运行中的启动器 |
| RSI 启动器增强（`app.asar`） | 通常需要 | 先直接写入，再用 `PatchRsiLauncher` / `RestoreRsiLauncher` |
| 汉化、`USER.cfg`、`system.cfg`、性能配置、键位、`attributes.xml` | 取决于访问权限 | 先直接写入，再用 `ChangeGameFiles` |
| P4K 下载到游戏目录 | 取决于访问权限 | 先直接写入；“拒绝访问”时先 `GrantGameAccess` 再重试 |
| 诊断：缺少的频道目录 | 取决于访问权限 | 直接创建，不提权 |
| 着色器缓存、设置、日志、下载 | 否 | 直接写入 |
| 桌面快捷方式、硬件信息 | 否 | 直接执行 |
| 更新 | 取决于安装程序 | `ShellExecute` |
| 输入法热键、模拟输入 | 否，除非游戏以管理员身份运行 | 直接执行 |

v3 提权运行的以下副作用不再存在：

- 无法从资源管理器拖入文件：非提权程序不能拖放到提权程序。[[文档](https://learn.microsoft.com/en-us/windows/win32/com/the-com-elevation-moniker)]
- 映射的网络驱动器不可见，由其打开的程序可能继承管理员权限 [推断]。
- 使用其他管理员的密码时，设置保存到该账户。

新的限制：热键和模拟输入对以管理员身份运行的游戏无效。因此以管理员身份启动启动器只用于排错。

## `crates/elevate`

```rust
// main 的第一行
if let Some(code) = sctoolbox_elevate::helper_main() {
    std::process::exit(code);
}

let elevator = Elevator::default().owner(hwnd).execution_alias("SCToolBox.exe"); // 两项均可选
// 每批操作弹一次 UAC。会阻塞，禁止在 UI 线程调用。
match elevator.run(&[Operation::SetNvmeSectorSize { enabled: true }]) {
    Ok(done) => {}
    Err(Error::Cancelled) => {} // 用户拒绝，不是错误
    Err(error) => {}
}

// 先直接写入，再提权（见 `rights_may_help`）
let changes = [FileChange::Write { path: "user.cfg".into(), text }];
write_game_files(&elevator, &live, &changes)?;
```

| 操作 | 限制 |
|---|---|
| `SetHosts` | 4 个固定域名和公网 IP；只修改带 `#StarCitizenToolBox` 的行 |
| `SetNvmeSectorSize` | 一个固定的注册表值 |
| `ChangeGameFiles` | 含 `Data.p4k` 和 `Bin64\StarCitizen.exe` 的目录；仅限 `user.cfg`、`data/system.cfg`、`data/Localization/**/*.ini`、`user/**/*.xml` |
| `GrantGameAccess` | 同上，且真实路径须直接位于名为 `StarCitizen` 的目录中；授予 Users“修改”权限；跳过链接和有硬链接的文件 |
| `InstallAntiCheat` | 游戏自带的安装程序，签名须为 EasyAntiCheat Oy；产品 ID 由助手读取 |
| `LaunchRsiLauncher` | 文件名固定，签名须为 Roberts Space Industries LLC |
| `PatchRsiLauncher` | 同上；只替换 `resources\app.asar` 中启动器页面的脚本，位置由助手查找；页面哈希须与请求一致 |
| `RestoreRsiLauncher` | 同上；恢复 `app.asar` 中保留的原脚本，不接受任何内容 |

一次请求最多 16 个操作、48 MB 文本，`ChangeGameFiles` 最多 256 个文件。

助手为同一个 exe 加 `--sctoolbox-elevated <管道> <进程号>`，完成一批后退出。请求经随机名称的单实例命名管道传递，不落盘。盒子核对另一端是否为自己启动的进程；助手核对进程号、会话和 exe 路径，并重新校验全部参数。目录以句柄持有，拒绝链接。文件以替换方式写入，不会经硬链接改到别处。

**无法防止**：已以该用户身份运行的恶意程序可注入盒子，并诱使用户同意 UAC。其能力仅限上表：

- `InstallAntiCheat` 和 `LaunchRsiLauncher` 从用户可写的目录启动有签名的程序。签名不涵盖旁边的 DLL 和 `app.asar`，因此可能运行外来代码。直接对这些程序请求 UAC 效果相同。
- **`PatchRsiLauncher` 的脚本无法核实**：增强数据没有签名，助手只检查大小和标记。恶意程序可将自己的脚本放入启动器页面，但无法放入主进程或其他文件。脚本以启动器的权限运行，仅当启动器以管理员身份运行或电脑有其他用户时，才超出恶意程序已有的权限。

厂商更换证书名称后，检查签名的操作返回 `Unsigned`，需更新 `src/windows/signature.rs`。

## 测试

已完成：Linux 上校验逻辑的单元测试；MSVC 目标的 `cargo check` 和 clippy；用 mingw 构建后在 **Wine 11** 中测试文件、联接点、硬链接、访问权限、hosts、注册表、管道、真实厂商签名，以及盒子与助手的完整交互。Wine 没有真实的 UAC、完整性级别和 MSIX。EAC 安装和启动器启动未实际执行。

需在 Windows 上完成，使用 `cargo build -p sctoolbox-elevate --example elevate`（用法见文件开头）：

| | 普通 exe | MSIX 旁加载，**无** `allowElevation` | MSIX，有 |
|---|---|---|---|
| 管理员：同意 / 拒绝 UAC | ☐ | ☐ | ☐ |
| 标准用户，使用其他账户的密码 | ☐ | ☐ | ☐ |
| 启用 Windows 11 管理员保护 | ☐ | ☐ | ☐ |
| 无 VC 运行库的干净系统（Windows 10、11） | ☐ | ☐ | ☐ |
| 执行别名：在系统设置中开启 / 关闭 | – | ☐ | ☐ |
| 每个操作各一次，含真实 EAC 和启动器 | ☐ | ☐ | – |
| 商店版从 3.x 更新到 4.0 | – | – | ☐ |

## 待决定

1. 首次提交是否声明 `allowElevation`：建议声明，目前关闭。
2. 是否购买代码签名证书：建议购买。
3. `GrantGameAccess` 授予 Users“修改”权限，本机所有用户均可修改游戏（v3 授予“完全控制”）。仅授予当前用户时，多账户电脑需重复授权。
4. 是否为 `RSILauncherEnhance` 的数据签名并由助手验证：建议实施。启动器增强的提权本身已决定随正式版提供。
