; The NIM installer: one Nexus-Setup.exe that people download and run, and that the service
; runs by itself to update NIM (crates\nim-service\src\update.rs), with
;   /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /ALLOWEDUSER=<SID>
;
; Built by installer\package.ps1 -Installer (the Release workflow) with Inno Setup 7, as a
; 64-bit program.
; The installer
;   1. checks the PC (64-bit Windows 10 1809 or later, AVX2);
;   2. on a first install, waits for System Protection to be turned on if it is off, then
;      makes a System Restore point (restore-point.ps1); if Windows cannot, it asks whether
;      to go on (a silent install stops here);
;   3. downloads Microsoft's Visual C++ and WebView2 runtimes, only where missing;
;   4. closes a running version: the manager, the service and its capture agents;
;   5. puts the programs, licences, Start menu shortcut and "Installed apps" entry in
;      place, as any installer does;
;   6. runs the installed `nexus-instance-manager-service install`, which registers and starts the
;      service, for the Windows user who opened the installer first, and opens the manager.
;
; The setup wizard and build.ps1 use `nexus-instance-manager-service install` too; run from another
; folder, it also does steps 2 and 5 (without the shortcut).
;
; It registers no uninstaller of Inno Setup's: the "Installed apps" entry opens NIM's own
; uninstall wizard, which removes everything, the shortcut included.

#ifndef AppVersion
  #error Pass /DAppVersion=<version>
#endif
; The folder with the four programs, README.md and THIRD_PARTY_NOTICES.txt.
#ifndef SourceFolder
  #error Pass /DSourceFolder=<folder>
#endif
#ifndef OutputName
  #define OutputName "Nexus-Setup"
#endif
; A version resource holds numbers only: 0.1.0-beta.1 becomes 0.1.0.
#define NumericVersion Pos("-", AppVersion) > 0 ? Copy(AppVersion, 1, Pos("-", AppVersion) - 1) : AppVersion

#define AppKey "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\NexusInstanceManager"
; The size Installed apps shows.
#define InstalledKB (FileSize(SourceFolder + "\nexus-instance-manager-service.exe") + FileSize(SourceFolder + "\nexus-instance-manager-setup.exe") + FileSize(SourceFolder + "\nexus-instance-manager-agent.exe") + FileSize(SourceFolder + "\nexus-instance-manager.exe")) / 1024

