# Настройки Prometheus

pg_doorman отдаёт Prometheus-метрики на HTTP-сервере из секции `[web]`. Включите `/metrics` через `[web]`; таблицы ниже показывают, какие состояния пулера отражают метрики.

## Включение HTTP-сервера

`/metrics` и встроенная веб-консоль обслуживаются одним и тем же HTTP-сервером `[web]`. Старые ключи `prometheus.*` пока принимаются как алиасы `web.*`, но новые конфиги должны использовать `[web]`.

```yaml
web:
  enabled: true     # включить HTTP-сервер для /metrics
  host: "0.0.0.0"
  port: 9127
  # Веб-консоль по умолчанию выключена; см. руководство по веб-консоли
  ui: false
  ui_anonymous: false
```

### Опции конфигурации

Полное описание веб-консоли — в [Веб-консоли](../guides/web-ui.md). Минимум для `/metrics`:

| Опция | Описание | По умолчанию |
|-------|----------|--------------|
| `enabled` | Включить или отключить HTTP-сервер с `/metrics`. | `false` |
| `host` | Адрес, на котором HTTP-сервер принимает соединения. | `"0.0.0.0"` |
| `port` | Порт HTTP-сервера. | `9127` |

## Настройка Prometheus

Добавьте следующий job в конфигурацию Prometheus, чтобы собирать метрики с pg_doorman:

```yaml
scrape_configs:
  - job_name: 'pg_doorman'
    static_configs:
      - targets: ['<pg_doorman_host>:9127']
```

Замените `<pg_doorman_host>` на имя хоста или IP-адрес вашего инстанса pg_doorman.

## Доступные метрики

pg_doorman экспортирует следующие метрики:

### Системные метрики

| Метрика | Описание |
|---------|----------|
| `pg_doorman_total_memory` | Общий объём памяти, выделенный процессу pg_doorman, в байтах. Позволяет отслеживать потребление памяти приложением. |

### Метрики соединений

| Метрика | Описание |
|---------|----------|
| `pg_doorman_connections_total` | Накопительный счётчик принятых клиентских соединений по типу: `plain` (без TLS), `tls`, `cancel` (запрос отмены), `total` (сумма). Для темпа подключений используйте `rate(pg_doorman_connections_total[5m])`. |
| `pg_doorman_connection_count` | Устаревшая gauge-версия `pg_doorman_connections_total`; будет удалена в 3.10. Новые правила и панели должны использовать `pg_doorman_connections_total`. |

### Метрики сокетов (только Linux)

| Метрика | Описание |
|---------|----------|
| `pg_doorman_sockets` | Счётчик сокетов, используемых pg_doorman, по типу сокета. Типы: 'tcp' (IPv4 TCP-сокеты), 'tcp6' (IPv6 TCP-сокеты), 'unix' (Unix domain sockets), 'unknown' (сокеты нераспознанного типа). Доступно только в Linux. |

### Метрики пула

| Метрика | Описание |
|---------|----------|
| `pg_doorman_pools_clients` | Число клиентов в пулах соединений по статусу, пользователю и базе. Значения статуса: `idle` (подключён, но не выполняет запросы), `waiting` (ждёт серверного соединения), `active` (выполняет запросы). |
| `pg_doorman_pools_servers` | Число серверов в пулах соединений по статусу, пользователю и базе. Значения статуса: `active` (обслуживает клиента) и `idle` (свободен для новых соединений). |
| `pg_doorman_pools_bytes_total` | Накопительный счётчик байт, переданных через пулы соединений, по направлению (`received`/`sent`), пользователю и базе. Для пропускной способности используйте `rate(pg_doorman_pools_bytes_total[5m])`. |
| `pg_doorman_pools_bytes` | Устаревшая gauge-версия `pg_doorman_pools_bytes_total`; будет удалена в 3.10. |
| `pg_doorman_pool_size` | Сконфигурированный максимальный размер пула на пользователя и базу. Полезен для расчёта оставшейся ёмкости пула вместе с pg_doorman_pools_servers. |
| `pg_doorman_backend_startup_parameter_errors_total` | Накопительный счётчик запусков бэкенда, которые PostgreSQL отклонил из-за `startup_parameters`. Лейблы: пул и SQLSTATE. Отклонённый параметр и имя пользователя пишутся в строку лога уровня `warn`, а не в лейблы метрики. |
| `pg_doorman_startup_parameters_dropped_total` | Накопительный счётчик событий, когда pg_doorman отбросил `startup_parameters` до отправки `StartupMessage`. Лейблы: пул и причина (`cascade_budget_exceeded`, `packet_cap_exceeded`, `auth_query_oversize`, `auth_query_overlay_oversize`, `auth_query_bad_type`, `auth_query_invalid_json`, `auth_query_invalid_shape`, `auth_query_invalid_entry`, `dedicated_mode`). |

