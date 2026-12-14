# Насколько DNA-DB универсальна — честная самооценка

> **Дата:** 2026-12-14 · линейка v4.3.0 (cms-edition) · все утверждения проверены по коду
> и e2e-прогонам; источники указаны построчно.
> Сопутствующие документы: [DB_COMPARISON_RU](DB_COMPARISON_RU.md) (бенчмарки),
> [SQL_FEATURES_RU](SQL_FEATURES_RU.md) (SQL-конформность 32/32),
> [CMS_EDITION_RU](CMS_EDITION_RU.md) (CMS-прогоны №1–№13).

**Короткий ответ.** DNA-DB универсальна как *совместимая замена MySQL для веб/CMS-нагрузок*:
два нативных wire-протокола, SQL-конформность 32/32 на каноническом прогоне, шесть CMS
переезжают без правки кода, эксплуатация (панель, метрики, самовосстановление) богаче ядер
MySQL и PostgreSQL из коробки. Универсальность как *движка общего назначения* выросла в
v4.4.0 (CHECK-ограничения errno 3819, ENUM/SET errno 1265, BOOLEAN, JSON-колонки errno 3141
с JSON_EXTRACT/JSON_UNQUOTE) и снова в v4.5.0: **ссылочная целостность исполняется на обеих
сторонах** (транзитивный ON DELETE CASCADE, UPDATE-проверки, errno 1451/1452, inline
REFERENCES), нативный DnaQL получил `|> UNION [ALL]` и `|> FULL [OUTER] JOIN` (FULL JOIN
транслируется из SQL), Strict-режим получил group commit (писатели делят один fsync раунда).
Осталось честное частичное: JSON без path-индексов, нет ON UPDATE CASCADE, нет представлений,
триггеров и хранимых процедур. Производительность: выигрыш у MySQL в 5 фазах из 7
(вставка 2,1×, пакет 2,6×, точечные чтения 1,8×), у PostgreSQL — в 3 из 7; узкое место
многопоточной вставки (0,5× к MySQL на прогоне v4.2.0) устранено архитектурно group commit'ом
v4.5 — свежие цифры после re-bench.

---

## 1. Ось «протоколы»: два wire-протокола в одном процессе

| Способность | DNA-DB | Чем подтверждено |
|---|---|---|
| MySQL wire protocol 4.1 | ✔ | `src/cms/mysqlwire/` — mysqli, PDO, wp-cli, mysql-клиент, mysqldump |
| Prepared statements (COM_STMT_PREPARE) | ✔ | `src/cms/mysqlwire/stmt.rs` |
| `USE db`, `SHOW DATABASES`, `SHOW TABLES` на wire | ✔ | `src/cms/compat/mod.rs` (USE), `src/cms/compat/shims_show.rs` |
| PostgreSQL wire protocol v3 | ✔ | `src/pgwire.rs` — psql, DBeaver, pgAdmin, psycopg2, pg8000, JDBC |
| Prepared statements в pgwire | ✔ | v4.2.0 (CHANGELOG, тесты pgwire) |
| MySQL-совместимые коды ошибок | ✔ | 1062/1054/1146/1213/1205… — `src/cms/compat/` (CMS_EDITION_RU.md, прогон №13) |
| Честный `SHOW CREATE TABLE` | ✔ | mysqldump roundtrip, `scripts/e2e_mysqldump_roundtrip.sh` |

Ни MySQL, ни PostgreSQL не умеют «говорить» протоколом друг друга — это уникальная
для ниши особенность DNA-DB: один сервер принимает и `mysqli`, и `psql`.

## 2. Ось «SQL»: что умеет движок

Канонический прогон соответствия — 32/32 проверок корректно
(`scripts/sql_feature_test.py`, независимый Python-оракул; для сравнения на прогоне
v3.5.0 против живых MySQL 8.4.6 и PostgreSQL 17.11: DNA-DB 25/32 → закрыто в v4.0).
Матрица ключевых возможностей (каждая ячейка проверена по коду/тестам):

