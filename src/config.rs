//! # Configuration Management
//!
//! This module defines the configuration structures and functions to manage and
//! load configuration settings for the application.

/***
=============
CONTRIBUTORS:
=============

Here's a check list when adding configuration values:

* Add the new configuration piece
* Document each field with the appropriate rustdoc comment
* Go to `starters/`, evaluate which starter needs a configuration update, and update as needed.
  apply a YAML comment above the new field or section with explanation and possible values.

Notes:
* Configuration is feature-dependent: with and without database
* Configuration is "stage" dependent: development, test, production
* We typically provide best practice values for development and test, but by-design we do not provide default values for production

***/
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::info;

use crate::{controller::middleware, environment::Environment, logger, scheduler, Error, Result};

static DEFAULT_FOLDER: OnceLock<PathBuf> = OnceLock::new();

fn get_default_folder() -> &'static PathBuf {
    DEFAULT_FOLDER.get_or_init(|| PathBuf::from("config"))
}
/// Main application configuration structure.
///
/// This struct encapsulates various configuration settings. The configuration
/// can be customized through YAML files for different environments.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub logger: Logger,
    pub server: Server,
    #[cfg(feature = "with-db")]
    pub database: Database,
    #[serde(default)]
    pub cache: CacheConfig,
    pub queue: Option<QueueConfig>,
    pub auth: Option<Auth>,
    #[serde(default)]
    pub workers: Workers,
    pub mailer: Option<Mailer>,
    pub initializers: Option<Initializers>,

    /// Custom app settings
    ///
    /// Example:
    /// ```yaml
    /// settings:
    ///   allow_list:
    ///     - google.com
    ///     - apple.com
    /// ```
    /// And then optionally deserialize it to your own `Settings` type by
    /// accessing `ctx.config.settings`.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,

    pub scheduler: Option<scheduler::Config>,

    /// Taozi actor runtime, supervision, bounded async pool, and compute gate settings.
    #[serde(default)]
    pub runtime: RuntimeConfig,
}

/// Configuration for the built-in Taozi stateful supervision microkernel.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RuntimeConfig {
    /// Optional explicit Taozi node name. Defaults to a sanitized version of `Hooks::app_name()`.
    pub node_name: Option<String>,
    /// Number of Tier A (`Shared`) hot worker tasks and timer shards.
    /// Defaults to `1` in `Environment::Test`, or `available_parallelism()` otherwise.
    pub worker_threads: Option<usize>,
    /// Number of Tier B (`Pinned`) `!Send` CPU-pinned OS thread shards (default: `0`).
    #[serde(default)]
    pub pinned_shards: usize,
    /// Enable per-turn hot-path latency timing in Taozi diagnostics (default: `false`).
    #[serde(default)]
    pub diagnostics_timing: bool,
    /// Check Taozi deadlock cycles on `/_health` (default: `true`).
    #[serde(default = "default_runtime_true")]
    pub deadlock_check: bool,
    /// Total graceful shutdown deadline in milliseconds (default: `15_000`).
    #[serde(default = "default_shutdown_timeout_ms")]
    pub shutdown_timeout_ms: u64,
    /// Maximum HTTP in-flight request drain window in milliseconds (default: `5_000`).
    #[serde(default = "default_http_drain_timeout_ms")]
    pub http_drain_timeout_ms: u64,
    /// Bounded in-process `WorkerMode::BackgroundAsync` worker pool configuration.
    #[serde(default)]
    pub async_jobs: AsyncJobsConfig,
    /// Bounded Argon2 / CPU compute gate configuration.
    #[serde(default)]
    pub compute: ComputeGateConfig,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            node_name: None,
            worker_threads: None,
            pinned_shards: 0,
            diagnostics_timing: false,
            deadlock_check: true,
            shutdown_timeout_ms: default_shutdown_timeout_ms(),
            http_drain_timeout_ms: default_http_drain_timeout_ms(),
            async_jobs: AsyncJobsConfig::default(),
            compute: ComputeGateConfig::default(),
        }
    }
}