### Метрики запросов и транзакций

| Метрика | Описание |
|---------|----------|
| `pg_doorman_pools_query_duration_seconds` | Гистограмма времени выполнения запросов на стороне PostgreSQL по пулу, в секундах. Квантили считайте через `histogram_quantile(q, sum by (le, user, database) (rate(pg_doorman_pools_query_duration_seconds_bucket[5m])))`; QPS — через `rate(..._count[5m])`. |
| `pg_doorman_pools_transaction_duration_seconds` | Гистограмма полного времени транзакций по пулу, в секундах. Агрегируется так же, как `pg_doorman_pools_query_duration_seconds`. |
| `pg_doorman_pools_wait_duration_seconds` | Гистограмма времени ожидания выдачи backend-соединения клиенту, в секундах. Для p99 используйте `histogram_quantile(0.99, ...)`. |
| `pg_doorman_pools_transactions_total` | Накопительный счётчик транзакций по пулу. Для TPS используйте `rate(pg_doorman_pools_transactions_total[5m])`. |
| `pg_doorman_pools_queries_percentile` | Устаревшая метрика; будет удалена в 3.10. Это заранее посчитанные перцентили, которые нельзя корректно суммировать между репликами. Используйте `pg_doorman_pools_query_duration_seconds_bucket` и `histogram_quantile()`. |
| `pg_doorman_pools_transactions_percentile` | Устаревшая метрика; будет удалена в 3.10. Используйте `pg_doorman_pools_transaction_duration_seconds`. |
| `pg_doorman_pools_transactions_count` | Устаревшая gauge-версия `pg_doorman_pools_transactions_total`; будет удалена в 3.10. |
| `pg_doorman_pools_transactions_total_time` | Сумма времени выполнения транзакций в пулах соединений, по пользователю и базе. В миллисекундах. |
| `pg_doorman_pools_queries_total` | Накопительный счётчик запросов по пулу. Для QPS используйте `rate(pg_doorman_pools_queries_total[5m])`. |
| `pg_doorman_pools_queries_count` | Устаревшая gauge-версия `pg_doorman_pools_queries_total`; будет удалена в 3.10. |
| `pg_doorman_pools_queries_total_time` | Сумма времени выполнения запросов в пулах соединений, по пользователю и базе. В миллисекундах. |
| `pg_doorman_pools_avg_wait_time` | Устаревшая метрика; будет удалена в 3.10. Это среднее значение, которое сглаживает пики хвостовой задержки. Используйте `pg_doorman_pools_wait_duration_seconds_bucket` и `histogram_quantile()`. |

### Метрики auth_query

Эти метрики доступны только когда `auth_query` сконфигурирован для одного или нескольких пулов.

| Метрика | Описание |
|---------|----------|
| `pg_doorman_auth_query_cache_total` | Накопительные события кеша auth_query по типу (`hits`/`misses`/`refetches`/`rate_limited`) и базе. Текущее число записей остаётся в `pg_doorman_auth_query_cache{type="entries"}`. |
| `pg_doorman_auth_query_auth_total` | Накопительный счётчик результатов auth_query-аутентификации по `result` (`success`/`failure`) и базе. |
| `pg_doorman_auth_query_executor_total` | Накопительный счётчик событий исполнителя auth_query по типу (`queries`/`errors`) и базе. |
| `pg_doorman_auth_query_dynamic_pools_total` | Накопительный счётчик событий жизненного цикла динамических пулов auth_query по типу (`created`/`destroyed`) и базе. Текущее число пулов остаётся в `pg_doorman_auth_query_dynamic_pools{type="current"}`. |
| `pg_doorman_auth_query_cache` | Текущее число закешированных учётных данных (`type="entries"`). Накопительные значения в этой метрике устарели; используйте `pg_doorman_auth_query_cache_total`. |
| `pg_doorman_auth_query_auth` | Устаревшая gauge-версия `pg_doorman_auth_query_auth_total`; будет удалена в 3.10. |
| `pg_doorman_auth_query_executor` | Устаревшая gauge-версия `pg_doorman_auth_query_executor_total`; будет удалена в 3.10. |
| `pg_doorman_auth_query_dynamic_pools` | Метрики жизненного цикла динамических пулов auth_query по типу и базе. Типы: `current` (сейчас активные динамические пулы), `created` (всего создано с момента старта), `destroyed` (всего удалено сборщиком или при RELOAD). Имеет смысл только в passthrough mode. |

