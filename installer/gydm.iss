; Установщик gydm (Inno Setup 6). Собирается в CI:
;   ISCC.exe /DAppVersion=0.5.0 /DSourceDir=<корень репозитория> installer\gydm.iss

#ifndef AppVersion
  #define AppVersion "0.5.0"
#endif
#ifndef SourceDir
  #define SourceDir ".."
#endif

[Setup]
AppId={{6B1F8C4E-3D7A-4E59-9C2B-7A1D5E8F0C31}
AppName=GYDM
AppVerName=GYDM {#AppVersion}
AppVersion={#AppVersion}
AppPublisher=GYDM
VersionInfoVersion={#AppVersion}
; установка поверх старой версии: та же папка, без лишних вопросов
UsePreviousAppDir=yes
UsePreviousTasks=yes
DisableDirPage=auto
DisableReadyPage=yes
; запущенный gydm.exe закрывается сам (очередь сохранена и продолжится)
CloseApplications=force
CloseApplicationsFilter=gydm.exe
RestartApplications=no
VersionInfoDescription=Загрузчик по публичным ссылкам Google Drive, Яндекс Диска, Dropbox и Облака Mail.ru
DefaultDirName={autopf}\gydm
DefaultGroupName=GYDM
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
Source: "{#SourceDir}\docs\yandex-disk.txt"; DestDir: "{app}"; DestName: "Yandex-Disk.txt"; Flags: ignoreversion
Source: "{#SourceDir}\app\ui\icon.png"; DestDir: "{app}"; DestName: "GYDM.png"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\GYDM — загрузчик"; Filename: "{app}\gydm.exe"; AppUserModelID: "GYDM.Downloader"
Name: "{autodesktop}\GYDM — загрузчик"; Filename: "{app}\gydm.exe"; AppUserModelID: "GYDM.Downloader"; Tasks: desktopicon

[InstallDelete]
; ярлыки прошлых версий с другим именем
Type: files; Name: "{autoprograms}\Загрузчик (gydm).lnk"
Type: files; Name: "{autodesktop}\Загрузчик (gydm).lnk"

[Registry]
; при удалении убрать запуск вместе с Windows (включается в настройках программы)
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "GYDM"; Flags: dontcreatekey uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\GYDM.Downloader"; Flags: dontcreatekey uninsdeletekey

[Run]
Filename: "{app}\gydm.exe"; Description: "Запустить GYDM"; Flags: nowait postinstall skipifsilent
; обновление из программы (тихая установка с /UPDATE=1) — открыть программу снова
Filename: "{app}\gydm.exe"; Flags: nowait; Check: IsUpdate

[Code]
// Очередь и настройки в %APPDATA%\Загрузчик при удалении не трогаем:
// после переустановки недокачанное продолжится.

// Запущено обновлением из программы (/UPDATE=1): после установки снова открыть GYDM.
function IsUpdate: Boolean;
begin
  Result := ExpandConstant('{param:update|0}') = '1';
end;
