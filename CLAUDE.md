# gydm

Десктопный загрузчик (Windows, Rust) по публичным ссылкам Google Drive, Яндекс Диска, Dropbox и Облака Mail.ru.
Название — первые буквы сервисов.

## Источники решений

- План и логика: https://claude.ai/artifact/JzgiNdv7ZjDy5LWFpxQLCZ (документ Claude Docs, читать через инструменты docs)
- Дизайн: https://claude.ai/artifact/HhauvLTrz7mJ9FujbPUvLz, вариант B (`VariantB.dc.html`): боковая панель с очередью
- `reference/yandex_loader.bat`, `reference/mailru_loader.bat` — рабочие скрипты автора. Поведение скачивания
  (докачка, `.part`, сброс на диск каждые 32 МБ, повторы, «Чётные / Нечётные») берётся из них. Не править: это эталон.

## Принятые решения

- Платформа: Windows 10/11. Интерфейс на русском.
- Стек: Slint (UI), tokio, reqwest (rustls), serde, scraper, rusqlite, keyring, oauth2, tracing.
- Рабочее пространство Cargo: `core` (очередь, движок, хранилище), `providers` (по модулю на сервис), `app` (Slint).
- Сервис отдаёт дерево файлов и прямые ссылки (`trait Provider`: `parse`, `list`, `resolve`); качает общий движок.
- По умолчанию 1 загрузка и 1 файл за раз, как в скриптах.
- Порядок этапов: каркас → движок + Яндекс → Mail.ru → очередь и SQLite → Google Drive → Dropbox → аккаунты → выпуск.

## Соглашения

- Тексты интерфейса и сообщения пользователю — по-русски, простыми словами.
- Сообщения коммитов — по-русски.

## Команды

- Тесты движка и сервисов: `cargo test -p gydm-core -p gydm-providers`
- Проверка как в CI: `cargo fmt --all --check` и `cargo clippy --workspace --all-targets -- -D warnings`
- Демо окна без интернета: `cargo run -p gydm --example demo` (`GYDM_DEMO_SCENE=new|empty`, `GYDM_DEMO_DARK=1`)
- Папка данных для отладки: переменная `GYDM_DATA_DIR`; журнал: `GYDM_LOG=debug`
- Сборка Windows и установщик — в GitHub Actions (`.github/workflows/ci.yml`)
