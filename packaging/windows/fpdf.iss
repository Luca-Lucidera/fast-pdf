#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\release\fpdf.exe"
#endif
#ifndef SourceIcon
  #define SourceIcon "..\..\assets\fpdf.ico"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif
#ifndef OutputBase
  #define OutputBase "fpdf-setup"
#endif

[Setup]
AppId={{8F64D4A6-4E93-4F2B-9E7C-9D8458B5B3F1}
AppName=FPDF
AppVersion={#AppVersion}
AppPublisher=FPDF
DefaultDirName={localappdata}\Programs\fpdf
DefaultGroupName=FPDF
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
SetupIconFile={#SourceIcon}
UninstallDisplayIcon={app}\fpdf.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBase}

[Languages]
Name: "italian"; MessagesFile: "compiler:Languages\Italian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "registerpdf"; Description: "Registra FPDF per aprire i file PDF"; GroupDescription: "Integrazione di sistema:"
Name: "addpath"; Description: "Aggiungi fpdf al PATH utente (CLI)"; GroupDescription: "Integrazione di sistema:"
Name: "desktopicon"; Description: "Crea un collegamento sul Desktop"; GroupDescription: "Collegamenti:"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceIcon}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\FPDF"; Filename: "{app}\fpdf.exe"; IconFilename: "{app}\fpdf.exe"
Name: "{autodesktop}\FPDF"; Filename: "{app}\fpdf.exe"; IconFilename: "{app}\fpdf.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\fpdf.exe"; Parameters: "--register-default --no-settings"; Flags: runhidden waituntilterminated; Tasks: registerpdf
Filename: "{app}\fpdf.exe"; Description: "Avvia FPDF"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\fpdf.exe"; Parameters: "--unregister-default"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterFPDF"

[Code]
const
  EnvKey = 'Environment';

procedure AddToUserPath(Dir: string);
var
  Paths, UpperPaths, UpperDir: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    Paths := '';
  UpperPaths := ';' + Uppercase(Paths) + ';';
  UpperDir := ';' + Uppercase(Dir) + ';';
  if Pos(UpperDir, UpperPaths) = 0 then
  begin
    if (Paths <> '') and (Paths[Length(Paths)] <> ';') then
      Paths := Paths + ';';
    Paths := Paths + Dir;
    RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths);
  end;
end;

procedure RemoveFromUserPath(Dir: string);
var
  Paths, Part, NewPaths: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    Exit;
  NewPaths := '';
  while Paths <> '' do
  begin
    P := Pos(';', Paths);
    if P = 0 then
    begin
      Part := Paths;
      Paths := '';
    end
    else
    begin
      Part := Copy(Paths, 1, P - 1);
      Delete(Paths, 1, P);
    end;
    if (Part <> '') and (Uppercase(Part) <> Uppercase(Dir)) then
    begin
      if NewPaths <> '' then
        NewPaths := NewPaths + ';';
      NewPaths := NewPaths + Part;
    end;
  end;
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', NewPaths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addpath') then
    AddToUserPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveFromUserPath(ExpandConstant('{app}'));
end;
