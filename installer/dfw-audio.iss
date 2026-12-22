#ifndef MyAppVersion
  #define MyAppVersion "0.2.0"
#endif

#define MyAppName "DFW Audio Router"
#define MyAppPublisher "DFW Audio"
#define MyAppURL "https://github.com/DualsFWShield/DFWAudio"
#define MyAppExeName "dfw-audio.exe"

[Setup]
AppId={{D9F4A2C1-7B3E-4E8A-9C12-5F8E3D2A1B4C}}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
AllowNoIcons=yes
LicenseFile=
OutputDir=..\target\installer
OutputBaseFilename=DFW-Audio-Router-Setup-{#MyAppVersion}
SetupIconFile=..\assets\app.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
AppMutex=Local\DFWAudioRouter_SingleInstance_v1
CloseApplications=force
RestartApplications=yes

[Languages]
Name: "french"; MessagesFile: "compiler:Languages\French.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "Lancer {#MyAppName} au démarrage de Windows (réduit en arrière-plan)"; GroupDescription: "Démarrage :"
Name: "virtualcable"; Description: "Installer le câble virtuel « DFW Audio » (isolation anti-écho sans pilote audio custom, via usbip-win2 + service Windows)"; GroupDescription: "Câble virtuel (optionnel, installable plus tard dans l'app) :"

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\Désinstaller {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "DFWAudioRouter"; ValueData: """{app}\{#MyAppExeName}"" --minimized"; Tasks: autostart; Flags: uninsdeletevalue

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--vc-setup-default"; StatusMsg: "Installation du câble virtuel « DFW Audio » (usbip-win2 et service Windows)…"; Flags: runhidden waituntilterminated skipifsilent; Tasks: virtualcable
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
  ExePath: String;
  ErrorCode: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    ExePath := ExpandConstant('{app}\{#MyAppExeName}');
    if RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\DFWVirtualCables') and FileExists(ExePath) then
    begin
      ShellExec('runas', ExePath, '--vc-uninstall-service', '', SW_HIDE, ewWaitUntilTerminated, ErrorCode);
    end;
  end;
  if CurUninstallStep = usPostUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'DFWAudioRouter');
    DataDir := ExpandConstant('{userappdata}\DFWAudioRouter');
    if (not UninstallSilent) and DirExists(DataDir) then
    begin
      if MsgBox('Voulez-vous également supprimer vos réglages et profils enregistrés dans :' + #13#10 + DataDir, mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
