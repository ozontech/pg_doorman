@startup-parameters
Feature: Per-pool startup_parameters
  pg_doorman sends configured PostgreSQL runtime parameters in every
  backend StartupMessage. Values come from general defaults, per-pool
  overrides, and (in auth_query passthrough mode) per-user overrides
  from an optional JSON column.

  Scenario: general.startup_parameters apply on a fresh backend
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [general.startup_parameters]
      statement_timeout = "12345"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    Then psql query "SHOW statement_timeout" via pg_doorman as user "example_user_1" to database "example_db" with password "test" returns "12345ms"

  Scenario: pool.startup_parameters overrides general per-key
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [general.startup_parameters]
      statement_timeout = "10001"
      lock_timeout = "5001"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      statement_timeout = "23456"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    Then psql query "SHOW statement_timeout" via pg_doorman as user "example_user_1" to database "example_db" with password "test" returns "23456ms"
    And psql query "SHOW lock_timeout" via pg_doorman as user "example_user_1" to database "example_db" with password "test" returns "5001ms"

  Scenario: auth_query passthrough per-user JSON column overrides pool default
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             postgres        127.0.0.1/32            trust
      host    all             all             127.0.0.1/32            md5
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/auth_query_startup_params_fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.postgres]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.postgres.startup_parameters]
      plan_cache_mode = "auto"

      [pools.postgres.auth_query]
      query = "SELECT username, password, startup_parameters FROM auth_users WHERE username = $1"
      user = "postgres"
      password = ""
      workers = 1
      pool_size = 5
      cache_ttl = "1h"
      cache_failure_ttl = "30s"
      min_interval = "0s"
      """
    Then psql query "SHOW plan_cache_mode" via pg_doorman as user "sp_tuned_user" to database "postgres" with password "tuned_pass" returns "force_custom_plan"
    And psql query "SHOW plan_cache_mode" via pg_doorman as user "sp_plain_user" to database "postgres" with password "plain_pass" returns "auto"

  Scenario: startup_parameters application_name wins over pool default
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"
      application_name = "doorman_default_app"

      [pools.example_db.startup_parameters]
      application_name = "operator_supplied_app"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    Then psql query "SHOW application_name" via pg_doorman as user "example_user_1" to database "example_db" with password "test" returns "operator_supplied_app"

  Scenario: reserved-key in startup_parameters is rejected at config validation
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    # pg_doorman is running with a valid config. Now overwrite the file with a
    # reserved-key violation and re-run the binary in -t mode to confirm config
    # validation rejects the change before any worker can pick it up.
    When we overwrite pg_doorman config file with:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      user = "evil_override"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    # `pg_doorman -t` exits non-zero when validation fails; the precise
    # reserved-key message lands in a logger that has not been initialised at
    # this point in startup, so we assert on the exit code only. The narrower
    # reserved-key behaviour is exercised by unit tests in src/config/tests.rs.
    And I run shell command "${DOORMAN_BINARY} -t ${DOORMAN_CONFIG_FILE}"
    Then the command should fail

  Scenario: unknown GUC produces a backend startup error with warn log
    Given pg_doorman log capture enabled
    And PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      nonexistent_guc_zzz = "value"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    Then psql connection to pg_doorman as user "example_user_1" to database "example_db" with password "test" fails
    And pg_doorman log contains "PG rejected operator-supplied startup parameter"
    And pg_doorman log contains "nonexistent_guc_zzz"

  Scenario: every subsequent connect fails the same way until the operator fixes the config
    Given pg_doorman log capture enabled
    And PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      nonexistent_guc_yyy = "value"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    # PostgreSQL rejects the unknown GUC at backend startup; pg_doorman
    # returns that rejection to the client. The next connect repeats the
    # same failure: pg_doorman does not strip the key or disable it for the
    # pool. The operator must fix the parameter in the config.
    Then psql connection to pg_doorman as user "example_user_1" to database "example_db" with password "test" fails
    Then psql connection to pg_doorman as user "example_user_1" to database "example_db" with password "test" fails
    And pg_doorman log contains "nonexistent_guc_yyy"

  Scenario: RESET ALL restores startup_parameters defaults
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "session"

      [pools.example_db.startup_parameters]
      plan_cache_mode = "force_custom_plan"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    When I run shell command:
      """
      PGPASSWORD=test PGSSLMODE=disable psql -h 127.0.0.1 -p ${DOORMAN_PORT} \
        -U example_user_1 -d example_db -A -t <<'SQL'
      SET plan_cache_mode = 'auto';
      SHOW plan_cache_mode;
      RESET ALL;
      SHOW plan_cache_mode;
      SQL
      """
    Then the command should succeed
    # The first SHOW returns the client-set value, the second returns the
    # Startup default configured by pg_doorman (RESET ALL falls back to reset_val,
    # which is the value PG saw in StartupMessage).
    And the command output should contain "auto"
    And the command output should contain "force_custom_plan"

  Scenario: DISCARD ALL restores startup_parameters defaults
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "session"

      [pools.example_db.startup_parameters]
      plan_cache_mode = "force_custom_plan"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    When I run shell command:
      """
      PGPASSWORD=test PGSSLMODE=disable psql -h 127.0.0.1 -p ${DOORMAN_PORT} \
        -U example_user_1 -d example_db -A -t <<'SQL'
      SET plan_cache_mode = 'auto';
      SHOW plan_cache_mode;
      DISCARD ALL;
      SHOW plan_cache_mode;
      SQL
      """
    Then the command should succeed
    And the command output should contain "auto"
    And the command output should contain "force_custom_plan"

  Scenario: RELOAD recycles pool when pool.startup_parameters changes
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      statement_timeout = "11111"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    Then psql query "SHOW statement_timeout" via pg_doorman as user "example_user_1" to database "example_db" with password "test" returns "11111ms"
    When we overwrite pg_doorman config file with:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      statement_timeout = "22222"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    And we create admin session "adm1" to pg_doorman as "admin" with password "admin"
    And we execute "RELOAD" on admin session "adm1"
    And we sleep for 500 milliseconds
    Then psql query "SHOW statement_timeout" via pg_doorman as user "example_user_1" to database "example_db" with password "test" returns "22222ms"

  Scenario: dedicated auth_query mode logs a warning and ignores per-user startup_parameters
    Given pg_doorman log capture enabled
    And PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             postgres        127.0.0.1/32            trust
      host    all             all             127.0.0.1/32            md5
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/auth_query_startup_params_fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.postgres]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.postgres.auth_query]
      query = "SELECT username, password, startup_parameters FROM auth_users WHERE username = $1"
      user = "postgres"
      password = ""
      workers = 1
      pool_size = 5
      cache_ttl = "1h"
      cache_failure_ttl = "30s"
      min_interval = "0s"
      server_user = "postgres"
      server_password = ""
      """
    # Authentication still succeeds. Dedicated mode ignores the per-user
    # JSON-column value because every dynamic user shares one backend
    # identity, and the warning makes that ignored value visible to the
    # operator.
    Then psql connection to pg_doorman as user "sp_tuned_user" to database "postgres" with password "tuned_pass" succeeds
    And pg_doorman log contains "per-user startup_parameters ignored in dedicated"

  Scenario: auth_query SQL without the startup_parameters column keeps working
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             postgres        127.0.0.1/32            trust
      host    all             all             127.0.0.1/32            md5
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/auth_query_passthrough_fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.postgres]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.postgres.auth_query]
      query = "SELECT username, password FROM auth_users WHERE username = $1"
      user = "postgres"
      password = ""
      workers = 1
      pool_size = 5
      cache_ttl = "1h"
      cache_failure_ttl = "30s"
      min_interval = "0s"
      """
    Then psql connection to pg_doorman as user "pt_md5_user" to database "postgres" with password "md5_pass" succeeds

  Scenario: admin SHOW STARTUP_PARAMETERS lists resolved parameters per pool
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [general.startup_parameters]
      statement_timeout = "10s"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.example_db.startup_parameters]
      plan_cache_mode = "force_custom_plan"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = "md58a67a0c805a5ee0384ea28e0dea557b6"
      pool_size = 2
      """
    When I run shell command:
      """
      PGPASSWORD=admin PGSSLMODE=disable psql -h 127.0.0.1 -p ${DOORMAN_PORT} \
        -U admin -d pgdoorman -A -t -c 'SHOW STARTUP_PARAMETERS'
      """
    Then the command should succeed
    # Default psql -A -t output is pipe-delimited:
    # user|database|parameter|value|source|state.
    # The general baseline shows up as source=general, the pool override
    # as source=pool, and the runtime state stays `applied` because the
    # cascade fits the operator budget for this fixture.
    And the command output should contain "statement_timeout|10s|general|applied"
    And the command output should contain "plan_cache_mode|force_custom_plan|pool|applied"

  # A common auth_query schema stores startup_parameters as jsonb.
  # pg_doorman must decode that column directly, without forcing the
  # operator to add a ::text cast to the SELECT.
  Scenario: auth_query startup_parameters from a jsonb column applies without ::text cast
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             postgres        127.0.0.1/32            trust
      host    all             all             127.0.0.1/32            md5
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/auth_query_jsonb_fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 md5"

      [pools.postgres]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [pools.postgres.startup_parameters]
      plan_cache_mode = "auto"

      [pools.postgres.auth_query]
      query = "SELECT username, password, startup_parameters FROM auth_users_jsonb WHERE username = $1"
      user = "postgres"
      password = ""
      workers = 1
      pool_size = 5
      cache_ttl = "1h"
      cache_failure_ttl = "30s"
      min_interval = "0s"
      """
    Then psql query "SHOW plan_cache_mode" via pg_doorman as user "sp_jsonb_user" to database "postgres" with password "jsonb_pass" returns "force_custom_plan"
  # Issue #274: lib/pq v1.11.1+ sends an empty `options\0\0` parameter in
  # StartupMessage. pg_doorman must accept empty parameter values while still
  # rejecting malformed pre-auth frames without panicking.
  Scenario: StartupMessage with empty options parameter value succeeds
    Given PostgreSQL started with pg_hba.conf:
      """
      local   all             all                                     trust
      host    all             all             127.0.0.1/32            trust
      host    all             all             ::1/128                 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 trust"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      pool_mode = "transaction"

      [[pools.example_db.users]]
      username = "example_user_1"
      password = ""
      pool_size = 2

      [pools.example_user_1]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}
      server_database = "example_db"
      pool_mode = "transaction"

      [[pools.example_user_1.users]]
      username = "example_user_1"
      password = ""
      pool_size = 2
      """
    When I run shell command:
      """
      python3 - "${DOORMAN_PORT}" <<'PY'
      import socket, struct, sys

      port = int(sys.argv[1])
      for params in (
          b"user\x00example_user_1\x00database\x00example_db\x00options\x00\x00\x00",
          b"user\x00example_user_1\x00database\x00\x00options\x00\x00\x00",
      ):
          startup = struct.pack("!ii", 8 + len(params), 196608) + params
          with socket.create_connection(("127.0.0.1", port), timeout=5.0) as s:
              s.sendall(startup)
              buf = bytearray()
              while True:
                  chunk = s.recv(4096)
                  assert chunk, "unexpected EOF during startup with empty parameter"
                  buf.extend(chunk)
                  pos = 0
                  ready = False
                  while len(buf) - pos >= 5:
                      tag = chr(buf[pos])
                      ln = struct.unpack_from("!i", buf, pos + 1)[0]
                      if len(buf) - pos < 1 + ln:
                          break
                      assert tag != "E", f"unexpected ErrorResponse: {bytes(buf[pos:pos+1+ln])!r}"
                      if tag == "Z":
                          ready = True
                      pos += 1 + ln
                  del buf[:pos]
                  if ready:
                      break
              q = b"SELECT 1\x00"
              s.sendall(b"Q" + struct.pack("!i", 4 + len(q)) + q)
              out = bytearray()
              while b"Z\x00\x00\x00\x05I" not in out:
                  c = s.recv(4096)
                  assert c, "unexpected EOF reading SELECT 1"
                  out.extend(c)
              assert b"1" in out
      print("EMPTY_OPTIONS_OK")
      PY
      """
    Then the command should succeed
    And the command output should contain "EMPTY_OPTIONS_OK"