### Метрики серверов

| Метрика | Описание |
|---------|----------|
| `pg_doorman_servers_prepared_hits` | Текущая сумма попаданий в кеш prepared statements по активным бэкендам пула, с лейблами `user` и `database`. Gauge может уменьшаться при ротации бэкендов; для `rate()` используйте `pg_doorman_servers_prepared_hits_total`. |
| `pg_doorman_servers_prepared_misses` | Текущая сумма промахов prepared statements по активным бэкендам пула, с лейблами `user` и `database`. Gauge может уменьшаться при ротации бэкендов; для `rate()` используйте `pg_doorman_servers_prepared_misses_total`. |
| `pg_doorman_servers_prepared_hits_total` | Накопительный счётчик попаданий в кеш prepared statements по всем бэкендам пула, с лейблами `user` и `database`. Используйте `rate()` для скорости попаданий. |
| `pg_doorman_servers_prepared_misses_total` | Накопительный счётчик промахов prepared statements по всем бэкендам пула, с лейблами `user` и `database`. Устойчивая ненулевая скорость означает, что запросы часто готовятся заново или кеш `server_prepared_statements_cache_size` слишком мал. |
| `pg_doorman_server_write_idle_timeouts_total` | Счётчик обменов с бэкендом, прерванных по `server_write_idle_timeout`, с лейблом `cause`. `backend`: PostgreSQL перестал читать запрос. `client`: клиент перестал читать ответы, и обратное давление дошло до PostgreSQL через pg_doorman. Каждое увеличение — одно закрытое соединение с бэкендом и один отключённый клиент. |

### Метрики клиентского кеша prepared statements

Клиентский кеш prepared statements делится на неограниченную Named-таблицу и Anonymous LRU, ограниченный `client_anonymous_prepared_cache_size`. Если этот параметр не задан, используется итоговый `prepared_statements_cache_size`.

| Метрика | Описание |
|---------|----------|
| `pg_doorman_clients_prepared_named_entries` | Gauge с лейблами `user` и `database`. Сумма Named-записей по кешам всех подключённых клиентов. Named-записи не имеют верхнего лимита и живут до отключения клиента или `DEALLOCATE`. Устойчивый рост часто означает, что драйвер или ORM создаёт новые имена statement на каждый запрос. |
| `pg_doorman_clients_prepared_anonymous_entries` | Gauge с лейблами `user` и `database`. Сумма Anonymous-записей по кешам всех подключённых клиентов. Anonymous-часть каждого клиента ограничена `client_anonymous_prepared_cache_size`, поэтому значение приближается максимум к `connected_clients * cache_size`. |
| `pg_doorman_clients_prepared_anonymous_evictions_total` | Накопительный счётчик вытеснений из Anonymous LRU, с лейблами `user` и `database`. Устойчивая ненулевая скорость означает, что `client_anonymous_prepared_cache_size` мал для нагрузки и LRU вытесняет записи быстрее, чем приложение успевает их повторно использовать. |

### Кандидаты adhoc по новизне Parse

Включите `general.adhoc_query_tracking`, чтобы измерять приблизительную долю впервые
замеченных `Parse`, в том числе при выключенном `prepared_statements`. При включённой
обработке prepared statements используется готовый хеш SQL, OID типов параметров
и стартовых параметров планировщика. При выключенной через XXH3-64 хешируются
только исходные байты SQL, без имени statement, OID параметров и состояния планировщика.
Один и тот же SQL может иметь разную идентичность в двух режимах. Эти счётчики
измеряют новизну, а не выполнения или подтверждённые одноразовые запросы.
Simple Query и повторные Bind/Execute без Parse не учитываются.

| Метрика | Описание |
|---------|----------|
| `pg_doorman_adhoc_candidate_parses_total` | Counter с лейблами `user` и `database`. Число Parse, хеша которых не было в Bloom-фильтре до добавления. Первый Parse обычного повторяемого запроса тоже кандидат; ложные срабатывания фильтра могут скрыть кандидатов. |
| `pg_doorman_adhoc_observed_parses_total` | Counter с лейблами `user` и `database`. Все Parse, наблюдавшиеся при включённом учёте, в том числе при выключенной обработке prepared statements. Знаменатель для доли candidate Parse. |
| `pg_doorman_adhoc_filter_resets_total` | Counter с лейблами `user` и `database`. Число очисток шардов при заполнении 25% битов. Очистка забывает историю, поэтому ранее встречавшиеся запросы могут снова стать кандидатами. |

