//! General configuration settings for the connection pooler.

use ipnet::IpNet;
use serde_derive::{Deserialize, Serialize};

use super::tls;
use super::{ByteSize, Duration, Include};
use crate::auth::hba::PgHba;

/// General configuration.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct General {
    #[serde(default = "General::default_host")]
    pub host: String,

    #[serde(default = "General::default_port")]
    pub port: u16,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokio_global_queue_interval: Option<u32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokio_event_interval: Option<u32>,

    #[serde(default = "General::default_connect_timeout")]
    pub connect_timeout: Duration,

    #[serde(default = "General::default_query_wait_timeout")]
    pub query_wait_timeout: Duration,

    #[serde(default = "General::default_idle_timeout")]
    pub idle_timeout: Duration,

    #[serde(default = "General::default_tcp_keepalives_idle")]
    pub tcp_keepalives_idle: u64,
    #[serde(default = "General::default_tcp_keepalives_count")]
    pub tcp_keepalives_count: u32,
    #[serde(default = "General::default_tcp_keepalives_interval")]
    pub tcp_keepalives_interval: u64,
    #[serde(default = "General::default_tcp_so_linger")]
    pub tcp_so_linger: u64,
    #[serde(default = "General::default_tcp_no_delay")]
    pub tcp_no_delay: bool,

    /// TCP_USER_TIMEOUT for client connections (in seconds).
    /// Helps detect dead connections faster than keepalive by setting a timeout
    /// on unacknowledged data. Only supported on Linux.
    /// 0 means disabled (uses OS default).
    /// Default: 0 (disabled)
    #[serde(default = "General::default_tcp_user_timeout")]
    pub tcp_user_timeout: u64,

    #[serde(default = "General::default_unix_socket_buffer_size")]
    pub unix_socket_buffer_size: ByteSize,

    /// Kernel SO_RCVBUF/SO_SNDBUF limits for accepted client TCP sockets,
    /// accepted web TCP sockets, and outbound backend TCP sockets. `0`
    /// (default) keeps Linux TCP autotuning active. A non-zero value sets
    /// fixed send/receive buffer limits for the socket and disables
    /// autotuning. Linux internally doubles the requested values and may
    /// clamp them by
    /// `net.core.rmem_max` / `net.core.wmem_max`. Use 64 KiB-256 KiB as
    /// a starting range for OLTP in one datacenter; measure before using
    /// smaller values, larger values, or WAN links.
    /// Default: 0 (disabled — kernel autotuning).
    #[serde(default = "General::default_tcp_socket_buffer_size")]
    pub tcp_socket_buffer_size: ByteSize,

    #[serde(default)]
    pub unix_socket_dir: Option<String>,

    /// Permission mode applied to the Unix socket file `.s.PGSQL.<port>` after bind.
    /// Specified as an octal string (e.g. `"0600"`, `"0660"`, `"0666"`).
    /// Only the lowest 9 bits (`0o777`) are honored.
    /// Default: `"0600"` (owner read/write only).
    #[serde(default = "General::default_unix_socket_mode")]
    pub unix_socket_mode: String,

    #[serde(default)] // True
    pub log_client_connections: bool,

    #[serde(default)] // True
    pub log_client_disconnections: bool,

    #[serde(default = "General::default_shutdown_timeout")] // 10_000
    pub shutdown_timeout: Duration,

    #[serde(default = "General::default_message_size_to_be_stream")] // 1024 * 1024
    pub message_size_to_be_stream: ByteSize,

    #[serde(default = "General::default_max_memory_usage")] // 256m
    pub max_memory_usage: ByteSize,

    #[serde(default = "General::default_max_connections")]
    pub max_connections: u64,

    /// Maximum number of server connections that can be created concurrently.
    /// Uses a semaphore to limit parallel connection creation instead of serializing with mutex.
    #[serde(default = "General::default_max_concurrent_creates")]
    pub max_concurrent_creates: usize,

    /// Warm pool ratio for connection scaling (0-100, percentage).
    /// Connections below this threshold of max_size are created immediately.
    #[serde(default = "General::default_scaling_warm_pool_ratio")]
    pub scaling_warm_pool_ratio: u32,

    /// Number of fast retries with yield_now() for low-latency waiting during connection creation.
    #[serde(default = "General::default_scaling_fast_retries")]
    pub scaling_fast_retries: u32,

    /// Hard cap on concurrent server connection creates per pool.
    /// Tasks above this limit wait for either an idle return or a create completion.
    /// Anti-thundering-herd: prevents N parallel timeout_get callers from each
    /// independently issuing a connect() under load. Must be >= 1.
    #[serde(default = "General::default_scaling_max_parallel_creates")]
    pub scaling_max_parallel_creates: u32,

    #[serde(default = "General::default_server_lifetime")]
    pub server_lifetime: Duration,

    #[serde(default = "General::default_retain_connections_time")]
    pub retain_connections_time: Duration,

    /// Maximum number of idle connections to close per retain cycle.
    /// 0 means unlimited (close all idle connections that exceed timeout).
    /// Default: 3
    #[serde(default = "General::default_retain_connections_max")]
    pub retain_connections_max: usize,

    /// Time after which an idle server connection should be checked before being
    /// given to a client. This helps detect dead connections caused by PostgreSQL
    /// restart, network issues, or server-side idle timeouts.
    /// 0 means disabled (no check).
    /// Default: 30s
    #[serde(default = "General::default_server_idle_check_timeout")]
    pub server_idle_check_timeout: Duration,

    /// Maximum time a write to a PostgreSQL backend may make no progress
    /// (not a single byte accepted by the socket) before the exchange is
    /// aborted and the backend connection is discarded. The countdown
    /// restarts after every successful write, so a large but progressing
    /// batch is never cut off. Applies to query roundtrips and deferred BEGIN.
    /// 0 means disabled (wait indefinitely).
    /// Default: 5s
    #[serde(default = "General::default_server_write_idle_timeout")]
    pub server_write_idle_timeout: Duration,

    #[serde(default = "General::default_server_round_robin")] // False
    pub server_round_robin: bool,

    #[serde(default = "General::default_sync_server_parameters")] // False
    pub sync_server_parameters: bool,

    #[serde(default = "General::default_worker_threads")]
    pub worker_threads: usize,

    #[serde(default = "General::default_proxy_copy_data_timeout")] // 15_000
    pub proxy_copy_data_timeout: Duration,

    // worker_cpu_affinity_pinning: пытаемся пинить каждый worker на CPU, начиная со второго CPU.
    #[serde(default = "General::default_worker_cpu_affinity_pinning")]
    pub worker_cpu_affinity_pinning: bool,
    // worker_stack_size: размера стэка каждого воркера.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_stack_size: Option<ByteSize>,
    // max_blocking_threads: максимальное количество блокирующих потоков tokio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_blocking_threads: Option<usize>,
    // tcp backlog.
    #[serde(default = "General::default_backlog")]
    pub backlog: u32,

    // pooler_check_query: ping pooler with simple query like '/* ping pooler */;'.
    #[serde(default = "General::default_pooler_check_query")]
    pub pooler_check_query: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_certificate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_private_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_ca_cert: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_mode: Option<String>,
    #[serde(default = "General::default_tls_rate_limit_per_second")]
    pub tls_rate_limit_per_second: usize,

    #[serde(default = "General::default_server_tls_mode")]
    pub server_tls_mode: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tls_ca_cert: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tls_certificate: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tls_private_key: Option<String>,

    /// Default Patroni REST API endpoints. Pools inherit this unless they set
    /// their own `patroni_api_urls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patroni_api_urls: Option<Vec<String>>,

    /// Default fallback cooldown for pools that do not set their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_cooldown: Option<super::Duration>,

    /// Default HTTP timeout for Patroni API requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patroni_api_timeout: Option<super::Duration>,

    /// Default TCP connect timeout for fallback candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_connect_timeout: Option<super::Duration>,

    /// Default fallback connection lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_lifetime: Option<super::Duration>,

    pub admin_username: String,
    pub admin_password: String,

    #[serde(default = "General::default_prepared_statements")]
    pub prepared_statements: bool,

    /// Track approximate first-seen Parse hashes per pool. Prepared handling
    /// reuses its existing hash; passthrough hashes raw SQL bytes with XXH3.
    /// Live-reloadable; each enabled pool uses a 2 MiB Bloom bit array.
    #[serde(default)]
    pub adhoc_query_tracking: bool,

    #[serde(default = "General::default_prepared_statements_cache_size")]
    pub prepared_statements_cache_size: usize,

    /// Per-backend prepared statement LRU size.
    ///
    /// Sizes the per-backend `LruCache<String, ()>` of `DOORMAN_<N>`
    /// names independently of the pool-level cache. When `None`
    /// (default), inherits the value of `prepared_statements_cache_size`
    /// (or the per-pool override, if set). A per-pool value overrides
    /// this one. Forced to 0 when `prepared_statements: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_prepared_statements_cache_size: Option<usize>,

    /// Per-client Anonymous prepared statement LRU size.
    ///
    /// Bounds the Anonymous part of the per-client cache. The Named part
    /// is always unbounded; this knob only constrains Anonymous entries.
    /// When `None` (default), inherits the value of
    /// `prepared_statements_cache_size`. `Some(0)` disables the LRU and
    /// uses an unlimited map; `Some(N)` caps the LRU at `N` entries.
    ///
    /// The `client_prepared_statements_cache_size` alias preserves
    /// backward compatibility for configs written before the field was
    /// renamed; the value is mapped onto this field as `Some(N)`. The
    /// parser also emits a `log::warn!` when the deprecated name is
    /// used so operators have a visible signal to update their
    /// configuration.
    #[serde(default, alias = "client_prepared_statements_cache_size")]
    pub client_anonymous_prepared_cache_size: Option<usize>,

    /// How often (seconds) the query interner runs its mark-and-sweep GC.
    /// The actual sweep ticks at `gc_interval / 4` so an entry marked on
    /// one cycle has a quarter-interval to be touched (and unmarked)
    /// before the next eviction pass. Setting this to 0 is rejected at
    /// startup; lower values increase CPU but shrink the interner faster
    /// after disconnect waves.
    #[serde(default = "General::default_query_interner_gc_interval_seconds")]
    pub query_interner_gc_interval_seconds: u64,

    /// Idle time (seconds) after which an anonymous interner entry
    /// becomes eligible for eviction. Bounds the upper memory cost of
    /// pg_doorman remembering the SQL text of an anonymous prepared
    /// statement after the last Bind or Parse referencing the same hash.
    /// `0` disables TTL eviction entirely (entries kept until process
    /// restart) — matches pre-3.7 behaviour.
    #[serde(default = "General::default_query_interner_anon_idle_ttl_seconds")]
    pub query_interner_anon_idle_ttl_seconds: u64,

    #[serde(default = "General::default_daemon_pid_file")]
    pub daemon_pid_file: String, // can be enabled only in daemon mode.

    #[serde(skip_serializing_if = "Option::is_none")]
    pub syslog_prog_name: Option<String>,

    #[serde(
        default = "General::default_hba",
        skip_serializing_if = "<[_]>::is_empty"
    )]
    pub hba: Vec<IpNet>,

    // New pg_hba rules: either inline content or a file path (see `PgHba` deserialization).
    #[serde(default, skip_serializing)]
    pub pg_hba: Option<PgHba>,

    /// Operator-supplied PostgreSQL configuration parameters added to
    /// backend `StartupMessage`s. The general map is the baseline;
    /// pool-level settings override per key, and passthrough `auth_query`
    /// rows can override per user. Config load validates reserved keys,
    /// GUC names, null bytes, and this level's size; the merged cascade is
    /// checked again before each backend startup. If PostgreSQL rejects an
    /// operator-supplied parameter at backend startup, the client receives
    /// the PG error unchanged — pg_doorman never substitutes its own
    /// retry, fallback, or per-key quarantine for the backend's verdict.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub startup_parameters: std::collections::BTreeMap<String, String>,
}

