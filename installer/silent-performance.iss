; Inno Setup script for the Silent Performance installer.
; Build the app first (cargo build --release), then compile this file with Inno Setup 6:
;   ISCC.exe installer\silent-performance.iss
; The installer is written to target\installer.
;
; The app sets up its own launch task, startup task and Start menu shortcut (it needs them to
; start elevated without a UAC prompt), so this installer only copies the program, asks it to set
; those up (--register) and, when uninstalling, asks it to remove them again (--uninstall).

#define AppName "Silent Performance"
#define AppExe "silent-performance.exe"
#define AppExePath AddBackslash(SourcePath) + "..\target\release\" + AppExe
#define AppVersion GetStringFileInfo(AppExePath, "ProductVersion")
#define AppUrl "https://github.com/dogukanaycicek/silent-performance"

[Setup]
AppId={{83655BF1-D4F9-4C1A-A430-E9AEF7D171D4}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}/issues
AppUpdatesURL={#AppUrl}/releases
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\target\installer
OutputBaseFilename=SilentPerformance-{#AppVersion}-setup
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; The app is closed by asking it to quit (see PrepareToInstall), so the fans go back to automatic.
CloseApplications=no
VersionInfoVersion={#AppVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} setup

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "tr"; MessagesFile: "compiler:Languages\Turkish.isl"

[CustomMessages]
en.NotSupported=This computer (%1) is not on the list of supported devices. Silent Performance will only show temperatures and fan speeds there; it will not change fan, CPU or GPU settings.%n%nContinue with the installation?
tr.NotSupported=Bu bilgisayar (%1) desteklenen cihazlar listesinde yok. Silent Performance burada yalnızca sıcaklıkları ve fan hızlarını gösterir; fan, işlemci ve ekran kartı ayarlarını değiştirmez.%n%nKuruluma devam edilsin mi?
en.Registering=Setting up the launch task and the Start menu shortcut...
tr.Registering=Başlatma görevi ve Başlat menüsü kısayolu hazırlanıyor...
en.OpenPawnIO=Open the PawnIO download page (needed for CPU power and temperature limits)
tr.OpenPawnIO=PawnIO indirme sayfasını aç (işlemci güç ve sıcaklık sınırları için gerekli)
en.DeleteSettings=Also delete the settings and the log?%n%n%1%n%2
tr.DeleteSettings=Ayarlar ve günlük dosyası da silinsin mi?%n%n%1%n%2
en.UnknownModel=unknown model
tr.UnknownModel=bilinmeyen model

[Files]
Source: "{#AppExePath}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
; The PawnIO module built into the program, and its license.
Source: "..\third_party\pawnio-modules\COPYING"; DestDir: "{app}\third_party\pawnio-modules"; Flags: ignoreversion
Source: "..\third_party\pawnio-modules\README.md"; DestDir: "{app}\third_party\pawnio-modules"; Flags: ignoreversion

[Run]
Filename: "{app}\{#AppExe}"; Parameters: "--register"; StatusMsg: "{cm:Registering}"; Flags: runhidden waituntilterminated
Filename: "{sys}\schtasks.exe"; Parameters: "/run /tn ""{#AppName}"""; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: postinstall nowait runhidden skipifsilent
Filename: "https://pawnio.eu"; Description: "{cm:OpenPawnIO}"; Flags: postinstall shellexec skipifsilent; Check: NeedsPawnIO

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "--uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "Unregister"

[Code]
function BiosValue(const Name: String): String;
begin
  if not RegQueryStringValue(HKLM, 'HARDWARE\DESCRIPTION\System\BIOS', Name, Result) then
    Result := '';
  Result := Trim(Result);
end;

{ The same list as SUPPORTED_BOARDS in src/device.rs. }
function DeviceSupported: Boolean;
begin
  Result := (CompareText(BiosValue('BaseBoardManufacturer'), 'HP') = 0)
    and (CompareText(BiosValue('BaseBoardProduct'), '88D1') = 0);
end;

{ PawnIO is the driver the app uses for the CPU power and temperature limits. }
function NeedsPawnIO: Boolean;
begin
  Result := DeviceSupported and not FileExists(ExpandConstant('{commonpf64}\PawnIO\PawnIOLib.dll'));
end;

function InitializeSetup: Boolean;
var
  Model: String;
begin
  Result := True;
  if not DeviceSupported then
  begin
    Model := BiosValue('SystemProductName');
    if Model = '' then
      Model := Trim(BiosValue('BaseBoardManufacturer') + ' ' + BiosValue('BaseBoardProduct'));
    if Model = '' then
      Model := CustomMessage('UnknownModel');
    Result := SuppressibleMsgBox(FmtMessage(CustomMessage('NotSupported'), [Model]), mbInformation, MB_OKCANCEL, IDOK) = IDOK;
  end;
end;

{ An update: ask the running app to quit the normal way. It hands the fans back to the BIOS and
  waits until it has ended, so its program file can be replaced. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\{#AppExe}')) then
    Exec(ExpandConstant('{app}\{#AppExe}'), '--quit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

{ Settings and the log are kept unless the user agrees to delete them, after seeing where they are. }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Settings, Local: String;
begin
  if (CurUninstallStep = usPostUninstall) and not UninstallSilent then
  begin
    Settings := ExpandConstant('{userappdata}\SilentPerformance');
    Local := ExpandConstant('{localappdata}\SilentPerformance');
    if DirExists(Settings) or DirExists(Local) then
      if MsgBox(FmtMessage(CustomMessage('DeleteSettings'), [Settings, Local]), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(Settings, True, True, True);
        DelTree(Local, True, True, True);
      end;
  end;
end;
