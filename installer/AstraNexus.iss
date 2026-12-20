#ifndef MyAppVersion
  #define MyAppVersion "2.0.1"
#endif
#ifndef MySourceExe
  #define MySourceExe "..\dist\windows\AstraNexus-Portable-" + MyAppVersion + ".exe"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\dist\windows"
#endif
#ifndef MyOutputBaseFilename
  #define MyOutputBaseFilename "AstraNexus-Setup-" + MyAppVersion
#endif

[Setup]
AppId=ru.arlekin.AstraNexus.Rust
AppName=Astra Nexus
AppVersion={#MyAppVersion}
AppVerName=Astra Nexus {#MyAppVersion}
AppPublisher=Astra Nexus Team
AppPublisherURL=https://arlekin.com.ru
AppSupportURL=https://github.com/stsoul4-ops/AstraNexusRust/releases
AppUpdatesURL=https://github.com/stsoul4-ops/AstraNexusRust/releases
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=commandline
DefaultDirName={localappdata}\Programs\AstraNexus
DefaultGroupName=Astra Nexus
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\icon.ico
UninstallDisplayName=Astra Nexus
OutputDir={#MyOutputDir}
OutputBaseFilename={#MyOutputBaseFilename}
AppMutex=Local\AstraNexusRust_SingleInstance
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
UsePreviousAppDir=yes
UsePreviousTasks=yes

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#MySourceExe}"; DestDir: "{app}"; DestName: "astra-desktop.exe"; Flags: ignoreversion
Source: "icon.ico"; DestDir: "{app}"; Flags: ignoreversion

[UninstallDelete]
Type: files; Name: "{app}\.astra-setup"

[Registry]
Root: HKCU; Subkey: "Software\AstraNexusRust"; ValueType: string; ValueName: "InstallMode"; ValueData: "setup"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\AstraNexusRust"; ValueType: string; ValueName: "InstallLocation"; ValueData: "{app}"
Root: HKCU; Subkey: "Software\AstraNexusRust"; ValueType: string; ValueName: "Version"; ValueData: "{#MyAppVersion}"
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\ru.arlekin.AstraNexus.Rust"; ValueType: string; ValueName: "DisplayName"; ValueData: "Astra Nexus"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\ru.arlekin.AstraNexus.Rust"; ValueType: string; ValueName: "IconUri"; ValueData: "{app}\icon.ico"

[Icons]
Name: "{autoprograms}\Astra Nexus"; Filename: "{app}\astra-desktop.exe"; IconFilename: "{app}\icon.ico"; AppUserModelID: "ru.arlekin.AstraNexus.Rust"
Name: "{autodesktop}\Astra Nexus"; Filename: "{app}\astra-desktop.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon; AppUserModelID: "ru.arlekin.AstraNexus.Rust"

[Run]
Filename: "{app}\astra-desktop.exe"; Description: "{cm:LaunchProgram,Astra Nexus}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\astra-desktop.exe"; Flags: nowait postinstall skipifnotsilent; Check: ShouldRelaunchSilent

[Code]
function ShouldRelaunchSilent(): Boolean;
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

function InitializeSetup(): Boolean;
var
  WaitedMs: Integer;
begin
  if WizardSilent() then
  begin
    WaitedMs := 0;
    while CheckForMutexes('Local\AstraNexusRust_SingleInstance') and (WaitedMs < 10000) do
    begin
      Sleep(250);
      WaitedMs := WaitedMs + 250;
    end;
  end;
  Result := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    SaveStringToFile(ExpandConstant('{app}\.astra-setup'), 'setup' + #13#10, False);
  end;
end;
