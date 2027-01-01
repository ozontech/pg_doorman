//! Reference documentation generator (Markdown).
//!
//! Generates markdown reference docs from `fields.yaml`, the same source
//! used by `annotated.rs` for config generation.

use std::fmt::Write;

use super::annotated::{FieldsData, FIELDS};

/// Generate the general settings reference doc.
pub fn generate_general_doc() -> String {
    let f = &*FIELDS;
    let mut out = String::with_capacity(16 * 1024);

    let _ = writeln!(out, "# Settings\n");
    write_config_format_section(&mut out);
    write_human_readable_section(&mut out);
    write_general_fields(&mut out, f);

    out
}

/// Generate the pool settings reference doc.
pub fn generate_pool_doc() -> String {
    let f = &*FIELDS;
    let mut out = String::with_capacity(8 * 1024);

    let _ = writeln!(out, "## Pool Settings\n");
    let _ = writeln!(out, "Each record in the pool is the name of the virtual database that the pg-doorman client can connect to.\n");
    let _ = writeln!(
        out,
        "```toml\n[pools.exampledb] # Declaring the 'exampledb' database\n```\n"
    );
    write_pool_fields(&mut out, f);
    write_auth_query_section(&mut out);
    write_user_fields(&mut out, f);

    out
}

/// Generate the prometheus settings reference doc.
pub fn generate_prometheus_doc() -> String {
    let f = &*FIELDS;
    let mut out = String::with_capacity(8 * 1024);

    let _ = writeln!(out, "# Prometheus Settings\n");
    let _ = writeln!(out, "pg_doorman exposes Prometheus metrics on the `[web]` listener. Enable `/metrics` through `[web]`; the tables below map metric names to the pooler state they report.\n");
    write_prometheus_fields(&mut out, f);
    write_prometheus_metrics_section(&mut out);

    out
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn field_doc(f: &FieldsData, section: &str, name: &str) -> String {
    let desc = f.field(section, name);
    let text = desc
        .doc
        .as_deref()
        .unwrap_or_else(|| desc.config.as_ref().map(|c| c.en.as_str()).unwrap_or(""));
    text.trim_end().to_string()
}

fn write_param(out: &mut String, f: &FieldsData, section: &str, name: &str) {
    let _ = writeln!(out, "### {name}\n");
    let desc = field_doc(f, section, name);
    if !desc.is_empty() {
        let _ = writeln!(out, "{desc}\n");
    }
    let field = f.field(section, name);
    if let Some(ref d) = field.default {
        let _ = writeln!(out, "Default: `{d}`.\n");
    }
}

// ---------------------------------------------------------------------------
// General doc
// ---------------------------------------------------------------------------

fn write_config_format_section(out: &mut String) {
    let _ = writeln!(out, "## Configuration File Format\n");
    let _ = writeln!(out, "pg_doorman supports two configuration file formats:\n");
    let _ = writeln!(
        out,
        "* **YAML** (`.yaml`, `.yml`) - The primary and recommended format for new configurations."
    );
    let _ = writeln!(out, "* **TOML** (`.toml`) - Supported for backward compatibility with existing configurations.\n");
    let _ = writeln!(out, "The format is automatically detected based on the file extension. Both formats support the same configuration options and can be used interchangeably.\n");

    write_config_examples(out);
    write_generate_command(out);
    write_include_files(out);
}

fn write_config_examples(out: &mut String) {
    let _ = writeln!(out, "### Example YAML Configuration (Recommended)\n");
    let _ = writeln!(
        out,
        "```yaml\ngeneral:\n  host: \"0.0.0.0\"\n  port: 6432\n  admin_username: \"admin\"\n  admin_password: \"change_me_to_a_long_random_secret\"\n\npools:\n  mydb:\n    server_host: \"localhost\"\n    server_port: 5432\n    pool_mode: \"transaction\"\n    users:\n      - username: \"myuser\"\n        password: \"md5...\"  # hash from pg_shadow / pg_authid\n        pool_size: 40\n```\n"
    );

    let _ = writeln!(out, "### Example TOML Configuration (Legacy)\n");
    let _ = writeln!(
        out,
        "```toml\n[general]\nhost = \"0.0.0.0\"\nport = 6432\nadmin_username = \"admin\"\nadmin_password = \"change_me_to_a_long_random_secret\"\n\n[pools.mydb]\nserver_host = \"localhost\"\nserver_port = 5432\npool_mode = \"transaction\"\n\n[[pools.mydb.users]]\nusername = \"myuser\"\npassword = \"md5...\"  # hash from pg_shadow / pg_authid\npool_size = 40\n```\n"
    );
}

fn write_generate_command(out: &mut String) {
    let _ = writeln!(out, "### Generate Command\n");
    let _ = writeln!(out, "The `generate` command can output configuration in either format. The format is determined by the output file extension. By default, the generated config includes detailed inline comments explaining every parameter.\n");
    let _ = writeln!(
        out,
        "```bash\n# Generate YAML configuration (recommended)\npg_doorman generate --output config.yaml\n\n# Generate TOML configuration (for backward compatibility)\npg_doorman generate --output config.toml\n\n# Generate a complete reference config without PG connection\npg_doorman generate --reference --output config.yaml\n\n# Generate reference config with Russian comments\npg_doorman generate --reference --ru --output config.yaml\n\n# Generate config without comments (plain serialization)\npg_doorman generate --no-comments --output config.yaml\n```\n"
    );

    let _ = writeln!(out, "| Flag | Description |");
    let _ = writeln!(out, "|------|-------------|");
    let _ = writeln!(out, "| `--no-comments` | Disable inline comments in generated config (by default, comments are included) |");
    let _ = writeln!(out, "| `--reference` | Generate a complete reference config with example values, no PostgreSQL connection needed |");
    let _ = writeln!(
        out,
        "| `--russian-comments`, `--ru` | Generate comments in Russian for quick start guide |"
    );
    let _ = writeln!(out, "| `--format`, `-f` | Output format: `yaml` (default) or `toml`. If `--output` is specified, format is auto-detected from file extension. This flag overrides auto-detection |\n");
}

fn write_include_files(out: &mut String) {
    let _ = writeln!(out, "### Include Files\n");
    let _ = writeln!(out, "Include files can be in either format, and you can mix formats. For example, a YAML main config can include TOML files and vice versa:\n");
    let _ = writeln!(
        out,
        "```yaml\ninclude:\n  files:\n    - \"pools.yaml\"\n    - \"users.toml\"\n```\n"
    );
}

fn write_human_readable_section(out: &mut String) {
    let _ = writeln!(out, "## Human-Readable Values\n");
    let _ = writeln!(out, "pg_doorman supports human-readable formats for duration and byte size values, while maintaining backward compatibility with numeric values.\n");
    let _ = writeln!(out, "### Duration Format\n");
    let _ = writeln!(out, "Duration values can be specified as:\n");
    let _ = writeln!(
        out,
        "* **Plain numbers**: interpreted as milliseconds (e.g., `5000` = 5 seconds)"
    );
    let _ = writeln!(out, "* **String with suffix**:");
    let _ = writeln!(out, "    * `ms` - milliseconds (e.g., `\"100ms\"`)");
    let _ = writeln!(
        out,
        "    * `s` - seconds (e.g., `\"5s\"` = 5000 milliseconds)"
    );
    let _ = writeln!(
        out,
        "    * `m` - minutes (e.g., `\"5m\"` = 300000 milliseconds)"
    );
    let _ = writeln!(
        out,
        "    * `h` - hours (e.g., `\"1h\"` = 3600000 milliseconds)"
    );
    let _ = writeln!(
        out,
        "    * `d` - days (e.g., `\"1d\"` = 86400000 milliseconds)\n"
    );

    let _ = writeln!(out, "**Examples:**");
    let _ = writeln!(out, "```yaml\ngeneral:\n  # All these are equivalent (3 seconds):\n  # connect_timeout: 3000      # backward compatible (milliseconds)\n  # connect_timeout: \"3s\"      # human-readable\n  # connect_timeout: \"3000ms\"  # explicit milliseconds\n  connect_timeout: \"3s\"\n  idle_timeout: \"10m\"        # 10 minutes\n  server_lifetime: \"1h\"      # 1 hour\n```\n");

    let _ = writeln!(out, "### Byte Size Format\n");
    let _ = writeln!(out, "Byte size values can be specified as:\n");
    let _ = writeln!(
        out,
        "* **Plain numbers**: interpreted as bytes (e.g., `1048576` = 1 MB)"
    );
    let _ = writeln!(out, "* **String with suffix** (case-insensitive):");
    let _ = writeln!(out, "    * `B` - bytes (e.g., `\"1024B\"`)");
    let _ = writeln!(
        out,
        "    * `K` or `KB` - kilobytes (e.g., `\"1K\"` or `\"1KB\"` = 1024 bytes)"
    );
    let _ = writeln!(
        out,
        "    * `M` or `MB` - megabytes (e.g., `\"1M\"` or `\"1MB\"` = 1048576 bytes)"
    );
    let _ = writeln!(
        out,
        "    * `G` or `GB` - gigabytes (e.g., `\"1G\"` or `\"1GB\"` = 1073741824 bytes)\n"
    );

    let _ = writeln!(
        out,
        "Note: Uses binary prefixes (1 KB = 1024 bytes, not 1000 bytes).\n"
    );
    let _ = writeln!(out, "**Examples:**");
    let _ = writeln!(out, "```yaml\ngeneral:\n  # All these are equivalent (256 MB):\n  # max_memory_usage: 268435456  # backward compatible (bytes)\n  # max_memory_usage: \"256MB\"    # human-readable\n  # max_memory_usage: \"256M\"     # short form\n  max_memory_usage: \"256MB\"\n  unix_socket_buffer_size: \"1MB\" # 1 MB\n  worker_stack_size: \"8MB\"       # 8 MB\n```\n");
}

fn write_general_fields(out: &mut String, f: &FieldsData) {
    let _ = writeln!(out, "## General Settings\n");

    let fields = [
        "host",
        "port",
        "backlog",
        "max_connections",
        "max_concurrent_creates",
        "tls_mode",
        "tls_ca_cert",
        "tls_private_key",
        "tls_certificate",
        "tls_rate_limit_per_second",
        "daemon_pid_file",
        "syslog_prog_name",
        "log_client_connections",
        "log_client_disconnections",
        "worker_threads",
        "worker_cpu_affinity_pinning",
        "tokio_global_queue_interval",
        "tokio_event_interval",
        "worker_stack_size",
        "max_blocking_threads",
        "connect_timeout",
        "query_wait_timeout",
        "idle_timeout",
        "server_lifetime",
        "retain_connections_time",
        "retain_connections_max",
        "server_idle_check_timeout",
        "server_write_idle_timeout",
        "server_round_robin",
        "sync_server_parameters",
        "tcp_so_linger",
        "tcp_no_delay",
        "tcp_keepalives_count",
        "tcp_keepalives_idle",
        "tcp_keepalives_interval",
        "tcp_user_timeout",
        "tcp_socket_buffer_size",
        "unix_socket_buffer_size",
        "unix_socket_dir",
        "unix_socket_mode",
        "admin_username",
        "admin_password",
        "prepared_statements",
        "prepared_statements_cache_size",
        "server_prepared_statements_cache_size",
        "client_anonymous_prepared_cache_size",
        "adhoc_query_tracking",
        "query_interner_gc_interval_seconds",
        "query_interner_anon_idle_ttl_seconds",
        "message_size_to_be_stream",
        "scaling_warm_pool_ratio",
        "scaling_fast_retries",
        "scaling_max_parallel_creates",
        "max_memory_usage",
        "shutdown_timeout",
        "proxy_copy_data_timeout",
        "server_tls_mode",
        "server_tls_ca_cert",
        "server_tls_certificate",
        "server_tls_private_key",
        "hba",
        "pg_hba",
        "pooler_check_query",
        "startup_parameters",
    ];

    for name in &fields {
        write_param(out, f, "general", name);
    }
}

// ---------------------------------------------------------------------------
// Pool doc
// ---------------------------------------------------------------------------

fn write_pool_fields(out: &mut String, f: &FieldsData) {
    let fields = [
        "server_host",
        "server_port",
        "server_database",
        "application_name",
        "connect_timeout",
        "idle_timeout",
        "server_lifetime",
        "pool_mode",
        "log_client_parameter_status_changes",
        "cleanup_server_connections",
        "scaling_warm_pool_ratio",
        "scaling_fast_retries",
        "max_db_connections",
        "min_connection_lifetime",
        "reserve_pool_size",
        "reserve_pool_timeout",
        "min_guaranteed_pool_size",
        "sync_server_parameters",
        "startup_parameters",
    ];

    for name in &fields {
        write_param(out, f, "pool", name);
    }
}

fn write_auth_query_section(out: &mut String) {
    let f = &*FIELDS;

    let _ = writeln!(out, "## Auth Query Settings\n");
    let _ = writeln!(out, "The `auth_query` section enables dynamic user authentication by querying a PostgreSQL database for credentials at connection time. This allows pg_doorman to authenticate users without listing them statically in the configuration file.\n");
    let _ = writeln!(out, "```yaml\npools:\n  mydb:\n    auth_query:\n      query: \"SELECT passwd FROM pg_shadow WHERE usename = $1\"\n      user: \"doorman_auth\"\n      password: \"auth_password\"\n```\n");
    let _ = writeln!(out, "There are two modes of operation:\n");
    let _ = writeln!(out, "- **Dedicated mode** (`server_user` is set): all dynamically authenticated users share one backend pool that connects to PostgreSQL as `server_user`. Use it when backend identity does not need to match the client user.");
    let _ = writeln!(out, "- **Passthrough mode** (`server_user` is not set): Each dynamically authenticated user gets their own connection pool that connects to PostgreSQL using their own credentials (MD5 pass-the-hash or SCRAM ClientKey passthrough). This preserves per-user identity on the backend.\n");
    let _ = writeln!(out, "Static users (defined in the `users` section) are always checked first. The auth_query is only used when the username is not found among static users.\n");
    let _ = writeln!(out, "```admonish warning title=\"Security Recommendation\"");
    let _ = writeln!(out, "The `user` that runs auth queries needs access to password hashes (e.g. from `pg_shadow`). **Do not use a superuser** for this purpose. Instead, create a `SECURITY DEFINER` function owned by a superuser and a dedicated role with minimal privileges:\n");
    let _ = writeln!(out, "~~~sql\n-- Create a dedicated role for auth queries\nCREATE ROLE doorman_auth LOGIN PASSWORD 'strong_password';\n\n-- Create a SECURITY DEFINER function (runs with owner's privileges)\nCREATE OR REPLACE FUNCTION pg_doorman_get_auth(p_usename TEXT)\nRETURNS TABLE (usename name, passwd text)\nLANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog AS\n$$\n  SELECT usename, passwd FROM pg_shadow WHERE usename = p_usename;\n$$;\n\n-- Grant execute only to the dedicated role\nREVOKE ALL ON FUNCTION pg_doorman_get_auth(TEXT) FROM PUBLIC;\nGRANT EXECUTE ON FUNCTION pg_doorman_get_auth(TEXT) TO doorman_auth;\n~~~\n\nThen use this function in the `query` parameter:\n\n~~~yaml\nauth_query:\n  query: \"SELECT * FROM pg_doorman_get_auth($1)\"\n  user: \"doorman_auth\"\n  password: \"strong_password\"\n~~~\n```\n");

    // Individual parameters from fields.yaml
    let fields = [
        "query",
        "user",
        "password",
        "database",
        "workers",
        "server_user",
        "server_password",
        "pool_size",
        "min_pool_size",
        "cache_ttl",
        "cache_failure_ttl",
        "min_interval",
    ];

    for name in &fields {
        write_param(out, f, "auth_query", name);
    }
}

fn write_user_fields(out: &mut String, f: &FieldsData) {
    let _ = writeln!(out, "## Pool Users Settings\n");
    let _ = writeln!(
        out,
        "```toml\n[pools.exampledb.users.0]\nusername = \"exampledb-user-0\" # A virtual user who can connect to this virtual database.\n```"
    );

    let fields = [
        "username",
        "password",
        "auth_pam_service",
        "server_username",
        "server_password",
        "pool_size",
        "min_pool_size",
        "server_lifetime",
    ];

    for name in &fields {
        write_param(out, f, "user", name);
    }

    // Add the passthrough auth info admonition (mdbook-admonish format)
    let _ = writeln!(
        out,
        "`````admonish info title=\"Passthrough Authentication\""
    );
    let _ = writeln!(out, "By default, PgDoorman uses **passthrough authentication**: the client's cryptographic proof (MD5 hash or SCRAM ClientKey) is automatically reused to authenticate to PostgreSQL. No plaintext passwords in config needed.\n");
    let _ = writeln!(out, "Set `server_username` and `server_password` **only** when the backend PostgreSQL user differs from the pool username (e.g., username mapping or JWT auth):\n");
    let _ = writeln!(out, "```yaml\nusers:\n  - username: \"app_user\"              # client-facing name\n    password: \"md5...\"                # hash for client authentication\n    server_username: \"pg_app_user\"    # different backend PostgreSQL user\n    server_password: \"plaintext_pwd\"  # plaintext password for that user\n```\n`````\n");
}

// ---------------------------------------------------------------------------
// Prometheus doc
// ---------------------------------------------------------------------------

fn write_prometheus_fields(out: &mut String, f: &FieldsData) {
    let _ = writeln!(out, "## Enabling the Web Listener\n");
    let _ = writeln!(out, "Both the Prometheus metrics endpoint (`/metrics`) and the optional operator console (the SPA on `/`, `/api/*`) are served by the same `[web]` listener. The legacy `prometheus.*` config keys are accepted as aliases for `web.*`.\n");
    let _ = writeln!(out, "```yaml\nweb:\n  enabled: true     # Bind the HTTP listener for /metrics\n  host: \"0.0.0.0\"\n  port: 9127\n  # Operator console is off by default; see the Web UI guide\n  ui: false\n  ui_anonymous: false\n```\n");

    let _ = writeln!(out, "### Configuration Options\n");
    let _ = writeln!(out, "For UI settings, see [Web UI](../guides/web-ui.md). The minimum to expose `/metrics` is:\n");

    let _ = writeln!(out, "| Option | Description | Default |");
    let _ = writeln!(out, "|--------|-------------|---------|");
    let _ = writeln!(
        out,
        "| `enabled` | {} | `false` |",
        field_doc(f, "web", "enabled")
    );
    let _ = writeln!(
        out,
        "| `host` | {} | `\"0.0.0.0\"` |",
        field_doc(f, "web", "host")
    );
    let _ = writeln!(
        out,
        "| `port` | {} | `9127` |\n",
        field_doc(f, "web", "port")
    );
}

fn write_prometheus_metrics_section(out: &mut String) {
    let _ = writeln!(out, "## Configuring Prometheus\n");
    let _ = writeln!(out, "Add the following job to your Prometheus configuration to scrape metrics from pg_doorman:\n");
    let _ = writeln!(out, "```yaml\nscrape_configs:\n  - job_name: 'pg_doorman'\n    static_configs:\n      - targets: ['<pg_doorman_host>:9127']\n```\n");
    let _ = writeln!(out, "Replace `<pg_doorman_host>` with the hostname or IP address of your pg_doorman instance.\n");

    let _ = writeln!(out, "## Available Metrics\n");
    let _ = writeln!(out, "pg_doorman exposes the following metrics:\n");

    // System Metrics
    let _ = writeln!(out, "### System Metrics\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_total_memory` | Total memory allocated to the pg_doorman process in bytes. Monitors the memory footprint of the application. |\n");

    // Connection Metrics
    let _ = writeln!(out, "### Connection Metrics\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_connections_total` | Cumulative count of accepted client connections by type. Types include: 'plain' (unencrypted), 'tls' (encrypted), 'cancel' (cancel-query startup), and 'total' (sum of all). Counter form; use `rate(pg_doorman_connections_total[5m])` for connection rate. |");
    let _ = writeln!(out, "| `pg_doorman_connection_count` | DEPRECATED, removed in 3.10. Gauge mirror of `pg_doorman_connections_total` kept for one minor release. New rules and dashboards must consume the counter form. |\n");

    // Socket Metrics
    let _ = writeln!(out, "### Socket Metrics (Linux only)\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_sockets` | Counter of sockets used by pg_doorman by socket type. Types include: 'tcp' (IPv4 TCP sockets), 'tcp6' (IPv6 TCP sockets), 'unix' (Unix domain sockets), and 'unknown' (sockets of unrecognized type). Only available on Linux systems. Collected by a background task every 15 seconds; scrapes serve whatever the last tick produced, so reported counts can lag reality by up to one refresh interval. Use Prometheus `scrape_interval` of at least 15 s to avoid scraping the same snapshot twice. |\n");

    // Pool Metrics
    let _ = writeln!(out, "### Pool Metrics\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_pools_clients` | Number of clients in connection pools by status, user, and database. Status values include: 'idle' (connected but not executing queries), 'waiting' (waiting for a server connection), and 'active' (currently executing queries). Helps monitor connection pool utilization and client distribution. |");
    let _ = writeln!(out, "| `pg_doorman_pools_servers` | Number of servers in connection pools by status, user, and database. Status values include: 'active' (actively serving clients) and 'idle' (available for new connections). Helps monitor server availability and load distribution. |");
    let _ = writeln!(out, "| `pg_doorman_pools_bytes_total` | Cumulative bytes transferred per pool and direction. Direction values include: 'received' (data from client) and 'sent' (data to client). Counter form; use `rate(pg_doorman_pools_bytes_total[5m])` for throughput. |");
    let _ = writeln!(out, "| `pg_doorman_pools_bytes` | DEPRECATED, removed in 3.10. Gauge mirror of `pg_doorman_pools_bytes_total`. |\n");
    let _ = writeln!(out, "| `pg_doorman_pool_size` | Configured maximum pool size per user and database. Useful for calculating remaining pool capacity together with pg_doorman_pools_servers. |\n");

    // Query and Transaction Metrics
    let _ = writeln!(out, "### Query and Transaction Metrics\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_pools_query_duration_seconds` | Server-side query latency histogram per pool, in seconds. Use `histogram_quantile(q, sum by (le, user, database) (rate(pg_doorman_pools_query_duration_seconds_bucket[5m])))` for quantiles; `rate(_count[5m])` for QPS. |");
    let _ = writeln!(out, "| `pg_doorman_pools_transaction_duration_seconds` | End-to-end transaction latency histogram per pool, in seconds. Same composition contract as `pg_doorman_pools_query_duration_seconds`. |");
    let _ = writeln!(out, "| `pg_doorman_pools_wait_duration_seconds` | Client checkout wait latency histogram per pool, in seconds. Use `histogram_quantile(0.99, ...)` for tail wait. |");
    let _ = writeln!(out, "| `pg_doorman_pools_transactions_total` | Cumulative transaction count per pool. Counter form; use `rate(pg_doorman_pools_transactions_total[5m])` for TPS. |");
    let _ = writeln!(out, "| `pg_doorman_pools_queries_percentile` | DEPRECATED, removed in 3.10. Pre-aggregated percentile gauge that cannot be summed across replicas. Use `pg_doorman_pools_query_duration_seconds_bucket` with `histogram_quantile()`. |");
    let _ = writeln!(out, "| `pg_doorman_pools_transactions_percentile` | DEPRECATED, removed in 3.10. See `pg_doorman_pools_transaction_duration_seconds`. |");
    let _ = writeln!(out, "| `pg_doorman_pools_transactions_count` | DEPRECATED, removed in 3.10. Gauge mirror of `pg_doorman_pools_transactions_total`. |");
    let _ = writeln!(out, "| `pg_doorman_pools_transactions_total_time` | Total time spent executing transactions in connection pools by user and database. Values are in milliseconds. Helps monitor overall transaction performance and identify users or databases with high transaction execution times. |");
    let _ = writeln!(out, "| `pg_doorman_pools_queries_total` | Cumulative query count per pool. Counter form; use `rate(pg_doorman_pools_queries_total[5m])` for QPS. |");
    let _ = writeln!(out, "| `pg_doorman_pools_queries_count` | DEPRECATED, removed in 3.10. Gauge mirror of `pg_doorman_pools_queries_total`. |");
    let _ = writeln!(out, "| `pg_doorman_pools_queries_total_time` | Total time spent executing queries in connection pools by user and database. Values are in milliseconds. Helps monitor overall query performance and identify users or databases with high query execution times. |");
    let _ = writeln!(out, "| `pg_doorman_pools_avg_wait_time` | DEPRECATED, removed in 3.10. Running mean that drowns tail wait spikes. Use `pg_doorman_pools_wait_duration_seconds_bucket` with `histogram_quantile()`. |\n");

    // Auth Query Metrics
    let _ = writeln!(out, "### Auth Query Metrics\n");
    let _ = writeln!(
        out,
        "These metrics are only available when `auth_query` is configured for one or more pools.\n"
    );
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_auth_query_cache_total` | Cumulative auth query cache events by type (`hits`/`misses`/`refetches`/`rate_limited`) and database. Counter form; the `entries` snapshot stays on `pg_doorman_auth_query_cache`. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_auth_total` | Cumulative auth query authentication outcomes by result (`success`/`failure`) and database. Counter form. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_executor_total` | Cumulative auth query executor events by type (`queries`/`errors`) and database. Counter form. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_dynamic_pools_total` | Cumulative auth query dynamic pool lifecycle events by type (`created`/`destroyed`) and database. Counter form; the `current` snapshot stays on `pg_doorman_auth_query_dynamic_pools`. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_cache` | Snapshot gauge for `entries` (current cached credentials). Cumulative members are deprecated in this metric — use `pg_doorman_auth_query_cache_total`. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_auth` | DEPRECATED, removed in 3.10. Gauge mirror of `pg_doorman_auth_query_auth_total`. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_executor` | DEPRECATED, removed in 3.10. Gauge mirror of `pg_doorman_auth_query_executor_total`. |");
    let _ = writeln!(out, "| `pg_doorman_auth_query_dynamic_pools` | Auth query dynamic pool lifecycle metrics by type and database. Types include: `current` (currently active dynamic pools), `created` (total pools created since startup), `destroyed` (total pools garbage-collected or removed on RELOAD). Only relevant in passthrough mode. |\n");

    // Configured startup_parameters
    let _ = writeln!(out, "### Configured startup_parameters\n");
    let _ = writeln!(
        out,
        "These metrics cover two failure points for configured startup parameters. `pg_doorman_backend_startup_parameter_errors_total` counts backend startups PostgreSQL rejected after pg_doorman sent the `StartupMessage`. `pg_doorman_startup_parameters_dropped_total` counts drop events before `StartupMessage`, either because the resolved parameter set was too large or because an auth_query JSON value was invalid.\n"
    );
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_backend_startup_parameter_errors_total` | Counter by `(pool, sqlstate)`. Increments when PostgreSQL rejects a backend startup and the `ErrorResponse` names a startup parameter sent by pg_doorman. SQLSTATEs with the `57P` prefix are excluded because Patroni-assisted fallback handles those errors. The failing parameter name and username are written to the warning log line, not to labels. pg_doorman first parses the common `parameter \"<name>\"` phrase, then scans the message for any sent key in double quotes. If neither lookup finds a key, the counter is not incremented. |");
    let _ = writeln!(out, "| `pg_doorman_startup_parameters_dropped_total` | Counter by `(pool, reason)`. Increments when pg_doorman drops startup parameters before sending `StartupMessage`. Reasons: `cascade_budget_exceeded`, `packet_cap_exceeded`, `auth_query_oversize`, `auth_query_overlay_oversize`, `auth_query_bad_type`, `auth_query_invalid_json`, `auth_query_invalid_shape`, `auth_query_invalid_entry`, `dedicated_mode`. |\n");

    // Server Metrics
    let _ = writeln!(out, "### Server Metrics\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_servers_prepared_hits` | Live aggregate of prepared-statement cache hits across currently active backends of each pool, by user and database. This gauge can decrease when backends rotate; use `pg_doorman_servers_prepared_hits_total` for rates. |");
    let _ = writeln!(out, "| `pg_doorman_servers_prepared_misses` | Live aggregate of prepared-statement cache misses across currently active backends of each pool, by user and database. This gauge can decrease when backends rotate; use `pg_doorman_servers_prepared_misses_total` for rates. |");
    let _ = writeln!(out, "| `pg_doorman_server_write_idle_timeouts_total` | Counter of backend exchanges aborted by `server_write_idle_timeout`, by `cause`. `backend`: PostgreSQL stopped reading the request. `client`: the client stopped reading replies, and the backpressure reached PostgreSQL through pg_doorman. Each increment is one discarded backend connection and one closed client. Alert on a non-zero rate. |");
    let _ = writeln!(out, "| `pg_doorman_servers_prepared_hits_total` | Counter form of prepared-statement cache hits across all backends of each pool, by user and database. Use `rate()` over this metric for hit throughput. |");
    let _ = writeln!(out, "| `pg_doorman_servers_prepared_misses_total` | Counter form of prepared-statement cache misses across all backends of each pool, by user and database. A sustained non-zero rate signals queries that could benefit from being prepared, or from a larger `server_prepared_statements_cache_size`. |\n");

    // Per-Client Prepared Statement Cache Metrics
    let _ = writeln!(out, "### Per-Client Prepared Statement Cache Metrics\n");
    let _ = writeln!(out, "The per-client prepared statement cache is split into a Named map (unbounded) and an Anonymous LRU bounded by `client_anonymous_prepared_cache_size` (defaults to the resolved `prepared_statements_cache_size` when unset). The three metrics below expose the size of each part and the eviction rate on the bounded part.\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_clients_prepared_named_entries` | Gauge by user and database. Sum of Named entries across every connected client's cache. Named statements have no upper bound and are kept until the client disconnects or sends `DEALLOCATE`. Sustained growth here indicates drivers that mint per-query named statements (some pgjdbc / Hibernate flows, some .NET Npgsql configurations) and may justify capping per-client memory at the application layer. |");
    let _ = writeln!(out, "| `pg_doorman_clients_prepared_anonymous_entries` | Gauge by user and database. Sum of Anonymous entries across every connected client's cache. Each client's Anonymous part is capped at `client_anonymous_prepared_cache_size`, so this gauge approaches at most `connected_clients * cache_size`. |");
    let _ = writeln!(out, "| `pg_doorman_clients_prepared_anonymous_evictions_total` | Counter by user and database. Cumulative count of Anonymous LRU evictions across all clients of the pool. A sustained non-zero rate signals that `client_anonymous_prepared_cache_size` is too small for the workload and the LRU is recycling entries faster than the application reuses them. The counter is monotonic per pool; an upgrade restarts it from zero. |\n");

    // Adhoc Parse candidate metrics
    let _ = writeln!(out, "### Adhoc Parse Candidate Metrics\n");
    let _ = writeln!(out, "Enable `general.adhoc_query_tracking` to measure approximate first-seen Parse traffic, including when `prepared_statements` is disabled. Enabled prepared-statement handling reuses its existing hash of SQL, parameter type OIDs, and startup planner parameters. Disabled handling hashes only raw SQL bytes with XXH3-64, excluding statement names, parameter OIDs, and planner state. The two modes can therefore assign different identities to the same SQL. These counters report novelty, not executions or confirmed one-off queries. Simple Query traffic and repeated Bind/Execute without Parse are excluded.\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_adhoc_candidate_parses_total` | Counter by user and database. Parse hashes absent from the Bloom filter before insertion. Ordinary reusable queries are candidates on first sight too; Bloom false positives can suppress candidates. |");
    let _ = writeln!(out, "| `pg_doorman_adhoc_observed_parses_total` | Counter by user and database. All Parse messages observed while tracking is enabled, including when prepared-statement handling is disabled. Use this counter as the denominator for candidate Parse share. |");
    let _ = writeln!(out, "| `pg_doorman_adhoc_filter_resets_total` | Counter by user and database. Shards cleared after reaching 25% bit occupancy. Clearing forgets history and can make previously seen queries candidates again. |\n");
    let _ = writeln!(out, "Candidate share per pool: `rate(pg_doorman_adhoc_candidate_parses_total[5m]) / rate(pg_doorman_adhoc_observed_parses_total[5m])`. The ratio has no value when no Parse messages were observed. All three counters remain cumulative through filter resets and RELOAD enable/disable changes. Tracking continues when the HTTP listener is disabled.\n");

    // Query Interner Metrics
    let _ = writeln!(out, "### Query Interner Metrics\n");
    let _ = writeln!(out, "The query interner is process-global. These metrics have no pool, user, or database labels; use the prepared-statement metrics above to locate the affected pool.\n");
    let _ = writeln!(out, "| Metric | Description |");
    let _ = writeln!(out, "|--------|-------------|");
    let _ = writeln!(out, "| `pg_doorman_query_interner_entries` | Gauge by `kind` (`named` or `anonymous`). Number of interned query texts. Refreshed once per GC sweep. |");
    let _ = writeln!(out, "| `pg_doorman_query_interner_bytes` | Gauge by `kind` (`named` or `anonymous`). Total bytes of interned query text. Refreshed once per GC sweep. |");
    let _ = writeln!(out, "| `pg_doorman_query_interner_evictions_total` | Counter by `kind` and `reason` (`gc_passive` or `ttl_expired`). Named entries are removed when no cache outside the interner still holds them; anonymous entries are removed after the idle TTL. |");
    let _ = writeln!(out, "| `pg_doorman_query_interner_synthetic_misses_total` | Counter of synthetic SQLSTATE `26000` responses for anonymous prepared statements whose state was no longer available when a later `Bind` or `Describe` referenced it. Check client Anonymous LRU evictions, WARN logs, `RESET INTERNER`, and TTL evictions before increasing `query_interner_anon_idle_ttl_seconds`. |");
    let _ = writeln!(out, "| `pg_doorman_query_interner_gc_duration_seconds` | Histogram of one interner GC sweep (named and anonymous combined), in seconds. Use this to detect large interners that make sweep time visible. |");
    let _ = writeln!(out, "| `pg_doorman_pooler_check_query_backend_total` | Counter of `pooler_check_query` probes forwarded to PostgreSQL (cache miss or RELOAD-induced re-probe). Steady-state value should be flat after warmup; a continuously rising rate means the per-pool cache is not retaining its entry. |");
    let _ = writeln!(out, "| `pg_doorman_pooler_check_query_cache_total` | Counter of `pooler_check_query` probes answered from the per-pool response cache without touching the backend. Hit rate = `cache_total / (cache_total + backend_total)`. |\n");

    // Grafana Dashboard
    let _ = writeln!(out, "## Grafana Dashboard\n");
    let _ = writeln!(out, "You can create a Grafana dashboard to visualize these metrics. Here's a simple example of panels you might want to include:\n");
    let _ = writeln!(out, "1. Connection counts by type\n2. Memory usage over time\n3. Client and server counts by pool\n4. Query and transaction performance percentiles\n5. Network traffic by pool\n");

    // Example Queries
    let _ = writeln!(out, "## Example Queries\n");
    let _ = writeln!(
        out,
        "Here are some example Prometheus queries that you might find useful:\n"
    );

    let _ = writeln!(out, "### Connection Rate\n");
    let _ = writeln!(
        out,
        "```\nrate(pg_doorman_connections_total{{type=\"total\"}}[5m])\n```\n"
    );

    let _ = writeln!(out, "### Pool Utilization\n");
    let _ = writeln!(out, "```\nsum by (database) (pg_doorman_pools_clients{{status=\"active\"}}) / sum by (database) (pg_doorman_pools_servers{{status=\"active\"}} + pg_doorman_pools_servers{{status=\"idle\"}})\n```\n");

    let _ = writeln!(out, "### Slow Queries (p99)\n");
    let _ = writeln!(
        out,
        "```\nhistogram_quantile(0.99, sum by (le, user, database) (rate(pg_doorman_pools_query_duration_seconds_bucket[5m])))\n```\n"
    );

    let _ = writeln!(out, "### Client Wait Time (p99)\n");
    let _ = writeln!(
        out,
        "```\nhistogram_quantile(0.99, sum by (le, user, database) (rate(pg_doorman_pools_wait_duration_seconds_bucket[5m])))\n```\n"
    );

    let _ = writeln!(out, "### Auth Query Cache Hit Rate\n");
    let _ = writeln!(out, "```\nrate(pg_doorman_auth_query_cache_total{{type=\"hits\"}}[5m]) / clamp_min(rate(pg_doorman_auth_query_cache_total{{type=\"hits\"}}[5m]) + rate(pg_doorman_auth_query_cache_total{{type=\"misses\"}}[5m]), 0.001)\n```\n");

    let _ = writeln!(out, "### Auth Query Failure Rate\n");
    let _ = writeln!(
        out,
        "```\nrate(pg_doorman_auth_query_auth_total{{result=\"failure\"}}[5m])\n```\n"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Read a reference doc file at runtime. Returns None if file doesn't exist
    /// (generated files are in `.gitignore` and may not be present locally).
    fn read_reference_doc(rel_path: &str) -> Option<String> {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let path = Path::new(manifest_dir).join(rel_path);
        std::fs::read_to_string(&path).ok()
    }

    #[test]
    fn test_general_doc_en_matches_file() {
        let generated = generate_general_doc();
        if let Some(file_content) = read_reference_doc("documentation/en/src/reference/general.md")
        {
            assert_eq!(
                generated, file_content,
                "EN general.md is outdated. Run: cargo run --bin pg_doorman -- generate-docs -o documentation/en/src/reference"
            );
        }
    }

    #[test]
    fn test_pool_doc_en_matches_file() {
        let generated = generate_pool_doc();
        if let Some(file_content) = read_reference_doc("documentation/en/src/reference/pool.md") {
            assert_eq!(
                generated, file_content,
                "EN pool.md is outdated. Run: cargo run --bin pg_doorman -- generate-docs -o documentation/en/src/reference"
            );
        }
    }

    #[test]
    fn test_prometheus_doc_en_matches_file() {
        let generated = generate_prometheus_doc();
        if let Some(file_content) =
            read_reference_doc("documentation/en/src/reference/prometheus.md")
        {
            assert_eq!(
                generated, file_content,
                "EN prometheus.md is outdated. Run: cargo run --bin pg_doorman -- generate-docs -o documentation/en/src/reference"
            );
        }
    }
}