impl General {
    pub fn default_host() -> String {
        "0.0.0.0".into()
    }

    pub fn default_port() -> u16 {
        5432
    }

    pub fn default_tls_rate_limit_per_second() -> usize {
        0
    }

    pub fn default_server_tls_mode() -> String {
        "allow".to_string()
    }
    pub fn default_server_lifetime() -> Duration {
        Duration::from_mins(20) // 20 min
    }

    pub fn default_retain_connections_time() -> Duration {
        Duration::from_secs(30) // 30 seconds
    }

    pub fn default_retain_connections_max() -> usize {
        3 // close up to 3 connections per retain cycle
    }

    pub fn default_server_idle_check_timeout() -> Duration {
        Duration::from_secs(60) // 60 seconds
    }

    pub fn default_server_write_idle_timeout() -> Duration {
        Duration::from_secs(5) // 5 seconds
    }

    pub fn default_connect_timeout() -> Duration {
        Duration::from_millis(3_000)
    }

    pub fn default_query_wait_timeout() -> Duration {
        Duration::from_millis(5000)
    }

    pub fn default_tcp_so_linger() -> u64 {
        0 // 0 seconds
    }

    pub fn default_unix_socket_buffer_size() -> ByteSize {
        ByteSize::from_mb(1) // 1mb
    }

