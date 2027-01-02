# v4 的管理员权限

v4 以普通权限启动，只在某个功能确实需要时弹一次 UAC。本文记录：这对微软商店版（MSIX）和普通版意味着什么、旧版哪些地方依赖管理员权限，以及 `crates/elevate` 怎么用。

证据分四类：**[文档]** 微软官方文档；**[答复]** 微软外部支持人员在 Q&A 的答复，不算正式文档；**[实测]** 其他项目在 issue / PR 里报告的测试结果；**[推断]** 我们自己的判断。查阅时间为 2027 年 1 月。我们还没有在真正的 Windows 上测试过任何一项。

## 结论

1. 去掉 `requireAdministrator` 不会妨碍上架，反而更符合商店的要求。
2. 商店版按需提权（`ShellExecuteEx` + `runas` 启动自己）**技术上大概率可行**。有上架应用实测：只有 `runFullTrust`、没有 `allowElevation` 也能弹出 UAC 并成功提权。没有官方文档明确保证这一点。
3. **审核是否通过不能确定**。官方文档写着“任何功能需要提权的应用不会被接受”，但旧版声明了 `allowElevation` 并已上架，也有同类应用在架。
4. 建议 v4 首次提交**保留 `allowElevation`**，改写理由；同时旁加载测试一个不声明它的包。测试通过的话，万一审核拒绝这项能力，去掉后重新提交即可。是否保留由项目负责人决定。

## 一、商店版（MSIX）

### `allowElevation` 是什么，什么时候需要

