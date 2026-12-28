# DStream

A modular, Singer-inspired ETL framework written in Rust. DStream separates **taps** (source connectors) from **targets** (destination connectors) over a NATS streaming protocol, backed by Postgres for metadata/state and Apache `object_store` for data-lake reads and writes.

```mermaid
flowchart LR
    subgraph Taps
        PG_SRC["tap-postgres<br/>(RDBMS)"]
        AC["tap-acumatica<br/>(ERP REST)"]
        CSV["tap-csv"]
        OBJ_SRC["tap-object-store"]
        FAKE["tap-faker"]
    end

    NATS["NATS<br/>ETL.data.&lt;stream_id&gt;.&lt;table&gt;"]
    OBJ_DST["target-object-store<br/>(Local / S3 / MinIO / R2)"]
    META["Postgres<br/>(SQLx migrations & state)"]

    PG_SRC --> NATS
    AC --> NATS
    CSV --> NATS
    OBJ_SRC --> NATS
    FAKE --> NATS
    NATS --> OBJ_DST
    OBJ_DST -.->|"state bookmark<br/>(post-write)"| META
```

## Workspace Crates

| Crate | Role | Purpose |
| --- | --- | --- |
| `crates/dstreams` | Core / CLI | Config & protocol types, NATS `StreamWriter`/`StreamListener`, pooled HTTP client, SQLx Postgres DAL & migrations |
| `crates/tap-postgres` | Source | Read-only PostgreSQL tap with `information_schema` discovery (columns + PKs), strict identifier validation, `row_to_json` extraction, and incremental polling |
| `crates/tap-acumatica` | Source | Async Acumatica ERP REST tap with cookie-session auth, `$top`/`$skip` pagination, and batched NATS publishing |
| `crates/tap-csv` | Source | CSV tap with schema discovery, custom delimiters, scalar type inference, and batched NATS publishing |
| `crates/tap-object-store` | Source | Object-store tap (Local FS, AWS S3, MinIO, R2) supporting `jsonl`, `json`, and `csv` with auto-detection |
| `crates/tap-faker` | Source | Deterministic synthetic data generator (`users`, `orders`, `events`) for demos, CI, and load testing |
| `crates/target-object-store` | Target | Object-store target powered by Apache `object_store` with Hive-style partitioning (`dt=YYYY-MM-DD/stream_id=<id>`) and post-write state updates |

## Current Status

| Component | Status |
| --- | --- |
| SQLx schema & migrations (`migrations/0001_initial.sql`) | Ready |
| NATS wire protocol (`StreamEnvelope`, `StreamWriter::write_batched`, `StreamListener`) | Ready |
| `tap-postgres`, `tap-csv`, `tap-object-store`, `tap-faker`, `tap-acumatica` | Ready |
| `target-object-store` (Local FS & S3/MinIO/R2, `jsonl`/`json`) | Ready |
| `dstreams` CLI (`migrate`, `state`, `catalog`) | Ready (`discover`/`sync`/`tap`/`target` orchestration stubs; run connector binaries directly) |
| NATS JetStream durability, Parquet output, `target-postgres` | Planned |

## Quick Start

### 1. Zero-infra local round-trip (`tap-faker → target-object-store → tap-object-store`)

```bash
# Generate synthetic records and write them into a Hive-partitioned local data lake
cargo run -p tap-faker -- generate --stream users --rows 25 | \
  cargo run -p target-object-store -- write \
    --config crates/target-object-store/example-config.local.json \
    --table users \
    --stream-id 1 \
    --input -

# Discover and read them back
cargo run -p tap-object-store -- discover \
  --config crates/target-object-store/example-config.local.json
cargo run -p tap-object-store -- read \
  --config crates/target-object-store/example-config.local.json
```

### 2. PostgreSQL RDBMS tap (`tap-postgres`)

Uses `DATABASE_URL` or standard `PGHOST`/`PGPORT`/`PGDATABASE`/`PGUSER`/`PGPASSWORD` env vars (read-only):

```bash
export DATABASE_URL=postgres://user:pass@localhost:5432/mydb

# Discover tables, column types, and primary keys
cargo run -p tap-postgres -- discover --schema public

# Read sample rows as JSONL
cargo run -p tap-postgres -- read --table users --limit 5

# Incremental read / publish to NATS
cargo run -p tap-postgres -- sync \
  --table users \
  --stream-id 1 \
  --replication-key updated_at \
  --since 2026-01-01T00:00:00Z
```

### 3. CSV tap (`tap-csv`)

```bash
cargo run -p tap-csv -- discover --input data.csv --stream orders
cargo run -p tap-csv -- read --input data.csv
cargo run -p tap-csv -- sync --input data.csv --stream orders --stream-id 2
```

### 4. Full local infrastructure stack (Postgres + NATS + MinIO)

```bash
cp .env.example .env
docker compose up -d

export DATABASE_URL=postgres://dstream:dstream@localhost:5432/dstream
export NATS_URL=nats://localhost:4222
export AWS_ACCESS_KEY_ID=minioadmin
export AWS_SECRET_ACCESS_KEY=minioadmin

cargo run -p dstreams -- migrate

# Terminal 1: start object-store target listener (writes to MinIO)
cargo run -p target-object-store -- listen \
  --config crates/target-object-store/example-config.minio.json \
  --stream-id 1 \
  --table users \
  --update-state

# Terminal 2: publish synthetic batches to NATS
cargo run -p tap-faker -- sync --stream users --stream-id 1 --rows 1000 --batch-size 250
```

## Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

See [docs/architecture.md](docs/architecture.md) for the NATS envelope spec, database schema, and object key layout.

## License

MIT — see [LICENSE](LICENSE).
