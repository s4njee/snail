; D1. Per-user installer. Register capabilities, never write Windows UserChoice.
#define AppName "Snail"
#define AppProg "Snail.Mailto"
#define MessageProg "Snail.Message"

[Setup]
AppId={{D1FBF277-11BE-4C18-BC83-C01A13237392}
AppName={#AppName}
AppVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\Snail
DefaultGroupName=Snail
UninstallDisplayIcon={app}\snail.exe
SetupIconFile={#IconPath}
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
ChangesAssociations=yes
Compression=lzma2
SolidCompression=yes
UsePreviousAppDir=yes
CloseApplications=no

[Files]
Source: "{#StageDir}\snail.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\snail-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\README-WINDOWS.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\font-licenses\*.txt"; DestDir: "{app}\font-licenses"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Snail"; Filename: "{app}\snail.exe"; AppUserModelID: "dev.snail.app"

[Registry]
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\dev.snail.app"; ValueType: string; ValueName: "DisplayName"; ValueData: "Snail"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "Snail"; ValueData: "Software\Snail\Capabilities"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Snail\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Snail"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Snail\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Mail, calendar and feeds on your own computer"
Root: HKCU; Subkey: "Software\Snail\Capabilities\URLAssociations"; ValueType: string; ValueName: "mailto"; ValueData: "{#AppProg}"
Root: HKCU; Subkey: "Software\Snail\Capabilities\FileAssociations"; ValueType: string; ValueName: ".eml"; ValueData: "{#MessageProg}"
Root: HKCU; Subkey: "Software\Classes\{#AppProg}"; ValueType: string; ValueData: "URL:Snail Mail Link"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppProg}"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\{#AppProg}\DefaultIcon"; ValueType: string; ValueData: "{app}\snail.exe,0"
Root: HKCU; Subkey: "Software\Classes\{#AppProg}\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Classes\{#MessageProg}"; ValueType: string; ValueData: "Email message"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#MessageProg}\DefaultIcon"; ValueType: string; ValueData: "{app}\snail.exe,0"
Root: HKCU; Subkey: "Software\Classes\{#MessageProg}\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Classes\.eml\OpenWithProgids"; ValueType: string; ValueName: "{#MessageProg}"; ValueData: ""; Flags: uninsdeletevalue

Root: HKCU; Subkey: "Software\Classes\snail-mail"; ValueType: string; ValueData: "URL:Snail Search Result"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\snail-mail"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\snail-mail\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""

[Code]
procedure CurStepChanged(CurStep: TSetupStep);
begin
    if CurStep = ssPostInstall then
        SaveStringToFile(ExpandConstant('{app}\.snail-installed'), 'inno-per-user', False);
end;

[UninstallDelete]
Type: files; Name: "{app}\.snail-installed"
