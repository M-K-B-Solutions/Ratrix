; Ratrix Windows Installer (Inno Setup 6)
;
; Per-user by default (%LOCALAPPDATA%\Programs\Ratrix, zero UAC prompt), with an optional
; all-users override dialog (Program Files). Overridable via iscc /D flags from CI.

#ifndef RatrixVersion
  #define RatrixVersion "0.4.12"
#endif

#ifndef RatrixVersionNumeric
  #define RatrixVersionNumeric "0.4.12.0"
#endif

#ifndef RatrixTag
  #define RatrixTag "v" + RatrixVersion
#endif

#ifndef RatrixRepoRoot
  #define RatrixRepoRoot "..\.."
#endif

#ifndef RatrixExePath
  #define RatrixExePath RatrixRepoRoot + "\target\release\ratrix.exe"
#endif

#ifndef RatrixOutputDir
  #define RatrixOutputDir RatrixRepoRoot + "\dist"
#endif

[Setup]
AppId=io.github.m_k_b_solutions.Ratrix
AppName=Ratrix
AppVersion={#RatrixVersion}
AppVerName=Ratrix {#RatrixVersion}
AppPublisher=M-K-B-Solutions
AppPublisherURL=https://github.com/M-K-B-Solutions/Ratrix
AppSupportURL=https://github.com/M-K-B-Solutions/Ratrix/issues
AppUpdatesURL=https://github.com/M-K-B-Solutions/Ratrix/releases
DefaultDirName={autopf}\Ratrix
DefaultGroupName=Ratrix
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
CloseApplications=yes
CloseApplicationsFilter=ratrix.exe
RestartApplications=yes
SetupIconFile={#RatrixRepoRoot}\assets\icons\ratrix.ico
UninstallDisplayIcon={app}\ratrix.exe
UninstallDisplayName=Ratrix
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
OutputDir={#RatrixOutputDir}
OutputBaseFilename=ratrix-{#RatrixTag}-x86_64-windows-setup
VersionInfoVersion={#RatrixVersionNumeric}
VersionInfoCompany=M-K-B-Solutions
VersionInfoProductName=Ratrix
VersionInfoProductTextVersion={#RatrixVersion}
VersionInfoDescription=Ratrix Setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "Start Ratrix when Windows starts"; GroupDescription: "Startup:"; Flags: unchecked

[Files]
Source: "{#RatrixExePath}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RatrixRepoRoot}\assets\icons\ratrix.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RatrixRepoRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RatrixRepoRoot}\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RatrixRepoRoot}\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RatrixRepoRoot}\THIRD_PARTY_LICENSES.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Ratrix"; Filename: "{app}\ratrix.exe"; AppUserModelID: "io.github.m_k_b_solutions.Ratrix"
Name: "{autodesktop}\Ratrix"; Filename: "{app}\ratrix.exe"; Tasks: desktopicon; AppUserModelID: "io.github.m_k_b_solutions.Ratrix"

[Registry]
Root: HKA; Subkey: "Software\Classes\AppUserModelId\io.github.m_k_b_solutions.Ratrix"; ValueType: string; ValueName: "DisplayName"; ValueData: "Ratrix"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\AppUserModelId\io.github.m_k_b_solutions.Ratrix"; ValueType: string; ValueName: "IconUri"; ValueData: "{app}\ratrix.ico"
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Ratrix"; ValueData: """{app}\ratrix.exe"""; Tasks: autostart; Flags: uninsdeletevalue

[Run]
Filename: "{app}\ratrix.exe"; Description: "{cm:LaunchProgram,Ratrix}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\ratrix.exe"; Flags: nowait runasoriginaluser; Check: ShouldRelaunchAfterSilentUpdate

[Code]
function ShouldRelaunchAfterSilentUpdate: Boolean;
var
  I: Integer;
begin
  Result := False;
  if not WizardSilent then
    Exit;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), '/RATRIX_RELAUNCH') = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;