/// Configuration for the bounded in-process `BackgroundAsync` worker pool.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AsyncJobsConfig {
    /// Number of supervised `AsyncJobWorkerActor` slots.
    /// Defaults to `1` in `Environment::Test`, or `available_parallelism()` otherwise.
    pub concurrency: Option<usize>,
    /// Bounded mailbox capacity per worker slot (default: `256`).
    #[serde(default = "default_async_jobs_mailbox_capacity")]
    pub mailbox_capacity: usize,
}

impl Default for AsyncJobsConfig {
    fn default() -> Self {
        Self {
            concurrency: None,
            mailbox_capacity: default_async_jobs_mailbox_capacity(),
        }
    }
}

/// Configuration for the bounded Argon2 / CPU compute gate (`pipi/compute`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ComputeGateConfig {
    /// Maximum concurrent blocking Argon2 tasks on Tokio's blocking pool.
    /// Defaults to `1` in `Environment::Test`, or `(available_parallelism() / 2).max(1)` otherwise.
    pub max_concurrency: Option<usize>,
    /// Bounded pending queue capacity before fast-rejecting with `Error::Overloaded` (default: `128`).
    #[serde(default = "default_compute_max_pending")]
    pub max_pending: usize,
    /// Maximum accepted password length in bytes before fast-rejecting with `Error::BadRequest` (default: `1024`).
    #[serde(default = "default_compute_max_password_bytes")]
    pub max_password_bytes: usize,
}

impl Default for ComputeGateConfig {
    fn default() -> Self {
        Self {
            max_concurrency: None,
            max_pending: default_compute_max_pending(),
            max_password_bytes: default_compute_max_password_bytes(),
        }
    }
}

fn default_runtime_true() -> bool {
    true
}

fn default_shutdown_timeout_ms() -> u64 {
    15_000
}

fn default_http_drain_timeout_ms() -> u64 {
    5_000
}

fn default_async_jobs_mailbox_capacity() -> usize {
    256
}

fn default_compute_max_pending() -> usize {
    128
}

fn default_compute_max_password_bytes() -> usize {
    1024
}

