; HapCD Windows 安装包（Inno Setup 6，每用户安装免 UAC）
; 构建：ISCC /DMyAppVersion=<版本> hapcd.iss（CI 在 stage 目录旁运行）
#ifndef MyAppVersion
  #define MyAppVersion "0.16.1"
#endif
#define MyAppName "HapCD"
#define MyAppExeName "hapcd.exe"

[Setup]
AppId={{C7D2A914-5E63-4B8F-A1D0-93E6F2B84C57}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher=Hap Series Inc.
DefaultDirName={localappdata}\Programs\HapCD
DefaultGroupName=HapCD
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=.
OutputBaseFilename=HapCD-{#MyAppVersion}-windows-x86_64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\hapcd.exe
SetupIconFile=stage\icon.ico
CloseApplications=yes
RestartApplications=no
ChangesAssociations=no

[Languages]
; Chinese only when CI found/downloaded a compatible isl and passes
; /DWithChinese; otherwise English-only instead of failing the build
; (the unofficial isl lags new Inno message IDs and can break ISCC).
#ifdef WithChinese
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
#endif
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务："; Flags: unchecked

[Files]
Source: "stage\hapcd.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\extension\*"; DestDir: "{app}\extension"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "stage\icon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\icon.png"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\HapCD"; Filename: "{app}\hapcd.exe"; WorkingDir: "{app}"; IconFilename: "{app}\icon.ico"
Name: "{group}\卸载 HapCD"; Filename: "{uninstallexe}"
Name: "{autodesktop}\HapCD"; Filename: "{app}\hapcd.exe"; WorkingDir: "{app}"; Tasks: desktopicon; IconFilename: "{app}\icon.ico"

[Run]
Filename: "{app}\hapcd.exe"; Description: "启动 HapCD"; Flags: nowait postinstall skipifsilent