| Возможность | DNA-DB | MySQL 8.0/8.4 | PostgreSQL 16/17 | Примечание |
|---|---|---|---|---|
| CREATE TABLE, PK, индексы | ✔ | ✔ | ✔ | 12 базовых типов + v4.4: ENUM/SET, BOOLEAN, JSON (`src/sql_engine/parser/ddl.rs`) |
| AUTO_INCREMENT | ✔ | ✔ | ✔ (serial) | парсер + разворот в дампах (`cms/compat/gate`) |
| INNER/LEFT/RIGHT/FULL JOIN | ✔ | ✔ | ✔ | v3.6 (`tests/sql_v36_features.rs`) |
| Скалярные/IN/EXISTS, коррелированные подзапросы | ✔ | ✔ | ✔ | `tests/sql_v36_features.rs` |
| CTE, WITH RECURSIVE | ✔ | ✔ | ✔ | v4.2.0 |
| UNION / UNION ALL | ✔ | ✔ | ✔ | SQL: v3.6/v4.2; **нативный DnaQL `|> UNION [ALL]` — v4.5** |
| Оконные функции (RANK, ROW_NUMBER, OVER) | ✔ | ✔ | ✔ | v4.2.0, `src/sql_engine/parser/select.rs` |
| ROLLUP / CUBE / WITH ROLLUP | ✔ | ✔ | ✔ (GROUP BY) | v4.2.0 |
| Транзакции BEGIN/COMMIT/ROLLBACK | ✔ | ✔ | ✔ | batch-WAL атомарность, `src/tx.rs` |
| Prepared statements | ✔ (оба протокола) | ✔ | ✔ | см. §1 |
| UPSERT | ✔ (ON CONFLICT) | ✔ (ON DUPLICATE KEY) | ✔ | `tests/sql_v36_features.rs` |
| **Online ALTER TABLE** (instant ADD/DROP/RENAME/MODIFY/CHANGE) | ✔ | частично (ALGORITHM=INSTANT — не все случаи) | ✗ (rewrite таблицы) | v4.2.0, один атомарный WAL-батч |
| EXPLAIN | ✔ | ✔ | ✔ | v3.6 |
| FOREIGN KEY (исполнение) | ✔ (v4.5) | ✔ | ✔ | INSERT-проверка родителя + **транзитивный ON DELETE CASCADE** (visit-set, циклы безопасны) + UPDATE-проверки обеих сторон (errno 1451/1452) + inline `REFERENCES` (`tests/fk_cascade_tests.rs`); нет ON UPDATE CASCADE (UPDATE родителя = RESTRICT) |
| CHECK-ограничения | ✔ (v4.4) | ✔ | ✔ | колонковые/табличные/CONSTRAINT-named, INSERT/UPDATE/upsert, errno 3819 (`tests/row_constraints_tests.rs`) |
| ENUM / SET | ✔ (v4.4) | ✔ | ✔ (CHECK) | списки допустимых значений исполняются на записи, errno 1265 |
| BOOLEAN | ✔ (v4.4, tinyint(1)) | ✔ | ✔ | TRUE = 1 / FALSE = 0 |
| JSON-тип | **частично** (v4.4) | ✔ | ✔ | TEXT-backed, валидация на записи (errno 3141), JSON_EXTRACT/JSON_UNQUOTE; без path-индексов и оператора `->` |
| FULL OUTER JOIN (нативный DnaQL) | ✔ (v4.5) | — | — | `|> FULL JOIN chr2 ON l = r`; SQL→DnaQL-транслятор переводит FULL JOIN в эту стадию (`tests/sql_v36_features.rs` — дифф с SQL-движком) |
| VIEW / TRIGGER / хранимые процедуры | ✗ | ✔ | ✔ | в планах |
| SHOW DATABASES / USE | ✔ (wire) | ✔ | ✔ (\c) | `src/cms/compat/mod.rs:398` |

