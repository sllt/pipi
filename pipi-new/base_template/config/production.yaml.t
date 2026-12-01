# Pipi production configuration file

# Application logging configuration
logger:
  # Enable or disable logging.
  enable: true
  # Disable pretty backtraces in production for lower overhead.
  pretty_backtrace: false
  # Log level, options: trace, debug, info, warn or error.
  level: {% raw %}{{{% endraw %} get_env(name="LOG_LEVEL", default="info") {% raw %}}}{% endraw %}
  # Define the logging format. options: compact, pretty or json
  format: json
  # override_filter: info

# Web server configuration
server:
  # Port on which the server will listen.
  port: {% raw %}{{{% endraw %} get_env(name="PORT", default="5150") {% raw %}}}{% endraw %}
  # Binding for the server (which interface to bind to)
  binding: {% raw %}{{{% endraw %} get_env(name="BINDING", default="0.0.0.0") {% raw %}}}{% endraw %}
  # The UI hostname or IP address that mailers will point to.
  host: {% raw %}{{{% endraw %} get_env(name="APP_HOST", default="http://localhost") {% raw %}}}{% endraw %}
  middlewares:
  {%- if settings.asset %}
    {%- if settings.asset.kind == "server" %}
    static:
      enable: true
      must_exist: true
      precompressed: true
      folder:
        uri: "/static"
        path: "assets/static"
      fallback: "assets/static/404.html"
  {%- elif settings.asset.kind == "client" %}
    fallback:
      enable: false
    static:
      enable: true
      must_exist: true
      precompressed: true
      folder:
        uri: "/"
        path: "frontend/dist"
      fallback: "frontend/dist/index.html"
  {%- endif %}

  {%- endif %}

# Taozi Supervision Runtime Configuration (optional; defaults apply when omitted)
# runtime:
#   pinned_shards: 0
#   deadlock_check: true
#   http_drain_timeout_ms: 5000
#   shutdown_timeout_ms: 15000
#   async_jobs:
#     mailbox_capacity: 256
#   compute:
#     max_pending: 128
#     max_password_bytes: 1024

{%- if settings.background %}

# Worker Configuration
workers:
  {%- if settings.background.kind == "BackgroundDbQueue" %}
  mode: BackgroundQueue
  {%- else %}
  mode: {{settings.background.kind}}
  {%- endif %}

  {% if settings.background.kind == "BackgroundQueue" %}
# Queue Configuration
queue:
  kind: Redis
  uri: {% raw %}{{{% endraw %} get_env(name="REDIS_URL", default="redis://127.0.0.1") {% raw %}}}{% endraw %}
  dangerously_flush: false
  {%- elif settings.background.kind == "BackgroundDbQueue" and settings.db %}
# Queue Configuration
queue:
  {%- if settings.db.kind == "pg" %}
  kind: Postgres
  {%- else %}
  kind: Sqlite
  {%- endif %}
  uri: {% raw %}{{{% endraw %} get_env(name="DATABASE_URL", default="{{settings.db.endpoint | replace(from='NAME', to=settings.package_name) | replace(from='ENV', to='production')}}") {% raw %}}}{% endraw %}
  dangerously_flush: false
  {%- endif %}
{%- endif -%}

{%- if settings.mailer %}

# Mailer Configuration.
mailer:
  smtp:
    enable: true
    host: {% raw %}{{{% endraw %} get_env(name="MAILER_HOST", default="localhost") {% raw %}}}{% endraw %}
    port: {% raw %}{{{% endraw %} get_env(name="MAILER_PORT", default="587") {% raw %}}}{% endraw %}
    secure: true
    # auth:
    #   user: {% raw %}{{{% endraw %} get_env(name="MAILER_USER", default="") {% raw %}}}{% endraw %}
    #   password: {% raw %}{{{% endraw %} get_env(name="MAILER_PASSWORD", default="") {% raw %}}}{% endraw %}
{%- endif %}

{%- if settings.db %}

# Database Configuration
database:
  uri: {% raw %}{{{% endraw %} get_env(name="DATABASE_URL", default="{{settings.db.endpoint | replace(from='NAME', to=settings.package_name) | replace(from='ENV', to='production')}}") {% raw %}}}{% endraw %}
  enable_logging: {% raw %}{{{% endraw %} get_env(name="DB_LOGGING", default="false") {% raw %}}}{% endraw %}
  connect_timeout: {% raw %}{{{% endraw %} get_env(name="DB_CONNECT_TIMEOUT", default="5000") {% raw %}}}{% endraw %}
  idle_timeout: {% raw %}{{{% endraw %} get_env(name="DB_IDLE_TIMEOUT", default="300000") {% raw %}}}{% endraw %}
  min_connections: {% raw %}{{{% endraw %} get_env(name="DB_MIN_CONNECTIONS", default="2") {% raw %}}}{% endraw %}
  max_connections: {% raw %}{{{% endraw %} get_env(name="DB_MAX_CONNECTIONS", default="20") {% raw %}}}{% endraw %}
  # Run migrations explicitly during deployment rather than on every instance boot.
  auto_migrate: false
  dangerously_truncate: false
  dangerously_recreate: false
{%- endif %}

{%- if settings.auth %}

# Authentication Configuration
auth:
  jwt:
    # Always supply a strong random JWT_SECRET via environment variable in production.
    secret: {% raw %}{{{% endraw %} get_env(name="JWT_SECRET", default="") {% raw %}}}{% endraw %}
    expiration: 604800 # 7 days
{%- endif %}
