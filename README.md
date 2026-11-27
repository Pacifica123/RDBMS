# RDBMS — Rust Database Management System

RDBMS — учебно-инженерная СУБД на Rust. Проект строится снизу вверх: сначала байты, страницы, журнал предзаписи и восстановление, потом каталог, транзакции, SQL, индексы, расширения и переносимость.

Это не обёртка над SQLite/PostgreSQL и не попытка сразу сделать промышленную СУБД. Текущая цель проще: маленькое ядро, где каждый слой можно проверить тестами и где понятно, какие гарантии уже есть, а каких ещё нет.

## Локальный запуск

Версия **0.11.0.3**. Для сборки нужен Rust с Cargo (MSRV проекта 1.75). Все зависимости находятся в workspace. Из корня проекта:

```sh
cargo run --offline --locked -p rdbms_cli -- notes.db
```

В открывшейся оболочке выполните:

```sql
CREATE TABLE notes (id INT, body TEXT);
CREATE INDEX notes_id ON notes(id);
INSERT INTO notes VALUES (1, 'черновик'), (2, 'пример');
UPDATE notes SET body = 'готово' WHERE id = 1;
DELETE FROM notes WHERE id = 2;
SELECT body FROM notes WHERE id = 1;
```

Последняя команда выведет заголовок `body` и строку `готово`. Введите `.quit`, затем проверьте результат в новом процессе:

```sh
cargo run --offline --locked -p rdbms_cli -- notes.db -e "SELECT * FROM notes;"
```

| Режим | Как пользоваться |
| --- | --- |
| Интерактивный | Завершайте SQL точкой с запятой. Доступны многострочный ввод, комментарии `--` и апостроф в строке через `''`. |
| Скрипт | `rdbms_cli notes.db -f setup.sql`, SQL из stdin или `-e "SQL"`. Ошибка завершает процесс с кодом 1. Предыдущие успешные операторы уже зафиксированы. |
| Обзор базы | Отдельной строкой введите `.tables`, `.schema` или `.stats`. Последняя команда выводит размеры файла страниц и WAL в байтах. |
| Вывод | Запрос возвращает заголовок и строки с разделителем табуляции. NULL печатается как `\N`. В тексте экранируются обратная косая черта, табуляция и переносы строк. |
| Существующая база | По умолчанию WAL для `notes.db` — `notes.db.wal`. Для прежней пары укажите оба исходных файла, например `rdbms_cli notes.dbonrs --wal notes.wal`. |
| Готовый бинарник | `cargo build --release --locked --offline -p rdbms_cli` создаёт `target/release/rdbms_cli` (на Windows — `.exe`). |

### Хранение и восстановление

Одна база состоит из файла страниц и его WAL. Храните и копируйте **оба файла вместе после закрытия процесса**. При открытии движок проверяет журнал и восстанавливает зафиксированные страницы до чтения каталога. Обрезанная запись или ошибка контрольной суммы прерывает открытие. Журнал растёт до размера истории записей, автоматического checkpoint пока нет. Для серии строк используйте один `INSERT ... VALUES (...), (...)`: движок пишет итоговый образ каждой изменённой страницы один раз на оператор.

Предполагается один владелец пары файлов на локальной файловой системе. CLI атомарно создаёт рядом с каждым файлом маркер `*.rdbms-lock` с PID владельца. При обычном выходе маркеры удаляются. После аварийного завершения убедитесь, что процесс-владелец и другие клиенты закрыты, затем удалите только оставшиеся маркеры этой пары. Встраиваемые клиенты отвечают за исключительный доступ самостоятельно. Открывайте одни и те же файлы по согласованным путям, без hard links.

### Возможности и пределы

Работают создание таблиц и индексов, пакетная вставка, проекция, равенство в `WHERE`, обновление одной колонки и удаление строк. Без `WHERE` изменение затрагивает всю таблицу. Каждый изменяющий SQL-оператор атомарен. Транзакции из нескольких SQL-команд, JOIN, ограничения уникальности, сортировка и сетевой протокол пока вне реализованного подмножества. Страницы каталога, строк и узлов индекса ограничены размером физической страницы. Выборка материализуется в памяти, при открытии читается весь WAL. Назначение этой версии — небольшие локальные базы.

