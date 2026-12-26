[Setup]
AppId=dev.fastfind.app
AppName=FastFind
AppVersion={#AppVersion}
AppPublisher=FastFind
AppPublisherURL=https://github.com/kevienkay/xfind
DefaultDirName={localappdata}\Programs\FastFind
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\fastfind-ui.exe
OutputBaseFilename=FastFind-{#AppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "{#BinDir}\fastfind.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\fastfind-ui.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\FastFind"; Filename: "{app}\fastfind-ui.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\fastfind-ui.exe"; Description: "Launch FastFind"; Flags: nowait postinstall skipifsilent
