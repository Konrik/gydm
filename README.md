<p align="center">
  <img src="docs/cover.svg" alt="GYDM для Windows и macOS — загрузчик по публичным ссылкам Google Drive, Яндекс Диска, Dropbox и Облака Mail.ru" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Konrik/gydm/releases/latest"><img src="https://img.shields.io/github/v/release/Konrik/gydm?label=%D0%B2%D1%8B%D0%BF%D1%83%D1%81%D0%BA" alt="Последний выпуск"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/Rust-stable-orange?logo=rust" alt="Rust stable"></a>
  <a href="https://slint.dev"><img src="https://img.shields.io/badge/UI-Slint-2379f4" alt="Slint"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078d4" alt="Windows 10/11">
  <img src="https://img.shields.io/badge/macOS-13%2B-555555" alt="macOS 13 и новее">
</p>

# GYDM

Загрузчик файлов и папок по публичным ссылкам **G**oogle Drive, **Y**andex (Яндекс Диск), **D**ropbox и Облака **M**ail.ru.
Программа для Windows и macOS, написана на Rust, интерфейс на Slint.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshot-dark.png">
  <img src="docs/screenshot-light.png" alt="Окно GYDM: очередь ссылок слева, справа — файлы загрузки с прогрессом">
</picture>

## Скачать

### macOS 13 и новее

Универсальная сборка для Apple Silicon и Intel называется `gydm-0.2.2-macos-universal.zip`. Откройте [выпуск v0.2.2](https://github.com/Konrik/gydm/releases/tag/v0.2.2). Скачайте и распакуйте ZIP, затем перенесите `GYDM.app` в папку «Программы».

Сборка без нотариализации Apple. Если macOS заблокирует первый запуск, откройте «Системные настройки → Конфиденциальность и безопасность» и нажмите «Всё равно открыть» для GYDM.

### Windows 10 и 11

На странице [последнего выпуска](https://github.com/Konrik/gydm/releases/latest):

- **`gydm-…-setup.exe`** — установщик. Ставится без прав администратора, обновляется поверх старой версии.
- **`gydm-…-portable.zip`** — без установки: распакуйте в любую папку и запустите `gydm.exe`.

`.exe` пока не подписан, поэтому Windows SmartScreen может предупредить: «Подробнее» → «Выполнить в любом случае».

## Как пользоваться

1. Скопируйте ссылку на папку или файл и нажмите **Ctrl+V** (**⌘V** на macOS) в окне программы или выберите «Новая загрузка».
2. Появится список файлов с размерами. Отметьте нужные галочками — по одному, по маске (`*.mov`), по типу,
   чётные / нечётные папки.
3. Выберите папку и нажмите «Скачать».

Можно закрыть окно или выключить компьютер: после запуска загрузка продолжится с того же места.
В Windows крестик прячет окно в трей, загрузки при этом идут дальше; выход — через значок GYDM в трее.

## Что умеет

- **Докачка** после обрыва связи, закрытия программы или выключения компьютера. Без связи ждёт и пробует снова.
- **Быстро**: файл качается частями в несколько потоков, несколько файлов одновременно.
  Число потоков, файлов и ограничение скорости меняются на лету, даже во время скачивания.
- **Очередь ссылок**: порядок перетаскиванием, пауза, «Начать сейчас», список готовых.
- **Выбор на ходу**: галочки можно менять во время скачивания, изменения применяются кнопкой «Скачать отмеченные».
  Скачанные файлы серые и не трогаются.
- **Проверка файлов** по md5 / sha256, если сервис их даёт. Уже скачанный файл можно докачать, пропустить или заменить.
- **Уведомление** по завершении, светлая и тёмная тема. В Windows щелчок по уведомлению открывает папку, а во время скачивания можно запретить переход в сон.
- **Обновления** в Windows можно скачивать и устанавливать из программы. На macOS скачайте новый архив и замените `GYDM.app` в папке «Программы».

| Сервис | Без входа | Со входом в аккаунт (Alpha) |
| --- | --- | --- |
| Яндекс Диск | всё | не нужен |
| Облако Mail.ru | всё | не нужен |
| Google Drive | файлы и небольшие папки | полное дерево папок, обход лимита скачиваний |
| Dropbox | файлы; папка — одним ZIP | выбор файлов в папке и докачка |
| Dropbox Transfer | файлы; папка — одним ZIP | — |

## Настройки по умолчанию

| Параметр | Значение |
| --- | --- |
| Файлов одновременно | 2 |
| Потоков на файл | 4 |
| Ссылок одновременно | 1 |
| Крестик | прячет окно в трей в Windows, закрывает приложение на macOS |
| Запуск вместе с Windows | выключен |

Настройки и очередь лежат в `%APPDATA%\Загрузчик\` на Windows и в `~/Library/Application Support/Загрузчик/` на macOS. У переносимой версии Windows данные хранятся в папке `data` рядом с `gydm.exe`.
Журнал можно найти в подпапке `logs` или во вкладке «Журнал» в окне загрузки.

## Для разработчиков

Нужен актуальный Rust stable. Сборка для macOS проверена с Rust 1.100.1.

```bash
cargo build --release -p gydm
```

```bash
cargo test -p gydm-core -p gydm-providers
```

```bash
cargo run -p gydm --example demo
```

Сборка для Windows прямо из Linux (нужен mingw-w64):

```bash
cargo build --release -p gydm --target x86_64-pc-windows-gnu
```

Для универсальной сборки на macOS 13 и новее установите инструменты командной строки Xcode. Архив содержит `GYDM.app` для Apple Silicon и Intel.

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
MACOSX_DEPLOYMENT_TARGET=13.0 cargo build --locked --release -p gydm \
  --target aarch64-apple-darwin --target x86_64-apple-darwin
version=$(cargo pkgid --locked -p gydm)
bash installer/package-macos.sh "${version##*@}" \
  target/aarch64-apple-darwin/release/gydm target/x86_64-apple-darwin/release/gydm target/dist
```

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) на каждый push проверяет код и собирает `.exe`,
переносимый ZIP и установщик Inno Setup; выпуск публикуется по тегу `v*` или ручным запуском с флагом `release`.

| Крейт | Что внутри |
| --- | --- |
| [`core`](core/) | движок скачивания, очередь, SQLite, настройки, обновления |
| [`providers`](providers/) | по модулю на сервис: `yandex`, `mailru`, `gdrive`, `dropbox` |
| [`app`](app/) | окно на Slint, трей, аккаунты, связь с Windows |

Сервис отдаёт список файлов и прямые ссылки (`trait Provider`: `parse`, `list`, `resolve`), сами байты качает общий движок.

<details>
<summary>Ключи для входа в аккаунты Google и Dropbox</summary>

Нужно своё приложение в Google Cloud Console и Dropbox App Console. Ключи встраиваются при сборке
(`GYDM_GOOGLE_CLIENT_ID`, `GYDM_GOOGLE_CLIENT_SECRET`, `GYDM_DROPBOX_APP_KEY`) или вписываются в «Настройки → Аккаунты».
Для Dropbox нужен адрес редиректа `http://localhost:47863/`.
Права: Google — `drive.readonly`; Dropbox — `files.metadata.read`, `files.content.read`, `sharing.read`.

</details>

Шрифт Inter встроен по лицензии SIL OFL 1.1 ([`app/ui/fonts/LICENSE-Inter.txt`](app/ui/fonts/LICENSE-Inter.txt)).
