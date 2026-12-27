; Instalador por usuário. Só a prioridade dos jogos pede administrador.
; Compilado por scripts/release.ps1,
; que passa AppVersion, DaemonExe, UiExe, ScreenExe e OutputDir.
#if !Defined(AppVersion) || !Defined(DaemonExe) || !Defined(UiExe) || !Defined(ScreenExe) || !Defined(OutputDir)
  #error Use scripts/release.ps1
#endif

[Setup]
; Nunca mude: é por ele que uma versão substitui a outra.
AppId={{7E0B7C52-3B0E-4C0B-9B0C-6A5D1F5C8E21}
AppName=Disgraçord
AppVersion={#AppVersion}
AppPublisher=Disgraçord
DefaultDirName={localappdata}\Programs\Disgraçord
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=Disgracord-Setup-v{#AppVersion}
SetupIconFile=..\assets\disgracord.ico
UninstallDisplayIcon={app}\disgracord.exe
UninstallDisplayName=Disgraçord
VersionInfoVersion={#AppVersion}
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
DisableDirPage=yes
DisableProgramGroupPage=yes
CloseApplications=force
RestartApplications=no

[Languages]
Name: "brazilianportuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Tasks]
Name: "desktopicon"; Description: "Criar atalho na área de trabalho"

[Files]
Source: "{#UiExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#DaemonExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ScreenExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Disgraçord"; Filename: "{app}\disgracord.exe"; WorkingDir: "{app}"; AppUserModelID: "Disgracord.Desktop"
Name: "{userdesktop}\Disgraçord"; Filename: "{app}\disgracord.exe"; WorkingDir: "{app}"; AppUserModelID: "Disgracord.Desktop"; Tasks: desktopicon

[Registry]
; Criada pelo daemon, para os avisos do Windows.
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Disgracord.Desktop"; Flags: dontcreatekey uninsdeletekey

[Run]
Filename: "{app}\disgracord.exe"; Description: "Abrir o Disgraçord"; Flags: postinstall nowait skipifsilent
; O auto-update passa /relaunch=1.
Filename: "{app}\disgracord.exe"; Flags: nowait; Check: ShouldRelaunch

[Code]
function ShouldRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;

{ O valor que o daemon grava para o Windows abrir os jogos com prioridade alta. }
function GamesRaised: Boolean;
var
  Priority: Cardinal;
begin
  Result := RegQueryDWordValue(HKLM64,
    'SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\tslgame.exe\PerfOptions',
    'CpuPriorityClass', Priority) and (Priority = 3);
end;

{ Quem desligou a opção no programa não a recebe de volta ao atualizar. }
function ShouldRaiseGames: Boolean;
var
  Config: AnsiString;
begin
  Result := not GamesRaised;
  if Result and LoadStringFromFile(ExpandConstant('{localappdata}\Disgracord\config.toml'), Config) then
    Result := Pos('game_priority = false', String(Config)) = 0;
end;

{ Depois de reabrir o programa, e recusar o pedido não é erro. }
procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if (CurStep = ssPostInstall) and ShouldRaiseGames then
    ShellExec('runas', ExpandConstant('{app}\disgracord-daemon.exe'),
      '--game-launch-priority on', '', SW_HIDE, ewNoWait, Code);
end;

{ Por nome, e não só os desta pasta: uma cópia antiga aberta de outro lugar
  seguraria o Named Pipe, e a interface nova falaria com o daemon velho. }
procedure CloseDisgracord;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'),
    '/F /IM disgracord.exe /IM disgracord-daemon.exe /IM disgracord-screen.exe', '', SW_HIDE,
    ewWaitUntilTerminated, Code);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  CloseDisgracord;
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    CloseDisgracord;
    if GamesRaised then
      ShellExec('runas', ExpandConstant('{app}\disgracord-daemon.exe'),
        '--game-launch-priority off', '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
end;