- [文档] 它是受限能力，让“微软合作伙伴或企业”的桌面应用保留依赖提权的功能，“无论在启动时还是运行中”；商店提交要按严格标准审批。旁加载不需要审批。[能力声明](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/app-capability-declarations)
- [文档] “任何功能需要提权的应用不会被商店接受。”[打包前的准备](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-prepare)
- [答复] exe 清单写了 `requireAdministrator` 时必须声明它，而且强制提权不太可能获批。[Q&A 5907620](https://learn.microsoft.com/en-us/answers/questions/5907620/run-msix-packaged-app-as-admin)
- [答复] 按需启动提权助手时也应声明它，并在认证说明里解释。[Q&A 5944062](https://learn.microsoft.com/en-gb/answers/questions/5944062/msix-win32-app-reading-raw-c-mft-only-when-run-as)
- [实测] 上一条与实测不一致：Symlinker 的 `allowElevation` 被商店拒绝，随后只用 `runFullTrust` 对自己的 exe 执行 `runas`，UAC 正常，版本已在商店发布。[Symlinker #44](https://github.com/amd989/Symlinker/pull/44)

### 不写 `requireAdministrator` 时，`runas` 能启动什么

| 目标 | 结果 | 依据 |
|---|---|---|
| (a) 包内自己的 exe，直接用路径 | 可以 | [实测] Symlinker |
| (a') 同一个 exe，用执行别名 | 可以，提权后仍有包标识，能写真实的 HKLM | [实测] [PowerToys 分支](https://github.com/crutkas/autoUpgradeAttempt/pull/23)，没有声明 `allowElevation` |
| (b) 包内另一个 exe | 可以 | [实测] [Windows Terminal](https://github.com/microsoft/terminal) 的 `elevate-shim.exe`（微软签名，参考价值打折） |
| (c) 包外的 exe，(d) 系统自带工具 | 应该可以，就是普通的 `ShellExecute` | [推断] 没找到禁止它的说法，也没找到专门的测试 |

也有几个项目在注释里说没有 `allowElevation` 时 `runas` 会被拦，但都没有给出测试。

### 提权后的进程看到什么

- **包标识**：经执行别名启动时保留 [实测]；直接用路径时可能没有。助手不依赖包标识，两种都能工作 [推断]。
- **运行库**：直接用路径启动时找不到框架包里的 DLL，干净的系统会缺 `vcruntime140.dll` [[实测](https://github.com/microsoft/terminal/issues/14501)]。**发布版必须静态链接 CRT**（`-C target-feature=+crt-static`）或把它放在 exe 旁边。
- **文件** [[文档](https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-behind-the-scenes)]：在 AppData 新建的文件进入应用私有目录；包外的路径（hosts、游戏目录）只看权限；包自身只读。
- **注册表** [文档，同上]：HKCU 的写入都进入私有副本，其他程序看不到；HKLM 的包外写入只看权限。
- **用别人的管理员密码提权**：助手属于另一个账户，它的 HKCU、AppData 都不是当前用户的。[文档] Windows 11 的[管理员保护](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/administrator-protection/)（默认关闭）对所有人都是如此。因此助手**不碰任何“当前用户”的位置**。标准用户在打包应用里提权曾有[出错报告](https://github.com/microsoft/WindowsAppSDK/issues/2371)，需要实测。

### 更新已上架的应用

- [文档] 能力获批后，之后的更新一般不必重新申请，除非新增能力；没获批则该次提交认证失败，可以去掉后再交。[提交选项](https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msix/manage-submission-options)
- [推断] 去掉 `requireAdministrator`、保留或去掉能力，都不影响老用户更新。去掉能力后想再加回来，要重新审批，而别的项目多次被拒（Symlinker；[arbol #10](https://github.com/tokitaari/arbol/issues/10)）。这是建议先保留的主要原因。
- 曾用**另一个管理员账户**的密码运行 v3 的用户，设置存在那个账户里，v4 找不到，需要重新设置 [推断]。

### 清单

```xml
<Package
  xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:uap3="http://schemas.microsoft.com/appx/manifest/uap/windows10/3"
  xmlns:desktop="http://schemas.microsoft.com/appx/manifest/desktop/windows10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  IgnorableNamespaces="uap uap3 desktop rescap">
  <!-- Identity、Publisher 与现有商店应用一致，版本号高于 3.x -->
  <Applications>
    <Application Id="App" Executable="SCToolBox.exe" EntryPoint="Windows.FullTrustApplication">
      <Extensions>
        <uap3:Extension Category="windows.appExecutionAlias"
                        Executable="SCToolBox.exe" EntryPoint="Windows.FullTrustApplication">
          <uap3:AppExecutionAlias>
            <desktop:ExecutionAlias Alias="SCToolBox.exe" />
          </uap3:AppExecutionAlias>
        </uap3:Extension>
      </Extensions>
    </Application>
  </Applications>
  <Capabilities>
    <Capability Name="internetClient" />
    <rescap:Capability Name="runFullTrust" />
    <rescap:Capability Name="allowElevation" />
  </Capabilities>
</Package>
```

两个版本的 exe 清单都用 `<requestedExecutionLevel level="asInvoker" uiAccess="false" />`。

### Partner Center

1. 上传包后，在 **Submission options** 为 `allowElevation` 填写理由。参考：

   > SCToolBox starts and runs without administrator rights. A few optional features change machine-wide settings or files that only administrators can write: RSI host entries in the hosts file, one fixed stornvme registry value that lets the game run on some NVMe drives, the game's own Easy Anti-Cheat setup, and game folders the user has no write access to. Only when the user chooses such a feature, the app explains what will change and starts its own executable through the standard UAC prompt. That process can only perform a fixed list of operations, validates every parameter itself, cannot run arbitrary commands or write arbitrary files or registry values, and exits when done. No service, driver, scheduled task or background process is installed. Declining the prompt leaves everything else working. Earlier versions required elevation at launch; this version removes that.

2. 在 **Notes for certification** 写明触发提权的步骤，以及没装游戏时怎样测试（hosts 功能不需要游戏）。
3. 可以提前发邮件询问 reportapp@microsoft.com（[答复] 中给出的地址）。
4. 若认证因该能力失败：去掉 `allowElevation` 重新提交，前提是下面的测试已通过。

[商店政策](https://learn.microsoft.com/en-us/windows/apps/publish/store-policies) 10.2.8 要求修改系统设置前征得用户同意，所以界面必须在弹 UAC 之前说明要改什么。

### 考虑过的其他办法

| 办法 | 不用的原因 |
|---|---|
| COM 提权名字对象 | [文档] 类必须[注册在 HKLM](https://learn.microsoft.com/en-us/windows/win32/com/the-com-elevation-moniker)，MSIX 做不到；[实测] 打包应用里[即使声明能力也失败](https://github.com/microsoft/WindowsAppSDK/issues/3092) |
| 打包服务（`packagedServices` + `localSystemServices`） | [文档] 商店大多不批准；而且会常驻一个 SYSTEM 进程 |
| 最高权限的计划任务 | 创建时本来就要提权；之后任何同用户程序都能无提示地触发它，等于绕过 UAC [推断] |
| 单独的小 exe | 没有证据表明 MSIX 需要它；同一个 exe 少一个要签名和更新的文件 |

## 二、普通版

- 按需提权没有额外限制，UAC 显示的发布者取决于**代码签名**，未签名显示“未知发布者”。
- exe 放在用户可写的目录时，恶意程序可以先替换它，再等用户同意 UAC。建议安装到 Program Files 并签名。
- 自动更新：旧版用 `CreateProcess` 运行安装程序，普通权限下遇到需要管理员的安装程序会报错 740，v4 改用 `ShellExecute`（`start_program`）。

## 三、RSI 启动器的目录，普通用户能写吗

没找到 RSI 的公开说明。以下来自本机安装的启动器（2026 年 12 月的文件）：

- 启动器以 `asInvoker` 运行，建立游戏库目录时会提权调用 `LauncherSupport.exe create-directory` / `fix-permission` 放开权限，**失败会被忽略**。具体授予了什么读不出来。
- **游戏目录**：[推断] 新装的通常可写，即使在 Program Files 下；旧安装、手动复制或失败过的不一定。
- **启动器自己的目录**（`resources\app.asar`）：没看到类似处理，按不可写对待。

所以两种情况都要支持：先直接写；**只要写入失败就提权再试一次**（2027-01-02 负责人决定），不论目录是否在 Program Files 下、也不限于“拒绝访问”。例外是提权也无济于事的情况：磁盘已满、超出配额、文件本身损坏，以及启动器文件根本不存在。用户拒绝 UAC 时显示第一次的错误，不再追问。

## 四、旧版清单

“看权限”指取决于目录的访问权限，先直接写。

| 功能 | 旧版位置 | 需要管理员？ | v4 |
|---|---|---|---|
| 整个程序 | `windows/runner/CMakeLists.txt`（`requireAdministrator`） | 否 | `asInvoker` |
| hosts 加速，写入 | `lib/ui/tools/dialogs/hosts_booster_dialog_ui.dart` | **需要** | `SetHosts` |
| 打开 hosts 文件 | 同上，`runas` 记事本 | 否，查看不需要 | 普通打开 |
| NVMe 补丁，写入 / 删除 | `rust/src/api/win32_api.rs` | **需要** | `SetNvmeSectorSize` |
| NVMe 补丁，检查；扇区大小 | 同上 | 否 | 直接读 |
| EAC 注册 | `lib/common/eac/eac_registrar.dart` | **需要** | `InstallAntiCheat` |
| EAC 的 HKCU 标记 | 同上 | 否 | 留在主程序；商店版写入私有副本，启动器看不到 |
| 重装 EAC：删 `%appdata%` | `lib/ui/tools/tools_ui_model.dart` | 否 | 直接删 |
| 重装 EAC：删游戏内的文件 | 同上 | 看权限 | 先 `GrantGameAccess` |
| 修复目录权限（icacls） | `lib/common/helper/launcher_permission_helper.dart` | **需要** | `GrantGameAccess` |
| 以管理员启动 RSI 启动器 | `SystemHelper.checkAndLaunchRSILauncher` | **需要** | `LaunchRsiLauncher` |
| 普通启动，含核心绑定和优先级 | 同上 | 否，旧版是顺带继承了权限 | 普通启动 |
| 关闭 RSI 启动器 | `kill_process_by_name` | 否，除非启动器本身已提权 | 提示用户手动关闭 |
| RSI 启动器增强（`app.asar`） | `rust/src/api/asar_api.rs` | 看权限，通常需要 | 先直接写，再 `PatchRsiLauncher` / `RestoreRsiLauncher` |
| 汉化、`USER.cfg`、`system.cfg`、性能配置、键位、`attributes.xml` | `lib/ui/home`、`lib/ui/tools` 等 | 看权限 | `write_game_files` |
| P4K 下载、更新、解包到游戏目录 | 同上 | 看权限 | 先 `GrantGameAccess` |
| 游戏诊断：创建 LIVE 目录 | `game_doctor` | 看权限 | 交给启动器 |
| 着色器缓存、设置、日志、下载 | AppData 和用户目录 | 否 | 直接写 |
| 桌面快捷方式、读开始菜单、硬件信息 | `rust/src/api/win32_api.rs` | 否 | 直接做 |
| 自动更新 | `lib/ui/settings/upgrade_dialog.dart` | 看安装程序 | `ShellExecute` |
| 输入法热键、模拟输入 | `rust/src/ime_hotkey/win_impl.rs` | 否，除非游戏以管理员运行 | 提示 |

提权运行带来的副作用，v4 会随之消失：

- 不能从资源管理器拖文件进来。[[文档](https://learn.microsoft.com/en-us/windows/win32/com/the-com-elevation-moniker)] 非提权程序不能拖放到提权程序。
- 看不到用户映射的网络驱动器；由它打开的浏览器、资源管理器和启动器可能也带管理员权限 [推断]。
- 用别人的管理员密码时，设置存到别人的账户里。

反过来的新限制：如果游戏或启动器以管理员运行，v4 的热键、模拟输入和关闭进程对它们无效。“以管理员启动”因此只应作为排错手段。

## 五、`crates/elevate`

```rust
// main 的第一行
if let Some(code) = sctoolbox_elevate::helper_main() {
    std::process::exit(code);
}

let elevator = Elevator::default().owner(hwnd).execution_alias("SCToolBox.exe");
// 一批操作只弹一次 UAC；会阻塞，不要放在 UI 线程
match elevator.run(&[Operation::SetNvmeSectorSize { enabled: true }]) {
    Ok(done) => {}
    Err(Error::Cancelled) => {} // 用户点了“否”，不是错误，安静返回
    Err(error) => {}
}

// 先直接写，失败就提权再试一次（磁盘已满等除外，见 `rights_may_help`）
let changes = [FileChange::Write { path: "user.cfg".into(), text }];
write_game_files(&elevator, &live, &changes)?;
```

| 操作 | 限制 |
|---|---|
| `SetHosts` | 只有 4 个固定域名和公网 IP，只改带 `#StarCitizenToolBox` 的行（旧版会丢掉其后的用户内容，已修正） |
| `SetNvmeSectorSize` | 一个固定的注册表值 |
| `ChangeGameFiles` | 含 `Data.p4k` 和 `Bin64\StarCitizen.exe` 的目录；只限 `user.cfg`、`data/system.cfg`、`data/Localization/**/*.ini`、`user/**/*.xml` |
| `GrantGameAccess` | 同上，且真实路径的上级目录必须叫 `StarCitizen`；给 Users“修改”权限，跳过链接和硬链接文件 |
| `InstallAntiCheat` | 游戏自带的安装程序，签名须为 EasyAntiCheat Oy，产品 ID 由助手自己读取 |
| `LaunchRsiLauncher` | 文件名固定，签名须为 Roberts Space Industries LLC |
| `PatchRsiLauncher` | 同上；只替换 `resources\app.asar` 里启动器页面的那一个脚本，位置由助手自己在原文件中找，页面哈希须与请求一致 |
| `RestoreRsiLauncher` | 同上；换回 `app.asar` 里保留的原脚本，不接受任何内容 |

助手是同一个 exe 加 `--sctoolbox-elevated <管道> <进程号>`，做完一批就退出。请求走随机名字的单实例命名管道，不落盘；主程序核对对方是不是自己启动的进程，助手核对对方的进程号、会话和 exe 路径，并重新校验全部参数。目录全程以句柄持有，链接一律拒绝；文件用“新建再替换”，不会透过硬链接改到别处。

**挡不住的情况**：已经以该用户身份运行的恶意程序可以注入主程序，再诱使用户同意 UAC。它能做的仅限上表。其中 `InstallAntiCheat` 和 `LaunchRsiLauncher` 会从用户可写的目录启动有签名的程序，签名不包括旁边的 DLL 和 `app.asar`，恶意程序可能借此运行自己的代码；它直接对这些程序请求 UAC 也有同样效果。

`PatchRsiLauncher` 的**脚本内容无法核实**：增强数据没有签名，助手只能检查大小和标记。因此恶意程序可以借它把自己的脚本放进启动器页面（放不进主进程脚本或其他文件），之后以启动器的权限运行。启动器平时是普通权限，这不比恶意程序已有的权限多；但如果用户以管理员启动启动器，或电脑上还有别的用户，就会。见“待决定”第 2 项。

厂商换证书名称后，检查启动器和 EAC 签名的几项会报 `Unsigned`，需要更新 `src/windows/signature.rs`。

## 六、测试

已做：校验逻辑的单元测试（Linux）；Windows 部分在 MSVC 目标上通过 `cargo check` 和 clippy，并用 mingw 构建后在 **Wine 11** 中跑通了文件、联接点、硬链接、权限、hosts、注册表、管道和真实厂商签名的测试，以及主程序与助手的完整往返。Wine 没有真正的 UAC、完整性级别和 MSIX，这些都**没有**测到。EAC 安装和启动器启动也没有真正执行过。

需要在 Windows 上做（`cargo build -p sctoolbox-elevate --example elevate`，用法见文件开头）：

| | 普通 exe | MSIX 旁加载，**无** `allowElevation` | MSIX，有 |
|---|---|---|---|
| 管理员账户：同意 / 拒绝 UAC | ☐ | ☐ | ☐ |
| 标准用户 + 另一账户的密码 | ☐ | ☐ | ☐ |
| Windows 11 管理员保护开启 | ☐ | ☐ | ☐ |
| 干净系统，无 VC 运行库（Win10、Win11） | ☐ | ☐ | ☐ |
| 执行别名：开启 / 在系统设置中关闭 | – | ☐ | ☐ |
| 每个操作各一次，含真实 EAC 和启动器 | ☐ | ☐ | – |
| 从商店版 3.x 更新到 4.0 | – | – | ☐ |

## 七、待决定

1. 首次提交是否保留 `allowElevation`（建议保留）。
2. RSI 启动器增强的提权现已实现，范围是页面的一个脚本（见第五节）。**已决定随正式版提供**（2027-01-02）。仍建议之后给 `RSILauncherEnhance` 的数据加签名，由助手验证后再写入。
3. 普通版是否安装到 Program Files，以及是否购买代码签名证书（都建议）。
4. `GrantGameAccess` 给 Users“修改”权限，即本机所有用户都能改游戏文件。旧版给的是“完全控制”。也可以只给当前用户，但在多账户电脑上要重复授权。
