; SlateHUD Per-User Windows Installer (Inno Setup 6 Unicode)
; Override defines via:
;   ISCC.exe /DAppVersion=1.6.0 /DBinaryPath=..\target\release\slate-app.exe /DOutputDir=..\dist installer\slatehud.iss

#ifndef AppVersion
  #define AppVersion "1.6.0"
#endif
#ifndef BinaryPath
  #define BinaryPath "..\target\release\slate-app.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "SlateHUD-Setup-" + AppVersion + "-x64"
#endif

[Setup]
; Stable fixed GUID AppId — never change across future releases so upgrades and WinGet track the same app.
; Inno Setup doubles only the opening '{' to escape constant expansion (writes {8E3C6B41-...}_is1).
AppId={{8E3C6B41-4F2A-4D7E-9B83-5A1F9E2C7D04}
AppName=SlateHUD
AppVersion={#AppVersion}
AppVerName=SlateHUD {#AppVersion}
AppPublisher=Element45
AppPublisherURL=https://github.com/TheElement45/slatehud-rs
AppSupportURL=https://github.com/TheElement45/slatehud-rs/issues
AppUpdatesURL=https://github.com/TheElement45/slatehud-rs/releases

; Per-user, zero-UAC, 64-bit install (%LOCALAPPDATA%\Programs\SlateHUD)
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DefaultDirName={autopf}\SlateHUD
DisableProgramGroupPage=yes
DirExistsWarning=no

; Branding & compression
LicenseFile=..\LICENSE
SetupIconFile=..\assets\slatehud.ico
UninstallDisplayIcon={app}\SlateHUD.exe
UninstallDisplayName=SlateHUD
WizardStyle=modern
Compression=lzma2/ultra64
SolidCompression=yes
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}

; Restart Manager backstop (omit AppMutex so /VERYSILENT upgrades never stall on a modal dialog;
; graceful IPC shutdown is performed in [Code] before file copy and uninstall).
CloseApplications=yes
CloseApplicationsFilter=SlateHUD.exe
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start SlateHUD automatically with Windows"; GroupDescription: "Additional options:"; Flags: unchecked
Name: "desktopicon"; Description: "Create a Desktop shortcut"; GroupDescription: "Additional options:"; Flags: unchecked

[Files]
Source: "{#BinaryPath}"; DestDir: "{app}"; DestName: "SlateHUD.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
; Same filename/location as instance.rs::install_start_menu_shortcut (%APPDATA%\Microsoft\Windows\Start Menu\Programs\SlateHUD.lnk)
Name: "{userprograms}\SlateHUD"; Filename: "{app}\SlateHUD.exe"; WorkingDir: "{app}"; Comment: "SlateHUD Native Desktop Suite"
Name: "{userdesktop}\SlateHUD"; Filename: "{app}\SlateHUD.exe"; WorkingDir: "{app}"; Comment: "SlateHUD Native Desktop Suite"; Tasks: desktopicon

[Registry]
; Matches instance.rs::set_autostart_enabled exact HKCU Run key, value name, and quoted executable path
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "SlateHUD"; ValueData: """{app}\SlateHUD.exe"""; Tasks: autostart; Flags: uninsdeletevalue

[Run]
Filename: "{app}\SlateHUD.exe"; Description: "Launch SlateHUD"; Flags: nowait postinstall skipifsilent
Filename: "{app}\SlateHUD.exe"; Flags: nowait postinstall skipifnotsilent; Check: ShouldSilentRelaunch

[Code]
const
  SLATE_MUTEX_NAME = 'Local\SlateHUD.SingleInstance';
  SLATE_TRAY_CLASS = 'SlateHudTrayMessageWindow';
  SLATE_QUIT_MSG = 'SlateHUD.Quit';
  RUN_SUBKEY = 'Software\Microsoft\Windows\CurrentVersion\Run';
  AUTOSTART_VALUE_NAME = 'SlateHUD';

function RegisterWindowMessageW(lpString: String): UINT;
  external 'RegisterWindowMessageW@user32.dll stdcall';

function FindWindowW(lpClassName: String; lpWindowName: INT_PTR): HWND;
  external 'FindWindowW@user32.dll stdcall';

function PostMessageW(hWnd: HWND; Msg: UINT; wParam: UINT_PTR; lParam: INT_PTR): BOOL;
  external 'PostMessageW@user32.dll stdcall';

function ShouldSilentRelaunch: Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), '/RELAUNCH') = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