    pub fn default_tcp_socket_buffer_size() -> ByteSize {
        ByteSize::from_bytes(0) // disabled — kernel autotuning
    }

    /// Default permission mode for the Unix socket file: `0600` (owner read/write only).
    pub fn default_unix_socket_mode() -> String {
        "0600".to_string()
    }

    /// Parse a Unix socket permission mode from its octal string form.
    ///
    /// Accepts strings like `"0600"`, `"600"`, `"0o660"`, `"0644"`. Only the lowest
    /// 9 bits (`0o777`) are honored — extra bits are rejected because they would
    /// silently enable setuid/setgid/sticky semantics on the socket file.
    ///
    /// Returns the parsed mode on success or a human-readable error otherwise.
    pub fn parse_unix_socket_mode(raw: &str) -> Result<u32, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("unix_socket_mode must not be empty".to_string());
        }
        let digits = trimmed
            .strip_prefix("0o")
            .or_else(|| trimmed.strip_prefix("0O"))
            .unwrap_or(trimmed);
        let parsed = u32::from_str_radix(digits, 8).map_err(|err| {
            format!("unix_socket_mode {raw:?} is not a valid octal number: {err}")
        })?;
        if parsed & !0o777 != 0 {
            return Err(format!(
                "unix_socket_mode {raw:?} sets bits outside 0o777; only standard rwx permissions are allowed"
            ));
        }
        Ok(parsed)
    }

    pub fn default_worker_cpu_affinity_pinning() -> bool {
        false
    }

    pub fn default_max_memory_usage() -> ByteSize {
        ByteSize::from_mb(256) // 256mb
    }

    pub fn default_max_connections() -> u64 {
        8 * 1024
    }

    /// Default maximum number of concurrent server connection creates.
    /// Allows up to 4 connections to be created in parallel per pool.
    pub fn default_max_concurrent_creates() -> usize {
        4
    }

    /// Default warm pool ratio: 20% (matches ScalingConfig::DEFAULT_WARM_POOL_RATIO * 100).
    pub fn default_scaling_warm_pool_ratio() -> u32 {
        20
    }

    /// Default fast retries: 10 (matches ScalingConfig::DEFAULT_FAST_RETRIES).
    pub fn default_scaling_fast_retries() -> u32 {
        10
    }

    /// Default max parallel creates per pool: 2 (matches ScalingConfig::DEFAULT_MAX_PARALLEL_CREATES).
    pub fn default_scaling_max_parallel_creates() -> u32 {
        2
    }

    pub fn default_backlog() -> u32 {
        0
    }

    pub fn default_tcp_no_delay() -> bool {
        true
    }

    pub fn default_sync_server_parameters() -> bool {
        false
    }

    // These keepalive defaults should detect a dead connection within 30 seconds.
    // Tokio defaults to disabling keepalives which keeps dead connections around indefinitely.
    // This can lead to permanent server pool exhaustion
    pub fn default_tcp_keepalives_idle() -> u64 {
        5 // 5 seconds
    }

    pub fn default_tcp_keepalives_count() -> u32 {
        5 // 5 time
    }

    pub fn default_tcp_keepalives_interval() -> u64 {
        5 // 5 seconds
    }

    /// Default: 60 seconds
    pub fn default_tcp_user_timeout() -> u64 {
        60 // 60 seconds
    }

    pub fn default_idle_timeout() -> Duration {
        Duration::from_millis(600_000) // 10 minutes
    }

    pub fn default_shutdown_timeout() -> Duration {
        Duration::from_secs(10) // 10 seconds
    }

    pub fn default_proxy_copy_data_timeout() -> Duration {
        Duration::from_secs(15) // 15 seconds
    }

    pub fn default_message_size_to_be_stream() -> ByteSize {
        ByteSize::from_mb(1) // 1mb
    }

    pub fn default_worker_threads() -> usize {
        4
    }

    pub fn default_server_round_robin() -> bool {
        false
    }

    pub fn default_prepared_statements_cache_size() -> usize {
        8 * 1024
    }
    pub fn default_prepared_statements() -> bool {
        true
    }

    pub fn default_query_interner_gc_interval_seconds() -> u64 {
        60
    }

    pub fn default_query_interner_anon_idle_ttl_seconds() -> u64 {
        60
    }

    pub fn default_daemon_pid_file() -> String {
        "/tmp/pg_doorman.pid".to_string()
    }

    /// Test-only builder that produces a `General` with the two
    /// prepared-cache knobs explicitly set and everything else at
    /// defaults. Lets tests outside this module exercise resolution
    /// helpers without struct-update syntax tripping over private
    /// fields.
    #[cfg(test)]
    pub(crate) fn test_with_cache_sizes(
        prepared_statements_cache_size: usize,
        client_anonymous_prepared_cache_size: Option<usize>,
    ) -> Self {
        Self {
            prepared_statements_cache_size,
            client_anonymous_prepared_cache_size,
            ..Default::default()
        }
    }

    pub fn default_pooler_check_query() -> String {
        ";".to_string()
    }

    pub fn default_hba() -> Vec<IpNet> {
        vec![]
    }

    pub fn default_include_files() -> Vec<String> {
        vec![]
    }

    pub fn default_include() -> Include {
        Include {
            files: Self::default_include_files(),
        }
    }

    pub fn only_ssl_connections(&self) -> bool {
        self.tls_mode
            .as_ref()
            .map(|mode| tls::TLSMode::from_string(mode.as_str()))
            .is_some_and(|result| match result {
                Ok(tls_mode) => {
                    match tls_mode {
                        tls::TLSMode::VerifyFull | tls::TLSMode::Require => true,
                        _ => false, // allow non-ssl connections
                    }
                }
                Err(_) => false,
            })
    }
}