/// Logger configuration
///
/// The Pipi logging stack is built on `tracing`, using a carefuly
/// crafted stack of filters and subscribers. We filter out noise,
/// apply a log level across your app, and sort out back traces for
/// a great developer experience.
///
/// Example (development):
/// ```yaml
/// # config/development.yaml
/// logger:
///   enable: true
///   pretty_backtrace: true
///   level: debug
///   format: compact
/// ```
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Logger {
    /// Enable log write to stdout
    pub enable: bool,

    /// Enable nice display of backtraces, in development this should be on.
    /// Turn it off in performance sensitive production deployments.
    #[serde(default)]
    pub pretty_backtrace: bool,

    /// Set the logger level.
    ///
    /// * options: `trace` | `debug` | `info` | `warn` | `error`
    pub level: logger::LogLevel,

    /// Set the logger format.
    ///
    /// * options: `compact` | `pretty` | `json`
    pub format: logger::Format,

    /// Override our custom tracing filter.
    ///
    /// Set this to your own filter if you want to see traces from internal
    /// libraries. See more [here](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#directives)
    pub override_filter: Option<String>,

    /// Set this if you want to write log to file
    pub file_appender: Option<LoggerFileAppender>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct LoggerFileAppender {
    /// Enable logger file appender
    pub enable: bool,

    /// Enable write log to file non-blocking
    #[serde(default)]
    pub non_blocking: bool,

    /// Set the logger file appender level.
    ///
    /// * options: `trace` | `debug` | `info` | `warn` | `error`
    pub level: logger::LogLevel,

    /// Set the logger file appender format.
    ///
    /// * options: `compact` | `pretty` | `json`
    pub format: logger::Format,

    /// Set the logger file appender rotation.
    pub rotation: logger::Rotation,

    /// Set the logger file appender dir
    ///
    /// default is `./logs`
    pub dir: Option<String>,

    /// Set log filename prefix
    pub filename_prefix: Option<String>,

    /// Set log filename suffix
    pub filename_suffix: Option<String>,

    /// Set the logger file appender keep max log files.
    pub max_log_files: usize,
}

/// Database configuration
///
/// Configures the [SeaORM](https://www.sea-ql.org/SeaORM/) connection and pool, as well as Pipi's additional DB
/// management utils such as `auto_migrate`, `truncate` and `recreate`.
///
/// Example (development):
/// ```yaml
/// # config/development.yaml
/// database:
///   uri: {{ get_env(name="DATABASE_URL", default="...") }}
///   enable_logging: true
///   connect_timeout: 500
///   idle_timeout: 500
///   min_connections: 1
///   max_connections: 1
///   auto_migrate: true
///   dangerously_truncate: false
///   dangerously_recreate: false
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct Database {
    /// The URI for connecting to the database. For example:
    /// * Postgres: `postgres://root:12341234@localhost:5432/myapp_development`
    /// * Sqlite: `sqlite://db.sqlite?mode=rwc`
    pub uri: String,

    /// Enable `SQLx` statement logging
    pub enable_logging: bool,

    /// Minimum number of connections for a pool
    pub min_connections: u32,

    /// Maximum number of connections for a pool
    pub max_connections: u32,

    /// Set the timeout duration when acquiring a connection
    pub connect_timeout: u64,

    /// Set the idle duration before closing a connection
    pub idle_timeout: u64,

    /// Set the timeout for acquiring a connection
    pub acquire_timeout: Option<u64>,

    /// Run migration up when application loads. It is recommended to turn it on
    /// in development. In production keep it off, and explicitly migrate your
    /// database every time you need.
    #[serde(default)]
    pub auto_migrate: bool,

    /// Truncate database when application loads. It will delete data from your
    /// tables. Commonly used in `test`.
    #[serde(default)]
    pub dangerously_truncate: bool,

    /// Recreate schema when application loads. Use it when you want to reset
    /// your database *and* structure (drop), this also deletes all of the data.
    /// Useful when you're just sketching out your project and trying out
    /// various things in development.
    #[serde(default)]
    pub dangerously_recreate: bool,

    // Execute query after initializing the DB
    /// for e.g. this can be used to confiure PRAGMAs for `SQLite` where you can pass all values as a string.
    /// Default values are:
    ///
    /// PRAGMA `foreign_keys` = ON;
    ///
    /// PRAGMA `journal_mode` = WAL;
    ///
    /// PRAGMA `synchronous` = NORMAL;
    ///
    /// PRAGMA `mmap_size` = 134217728;
    ///
    /// PRAGMA `journal_size_limit` = 67108864;
    ///
    /// PRAGMA `cache_size` = 2000;
    ///
    /// PRAGMA `busy_timeout` = 5000;
    pub run_on_start: Option<String>,
}

/// Cache configurations for the application
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "kind")]
pub enum CacheConfig {
    #[cfg(feature = "cache_inmem")]
    /// In-memory cache
    InMem(InMemCacheConfig),
    #[cfg(feature = "cache_redis")]
    /// Redis cache
    Redis(RedisCacheConfig),
    /// Null cache
    #[default]
    Null,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InMemCacheConfig {
    #[serde(default = "cache_in_mem_max_capacity")]
    pub max_capacity: u64,
}

fn cache_in_mem_max_capacity() -> u64 {
    32 * 1024 * 1024
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RedisCacheConfig {
    /// Connection for the legacy, unprefixed cache driver. Its clear operation
    /// is refused; opt into `cache::drivers::redis::new_namespaced` in a hook
    /// when sharing Redis or requiring scoped clearing.
    pub uri: String,
    /// Sets the maximum number of connections managed by the pool.
    pub max_size: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind")]
pub enum QueueConfig {
    /// Redis queue
    Redis(RedisQueueConfig),
    /// Postgres queue
    Postgres(PostgresQueueConfig),
    /// Sqlite queue
    Sqlite(SqliteQueueConfig),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RedisQueueConfig {
    pub uri: String,
    /// Keep false: legacy Redis keys have no application ownership namespace,
    /// so enabling startup clearing now returns an error without deleting data.
    #[serde(default)]
    pub dangerously_flush: bool,

    /// Custom queue names declaration. Useful to model priority queues.
    /// First queue in list is more important.
    pub queues: Option<Vec<String>>,

    #[serde(default = "num_workers")]
    pub num_workers: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PostgresQueueConfig {
    pub uri: String,

    #[serde(default)]
    pub dangerously_flush: bool,

    #[serde(default)]
    pub enable_logging: bool,

    #[serde(default = "db_max_conn")]
    pub max_connections: u32,

    #[serde(default = "db_min_conn")]
    pub min_connections: u32,

    #[serde(default = "db_connect_timeout")]
    pub connect_timeout: u64,

    #[serde(default = "db_idle_timeout")]
    pub idle_timeout: u64,

    #[serde(default = "pgq_poll_interval")]
    pub poll_interval_sec: u32,

    #[serde(default = "num_workers")]
    pub num_workers: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SqliteQueueConfig {
    pub uri: String,

    #[serde(default)]
    pub dangerously_flush: bool,

    #[serde(default)]
    pub enable_logging: bool,

    #[serde(default = "db_max_conn")]
    pub max_connections: u32,

    #[serde(default = "db_min_conn")]
    pub min_connections: u32,

    #[serde(default = "db_connect_timeout")]
    pub connect_timeout: u64,

    #[serde(default = "db_idle_timeout")]
    pub idle_timeout: u64,

    #[serde(default = "sqlt_poll_interval")]
    pub poll_interval_sec: u32,

    #[serde(default = "num_workers")]
    pub num_workers: u32,
}

fn db_min_conn() -> u32 {
    1
}

fn db_max_conn() -> u32 {
    20
}

fn db_connect_timeout() -> u64 {
    500
}

fn db_idle_timeout() -> u64 {
    500
}

fn pgq_poll_interval() -> u32 {
    1
}

fn sqlt_poll_interval() -> u32 {
    1
}

fn num_workers() -> u32 {
    2
}

/// User authentication configuration.
///
/// Example (development):
/// ```yaml
/// # config/development.yaml
/// auth:
///   jwt:
///     secret: <your secret>
///     expiration: 604800 # 7 days
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Auth {
    /// JWT authentication config
    pub jwt: Option<JWT>,
}

/// JWT configuration structure.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JWT {
    /// The location(s) where JWT tokens are expected to be found during
    /// authentication. Can be a single location or an array of locations.
    pub location: Option<JWTLocationConfig>,
    /// The secret key For JWT token
    pub secret: String,
    /// The expiration time for authentication tokens
    pub expiration: u64,
}

/// Defines the authentication mechanism for middleware.
///
/// This enum represents various ways to authenticate using JSON Web Tokens
/// (JWT) within middleware.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "from")]
pub enum JWTLocation {
    /// Authenticate using a Bearer token.
    Bearer,
    /// Authenticate using a token passed as a query parameter.
    Query { name: String },
    /// Authenticate using a token stored in a cookie.
    Cookie { name: String },
}

/// Configuration for JWT location(s) - supports both single location and multiple locations
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum JWTLocationConfig {
    /// Single authentication location
    Single(JWTLocation),
    /// Multiple authentication locations (tried in order)
    Multiple(Vec<JWTLocation>),
}

/// Server configuration structure.
///
/// Example (development):
/// ```yaml
/// # config/development.yaml
/// server:
///   port: {{ get_env(name="NODE_PORT", default=5150) }}
///   host: http://localhost
///   middlewares:
///     limit_payload:
///       enable: true
///       body_limit: 5mb
///     logger:
///       enable: true
///     catch_panic:
///       enable: true
///     timeout_request:
///       enable: true
///       timeout: 5000
///     compression:
///       enable: true
///     cors:
///       enable: true
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Server {
    /// The address on which the server should listen on for incoming
    /// connections.
    #[serde(default = "default_binding")]
    pub binding: String,
    /// The port on which the server should listen for incoming connections.
    pub port: i32,
    /// The webserver host
    pub host: String,
    /// Identify via the `Server` header
    pub ident: Option<String>,
    /// Middleware configurations for the server, including payload limits,
    /// logging, and error handling.
    #[serde(default)]
    pub middlewares: middleware::Config,
}

fn default_binding() -> String {
    "localhost".to_string()
}

impl Server {
    #[must_use]
    pub fn full_url(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}
/// Background worker configuration
/// Example (development):
/// ```yaml
/// # config/development.yaml
/// workers:
///   mode: BackgroundQueue
/// ```
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Workers {
    /// Toggle between different worker modes
    pub mode: WorkerMode,
}

/// Worker mode configuration
#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum WorkerMode {
    /// Workers operate asynchronously in the background, processing queued
    /// tasks. **Requires a Redis connection**.
    #[default]
    BackgroundQueue,
    /// Workers operate in the foreground in the same process and block until
    /// tasks are completed.
    ForegroundBlocking,
    /// Workers operate asynchronously in the background, processing tasks with
    /// async capabilities in the same process.
    BackgroundAsync,
}

/// Mailer configuration
///
/// Example (development), to capture mails with something like [mailcrab](https://github.com/tweedegolf/mailcrab):
/// ```yaml
/// # config/development.yaml
/// mailer:
///   smtp:
///     enable: true
///     host: localhost
///     port: 1025
///     secure: false
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Mailer {
    pub smtp: Option<SmtpMailer>,

    #[serde(default)]
    pub stub: bool,
}

/// Initializers configuration
///
/// Example (development): To configure settings for oauth2 or custom view
/// engine
/// ```yaml
/// # config/development.yaml
/// initializers:
///  oauth2:
///   authorization_code: # Authorization code grant type
///     - client_identifier: google # Identifier for the `OAuth2` provider.
///       Replace 'google' with your provider's name if different, must be
///       unique within the oauth2 config. ... # other fields
pub type Initializers = BTreeMap<String, serde_json::Value>;

/// SMTP mailer configuration structure.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SmtpMailer {
    pub enable: bool,
    /// SMTP host. for example: localhost, smtp.gmail.com etc.
    pub host: String,
    /// SMTP port/
    pub port: u16,
    /// Enable TLS
    pub secure: bool,
    /// Auth SMTP server
    pub auth: Option<MailerAuth>,
    /// Optional EHLO client ID instead of hostname
    pub hello_name: Option<String>,
}

/// Authentication details for the mailer
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MailerAuth {
    /// User
    pub user: String,
    /// Password
    pub password: String,
}

impl Config {
    /// Creates a new configuration instance based on the specified environment.
    ///
    /// # Errors
    ///
    /// Returns error when could not convert the give path to
    /// [`Config`] struct.
    ///
    /// # Example
    ///
    /// ```rust
    /// use pipi::{
    ///     config::Config,
    ///     environment::Environment,
    /// };
    ///
    /// #[tokio::main]
    /// async fn load(environment: &Environment) -> Config {
    ///     Config::new(environment).expect("configuration loading")
    /// }
    pub fn new(env: &Environment) -> Result<Self> {
        let config = Self::from_folder(env, get_default_folder().as_path())?;
        Ok(config)
    }

    /// Loads configuration settings from a folder for the specified
    /// environment.
    ///
    /// # Errors
    /// Returns error when could not convert the give path to
    /// [`Config`] struct.
    ///
    /// # Example
    ///
    /// ```rust
    /// use pipi::{
    ///     config::Config,
    ///     environment::Environment,
    /// };
    /// use std::path::PathBuf;
    ///
    /// #[tokio::main]
    /// async fn load(environment: &Environment) -> Config{
    ///     Config::from_folder(environment, &PathBuf::from("config")).expect("configuration loading")
    /// }
    pub fn from_folder(env: &Environment, path: &Path) -> Result<Self> {
        // by order of precedence
        let files = [
            path.join(format!("{env}.local.yaml")),
            path.join(format!("{env}.yaml")),
        ];

        let selected_path = files.iter().find(|p| p.exists()).ok_or_else(|| {
            Error::Message(format!(
                "no configuration file found in folder: {}",
                path.display()
            ))
        })?;

        info!(selected_path =? selected_path, "loading environment from");

        let content = fs::read_to_string(selected_path)?;
        let rendered = crate::tera::render_string(&content, &json!({}))?;

        serde_yaml::from_str(&rendered)
            .map_err(|err| Error::YAMLFile(err, selected_path.to_string_lossy().to_string()))
    }

    /// Get a reference to the JWT configuration.
    ///
    /// # Errors
    /// return an error when jwt token not configured
    pub fn get_jwt_config(&self) -> Result<&JWT> {
        self.auth
            .as_ref()
            .and_then(|auth| auth.jwt.as_ref())
            .map_or_else(
                || Err(Error::Any("no JWT config found".to_string().into())),
                Ok,
            )
    }

    /// Serializes the configuration to YAML with secrets and URI passwords redacted.
    #[must_use]
    pub fn to_redacted_yaml(&self) -> String {
        match serde_json::to_value(self) {
            Ok(mut value) => {
                redact_config_value(&mut value);
                serde_yaml::to_string(&value).unwrap_or_default()
            }
            Err(_) => String::new(),
        }
    }
}

const REDACTED_VALUE: &str = "[REDACTED]";
const SENSITIVE_CONFIG_KEYS: &[&str] = &[
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "private_key",
    "access_key",
    "token",
];

fn is_sensitive_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_CONFIG_KEYS.iter().any(|kw| lower.contains(kw))
}

fn redact_uri_password(input: &str) -> Option<String> {
    let scheme_pos = input.find("://")?;
    let after_scheme = &input[scheme_pos + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let at_pos = authority.rfind('@')?;
    let userinfo = &authority[..at_pos];
    let colon_pos = userinfo.find(':')?;

    let prefix_end = scheme_pos + 3 + colon_pos + 1;
    let password_end = scheme_pos + 3 + at_pos;
    if prefix_end == password_end {
        return None;
    }

    let mut redacted = String::with_capacity(input.len());
    redacted.push_str(&input[..prefix_end]);
    redacted.push_str(REDACTED_VALUE);
    redacted.push_str(&input[password_end..]);
    Some(redacted)
}

fn redact_config_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if is_sensitive_config_key(key) {
                    if let serde_json::Value::String(s) = val {
                        if !s.is_empty() {
                            *s = REDACTED_VALUE.to_string();
                        }
                        continue;
                    }
                }
                redact_config_value(val);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                redact_config_value(item);
            }
        }
        serde_json::Value::String(s) => {
            if let Some(redacted) = redact_uri_password(s) {
                *s = redacted;
            }
        }
        _ => {}
    }
}

