#ifndef MyAppVersion
  #define MyAppVersion "0.6.0"
#endif

[Setup]
AppId={{8F6C6D59-3E8E-4A3F-B5F0-9D4C957B2E11}
AppName=Unzippy
AppVersion={#MyAppVersion}
AppVerName=Unzippy {#MyAppVersion}
AppPublisher=feffelicious
AppPublisherURL=https://github.com/feffelicious/unzippy
AppSupportURL=https://github.com/feffelicious/unzippy/issues
AppUpdatesURL=https://github.com/feffelicious/unzippy/releases
DefaultDirName={localappdata}\Programs\Unzippy
DisableDirPage=no
DefaultGroupName=Unzippy
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=unzippy-v{#MyAppVersion}-x86_64-windows-setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\assets\unzippy.ico
UninstallDisplayIcon={app}\unzippy-gui.exe

[Tasks]
Name: "contextmenu"; Description: "Add Unzippy to Explorer right-click menu and ""Open with"" for .zip files"; GroupDescription: "Shell integration:"
Name: "addtopath"; Description: "Add unzippy CLI to your user PATH"; GroupDescription: "Shell integration:"

[Files]
Source: "..\..\target\x86_64-pc-windows-msvc\release\unzippy.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\x86_64-pc-windows-msvc\release\unzippy-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\x86_64-pc-windows-msvc\release\unzippy_shell.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "win11\*"; DestDir: "{app}\win11"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Unzippy"; Filename: "{app}\unzippy-gui.exe"

[Run]
Filename: "{app}\unzippy-gui.exe"; Parameters: "--install --quiet"; Tasks: contextmenu and not addtopath; Flags: waituntilterminated
Filename: "{app}\unzippy-gui.exe"; Parameters: "--install --add-to-path --quiet"; Tasks: contextmenu and addtopath; Flags: waituntilterminated
Filename: "{app}\unzippy-gui.exe"; Parameters: "--add-to-path --quiet"; Tasks: addtopath and not contextmenu; Flags: waituntilterminated

[UninstallRun]
Filename: "{app}\unzippy-gui.exe"; Parameters: "--uninstall --quiet"; Flags: waituntilterminated; RunOnceId: "UnzippyUninstallReg"
