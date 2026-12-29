; D1. Per-user installer. Register capabilities, never write Windows UserChoice.
#define AppName "Snail"
#define AppProg "Snail.Mailto"
#define MessageProg "Snail.Message"
#define SubscribeProg "Snail.Subscribe"
#define CalendarProg "Snail.Calendar"
#define FeedsProg "Snail.Feeds"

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

Root: HKCU; Subkey: "Software\Snail\Capabilities\URLAssociations"; ValueType: string; ValueName: "webcal"; ValueData: "{#SubscribeProg}"
Root: HKCU; Subkey: "Software\Snail\Capabilities\URLAssociations"; ValueType: string; ValueName: "feed"; ValueData: "{#SubscribeProg}"
Root: HKCU; Subkey: "Software\Snail\Capabilities\URLAssociations"; ValueType: string; ValueName: "feeds"; ValueData: "{#SubscribeProg}"
Root: HKCU; Subkey: "Software\Snail\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ics"; ValueData: "{#CalendarProg}"
Root: HKCU; Subkey: "Software\Classes\.ics\OpenWithProgids"; ValueType: string; ValueName: "{#CalendarProg}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Snail\Capabilities\FileAssociations"; ValueType: string; ValueName: ".opml"; ValueData: "{#FeedsProg}"
Root: HKCU; Subkey: "Software\Classes\.opml\OpenWithProgids"; ValueType: string; ValueName: "{#FeedsProg}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\{#SubscribeProg}"; ValueType: string; ValueData: "URL:Snail Subscribe Link"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#SubscribeProg}"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\{#SubscribeProg}\DefaultIcon"; ValueType: string; ValueData: "{app}\snail.exe,0"
Root: HKCU; Subkey: "Software\Classes\{#SubscribeProg}\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Classes\{#CalendarProg}"; ValueType: string; ValueData: "Calendar file"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#CalendarProg}\DefaultIcon"; ValueType: string; ValueData: "{app}\snail.exe,0"
Root: HKCU; Subkey: "Software\Classes\{#CalendarProg}\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Classes\{#FeedsProg}"; ValueType: string; ValueData: "Feed subscriptions"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#FeedsProg}\DefaultIcon"; ValueType: string; ValueData: "{app}\snail.exe,0"
Root: HKCU; Subkey: "Software\Classes\{#FeedsProg}\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""

Root: HKCU; Subkey: "Software\Classes\snail-mail"; ValueType: string; ValueData: "URL:Snail Search Result"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\snail-mail"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\snail-mail\shell\open\command"; ValueType: string; ValueData: """{app}\snail.exe"" ""%1"""

; Snail writes this itself when the user asks it to start at sign-in. Setup only takes it away.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Snail"; Flags: dontcreatekey uninsdeletevalue

[Code]
procedure CurStepChanged(CurStep: TSetupStep);
begin
    if CurStep = ssPostInstall then
        SaveStringToFile(ExpandConstant('{app}\.snail-installed'), 'inno-per-user', False);
end;

[UninstallDelete]
Type: files; Name: "{app}\.snail-installed"