impl std::fmt::Display for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_redacted_yaml())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::tests_cfg;

    #[test]
    fn display_redacts_secrets_and_uri_passwords() {
        let mut cfg = tests_cfg::config::test_config();
        #[cfg(feature = "with-db")]
        {
            cfg.database.uri =
                "postgres://dbuser:super-secret-db-pass@localhost:5432/mydb".to_string();
        }
        cfg.auth = Some(Auth {
            jwt: Some(JWT {
                location: None,
                secret: "top-secret-jwt-key".to_string(),
                expiration: 3600,
            }),
        });
        cfg.queue = Some(QueueConfig::Redis(RedisQueueConfig {
            uri: "redis://default:redis-secret-pw@127.0.0.1:6379/0".to_string(),
            dangerously_flush: false,
            queues: None,
            num_workers: 2,
        }));
        cfg.mailer = Some(Mailer {
            stub: false,
            smtp: Some(SmtpMailer {
                enable: true,
                host: "smtp.example.com".to_string(),
                port: 587,
                secure: true,
                auth: Some(MailerAuth {
                    user: "mailer-user".to_string(),
                    password: "smtp-secret-password".to_string(),
                }),
                hello_name: None,
            }),
        });
        let mut initializers = BTreeMap::new();
        initializers.insert(
            "oauth2".to_string(),
            json!({ "client_secret": "oauth-secret-xyz", "client_id": "public-id" }),
        );
        cfg.initializers = Some(initializers);

        let rendered = format!("{cfg}");
        assert!(!rendered.contains("top-secret-jwt-key"));
        assert!(!rendered.contains("super-secret-db-pass"));
        assert!(!rendered.contains("redis-secret-pw"));
        assert!(!rendered.contains("smtp-secret-password"));
        assert!(!rendered.contains("oauth-secret-xyz"));
        assert!(rendered.contains("public-id"));
        assert!(rendered.contains("3600"));
        assert!(rendered.contains("[REDACTED]"));
    }
}
