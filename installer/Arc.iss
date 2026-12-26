[Setup]
AppId={{BA3CA30B-90F0-407B-88C2-819FB2209615}
AppName=Arc
AppVersion={#AppVersion}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
UsePreviousPrivileges=no
DefaultDirName={autopf}\Arc
DisableDirPage=no
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\arc.exe
OutputDir=..\target\installer
OutputBaseFilename=Arc-Setup-{#AppVersion}-win-x64
Compression=lzma2
SolidCompression=yes

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\arc.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Arc"; Filename: "{app}\arc.exe"
Name: "{autodesktop}\Arc"; Filename: "{app}\arc.exe"; Tasks: desktopicon