[Setup]
SetupIconFile=..\crates\nim-app\assets\nexus.ico
AppId=NexusInstanceManager
AppName=Nexus Instance Manager
AppVersion={#AppVersion}
AppVerName=Nexus Instance Manager {#AppVersion}
AppPublisher=Nexus Instance Manager
VersionInfoVersion={#NumericVersion}
VersionInfoDescription=Nexus Setup
OutputBaseFilename={#OutputName}
; Always here: the service runs only from this folder.
DefaultDirName={autopf}\nexus-instance-manager
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
DisableReadyPage=no
Uninstallable=no
; Setup asks for administrator rights only after its loader unpacked it to the user's Temp
; folder, which fails where that folder can't be written to. So installer\package.ps1 also
; marks the finished Nexus-Setup.exe as needing them, and Windows asks before it starts.
PrivilegesRequired=admin
; Setup is itself a 64-bit program, as everything it installs is.
SetupArchitecture=x64
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.17763
Compression=lzma2/max
SolidCompression=yes
; Exact file times: by them the manager tells whether a copy is the installed one.
TimeStampsInUTC=yes
WizardStyle=modern
; One picture for each screen scale: 100, 125, 150 and 200 %.
WizardImageFile=images\wizard-164.bmp,images\wizard-192.bmp,images\wizard-246.bmp,images\wizard-328.bmp
WizardSmallImageFile=images\wizard-small-55.bmp,images\wizard-small-64.bmp,images\wizard-small-83.bmp,images\wizard-small-110.bmp
; Setup closes the programs itself (StopPrograms).
CloseApplications=no
SetupLogging=yes

[Messages]
WelcomeLabel2=This installs [name/ver]: the manager, its Windows service and the Microsoft runtimes they need, if this PC does not have them yet.%n%nWhen it finishes, Nexus Instance Manager opens and helps you set up your instances.
FinishedLabel=Nexus Instance Manager is installed and its service is running. You can open it from the Start menu.
FinishedLabelNoIcons=Nexus Instance Manager is installed and its service is running.

[Files]
; ignoreversion: a beta has the same version resource as the next one.
Source: "{#SourceFolder}\nexus-instance-manager-service.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceFolder}\nexus-instance-manager-setup.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceFolder}\nexus-instance-manager-agent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceFolder}\nexus-instance-manager.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceFolder}\THIRD_PARTY_NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceFolder}\README.md"; DestDir: "{app}"; Flags: ignoreversion
; Only run from Setup's temporary folder (MakeRestorePoint).
Source: "restore-point.ps1"; Flags: dontcopy

[Icons]
; `nexus-instance-manager-service uninstall` deletes exactly this file: keep its name and place.
Name: "{commonprograms}\Nexus Instance Manager"; Filename: "{app}\nexus-instance-manager.exe"; WorkingDir: "{app}"; Comment: "Nexus Instance Manager"

[Registry]
; NIM's entry in Installed apps, which opens its own uninstall wizard. The same values as
; list_in_installed_apps in crates\nim-service\src\uninstall.rs: change both together.
Root: HKLM; Subkey: "{#AppKey}"; ValueType: string; ValueName: "DisplayName"; ValueData: "Nexus Instance Manager"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: string; ValueName: "DisplayVersion"; ValueData: "{#AppVersion}"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: string; ValueName: "Publisher"; ValueData: "Nexus Instance Manager"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: string; ValueName: "DisplayIcon"; ValueData: "{app}\nexus-instance-manager.exe"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: string; ValueName: "InstallLocation"; ValueData: "{app}"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: string; ValueName: "UninstallString"; ValueData: """{app}\nexus-instance-manager.exe"" --uninstall"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: dword; ValueName: "EstimatedSize"; ValueData: "{#InstalledKB}"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: dword; ValueName: "NoModify"; ValueData: "1"
Root: HKLM; Subkey: "{#AppKey}"; ValueType: dword; ValueName: "NoRepair"; ValueData: "1"

[Run]
; Through Explorer, so that the manager runs unelevated, as build.ps1 does. runasoriginaluser
; does nothing in a Setup that Windows started as administrator.
Filename: "{win}\explorer.exe"; Parameters: """{app}\nexus-instance-manager.exe"""; Description: "Open Nexus Instance Manager"; Flags: postinstall nowait skipifsilent; Check: CanOpenManager

[Code]
const
  // Permanent links to the newest versions, from Microsoft.
  VcRuntimeUrl = 'https://aka.ms/vc14/vc_redist.x64.exe';
  WebView2Url = 'https://go.microsoft.com/fwlink/p/?LinkId=2124703';
  VcRuntimeParameters = '/install /quiet /norestart';
  PF_AVX2_INSTRUCTIONS_AVAILABLE = 40;
  WTSUserName = 5;
  WTSDomainName = 7;
  WTS_CURRENT_SESSION = $FFFFFFFF;
  WebView2Client = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  MarkerKey = 'Software\NexusInstanceManager-Setup';
  ServiceName = 'NexusInstanceManager';
  OldServiceName = 'HvdiService';
  // How far an update is, for the window that shows it (crates\nim-app\src\update_window.rs).
  ProgressKey = 'SOFTWARE\NexusInstanceManager\Update';
  StageClosing = 1;
  StageCopying = 2;
  StageService = 3;
  StageDone = 4;
  StageFailed = 5;

var
  Progress: TOutputMarqueeProgressWizardPage;
  Download: TDownloadWizardPage;
  // Asks for System Protection to be turned on; shown only while it is off.
  ProtectionPage: TWizardPage;
  // The user the service will answer, found by PrepareToInstall.
  AllowedSid: String;
  // The service Setup stopped, while nothing has started it again; '' when none.
  StoppedService: String;
  // Why the service could not be installed; '' when it was.
  ServiceError: String;
  // Whether an update writes how far it is, and the last it wrote.
  ShowsUpdate: Boolean;
  UpdateStage, UpdatePercent: Integer;
  // Whether Setup runs with the account of the user who opened it.
  OpenedByOwnAccount: Boolean;

function IsProcessorFeaturePresent(Feature: DWORD): DWORD;
  external 'IsProcessorFeaturePresent@kernel32.dll stdcall';

function GetCurrentProcessId: DWORD;
  external 'GetCurrentProcessId@kernel32.dll stdcall';

// Handles and the strings that Windows allocates are pointers: NativeUInt, never DWORD.
function WTSQuerySessionInformation(Server: NativeUInt; SessionId, InfoClass: DWORD; var Buffer: NativeUInt; var Bytes: DWORD): BOOL;
  external 'WTSQuerySessionInformationW@wtsapi32.dll stdcall';
procedure WTSFreeMemory(Memory: NativeUInt);
  external 'WTSFreeMemory@wtsapi32.dll stdcall';
function LookupAccountName(System, Account, Sid: String; var SidSize: DWORD; Domain: String; var DomainSize, SidUse: DWORD): BOOL;
  external 'LookupAccountNameW@advapi32.dll stdcall';
function ConvertSidToStringSid(Sid: String; var Text: NativeUInt): BOOL;
  external 'ConvertSidToStringSidW@advapi32.dll stdcall';
function LocalFree(Memory: NativeUInt): NativeUInt;
  external 'LocalFree@kernel32.dll stdcall';
function StringLength(Text: NativeUInt): Integer;
  external 'lstrlenW@kernel32.dll stdcall';
function CopyString(Target: String; Source: NativeUInt): NativeUInt;
  external 'lstrcpyW@kernel32.dll stdcall';

// Copies a string that Windows allocated, and frees it.
function TakeString(Text: NativeUInt; FromWts: Boolean): String;
begin
  SetLength(Result, StringLength(Text));
  if Result <> '' then
    CopyString(Result, Text);
  if FromWts then
    WTSFreeMemory(Text)
  else
    LocalFree(Text);
end;

function SessionInformation(InfoClass: DWORD): String;
var
  Text: NativeUInt;
  Bytes: DWORD;
begin
  Result := '';
  if WTSQuerySessionInformation(0, WTS_CURRENT_SESSION, InfoClass, Text, Bytes) then
    Result := TakeString(Text, True);
end;

// Says so and returns False on a PC NIM cannot run on.
function CanRunHere: Boolean;
var
  Version: TWindowsVersion;
begin
  Result := True;
  GetWindowsVersionEx(Version);
  // Windows answers for AVX2 since version 2004 (build 19041) only.
  if (Version.Build >= 19041) and (IsProcessorFeaturePresent(PF_AVX2_INSTRUCTIONS_AVAILABLE) = 0) then
  begin
    SuppressibleMsgBox('Nexus Instance Manager needs a processor with AVX2 (Intel Core since 2013, AMD since 2015). ' +
      'This PC''s processor does not have it, so it cannot run here.', mbCriticalError, MB_OK, IDOK);
    Result := False;
  end;
end;

// The programs, and the Zydis.dll that Remote Desktop Services loads for NIM's
// Remote Desktop patch, use the Visual C++ runtime from System32.
function HasVcRuntime: Boolean;
begin
  // System32 is the 64-bit one: Setup is a 64-bit program.
  Result := FileExists(ExpandConstant('{sys}\vcruntime140.dll')) and
    FileExists(ExpandConstant('{sys}\vcruntime140_1.dll'));
end;

// Whether Windows trusts the file's signature and Microsoft made it: it is about
// to run as administrator.
function IsSignedByMicrosoft(const FileName: String): Boolean;
var
  Command: String;
  Code: Integer;
begin
  Command := '$s = Get-AuthenticodeSignature -LiteralPath ''' + FileName + '''; ' +
    'if ($s.Status -eq ''Valid'' -and $s.SignerCertificate.Subject -match ''O=Microsoft Corporation(,|$)'') { exit 0 }; exit 1';
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + Command + '"',
    '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  if not Result then
    Log(FileName + ' is not signed by Microsoft');
end;

function InitializeSetup: Boolean;
begin
  Result := CanRunHere;
end;

// Whether some version of NIM is installed. OldServiceName: one from before the first public release.
function IsInstalled: Boolean;
begin
  Result := RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\' + ServiceName) or
    RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\' + OldServiceName);
end;

{ ---- System Protection ---- }

// Whether Windows can make restore points of its own drive. Test-Protection in
// restore-point.ps1 does the same. Windows Server has none, and needs none.
function ProtectionOn: Boolean;
var
  Version: TWindowsVersion;
  Interval: Cardinal;
  Drives, Current: String;
begin
  Result := True;
  GetWindowsVersionEx(Version);
  if Version.ProductType <> VER_NT_WORKSTATION then
    exit;
  Current := 'SOFTWARE\Microsoft\Windows NT\CurrentVersion\';
  if not RegQueryDWordValue(HKLM, Current + 'SystemRestore', 'RPSessionInterval', Interval) then
    Interval := 2;
  // The protected drives, as \\?\Volume{...}\:(C%3A).
  if Interval = 0 then
    Result := False
  else if RegQueryMultiStringValue(HKLM, Current + 'SPP\Clients', '{09F7EDC5-294E-4180-AF6A-FB0E6A0E9513}', Drives) then
    Result := Pos('(' + Uppercase(Copy(ExpandConstant('{sd}'), 1, 1)) + '%3A)', Uppercase(Drives)) > 0
  else
    Result := Interval = 1;
end;

procedure OpenProtection(Sender: TObject);
var
  Code: Integer;
begin
  // The 64-bit one: a 32-bit Setup opened the 32-bit one, which has no System Protection tab.
  if not Exec(ExpandConstant('{sys}\SystemPropertiesProtection.exe'), '', '', SW_SHOWNORMAL, ewNoWait, Code) then
    MsgBox('Windows could not open System Protection: ' + SysErrorMessage(Code) + '. Search Start for "Create a restore point" instead.', mbError, MB_OK);
end;

procedure CreateProtectionPage;
var
  Text: TNewStaticText;
  Open: TNewButton;
begin
  ProtectionPage := CreateCustomPage(wpWelcome, 'System Protection is turned off',
    'Windows cannot make a restore point until you turn it on.');
  Text := TNewStaticText.Create(ProtectionPage);
  Text.Parent := ProtectionPage.Surface;
  Text.AutoSize := False;
  Text.WordWrap := True;
  Text.Width := ProtectionPage.SurfaceWidth;
  Text.Caption :=
    'Turn on System Protection for the Windows drive (' + ExpandConstant('{sd}') + '), then choose Continue.';
  Text.AdjustHeight;

  Open := TNewButton.Create(ProtectionPage);
  Open.Parent := ProtectionPage.Surface;
  Open.Top := Text.Top + Text.Height + ScaleY(16);
  Open.Width := ScaleX(170);
  Open.Height := WizardForm.NextButton.Height;
  Open.Caption := 'Open System Protection';
  Open.OnClick := @OpenProtection;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := (PageID = ProtectionPage.ID) and (WizardSilent or IsInstalled or ProtectionOn);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if (CurPageID <> ProtectionPage.ID) or WizardSilent then
    exit;
  Result := ProtectionOn;
  if Result then
    Log('System Protection was turned on')
  else
    MsgBox('System Protection is still off for the Windows drive (' + ExpandConstant('{sd}') + ').' + #13#10#13#10 +
      'Turn it on, then choose Continue.', mbInformation, MB_OK);
end;

procedure InitializeWizard;
begin
  CreateProtectionPage;
  Download := CreateDownloadPage('Downloading Microsoft runtimes',
    'Nexus Instance Manager needs these and this PC does not have them yet.', nil);
  Progress := CreateOutputMarqueeProgressPage('Installing Nexus Instance Manager',
    'This takes a moment.');
end;

{ ---- Microsoft runtimes ---- }

function IsRealVersion(const Version: String): Boolean;
begin
  Result := (Version <> '') and (Version <> '0.0.0.0');
end;

function HasWebView2(const UserSid: String): Boolean;
var
  Version: String;
begin
  Result := (RegQueryStringValue(HKLM32, 'SOFTWARE\' + WebView2Client, 'pv', Version) and IsRealVersion(Version)) or
    (RegQueryStringValue(HKU, UserSid + '\Software\' + WebView2Client, 'pv', Version) and IsRealVersion(Version));
end;

// Downloads and runs one Microsoft installer. Returns '' or what went wrong.
function InstallRuntime(const Name, Url, FileName, Parameters: String): String;
var
  Path: String;
  Code: Integer;
begin
  Result := '';
  Path := ExpandConstant('{tmp}\') + FileName;
  Download.Clear;
  Download.Add(Url, FileName, '');
  Download.Show;
  try
    try
      Download.Download;
    except
      Result := 'could not download ' + Name + ': ' + GetExceptionMessage;
    end;
  finally
    Download.Hide;
  end;
  if Result <> '' then
    exit;

  Progress.SetText('Installing ' + Name + '...', '');
  Progress.Show;
  try
    if not IsSignedByMicrosoft(Path) then
      Result := 'the downloaded ' + Name + ' is not signed by Microsoft, so it was not run'
    else if not Exec(Path, Parameters, '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Result := 'could not start ' + Name + ': ' + SysErrorMessage(Code)
    else
      Log(Name + ' ended with exit code ' + IntToStr(Code));
  finally
    Progress.Hide;
  end;
end;

{ ---- The Windows user who opened the installer ---- }

// A person's account (local, domain or Microsoft Entra), not SYSTEM.
function IsPersonSid(const Sid: String): Boolean;
begin
  Result := (Pos('S-1-5-21-', Sid) = 1) or (Pos('S-1-12-1-', Sid) = 1);
end;

// The user NIM was installed for, whom the service names when it updates itself; '' when a
// person runs Setup.
function UpdatedUserSid: String;
begin
  Result := ExpandConstant('{param:ALLOWEDUSER}');
  if not IsPersonSid(Result) then
    Result := '';
end;

// The Windows user signed in to this session, whoever's rights Setup runs with: not the
// administrator whose password UAC asked for. '' when there is none (Setup run by a
// service or over SSH).
function SessionUserSid: String;
var
  Name, Domain, LookedUpDomain, Sid: String;
  SidText: NativeUInt;
  SidSize, DomainSize, SidUse: DWORD;
begin
  Result := '';
  Name := SessionInformation(WTSUserName);
  Domain := SessionInformation(WTSDomainName);
  if Name = '' then
    exit;
  if Domain <> '' then
    Name := Domain + '\' + Name;
  // SECURITY_MAX_SID_SIZE is 68 bytes; a domain name has at most 255 characters.
  SidSize := 68;
  DomainSize := 256;
  SetLength(Sid, SidSize);
  SetLength(LookedUpDomain, DomainSize);
  if not LookupAccountName('', Name, Sid, SidSize, LookedUpDomain, DomainSize, SidUse) then
  begin
    Log('The SID of the signed-in user could not be read: ' + SysErrorMessage(DLLGetLastError));
    exit;
  end;
  if ConvertSidToStringSid(Sid, SidText) then
    Result := TakeString(SidText, False);
end;

// The user whose rights Setup runs with, who writes a one-time value in their own
// registry hive; the hive that holds it is named by their SID. '' when it cannot be found.
function ProcessUserSid: String;
var
  Token, Value: String;
  Users: TArrayOfString;
  I: Integer;
begin
  Result := '';
  Token := GetSHA256OfUnicodeString(ExpandConstant('{tmp}') + GetDateTimeString('yyyymmddhhnnsszzz', #0, #0));
  if not RegWriteStringValue(HKCU, MarkerKey, 'Token', Token) then
    exit;
  if RegGetSubkeyNames(HKU, '', Users) then
    for I := 0 to GetArrayLength(Users) - 1 do
      if RegQueryStringValue(HKU, Users[I] + '\' + MarkerKey, 'Token', Value) and (Value = Token) then
        Result := Users[I];
  RegDeleteKeyIncludingSubkeys(HKCU, MarkerKey);
end;

// Every person on the PC may use NIM; the service notes the one who opened the installer as
// its first user. '' when that cannot be told.
function OriginalUserSid: String;
var
  SessionUser, ProcessUser: String;
begin
  // An update, which the service runs as SYSTEM: nobody opened Setup.
  Result := UpdatedUserSid;
  if Result <> '' then
    exit;
  ProcessUser := ProcessUserSid;
  SessionUser := SessionUserSid;
  Result := SessionUser;
  if not IsPersonSid(Result) then
    Result := ProcessUser;
  if not IsPersonSid(Result) then
    Result := '';
  OpenedByOwnAccount := (Result <> '') and (Result = ProcessUser);
  Log('The user signed in to this session: ' + SessionUser + '; Setup runs as: ' + ProcessUser);
end;

// Explorer opens the manager as the user it runs as, who must be the one the service allows.
function CanOpenManager: Boolean;
begin
  Result := OpenedByOwnAccount;
end;

{ ---- NIM ---- }

// Whether a program can be replaced: it is not there, or nothing runs it.
function CanReplace(const FileName: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := not FileExists(FileName);
  if Result then
    exit;
  try
    Stream := TFileStream.Create(FileName, fmOpenReadWrite);
    Stream.Free;
    Result := True;
  except
    Result := False;
  end;
end;

procedure RunHidden(const Name, Parameters: String; var Code: Integer);
begin
  if not Exec(ExpandConstant('{sys}\') + Name, Parameters, '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  Log(Name + ' ' + Parameters + ' ended with exit code ' + IntToStr(Code));
end;

// Starts the service again when Setup stopped it and did not get to install it.
procedure RestartService;
var
  Code: Integer;
begin
  if StoppedService <> '' then
    RunHidden('net.exe', 'start ' + StoppedService, Code);
  StoppedService := '';
end;

procedure StopService(const Name: String);
var
  Code: Integer;
begin
  if not RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\' + Name) then
    exit;
  RunHidden('net.exe', 'stop ' + Name + ' /y', Code);
  if Code = 0 then
    StoppedService := Name;
end;

{ ---- The window that shows an update ---- }

procedure SetUpdateStage(Stage: Integer);
begin
  if not ShowsUpdate or (UpdateStage = Stage) then
    exit;
  UpdateStage := Stage;
  RegWriteDWordValue(HKLM, ProgressKey, 'Stage', Stage);
end;

procedure UpdateFailed(const Error: String);
begin
  if not ShowsUpdate or (UpdateStage >= StageDone) then
    exit;
  RegWriteStringValue(HKLM, ProgressKey, 'Error', Error);
  SetUpdateStage(StageFailed);
end;

// Opens a window that shows the update where the manager is open: Setup is silent and
// about to close it. The window is a copy of the new manager, so that it also shows when
// an older version starts the update. Under a name of its own, StopPrograms leaves it.
// Whatever goes wrong here, the update goes on.
procedure ShowUpdateWindow;
var
  Window: String;
  Shown: Cardinal;
  Code, Tries: Integer;
begin
  try
    RegDeleteKeyIncludingSubkeys(HKLM, ProgressKey);
    ShowsUpdate := RegWriteDWordValue(HKLM, ProgressKey, 'Percent', 0);
    SetUpdateStage(StageClosing);
    Window := ExpandConstant('{app}\nexus-update.exe');
    // One from an update that failed.
    if FileExists(Window) then
      RunHidden('taskkill.exe', '/F /IM nexus-update.exe', Code);
    ExtractTemporaryFile('nexus-instance-manager.exe');
    // Not from Setup's folder, which only administrators can read. A program that just
    // ended stays in use for a moment.
    Tries := 0;
    while not CopyFile(ExpandConstant('{tmp}\nexus-instance-manager.exe'), Window, False) do
    begin
      Tries := Tries + 1;
      if Tries = 10 then
      begin
        Log('The update window could not be copied');
        exit;
      end;
      Sleep(200);
    end;
    // Not waited for without end: a window that hangs must not hold up the update.
    if not Exec(Window, '--show-update ' + IntToStr(GetCurrentProcessId), ExpandConstant('{app}'), SW_HIDE, ewNoWait, Code) then
    begin
      Log('The update window could not be started: ' + SysErrorMessage(Code));
      exit;
    end;
    // It looks where the manager is open: that must not be closed before.
    Tries := 0;
    while (Tries < 100) and not RegQueryDWordValue(HKLM, ProgressKey, 'Shown', Shown) do
    begin
      Tries := Tries + 1;
      Sleep(100);
    end;
    Log('The update window was started; waited ' + IntToStr(Tries * 100) + ' ms');
  except
    Log('The update window: ' + GetExceptionMessage);
  end;
end;

// Closes the installed programs, so that they can be replaced. Returns '' or what
// still runs. Instances stay signed in: the service only disconnects from them.
function StopPrograms: String;
var
  Names: TArrayOfString;
  Folder: String;
  Code, I, Tries: Integer;
begin
  Result := '';
  Folder := ExpandConstant('{app}\');
  Progress.SetText('Closing the running version...', '');
  Progress.Show;
  try
    SetArrayLength(Names, 4);
    Names[0] := 'nexus-instance-manager.exe';
    Names[1] := 'nexus-instance-manager-agent.exe';
    Names[2] := 'nexus-instance-manager-setup.exe';
    Names[3] := 'nexus-instance-manager-service.exe';
    // The service first: it starts the agents again. Under its old name it may run
    // from this folder too.
    StopService(OldServiceName);
    StopService(ServiceName);
    for I := 0 to 2 do
      if FileExists(Folder + Names[I]) then
        RunHidden('taskkill.exe', '/F /IM ' + Names[I], Code);
    // A program that just ended stays in use for a moment; the service may still be
    // busy restarting Remote Desktop Services.
    for I := 0 to 3 do
    begin
      Tries := 0;
      while (Tries < 120) and not CanReplace(Folder + Names[I]) do
      begin
        Tries := Tries + 1;
        Sleep(500);
      end;
      if (Result = '') and not CanReplace(Folder + Names[I]) then
        Result := Names[I] + ' is still running. Close it, or restart Windows, and try again';
      if Result <> '' then
        break;
    end;
  finally
    Progress.Hide;
  end;
  if Result <> '' then
    RestartService;
end;

// Makes a System Restore point. Returns '' or why there is none. The script stops waiting
// for Windows after five minutes.
function MakeRestorePoint: String;
var
  Script, ResultFile, Command: String;
  Output: AnsiString;
  Code: Integer;
begin
  Result := '';
  Progress.SetText('Making a System Restore point...', 'This can take a few minutes.');
  Progress.Show;
  try
    ExtractTemporaryFile('restore-point.ps1');
    Script := ExpandConstant('{tmp}\restore-point.ps1');
    ResultFile := ExpandConstant('{tmp}\restore-point.txt');
    StringChangeEx(Script, '''', '''''', True);
    StringChangeEx(ResultFile, '''', '''''', True);
    // Its text as a command, not the file: an execution policy cannot refuse it.
    Command := '& ([scriptblock]::Create([IO.File]::ReadAllText(''' + Script + '''))) | ' +
      'ForEach-Object { [IO.File]::AppendAllText(''' + ResultFile + ''', [string]$_) }';
    if not Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
      '-NoProfile -NonInteractive -Command "' + Command + '"',
      '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Result := 'cannot start PowerShell: ' + SysErrorMessage(Code)
    else
    begin
      Output := '';
      LoadStringFromFile(ExpandConstant('{tmp}\restore-point.txt'), Output);
      Log('restore-point.ps1 ended with exit code ' + IntToStr(Code) + ': ' + UTF8Decode(Output));
      if Code <> 0 then
      begin
        Result := Trim(UTF8Decode(Output));
        if Result = '' then
          Result := 'PowerShell ended with exit code ' + IntToStr(Code);
      end;
    end;
  finally
    Progress.Hide;
  end;
end;

// Makes the restore point of a first install, or asks what to do without one. Returns ''
// to go on, or why Setup stops: the person chose to, or it is silent.
function RestorePointOrGoOn: String;
begin
  while True do
  begin
    Result := MakeRestorePoint;
    if Result = '' then
      exit;
    if Copy(Result, Length(Result), 1) = '.' then
      Delete(Result, Length(Result), 1);
    Log('No System Restore point: ' + Result);
    if WizardSilent then
      exit;
    case TaskDialogMsgBox('Windows could not make a restore point',
      Result + '.' + #13#10#13#10 + 'A restore point lets you undo the changes to Windows. You can install without one.',
      mbError, MB_YESNOCANCEL, ['Try again', 'Continue anyway'], 0) of
      IDYES: Log('Trying the System Restore point again');
      IDNO:
        begin
          Log('The person continues without a System Restore point');
          Result := '';
          exit;
        end;
    else
      exit;
    end;
  end;
end;

// Runs the installed `nexus-instance-manager-service install`: it registers and starts the
// service, and takes over an installation from before the names changed. Returns '' or
// its error.
function InstallService: String;
var
  ResultFile: String;
  Output: AnsiString;
  Code: Integer;
begin
  Result := '';
  WizardForm.StatusLabel.Caption := 'Installing the service...';
  ResultFile := ExpandConstant('{tmp}\install-result.txt');
  if not Exec(ExpandConstant('{app}\nexus-instance-manager-service.exe'),
    'install --restart --restore-point-made --user ' + AllowedSid + ' --result "' + ResultFile + '"',
    ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, Code) then
    Result := 'cannot start nexus-instance-manager-service.exe: ' + SysErrorMessage(Code)
  else if Code <> 0 then
  begin
    if LoadStringFromFile(ResultFile, Output) and (Output <> '') then
    begin
      Result := Trim(UTF8Decode(Output));
      if Pos('error: ', Result) = 1 then
        Delete(Result, 1, Length('error: '));
    end
    else
      Result := 'nexus-instance-manager-service install ended with exit code ' + IntToStr(Code);
  end;
end;

// What can be checked is checked here, before Setup changes anything: a text returned
// from here stops Setup and is shown (a silent one exits with 7).
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Error: String;
begin
  Result := '';
  AllowedSid := OriginalUserSid;
  if AllowedSid = '' then
  begin
    Result := 'Setup could not tell which Windows user opened it. Open it again from that user''s desktop.';
    exit;
  end;

  // Before anything changes. Not in an update, which replaces NIM's own programs only.
  if not IsInstalled then
  begin
    Error := RestorePointOrGoOn;
    if Error <> '' then
    begin
      Result := 'Nothing was installed, because Windows could not make a System Restore point first: ' + Error + '.' + #13#10#13#10 +
        'Search Start for "Create a restore point", turn protection on for the Windows drive, and try again.';
      exit;
    end;
  end;

  if not HasVcRuntime then
  begin
    Error := InstallRuntime('the Visual C++ runtime', VcRuntimeUrl, 'vc_redist.x64.exe', VcRuntimeParameters);
    // Its exit code also reports a wanted restart: what counts is that it is there.
    if (Error = '') and not HasVcRuntime then
      Error := 'the Visual C++ runtime did not install';
    if Error <> '' then
    begin
      Result := 'Nexus Instance Manager needs Microsoft''s Visual C++ runtime, but ' + Error + '.' + #13#10#13#10 +
        'Check the internet connection and try again, or install it yourself from ' + VcRuntimeUrl;
      exit;
    end;
  end;

  // Only Roblox's sign-in page needs it, and NIM's own setup checks it again. Not in an
  // update: before that user signs in, their own copy cannot be seen.
  if (UpdatedUserSid = '') and not HasWebView2(AllowedSid) then
  begin
    Error := InstallRuntime('the WebView2 runtime', WebView2Url, 'MicrosoftEdgeWebview2Setup.exe', '/silent /install');
    if (Error = '') and not HasWebView2(AllowedSid) then
      Error := 'the WebView2 runtime did not install';
    if Error <> '' then
      SuppressibleMsgBox('Nexus Instance Manager shows Roblox''s sign-in page with Microsoft''s WebView2 runtime, but ' + Error + '.' + #13#10#13#10 +
        'It will be installed anyway. Install WebView2 before you add an instance.', mbInformation, MB_OK, IDOK);
  end;

  if WizardSilent and (UpdatedUserSid <> '') then
    ShowUpdateWindow;

  // Last: nothing after it can stop Setup before the programs are replaced.
  Error := StopPrograms;
  if Error <> '' then
  begin
    Result := 'Nexus Instance Manager could not be installed: ' + Error + '.';
    UpdateFailed(Error + '.');
  end;
end;

procedure CurInstallProgressChanged(CurProgress, MaxProgress: Integer);
var
  Percent: Integer;
begin
  if not ShowsUpdate or (MaxProgress <= 0) then
    exit;
  Percent := Round(100.0 * CurProgress / MaxProgress);
  if Percent <> UpdatePercent then
  begin
    UpdatePercent := Percent;
    RegWriteDWordValue(HKLM, ProgressKey, 'Percent', Percent);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    SetUpdateStage(StageCopying);
  if CurStep <> ssPostInstall then
    exit;
  SetUpdateStage(StageService);
  ServiceError := InstallService;
  if ServiceError = '' then
  begin
    StoppedService := '';
    SetUpdateStage(StageDone);
  end
  else
  begin
    Log('The service could not be installed: ' + ServiceError);
    RestartService;
    UpdateFailed('The Windows service could not be installed: ' + ServiceError + '.');
    SuppressibleMsgBox('The programs are installed, but their Windows service is not: ' + ServiceError + '.' + #13#10#13#10 +
      'Open Nexus Instance Manager: its setup wizard can try again.', mbCriticalError, MB_OK, IDOK);
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = ProtectionPage.ID then
  begin
    Log('System Protection is off for the Windows drive');
    WizardForm.NextButton.Caption := 'Continue';
  end;
  if (CurPageID = wpFinished) and (ServiceError <> '') then
    WizardForm.FinishedLabel.Caption := 'The programs are installed, but their Windows service is not: ' + ServiceError + '.' + #13#10#13#10 +
      'Open Nexus Instance Manager: its setup wizard can try again.';
end;

// Setup itself ran to the end, but a silent install must not report success.
function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if ServiceError <> '' then
    Result := 10;
end;

// Setup ended before it could install the service, for example because a file could
// not be written.
procedure DeinitializeSetup;
begin
  RestartService;
  UpdateFailed('');
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo,
  MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
begin
  Result := 'Nexus Instance Manager {#AppVersion} will be installed in:' + NewLine + Space + ExpandConstant('{autopf}\nexus-instance-manager') + NewLine + NewLine;
  if IsInstalled then
    Result := Result +
      'Nexus Instance Manager is already installed. Your instances and settings are kept.' + NewLine + NewLine +
      'Updating closes the manager and restarts the service: every instance reconnects.' + NewLine
  else
    Result := Result +
      'First, Windows makes a System Restore point, so that you can go back. This can' + NewLine +
      'take a few minutes.' + NewLine + NewLine +
      'The service turns on Remote Desktop on this PC and adds a patch (TermWrap) that' + NewLine +
      'lets Windows run several sessions at once. Remote Desktop Services restarts once.' + NewLine;
end;