## 3. Ось «CMS»: переезд без правки кода

| CMS | Версия | Путь подключения | Результат E2E |
|---|---|---|---|
| WordPress | 6.x | MySQL wire / drop-in `db.php` | **21/21 артефактов идентичны MariaDB** (CMS_EDITION_RU.md, §92,124) |
| WooCommerce | 8.x+ | wpdb + транзакции/HPOS | **12/12, 0 SQL-ошибок** |
| Drupal | 11.x | штатный PDO MySQL | web-установщик `core/install.php` ✔ |
| Joomla | 5.x | MySQLi / PDO MySQL / **PDO PgSQL** | два независимых пути |
| MediaWiki | 1.43 LTS | штатный mysqli | CLI-установщик ✔ |
| OpenCart | 4.x | штатный mysqli | официальный CLI-установщик ✔ |

Полный цикл wp-cli (установка, dbDelta, посты, меты, авторизация) воспроизводит
артефакты MariaDB 10.11.11 21/21; mysqldump roundtrip и backup/restore закрыты
e2e-скриптами.

## 4. Ось «эксплуатация»: что есть из коробки

| Возможность | DNA-DB | MySQL 8 | PostgreSQL 16 |
|---|---|---|---|
| Веб-панель администрирования (базы, таблицы, SQL/DnaQL, компакция) | ✔ встроена (:9310) | ✗ (Workbench отдельно) | ✗ (pgAdmin отдельно) |
| Prometheus-метрики + готовый дашборд Grafana | ✔ (/metrics, 11 панелей) | ✗ (экспортер отдельно) | ✗ (экспортер отдельно) |
| Самовосстановление (RS(4+2), scrubber, doctor, двойная спираль A/B) | ✔ | ✗ | ✗ |
| Выживание `kill -9` без потери подтверждённых данных | ✔ (123 408 записей, 0 потерь — v3.5 прогон) | ✔ (InnoDB) | ✔ (WAL) |
| Raft-репликация | ✔ встроенная | ✗ (Group Replication — отдельный продукт) | ✗ (расширения/патрон) |
| S3-тиринг, PITR | ✔ | частично | частично (WAL-архив) |
| TLS 1.3 + Argon2id | ✔ | ✔ | ✔ |
| Docker + compose со стеком мониторинга | ✔ | ✗ (официальный образ без панели/метрик) | ✗ |
| SHA256-пребилд + systemd-установка одной командой | ✔ (install.sh) | ✔ (apt) | ✔ (apt) |

## 5. Ось «производительность» (прогон 2026-11-09, ubuntu-latest, durability по умолчанию)

DNA-DB v4.2.0 (strict fsync) · MySQL 8.0.46 · PostgreSQL 16.15 —
полные таблицы и графики: [DB_COMPARISON_RU.md §9](DB_COMPARISON_RU.md).

| Фаза | DNA-DB | MySQL | PostgreSQL | к MySQL | к PG |
|---|---:|---:|---:|---:|---:|
| Вставка, 1 поток | 4 263 | 2 022 | **7 258** | **2,1×** | 0,6× |
| Вставка, 8 потоков | 4 472 | 8 879 | **28 415** | 0,5× | 0,16× |
| Пакет ×200 строк | **278 857** | 108 922 | 241 057 | **2,6×** | **1,2×** |
| Точечное чтение | **34 261** | 18 701 | 23 743 | **1,8×** | **1,4×** |
| Смешанная 80/20, 8 потоков | 15 380 | 15 863 | **36 243** | 0,97× (паритет) | 0,4× |
| SQL INSERT ×3 000 | 4 005 | 1 561 | **7 131** | **2,6×** | 0,6× |
| SQL SELECT по PK ×1 500 | **28 188** | 16 366 | 21 976 | **1,7×** | **1,3×** |

