; Inno Setup 6 installer script for RefLoupe v1.3.7
#define MyAppName "RefLoupe"
#define MyAppVersion "1.3.7"
#define MyAppPublisher "RefLoupe"
#define MyAppExeName "refloupe.exe"

[Setup]
AppId={{8F6D3C4A-9C7B-4E91-A612-5D9F88B01E24}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=RefLoupe-Setup-v{#MyAppVersion}
SetupIconFile=..\assets\refloupe.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "assoc_rfb"; Description: "Открывать проекты .rfb и сцены .pur в RefLoupe"; GroupDescription: "Ассоциации файлов:"

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Classes\.rfb"; ValueType: string; ValueName: ""; ValueData: "RefLoupe.Project"; Flags: uninsdeletevalue; Tasks: assoc_rfb
Root: HKA; Subkey: "Software\Classes\RefLoupe.Project"; ValueType: string; ValueName: ""; ValueData: "Проект сцены RefLoupe"; Flags: uninsdeletekey; Tasks: assoc_rfb
Root: HKA; Subkey: "Software\Classes\RefLoupe.Project\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Tasks: assoc_rfb
Root: HKA; Subkey: "Software\Classes\RefLoupe.Project\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: assoc_rfb
Root: HKA; Subkey: "Software\Classes\.pur\OpenWithProgids"; ValueType: none; ValueName: "RefLoupe.Project"; Flags: uninsdeletevalue; Tasks: assoc_rfb

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
