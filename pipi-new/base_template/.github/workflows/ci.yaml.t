name: CI
on:
  push:
    branches:
      - master
      - main
  pull_request:

env:
  RUST_TOOLCHAIN: stable

jobs:
  rustfmt:
    name: Check Style
    runs-on: ubuntu-latest

    permissions:
      contents: read

    steps:
      - name: Checkout the code
        uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          toolchain: ${% raw %}{{ env.RUST_TOOLCHAIN }}{% endraw %}
          components: rustfmt
      - name: Run cargo fmt
        run: cargo fmt --all -- --check

  clippy:
    name: Run Clippy
    runs-on: ubuntu-latest

    permissions:
      contents: read

    steps:
      - name: Checkout the code
        uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          toolchain: ${% raw %}{{ env.RUST_TOOLCHAIN }}{% endraw %}
          components: clippy
      - name: Setup Rust cache
        uses: Swatinem/rust-cache@v2
      - name: Run cargo clippy
        run: cargo clippy --all-features -- -D warnings -W clippy::pedantic -W clippy::nursery -W rust-2018-idioms -A clippy::result_large_err

  test:
    name: Run Tests
    runs-on: ubuntu-latest

    permissions:
      contents: read

    {%- set need_redis = settings.background and settings.background.kind == "BackgroundQueue" -%}
    {%- set need_postgres = settings.db and settings.db.kind == "pg" -%}
    {%- if need_redis or need_postgres %}
    services:
      {%- if need_redis %}
      redis:
        image: redis
        options: >-
          --health-cmd "redis-cli ping"
          --health-interval 10s
          --health-timeout 5s
          --health-retries 5
        ports:
          - "6379:6379"
      {%- endif %}
      {%- if need_postgres %}
      postgres:
        image: postgres
        env:
          POSTGRES_DB: postgres_test
          POSTGRES_USER: postgres
          POSTGRES_PASSWORD: postgres
        ports:
          - "5432:5432"
        options: >-
          --health-cmd pg_isready
          --health-interval 10s
          --health-timeout 5s
          --health-retries 5
      {%- endif %}
    {%- endif %}

    steps:
      - name: Checkout the code
        uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          toolchain: ${% raw %}{{ env.RUST_TOOLCHAIN }}{% endraw %}

      {%- if settings.asset %}
      {%- if settings.asset.kind == "client" %}
      - name: Setup node
        uses: actions/setup-node@v4
        with:
          node-version: "20"
      - name: Build frontend
        run: npm install && npm run build
        working-directory: ./frontend
      {%- endif -%}
      {%- endif %}
      - name: Setup Rust cache
        uses: Swatinem/rust-cache@v2
      - name: Run cargo test
        run: cargo test --all-features --workspace
        {%- if need_redis or need_postgres %}
        env:
          {%- if need_redis %}
          REDIS_URL: redis://localhost:${% raw %}{{ job.services.redis.ports[6379] }}{% endraw %}
          {%- endif %}
          {%- if need_postgres %}
          DATABASE_URL: postgres://postgres:postgres@localhost:5432/postgres_test
          {%- endif %}
        {%- endif %}
