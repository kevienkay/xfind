[Setup]
AppId=dev.fastfind.app
AppName=WingFind
AppVersion={#AppVersion}
AppPublisher=WingFind
AppPublisherURL=https://github.com/kevienkay/xfind
DefaultDirName={localappdata}\Programs\WingFind
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
SetupIconFile=..\..\assets\branding\wingfind.ico
UninstallDisplayIcon={app}\fastfind-ui.exe
OutputBaseFilename=WingFind-{#AppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "{#BinDir}\fastfind.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\fastfind-ui.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\WingFind"; Filename: "{app}\fastfind-ui.exe"; WorkingDir: "{app}"; AppUserModelID: "dev.fastfind.app"

[Run]
Filename: "{app}\fastfind-ui.exe"; Description: "Launch WingFind"; Flags: nowait postinstall skipifsilent
