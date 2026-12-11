; Windows installer, built by the release workflow with Inno Setup 6:
;   ISCC /DAppVersion=<x.y.z> installer\lily.iss
; Installs per user, without an admin prompt, so the app can update itself
; by running a newer installer silently with /relaunch=1.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#define AppName "Lily"
#define AppExe "lily.exe"
#define AppUserModelId "Visxoz.Lily"

[Setup]
; Never change: Windows matches updates and the uninstaller by it.
AppId={{B7890858-E228-45C7-90D8-AF4B2B565E3A}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Visxoz
AppPublisherURL=https://github.com/Visxoz/lily
AppSupportURL=https://github.com/Visxoz/lily/issues
AppUpdatesURL=https://github.com/Visxoz/lily/releases
; Copies installed as ytm-native stay in its folder, as the AppId is the same.
DefaultDirName={localappdata}\Programs\{#AppName}
DisableDirPage=auto
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\dist
OutputBaseFilename=lily_{#AppVersion}_x64-setup
SetupIconFile=..\icons\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; Close a running copy before replacing it, without asking when silent.
CloseApplications=force
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[InstallDelete]
; What versions named ytm-native left, so an upgrade leaves no dead shortcuts.
Type: files; Name: "{app}\ytm-native.exe"
Type: files; Name: "{autoprograms}\ytm-native.lnk"
Type: files; Name: "{autodesktop}\ytm-native.lnk"

[Files]
Source: "..\target\release\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; The ID the app sets on itself (platform::APP_ID), which toasts are shown under.
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; AppUserModelID: "{#AppUserModelId}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; AppUserModelID: "{#AppUserModelId}"; Tasks: desktopicon

[Registry]
; lily:// links, which a running copy is handed (launch.rs).
Root: HKCU; Subkey: "Software\Classes\lily"; ValueType: string; ValueName: ""; ValueData: "URL:Lily"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\lily"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\lily\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"",0"
Root: HKCU; Subkey: "Software\Classes\lily\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""
; Written by the app's Open at sign-in setting; only removed here.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Lily"; Flags: dontcreatekey uninsdeletevalue

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent
; After a silent update started from the app, open it again.
Filename: "{app}\{#AppExe}"; Flags: nowait; Check: Relaunch

[Code]
function Relaunch: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;