function GracefulStopSlateHUD(): Boolean;
var
  TrayWnd: HWND;
  QuitMsg: UINT;
  ElapsedMs: Integer;
begin
  if not CheckForMutexes(SLATE_MUTEX_NAME) then
  begin
    Result := True;
    Exit;
  end;

  TrayWnd := FindWindowW(SLATE_TRAY_CLASS, 0);
  if TrayWnd <> 0 then
  begin
    QuitMsg := RegisterWindowMessageW(SLATE_QUIT_MSG);
    if QuitMsg <> 0 then
      PostMessageW(TrayWnd, QuitMsg, 0, 0);
  end;

  ElapsedMs := 0;
  while ElapsedMs < 3500 do
  begin
    Sleep(100);
    ElapsedMs := ElapsedMs + 100;
    if not CheckForMutexes(SLATE_MUTEX_NAME) then
    begin
      Result := True;
      Exit;
    end;
    { Legacy pre-1.5.1 builds do not recognize SlateHUD.Quit; fall back cleanly after 2000 ms
      if no tray window existed or the exact same tray HWND is still unresponsive so
      CloseApplications=yes / Restart Manager can take over without hanging. }
    if (ElapsedMs >= 2000) and ((TrayWnd = 0) or (FindWindowW(SLATE_TRAY_CLASS, 0) = TrayWnd)) then
    begin
      Log('SlateHUD mutex still held after 2000 ms; handing off to Restart Manager.');
      Result := False;
      Exit;
    end;
  end;

  Result := not CheckForMutexes(SLATE_MUTEX_NAME);
  if not Result then
    Log('SlateHUD mutex still held after 3500 ms; handing off to Restart Manager.');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  GracefulStopSlateHUD();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  GracefulStopSlateHUD();
  Result := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ExistingRunValue: String;
  ExpectedRunValue: String;
begin
  if CurStep = ssPostInstall then
  begin
    { If the user already has autostart enabled (e.g. from a portable install or Settings toggle),
      update HKCU\...\Run\SlateHUD to the newly installed binary even when the task is unchecked. }
    if RegQueryStringValue(HKEY_CURRENT_USER, RUN_SUBKEY, AUTOSTART_VALUE_NAME, ExistingRunValue) and
       (Trim(ExistingRunValue) <> '') then
    begin
      ExpectedRunValue := AddQuotes(ExpandConstant('{app}\SlateHUD.exe'));
      if CompareText(Trim(ExistingRunValue), ExpectedRunValue) <> 0 then
        RegWriteStringValue(HKEY_CURRENT_USER, RUN_SUBKEY, AUTOSTART_VALUE_NAME, ExpectedRunValue);
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ExistingRunValue: String;
  InstalledExe: String;
  DataDir: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    { Always remove HKCU\...\Run\SlateHUD if it points to this installed executable,
      so uninstall never leaves a stale Run entry when autostart was enabled in Settings. }
    if RegQueryStringValue(HKEY_CURRENT_USER, RUN_SUBKEY, AUTOSTART_VALUE_NAME, ExistingRunValue) then
    begin
      InstalledExe := ExpandConstant('{app}\SlateHUD.exe');
      if CompareText(Trim(RemoveQuotes(Trim(ExistingRunValue))), InstalledExe) = 0 then
        RegDeleteValue(HKEY_CURRENT_USER, RUN_SUBKEY, AUTOSTART_VALUE_NAME);
    end;

    { Preserve user configuration/notes/cache on silent uninstalls and by default interactively;
      only delete %LOCALAPPDATA%\SlateHUD when the user explicitly confirms Yes. }
    DataDir := ExpandConstant('{localappdata}\SlateHUD');
    if (not UninstallSilent) and DirExists(DataDir) then
    begin
      if MsgBox(
        'Also remove your SlateHUD configuration, notes, and cached data in %LOCALAPPDATA%\SlateHUD?',
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