p99 точечного чтения: 0,040 мс (DNA-DB) против 0,081 (MySQL) и 0,062 (PG).

## 6. Честные ограничения

1. **JSON — частично** (v4.4): TEXT-backed с валидацией на записи и
   JSON_EXTRACT/JSON_UNQUOTE; нет path-индексов и оператора `->`
   (функциональный эквивалент `->>` — JSON_UNQUOTE(JSON_EXTRACT(…))).
2. **FOREIGN KEY** — исполнение закрыто в v4.5 (транзитивный CASCADE,
   UPDATE-проверки обеих сторон, inline REFERENCES, errno 1451/1452).
   Осталось: `ON UPDATE CASCADE` (UPDATE родителя сейчас = RESTRICT) и
   FK на составные ключи (цель FK должна быть первой PK-колонкой).
3. **ENUM/SET на ALTER** — MODIFY/CHANGE сбрасывает список допустимых
   значений переобъявляемой колонки (redeclaration semantics); полный
   перенос parsed-meta через Stmt::ModifyColumn — follow-up.
4. **VIEW, триггеры, хранимые процедуры** — не реализованы.
5. **Нативный DnaQL UNION** — `|> UNION [ALL] chr2` появился в v4.5, но
   правая сторона — целая хромосома: проекция правого SELECT'а не
   выразима без под-пайплайнов, поэтому SQL→DnaQL-транслятор по-прежнему
   честно отвергает SQL UNION (RIGHT JOIN тоже; FULL JOIN теперь
   транслируется).
6. **Многопоточная вставка** — узкое место ack-подтверждения strict fsync
   закрыто в v4.5 group commit (писатели делят один fsync раунда вместо
   очереди за mutation gate; ack перенесён за gate — читатель может увидеть
   ещё не fsync-нутую запись, подтверждённая потерять не может). Свежие
   цифры к MySQL/PG — после re-bench (прогон 2026-11-09 был на v4.2.0).
7. Один PK на таблицу (single-PK limitation, CMS_EDITION_RU.md §4).

## 7. Итоговая шкала универсальности

| Область | Оценка | Комментарий |
|---|---|---|
| Замена MySQL для CMS/веб | **высокая** | 2 протокола, 32/32 SQL, 6 CMS E2E, wp-cli 21/21 |
| Совместимость клиентов | **высокая** | mysqli/PDO/wp-cli/mysqldump/psql/psycopg2/JDBC/DBeaver |
| Эксплуатация | **выше ядер MySQL/PG** | панель, метрики, Grafana, doctor, Raft — в одном бинарнике |
| Движок общего назначения | **высокая (v4.5)** | CHECK/ENUM/SET/BOOLEAN/JSON/FK-исполнение закрыты; осталось: views, triggers, ON UPDATE CASCADE |
| Аналитическая нагрузка | **средняя** | GROUP BY/ROLLUP/окна есть; MT-вставка — group commit с v4.5, свежий re-bench pending |

## 8. Источники

- Бенчмарк: `docs/bench_compare_results_linux.json` (2026-11-09, DNA-DB v4.2.0,
  MySQL 8.0.46-0ubuntu0.24.04.4, PostgreSQL 16.15; durability по умолчанию).
- SQL-конформность: `docs/SQL_FEATURES_RU.md`, `docs/sql_feature_results.json`
  (канонический прогон v4.0.0: 32/32).
- CMS: `docs/CMS_EDITION_RU.md` (прогоны №1–№13), `docs/WP_MIGRATION_3STEPS_RU.md`.
- Код: `src/cms/mysqlwire/`, `src/cms/compat/`, `src/pgwire.rs`, `src/tx.rs`,
  `src/sql_engine/parser/ddl.rs`, `src/sql_engine/parser/select.rs`,
  `tests/sql_v36_features.rs`.
- Надёжность: `docs/TEST_RESULTS_RU.md` (kill9 123 408 записей / 0 потерь, chaos 3/3).
