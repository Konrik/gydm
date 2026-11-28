# gydm

Десктопный загрузчик (Windows, Rust) по публичным ссылкам Google Drive, Яндекс Диска, Dropbox и Облака Mail.ru.
Название — первые буквы сервисов.

## Источники решений

- План и логика: https://claude.ai/artifact/JzgiNdv7ZjDy5LWFpxQLCZ (документ Claude Docs, читать через инструменты docs)
- Дизайн: https://claude.ai/artifact/HhauvLTrz7mJ9FujbPUvLz, вариант B (`VariantB.dc.html`): боковая панель с очередью
- Поведение скачивания (докачка, `.part`, сброс на диск каждые 32 МБ, повторы, «Чётные / Нечётные») закреплено
  тестами движка (`core/tests/engine.rs`). Прежние эталонные `.bat`-скрипты убраны из репозитория (есть в истории git);
  в интерфейсе и документации на них не ссылаться.

## Принятые решения

- Платформа: Windows 10/11. Интерфейс на русском.
- Стек: Slint (UI), tokio, reqwest (rustls), serde, scraper, rusqlite, keyring, oauth2, tracing.
- Рабочее пространство Cargo: `core` (очередь, движок, хранилище), `providers` (по модулю на сервис), `app` (Slint).
- Сервис отдаёт дерево файлов и прямые ссылки (`trait Provider`: `parse`, `list`, `resolve`); качает общий движок.
- По умолчанию 1 загрузка и 2 файла за раз (по замеру на Яндексе), файл — в 4 потока (части по `Range`, карта `.part.map`);
  1 поток — одним соединением. Скорость, потоки и число файлов/ссылок применяются на лету.
- У начатой загрузки галочки не уходят в движок сами: «Скачать отмеченные» / «Применить». Скачанные файлы серые, не меняются.
- Обновления: GitHub Releases `Konrik/gydm` при каждом запуске, отдельное окно; установщик ставится поверх (тот же AppId),
  переносимая версия меняет `gydm.exe` (старый — `gydm.exe.old`). В диспетчере задач — «gydm downloader».
- Боковая панель раздвигается: 200–272 точки или компактная (64, одни значки); ширина — `sidebar_width` в настройках.
- Пользователю перед выпуском — переносимая сборка на тест; пуш и выпуск в `main` — после его проверки.
- Крестик по умолчанию прячет окно в трей (`close_to_tray`), выход — из меню значка. Вторая копия не запускается,
  а показывает окно первой (метка `Local\GYDM.Downloader.<хеш папки данных>`).
- Порядок этапов: каркас → движок + Яндекс → Mail.ru → очередь и SQLite → Google Drive → Dropbox → аккаунты → выпуск.

## Соглашения

- Тексты интерфейса и сообщения пользователю — по-русски, простыми словами.
- Сообщения коммитов (заголовок и описание) — по-английски. Описание выпуска (`installer/release-notes.md`) — по-русски.

## Команды

- Тесты движка и сервисов: `cargo test -p gydm-core -p gydm-providers`
- Проверка как в CI: `cargo fmt --all --check` и `cargo clippy --workspace --all-targets -- -D warnings`
- Демо окна без интернета: `cargo run -p gydm --example demo` (`GYDM_DEMO_SCENE=new|empty`, `GYDM_DEMO_DARK=1`)
- Папка данных для отладки: переменная `GYDM_DATA_DIR`; журнал: `GYDM_LOG=debug`
- Сборка Windows и установщик — в GitHub Actions (`.github/workflows/ci.yml`)
- Переносимая сборка из Linux: `cargo build --release -p gydm --target x86_64-pc-windows-gnu` (нужен mingw-w64)
- Проверка обновлений без выпуска: `GYDM_PRETEND_VERSION=0.0.1` (притвориться старой), `GYDM_UPDATE_API=<адрес>` (свой сервер)
- Скриншоты демо в Linux: Xvfb + `SLINT_BACKEND=winit-software`, `GYDM_DEMO_SCENE=settings|new|empty`, `GYDM_DEMO_TOGGLE=1`
- Картинки README — в `docs/`: `cover.svg` (логотипы из `app/ui/logos`), `screenshot-light/dark.png` — демо в 2x (`SLINT_SCALE_FACTOR=2`, `GYDM_DEMO_DL=<папка>`)
