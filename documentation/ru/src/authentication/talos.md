# Аутентификация Talos

Talos — схема аутентификации на основе JWT, разработанная в Ozon. Токен несёт в claim `resource_access` назначение роли на каждую базу, а pg_doorman извлекает наивысшую роль, чтобы выбрать идентичность бэкенда. Несколько ключей подписи поддерживаются через заголовок `kid`.

Если вы работаете внутри стека идентификации Ozon Talos — это нужная вам интеграция. Снаружи предпочитайте обычный [JWT](jwt.md).

## Как это работает

1. Клиент подключается с именем из `talos.username` (по умолчанию `talos`) и JWT в качестве пароля.
2. pg_doorman читает поле `kid` из заголовка JWT и ищет соответствующий публичный ключ в `talos.keys`.
3. Токен проверяется (RS256, `exp`, `nbf`). Если в токене есть непустое поле `issuedByUser`, его значение должно точно совпадать с именем пользователя, указанным клиентом при подключении, с учётом регистра.
4. pg_doorman обходит ключи `resource_access`, разбивает каждый по `:` и сверяет часть **после двоеточия** с `talos.databases`. То есть ключ вида `"postgres.stg:billing"` совпадает с базой `billing`. Роли из всех совпавших записей собираются вместе; побеждает наивысшая (`owner` > `read_write` > `read_only` > `analyst`).
5. PgDoorman проверяет пользователей пула по порядку — `<clientId>`, `srv-<clientId>`, `srv-<service>`, затем наивысшую роль. Если `issuedByUser` не пустой, то PgDoorman пропускает личные и сервисные пулы и сразу выбирает наивысшую роль.

## Конфигурация

```yaml
general:
  host: "0.0.0.0"
  port: 6432
  admin_username: "admin"
  admin_password: "admin-password"

talos:
  username: "talos"
  allow_auth_fallback: false
  keys:
    - "/etc/pg_doorman/talos/keys/abc123.pem"
    - "/etc/pg_doorman/talos/keys/def456.pem"
  databases:
    - "billing"
    - "inventory"

pools:
  billing:
    server_host: "127.0.0.1"
    server_port: 5432
    pool_mode: "transaction"
    users:
      - username: "owner"
        password: ""
        server_username: "billing_owner"
        server_password: "md5..."
        pool_size: 20
      - username: "read_write"
        password: ""
        server_username: "billing_app"
        server_password: "md5..."
        pool_size: 40
      - username: "read_only"
        password: ""
        server_username: "billing_ro"
        server_password: "md5..."
        pool_size: 60
      - username: "analyst"
        password: ""
        server_username: "billing_analyst"
        server_password: "md5..."
        pool_size: 10
```

Имя файла каждого ключа без расширения (`abc123`, `def456`) — это `kid`, который сверяется с заголовком JWT.

`databases` — фильтр: только перечисленные базы допускаются для Talos. Токен без записи для запрошенной базы будет отвергнут.

## Структура токена

```json
{
  "kid": "abc123",
  "alg": "RS256"
}
.
{
  "exp": 1714500000,
  "nbf": 1714400000,
  "clientId": "billing-service",
  "resource_access": {
    "postgres.stg:billing": { "roles": ["read_write"] },
    "postgres.stg:inventory": { "roles": ["read_only", "read_write"] }
  }
}
```

Ключи `resource_access` обязаны содержать двоеточие. pg_doorman игнорирует всё до него и сверяет суффикс с `talos.databases`. Токен, собранный без префикса с двоеточием, не даст ни одной роли, и аутентификация провалится с сообщением «Token may not contain valid roles for the requested databases».

Клиент, подключающийся к `inventory` с этим токеном, попадает в пользователя `read_write` (максимум из двух перечисленных ролей).

## Порядок выбора метода

PgDoorman сначала проверяет Talos, если имя пользователя совпадает с `talos.username` и HBA разрешает для него MD5 или SCRAM.

Укажите `username: "*"` в разделе `talos`, чтобы принимать любое имя пользователя для пулов баз данных. HBA по-прежнему проверяет исходное имя пользователя. Звёздочка не распространяется на административные базы `pgdoorman` и `pgbouncer`.

По умолчанию клиент с подходящим именем должен предоставить действительный токен Talos. Если клиент не прошел Talos аутентификацию и установлен параметр `talos.allow_auth_fallback: true`, то PgDoorman предпримет попытку использовать остальные методы аутентификации (на данный момент поддерживается только [PAM](pam.md)), если это возможно.

Смотрите [Обзор](overview.md#порядок-выбора-метода).

## Оговорки

- При изменении `talos.username` обновите настройки клиентов и правила HBA, в которых указано прежнее имя.
- При `talos.username = "*"` PgDoorman запрашивает пароль в открытом виде у всех клиентов, для которых разрешена аутентификация Talos. Без TLS пароль или токен можно перехватить. Используйте `hostssl` в [HBA](hba.md), чтобы требовать TLS для таких подключений.
- Сопоставление роли с пользователем фиксированное: `owner`, `read_write`, `read_only`, `analyst`. Кастомные имена ролей требуют изменений в коде.
- Несколько ролей в одной записи `resource_access` свёртываются в максимум. Семантики «deny» нет.
- Публичные ключи загружаются один раз при старте и перечитываются по `SIGHUP`.
- В `application_name` PgDoorman записывает непустое значение `issuedByUser`, иначе — `clientId`. Чтобы в `pg_stat_activity` отображалось имя пользователя, выпустившего токен, установите `sync_server_parameters: true` и не задавайте `startup_parameters.application_name`.
