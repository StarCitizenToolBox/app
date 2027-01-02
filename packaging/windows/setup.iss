; The installer, for Inno Setup 6. It takes the place of v3, which it finds by
; the AppId: the same folder, shortcuts and entry among the installed programs.
; scripts/package.py runs it:
;
;   iscc /DVersion=4.0.0 /DNumbers=4.0.0.0 /DFolder=<program's folder> /DLanguages=<.isl files> /O<to> setup.iss
;
; v3 downloads the file `V<version>_SETUP.exe` of a release and runs it as an
; administrator with /SILENT, so the file's name and AppId must stay.

#define Name "SC汉化盒子 DEV"
#define Program "SCToolBox.exe"
#define Site "https://github.com/StarCitizenToolBox/app"

[Setup]
AppId={{9702FDC1-619A-4A3B-9C3A-0F2F6F3A4AC5}
AppName={#Name}
AppVersion={#Version}
AppPublisher=xkeyc Studio
AppPublisherURL={#Site}
AppSupportURL={#Site}
AppUpdatesURL={#Site}
VersionInfoVersion={#Numbers}
DefaultDirName={autopf}\Starcitizen_Doctor
DefaultGroupName={#Name}
AllowNoIcons=yes
; A folder that only administrators can write: see docs/v4/elevation.md.
PrivilegesRequired=admin
OutputBaseFilename=V{#Version}_SETUP
SetupIconFile=app.ico
UninstallDisplayIcon={app}\{#Program}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763

[Languages]
Name: "ChineseSimplified"; MessagesFile: "{#Languages}\ChineseSimplified.isl"
Name: "ChineseTraditional"; MessagesFile: "{#Languages}\ChineseTraditional.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

; v3's files by name, because people choose their own folders, and what an older
; v4 came with.
[InstallDelete]
Type: files; Name: "{app}\starcitizen_doctor.exe"
Type: files; Name: "{app}\flutter_windows.dll"
Type: files; Name: "{app}\app_links_plugin.dll"
Type: files; Name: "{app}\desktop_multi_window_plugin.dll"
Type: files; Name: "{app}\screen_retriever_windows_plugin.dll"
Type: files; Name: "{app}\url_launcher_windows_plugin.dll"
Type: files; Name: "{app}\window_manager_plugin.dll"
Type: files; Name: "{app}\rust.dll"
Type: files; Name: "{app}\native_assets.json"
Type: files; Name: "{app}\msvcp140.dll"
Type: files; Name: "{app}\msvcp140_1.dll"
Type: files; Name: "{app}\msvcp140_app.dll"
Type: files; Name: "{app}\vcruntime140.dll"
Type: files; Name: "{app}\vcruntime140_1.dll"
Type: files; Name: "{app}\vcruntime140_app.dll"
Type: files; Name: "{app}\vcruntime140_1_app.dll"
Type: files; Name: "{app}\data\app.so"
Type: files; Name: "{app}\data\icudtl.dat"
Type: filesandordirs; Name: "{app}\data\flutter_assets"
Type: dirifempty; Name: "{app}\data"
Type: files; Name: "{app}\plugins\*.sctplug"

[Files]
Source: "{#Folder}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#Name}"; Filename: "{app}\{#Program}"
Name: "{autodesktop}\{#Name}"; Filename: "{app}\{#Program}"; Tasks: desktopicon

; Also after /SILENT, as v3 expects. Not as the administrator that installs: v4
; runs with the user's rights.
[Run]
Filename: "{app}\{#Program}"; Description: "{cm:LaunchProgram,{#StringChange(Name, '&', '&&')}}"; Flags: runasoriginaluser postinstall nowait
