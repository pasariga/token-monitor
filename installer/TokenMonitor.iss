[Setup]
AppId=pasariga.TokenMonitor
AppName=Token Monitor
AppVersion=1.2.0
AppPublisher=pasariga
DefaultDirName={localappdata}\Programs\Token Monitor
DefaultGroupName=Token Monitor
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.22000
OutputDir=..\dist
OutputBaseFilename=TokenMonitor-1.2.0-win-x64-Setup
Compression=lzma2
SolidCompression=yes
UninstallDisplayIcon={app}\TokenMonitor.exe
CloseApplications=yes

[Files]
Source: "..\dist\TokenMonitor.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD-PARTY-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\DEPENDENCY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Token Monitor"; Filename: "{app}\TokenMonitor.exe"
