; Установщик gydm (Inno Setup 6). Собирается в CI:
;   ISCC.exe /DAppVersion=0.1.0 /DSourceDir=<корень репозитория> installer\gydm.iss

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef SourceDir
  #define SourceDir ".."
#endif

[Setup]
AppId={{6B1F8C4E-3D7A-4E59-9C2B-7A1D5E8F0C31}
AppName=gydm
AppVerName=gydm {#AppVersion}
AppVersion={#AppVersion}
AppPublisher=gydm
VersionInfoDescription=Загрузчик по публичным ссылкам Google Drive, Яндекс Диска, Dropbox и Облака Mail.ru
DefaultDirName={autopf}\gydm
DefaultGroupName=gydm
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir={#SourceDir}\dist
OutputBaseFilename=gydm-{#AppVersion}-setup
SetupIconFile={#SourceDir}\app\assets\icon.ico
UninstallDisplayIcon={app}\gydm.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
Name: "desktopicon"; Description: "Значок на рабочем столе"; GroupDescription: "Дополнительно:"

[Files]
Source: "{#SourceDir}\target\release\gydm.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\app\ui\fonts\LICENSE-Inter.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Загрузчик (gydm)"; Filename: "{app}\gydm.exe"
Name: "{autodesktop}\Загрузчик (gydm)"; Filename: "{app}\gydm.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\gydm.exe"; Description: "Запустить Загрузчик"; Flags: nowait postinstall skipifsilent

; Очередь и настройки в %APPDATA%\Загрузчик при удалении не трогаем:
; после переустановки недокачанное продолжится.