impl Default for General {
    fn default() -> General {
        General {
            host: Self::default_host(),
            port: Self::default_port(),
            tokio_global_queue_interval: None,
            tokio_event_interval: None,
            connect_timeout: General::default_connect_timeout(),
            query_wait_timeout: General::default_query_wait_timeout(),
            idle_timeout: General::default_idle_timeout(),
            shutdown_timeout: Self::default_shutdown_timeout(),
            proxy_copy_data_timeout: Self::default_proxy_copy_data_timeout(),
            message_size_to_be_stream: Self::default_message_size_to_be_stream(),
            max_memory_usage: Self::default_max_memory_usage(),
            max_connections: Self::default_max_connections(),
            max_concurrent_creates: Self::default_max_concurrent_creates(),
            scaling_warm_pool_ratio: Self::default_scaling_warm_pool_ratio(),
            scaling_fast_retries: Self::default_scaling_fast_retries(),
            scaling_max_parallel_creates: Self::default_scaling_max_parallel_creates(),
            worker_threads: Self::default_worker_threads(),
            worker_cpu_affinity_pinning: Self::default_worker_cpu_affinity_pinning(),
            worker_stack_size: None,
            max_blocking_threads: None,
            tcp_keepalives_idle: Self::default_tcp_keepalives_idle(),
            tcp_keepalives_count: Self::default_tcp_keepalives_count(),
            tcp_keepalives_interval: Self::default_tcp_keepalives_interval(),
            tcp_so_linger: Self::default_tcp_so_linger(),
            tcp_no_delay: Self::default_tcp_no_delay(),
            tcp_user_timeout: Self::default_tcp_user_timeout(),
            unix_socket_buffer_size: Self::default_unix_socket_buffer_size(),
            tcp_socket_buffer_size: Self::default_tcp_socket_buffer_size(),
            unix_socket_dir: None,
            unix_socket_mode: Self::default_unix_socket_mode(),
            log_client_connections: true,
            log_client_disconnections: true,
            sync_server_parameters: Self::default_sync_server_parameters(),
            tls_certificate: None,
            tls_private_key: None,
            tls_ca_cert: None,
            tls_mode: None,
            tls_rate_limit_per_second: Self::default_tls_rate_limit_per_second(),
            server_tls_mode: Self::default_server_tls_mode(),
            server_tls_ca_cert: None,
            server_tls_certificate: None,
            server_tls_private_key: None,
            patroni_api_urls: None,
            fallback_cooldown: None,
            patroni_api_timeout: None,
            fallback_connect_timeout: None,
            fallback_lifetime: None,
            admin_username: String::from("admin"),
            admin_password: String::from("admin"),
            server_lifetime: Self::default_server_lifetime(),
            retain_connections_time: Self::default_retain_connections_time(),
            retain_connections_max: Self::default_retain_connections_max(),
            server_idle_check_timeout: Self::default_server_idle_check_timeout(),
            server_write_idle_timeout: Self::default_server_write_idle_timeout(),
            server_round_robin: Self::default_server_round_robin(),
            prepared_statements: Self::default_prepared_statements(),
            adhoc_query_tracking: false,
            prepared_statements_cache_size: Self::default_prepared_statements_cache_size(),
            server_prepared_statements_cache_size: None,
            client_anonymous_prepared_cache_size: None,
            query_interner_gc_interval_seconds: Self::default_query_interner_gc_interval_seconds(),
            query_interner_anon_idle_ttl_seconds:
                Self::default_query_interner_anon_idle_ttl_seconds(),
            hba: Self::default_hba(),
            pg_hba: None,
            startup_parameters: std::collections::BTreeMap::new(),
            daemon_pid_file: Self::default_daemon_pid_file(),
            syslog_prog_name: None,
            pooler_check_query: Self::default_pooler_check_query(),
            backlog: Self::default_backlog(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_unix_socket_mode_accepts_owner_only() {
        assert_eq!(General::parse_unix_socket_mode("0600").unwrap(), 0o600);
    }

    #[test]
    fn parse_unix_socket_mode_accepts_group_readable() {
        assert_eq!(General::parse_unix_socket_mode("0660").unwrap(), 0o660);
    }

    #[test]
    fn parse_unix_socket_mode_accepts_world_writable() {
        assert_eq!(General::parse_unix_socket_mode("0666").unwrap(), 0o666);
    }

    #[test]
    fn parse_unix_socket_mode_accepts_full_octal() {
        assert_eq!(General::parse_unix_socket_mode("0777").unwrap(), 0o777);
    }

    #[test]
    fn parse_unix_socket_mode_accepts_three_digit_form() {
        assert_eq!(General::parse_unix_socket_mode("644").unwrap(), 0o644);
    }

    #[test]
    fn parse_unix_socket_mode_accepts_zero() {
        // Mode 0 is technically valid (no access for anyone). The kernel will reject
        // any subsequent connect(), so this is a self-inflicted footgun, not a parser
        // bug — accept it to keep the parser scope tight to syntax + bit checks.
        assert_eq!(General::parse_unix_socket_mode("0000").unwrap(), 0);
    }

    #[test]
    fn parse_unix_socket_mode_accepts_0o_prefix() {
        assert_eq!(General::parse_unix_socket_mode("0o640").unwrap(), 0o640);
    }

    #[test]
    fn parse_unix_socket_mode_default_matches_owner_only() {
        let parsed = General::parse_unix_socket_mode(&General::default_unix_socket_mode()).unwrap();
        assert_eq!(parsed, 0o600);
    }

    #[test]
    fn parse_unix_socket_mode_rejects_non_octal_digit() {
        let err = General::parse_unix_socket_mode("0900").unwrap_err();
        assert!(err.contains("octal"), "unexpected error: {err}");
    }

    #[test]
    fn parse_unix_socket_mode_rejects_alphabetic() {
        let err = General::parse_unix_socket_mode("abc").unwrap_err();
        assert!(err.contains("octal"), "unexpected error: {err}");
    }

    #[test]
    fn parse_unix_socket_mode_rejects_overflow_into_setuid_bit() {
        // 01600 sets the setuid bit (0o4000 family is masked out by !0o777 → bit 0o1000 is rejected).
        let err = General::parse_unix_socket_mode("01600").unwrap_err();
        assert!(err.contains("0o777"), "unexpected error: {err}");
    }

    #[test]
    fn parse_unix_socket_mode_rejects_far_overflow() {
        let err = General::parse_unix_socket_mode("12345").unwrap_err();
        assert!(err.contains("0o777"), "unexpected error: {err}");
    }

    #[test]
    fn parse_unix_socket_mode_rejects_empty() {
        let err = General::parse_unix_socket_mode("").unwrap_err();
        assert!(err.contains("empty"), "unexpected error: {err}");
    }

    #[test]
    fn parse_unix_socket_mode_rejects_whitespace_only() {
        let err = General::parse_unix_socket_mode("   ").unwrap_err();
        assert!(err.contains("empty"), "unexpected error: {err}");
    }

    #[test]
    fn tcp_socket_buffer_size_defaults_to_zero() {
        // Default = 0 keeps PgBouncer-compatible behaviour: setsockopt is
        // skipped entirely and the Linux TCP autotuner stays in charge.
        // Any change to this default needs explicit operator opt-in
        // because pinning the buffer disables autotuning permanently.
        let g = General::default();
        assert_eq!(g.tcp_socket_buffer_size.as_bytes(), 0);
    }

    #[test]
    fn tcp_socket_buffer_size_accepts_explicit_bytes() {
        let yaml = r#"
host: "0.0.0.0"
port: 6432
admin_username: "admin"
admin_password: "x"
tcp_socket_buffer_size: 65536
"#;
        let parsed: General = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(parsed.tcp_socket_buffer_size.as_bytes(), 65_536);
    }

    #[test]
    fn tcp_socket_buffer_size_accepts_human_readable() {
        // ByteSize parses "64KB" / "256KB" — the human-readable form is
        // what the docs recommend operators write, so the parser must
        // accept it.
        let yaml = r#"
host: "0.0.0.0"
port: 6432
admin_username: "admin"
admin_password: "x"
tcp_socket_buffer_size: "64KB"
"#;
        let parsed: General = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(parsed.tcp_socket_buffer_size.as_bytes(), 64 * 1024);
    }

    #[test]
    fn client_anon_cache_size_defaults_to_none() {
        let g = General::default();
        assert!(g.client_anonymous_prepared_cache_size.is_none());
    }

    #[test]
    fn client_anon_cache_size_explicit_zero_is_unlimited() {
        let yaml = r#"
host: "0.0.0.0"
port: 6432
admin_username: "admin"
admin_password: "x"
client_anonymous_prepared_cache_size: 0
"#;
        let parsed: General = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(parsed.client_anonymous_prepared_cache_size, Some(0));
    }

    #[test]
    fn client_anon_cache_size_explicit_value_is_kept() {
        let yaml = r#"
host: "0.0.0.0"
port: 6432
admin_username: "admin"
admin_password: "x"
client_anonymous_prepared_cache_size: 512
"#;
        let parsed: General = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(parsed.client_anonymous_prepared_cache_size, Some(512));
    }

    #[test]
    fn server_cache_size_defaults_to_none() {
        let g = General::default();
        assert!(g.server_prepared_statements_cache_size.is_none());
    }

    #[test]
    fn adhoc_tracking_is_opt_in_and_roundtrips_both_formats() {
        let defaults = General::default();
        assert!(!defaults.adhoc_query_tracking);

        let yaml = serde_yaml::to_string(&defaults).unwrap();
        let yaml_without_flag = yaml.replace("adhoc_query_tracking: false\n", "");
        let parsed: General = serde_yaml::from_str(&yaml_without_flag).unwrap();
        assert!(!parsed.adhoc_query_tracking);

        let mut enabled = defaults;
        enabled.adhoc_query_tracking = true;
        let parsed: General =
            serde_yaml::from_str(&serde_yaml::to_string(&enabled).unwrap()).unwrap();
        assert!(parsed.adhoc_query_tracking);
        let parsed: General = toml::from_str(&toml::to_string(&enabled).unwrap()).unwrap();
        assert!(parsed.adhoc_query_tracking);
    }

    #[test]
    fn server_cache_size_parses_when_set() {
        let yaml = r#"
host: "0.0.0.0"
port: 6432
admin_username: "admin"
admin_password: "x"
server_prepared_statements_cache_size: 4096
"#;
        let parsed: General = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(parsed.server_prepared_statements_cache_size, Some(4096));
    }

    #[test]
    fn old_field_is_aliased_to_new_field() {
        let yaml = r#"
host: "0.0.0.0"
port: 6432
admin_username: "admin"
admin_password: "x"
client_prepared_statements_cache_size: 1024
"#;
        let parsed: serde_yaml::Result<General> = serde_yaml::from_str(yaml);
        assert!(parsed.is_ok(), "should parse with deprecated field name");
        // The alias should map the value into the new field as Some(1024).
        assert_eq!(
            parsed.unwrap().client_anonymous_prepared_cache_size,
            Some(1024),
        );
    }

    #[test]
    fn old_field_is_aliased_to_new_field_in_toml() {
        let toml_input = r#"
host = "0.0.0.0"
port = 6432
admin_username = "admin"
admin_password = "x"
client_prepared_statements_cache_size = 2048
"#;
        let parsed: Result<General, _> = toml::from_str(toml_input);
        assert!(parsed.is_ok(), "should parse with deprecated field name");
        assert_eq!(
            parsed.unwrap().client_anonymous_prepared_cache_size,
            Some(2048),
        );
    }
}
