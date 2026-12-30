#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif

[Setup]
AppId={{8E9B4C2A-7D3F-4B1E-9A5C-6F2D8E1A4B7C}
AppName=TinyTypeCorrect
AppVersion={#MyAppVersion}
AppPublisher=TinyTypeCorrect
AppPublisherURL=https://github.com/securenqwerty/TinyTypeCorrect
AppSupportURL=https://github.com/securenqwerty/TinyTypeCorrect/issues
AppUpdatesURL=https://github.com/securenqwerty/TinyTypeCorrect/releases/latest
DefaultDirName={localappdata}\Programs\TinyTypeCorrect
DefaultGroupName=TinyTypeCorrect
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible or x86compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
SetupIconFile=tinytc.ico
UninstallDisplayIcon={app}\tinytc.exe
UninstallDisplayName=TinyTypeCorrect
OutputDir=..\..\dist
OutputBaseFilename=TinyTypeCorrect-Setup
Compression=lzma2/ultra64
SolidCompression=yes
CloseApplications=force
RestartApplications=yes

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "Запускать TinyTypeCorrect вместе с Windows"; GroupDescription: "Автозапуск:"

[Files]
Source: "..\..\target\x86_64-pc-windows-msvc\release\tinytc.exe"; DestDir: "{app}"; Flags: ignoreversion; Check: Is64BitInstallMode
Source: "..\..\target\i686-pc-windows-msvc\release\tinytc.exe"; DestDir: "{app}"; Flags: ignoreversion; Check: not Is64BitInstallMode
Source: "..\..\config\default.toml"; DestDir: "{app}"; DestName: "config.toml"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\TinyTypeCorrect"; Filename: "{app}\tinytc.exe"
Name: "{autoprograms}\Удалить TinyTypeCorrect"; Filename: "{uninstallexe}"
Name: "{autodesktop}\TinyTypeCorrect"; Filename: "{app}\tinytc.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "TinyTypeCorrect"; ValueData: """{app}\tinytc.exe"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\tinytc.exe"; Description: "Запустить TinyTypeCorrect"; Flags: nowait postinstall skipifsilent
Filename: "{app}\tinytc.exe"; Flags: nowait skipifnotsilent

[UninstallRun]
Filename: "taskkill.exe"; Parameters: "/F /IM tinytc.exe"; Flags: runhidden; RunOnceId: "KillTinyTC"

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Exec('taskkill.exe', '/F /IM tinytc.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Result := '';
end;