## Структура workspace

```text
crates/
  rdbms_core/       общие типы, ошибки, идентификаторы, Value, ExecResult
  rdbms_vfs/        VFS, random-access IO, sync_data, PageFile
  rdbms_page/       физическая страница, header, checksum, slotted page
  rdbms_wal/        WAL records, LSN, writer/reader, commit marker
  rdbms_recovery/   redo-only recovery loop
  rdbms_catalog/    persistent catalog, heap table metadata, extension metadata
  rdbms_tx/         transactions v0, dirty-page staging, commit/rollback
  rdbms_sql/        parser/executor маленького SQL subset
  rdbms_index/      B+Tree index v0 для равенства
  rdbms_ext_abi/    C-compatible ABI sketch для будущих расширений
  rdbms_extension/  static extension registry v0
  rdbms_android/    Android cdylib/JNI smoke boundary
  rdbms_cli/        локальная SQL-оболочка и выполнение скриптов

docs/               основная документация проекта
platform/android/   Java wrapper для JNI smoke
tests/              сквозные проверки CLI и сравнение с SQLite
.devctl/            правила devctl-патчей
tools/devctl/       локальная проверка manifest.json
```

## Правильный порядок развития

Главное правило проекта:

```text
байты → страницы → VFS/page store → WAL → recovery → каталог → heap table → транзакция → SQL subset → индекс → расширения → переносимость
```

SQL shell не является первым доказательством СУБД. Для этого проекта важнее уметь записать страницу, прочитать её после reopen, обнаружить повреждение, восстановить committed данные после WAL и только потом поднимать SQL-слой.

## Документы первого чтения

Начинать лучше в таком порядке:

1. `docs/architecture.md` — общая схема слоёв.
2. `docs/format.md` — физические форматы страницы, WAL, catalog, row, index.
3. `docs/wal.md` — как устроен журнал предзаписи.
4. `docs/recovery.md` — что делает восстановление.
5. `docs/transactions.md` — commit protocol Этап 6.
6. `docs/sql.md` — текущий SQL subset.
7. `docs/index.md` — B+Tree v0 простыми словами.
8. `docs/extension.md` и `docs/extension_abi.md` — расширения.
9. `docs/platform.md` — Windows/Android/CI boundary.
10. `docs/roadmap.md` — что уже сделано и что дальше.
11. `docs/non_goals.md` — что проект сознательно не обещает.
12. `docs/development/client_research_version_plan.md` — вердикт после MVP-клиента и план версий ядра.
13. `docs/development/versioning.md` — как читать и bump-ать версию.
14. `docs/development/devctl_patches.md` — как готовить патчи.

## Проверки

Основные команды:

```bash
cargo check --workspace
cargo test --workspace
python -B tests/differential/cli.py
python tools/devctl/validate_version_files.py
python tools/devctl/validate_patch_manifest.py .devctl/templates/patch_manifest.template.json
```

Для SQL-слоя отдельно полезно:

```bash
cargo test -p rdbms_sql
```

Для platform stage:

```bash
cargo test -p rdbms_vfs
cargo test -p rdbms_android
```

Android cross-build зависит от установленного Android target/NDK и обычно проверяется в CI.

## Как вносить изменения

Проект обновляется через devctl-патчи. Патч должен быть zip-архивом с `manifest.json`, `PATCH_SUMMARY.md` и каталогом `files/`, где лежат финальные версии изменённых файлов.

Ветка проекта: `master`. В `manifest.json` поля `base.branch` и `push.branch` должны указывать `master`.

`apply.delete` всегда пишется как массив объектов, а не строк:

```json
"delete": [
  { "path": "old/file.md", "recursive": false, "required": false }
]
```

Перед упаковкой патча нужно проверить manifest:

```bash
python tools/devctl/validate_patch_manifest.py path/to/manifest.json
```
