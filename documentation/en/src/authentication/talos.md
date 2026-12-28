# Talos Authentication

Talos is a JWT-based authentication scheme developed at Ozon. The token carries a role assignment per database in its `resource_access` claim, and PgDoorman extracts the highest role to pick the backend identity. Multiple signing keys are supported via the `kid` header.

If you operate inside Ozon's Talos identity stack, this is the integration. Outside, prefer plain [JWT](jwt.md).

## How it works

1. A client connects with the username set by `talos.username` (default `talos`) and a JWT as the password.
2. PgDoorman reads the `kid` field from the JWT header and looks up the matching public key in `talos.keys`.
3. The token is verified (RS256, `exp`, `nbf`). If the token contains a nonempty `issuedByUser` claim, its value must exactly match the username supplied by the client, including case.
4. PgDoorman walks `resource_access` keys, splits each on `:`, and matches the part **after the colon** against `talos.databases`. So a key like `"postgres.stg:billing"` matches the `billing` database. The roles from every matching entry are collected; the highest wins (`owner` > `read_write` > `read_only` > `analyst`).
5. PgDoorman tries pool users in order — `<clientId>`, `srv-<clientId>`, `srv-<service>`, then the highest role. A nonempty `issuedByUser` skips personal and service pools and selects the highest role directly.

## Configuration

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

The file stem of each key (`abc123`, `def456`) is the `kid` matched against the JWT header.

`databases` is a filter: only listed databases are eligible for Talos. A token without an entry for the requested database is rejected.

## Token shape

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

`resource_access` keys must include a colon. PgDoorman ignores everything before it and matches the suffix against `talos.databases`. A token built without the colon prefix will produce no role and authentication will fail with "Token may not contain valid roles for the requested databases".

A client connecting to `inventory` with this token lands in the `read_write` user (max of the two listed roles).

## Dispatch order

Talos has highest priority. PgDoorman tries Talos first when the username matches `talos.username` and HBA allows MD5 or SCRAM for that user.

Set `username: "*"` in the `talos` section to accept any client username for database pools. HBA still checks the original username. The wildcard skips the `pgdoorman` and `pgbouncer` admin databases.

By default, matching clients must supply a valid Talos token. If Talos authentication failed with `talos.allow_auth_fallback: true`, then fallback to another authentication methods will be performed (currently only [PAM](pam.md) is supported) if possible.

See [Overview](overview.md#dispatch-order).

## Caveats

- If you change `talos.username`, update client connections and any HBA rules that name the old user.
- With `talos.username = "*"`, PgDoorman requests a plaintext password from every client eligible for Talos. Without TLS, password or token can be exposed. Use `hostssl` in [HBA](hba.md) to require TLS for these connections.
- The role-to-user mapping is fixed: `owner`, `read_write`, `read_only`, `analyst`. Custom role names need code changes.
- Multiple roles in the same `resource_access` entry collapse to the maximum. There is no "deny" semantics.
- Public keys are loaded once at startup and reloaded on `SIGHUP`.
- PgDoorman sets `application_name` to the nonempty `issuedByUser` or otherwise to `clientId`. To show the issuer in `pg_stat_activity`, set `sync_server_parameters: true` and leave `startup_parameters.application_name` unset.