Доля кандидатов на пул:
`rate(pg_doorman_adhoc_candidate_parses_total[5m]) / rate(pg_doorman_adhoc_observed_parses_total[5m])`.
Если наблюдаемых Parse нет, у отношения нет значения. Все три счётчика сохраняют
накопленные значения при очистке фильтра и включении/отключении учёта через RELOAD.
Учёт продолжается и при выключенном HTTP listener.

### Метрики query interner

Query interner общий для процесса. У этих метрик нет лейблов пула, пользователя или базы; для привязки к нагрузке смотрите метрики prepared statements выше и WARN-строки о synthetic miss.

| Метрика | Описание |
|---------|----------|
| `pg_doorman_query_interner_entries` | Gauge по `kind` (`named` или `anonymous`). Число интернированных текстов запросов. Обновляется один раз за проход GC. |
| `pg_doorman_query_interner_bytes` | Gauge по `kind` (`named` или `anonymous`). Суммарный объём интернированных текстов запросов в байтах. Обновляется один раз за проход GC. |
| `pg_doorman_query_interner_evictions_total` | Counter по `kind` и `reason` (`gc_passive` или `ttl_expired`). Named-записи удаляются, когда их больше не держит ни один кеш вне interner; anonymous-записи удаляются после idle TTL. |
| `pg_doorman_query_interner_synthetic_misses_total` | Counter синтетических ответов SQLSTATE `26000` для anonymous prepared statements, состояние которых уже недоступно при последующем `Bind` или `Describe`. Перед увеличением `query_interner_anon_idle_ttl_seconds` проверьте вытеснения из клиентского Anonymous LRU, WARN-логи, `RESET INTERNER` и TTL-вытеснения. |
| `pg_doorman_query_interner_gc_duration_seconds` | Гистограмма времени одного прохода GC interner (named и anonymous вместе), в секундах. Помогает увидеть, когда большой interner делает обход заметным. |
| `pg_doorman_pooler_check_query_backend_total` | Counter пробов `pooler_check_query`, отправленных в PostgreSQL (промах кеша или повторная проба после RELOAD). После прогрева значение должно быть стабильным; постоянно растущий rate означает, что популовый кеш не удерживает запись. |
| `pg_doorman_pooler_check_query_cache_total` | Counter пробов `pooler_check_query`, обслуженных из популового кеша ответа без обращения к бэкенду. Hit rate = `cache_total / (cache_total + backend_total)`. |

### Метрики серверного TLS

Активны, если включён TLS к PostgreSQL (`server_tls_mode != "disable"`).

| Метрика | Тип | Описание |
|---------|-----|----------|
| `pg_doorman_server_tls_connections` | gauge по пулу | Число активных TLS-соединений к PostgreSQL. |
| `pg_doorman_server_tls_handshake_duration_seconds` | histogram по пулу | Распределение длительности TLS handshake. |
| `pg_doorman_server_tls_handshake_errors_total` | counter по пулу | Счётчик неуспешных TLS handshake. Алертить при ненулевой скорости. |

Подробнее — см. [Клиентский и серверный TLS](../guides/tls.md#Мониторинг).

## Дашборд Grafana

Базовый набор панелей для дашборда:

1. Число соединений по типу
2. Использование памяти во времени
3. Число клиентов и серверов по пулам
4. Перцентили запросов и транзакций
5. Сетевой трафик по пулам

## Примеры запросов

Несколько примеров запросов Prometheus, которые могут быть полезны:

### Темп подключений

```
rate(pg_doorman_connections_total{type="total"}[5m])
```

### Загрузка пула

```
sum by (database) (pg_doorman_pools_clients{status="active"}) / sum by (database) (pg_doorman_pools_servers{status="active"} + pg_doorman_pools_servers{status="idle"})
```

### Медленные запросы (p99)

```
histogram_quantile(0.99, sum by (le, user, database) (rate(pg_doorman_pools_query_duration_seconds_bucket[5m])))
```

### Время ожидания клиентов (p99)

```
histogram_quantile(0.99, sum by (le, user, database) (rate(pg_doorman_pools_wait_duration_seconds_bucket[5m])))
```

### Hit rate кеша auth_query

```
rate(pg_doorman_auth_query_cache_total{type="hits"}[5m]) / clamp_min(rate(pg_doorman_auth_query_cache_total{type="hits"}[5m]) + rate(pg_doorman_auth_query_cache_total{type="misses"}[5m]), 0.001)
```

### Темп ошибок auth_query

```
rate(pg_doorman_auth_query_auth_total{result="failure"}[5m])
```
