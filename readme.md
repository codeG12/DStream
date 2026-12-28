# DStream

A modular, Singer-inspired ETL framework written in Rust. DStream separates **taps** (source connectors) from **targets** (destination connectors) over a NATS streaming protocol, backed by Postgres for metadata/state, **`datafusion-table-providers`** for RDBMS reads, and **Delta Lake (`deltalake` / `delta-rs`)** over Apache `object_store` for ACID lakehouse reads and writes.

```mermaid
flowchart LR
    subgraph Taps
        PG_SRC["tap-postgres<br/>(datafusion-table-providers)"]
        AC["tap-acumatica<br/>(ERP REST)"]
        CSV["tap-csv"]
        OBJ_SRC["tap-object-store<br/>(Delta Lake + JSONL/CSV)"]
        FAKE["tap-faker"]
    end

    NATS["NATS<br/>ETL.data.&lt;stream_id&gt;.&lt;table&gt;"]
    OBJ_DST["target-object-store<br/>(Delta Lake default / JSONL)"]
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
| `crates/tap-postgres` | Source | Read-only PostgreSQL tap powered by `datafusion-table-providers` (`v0.2.4` / DataFusion `44`) with `information_schema` discovery (columns + PKs), SQL pushdown (`--query`), and Arrow → JSONL encoding |
| `crates/tap-acumatica` | Source | Async Acumatica ERP REST tap with cookie-session auth, `$top`/`$skip` pagination, and batched NATS publishing |
| `crates/tap-csv` | Source | CSV tap with schema discovery, custom delimiters, scalar type inference, and batched NATS publishing |
| `crates/tap-object-store` | Source | Delta Lake reader (Parquet + `_delta_log`, `--version` time travel) with fallback support for `jsonl`, `json`, and `csv` on Local FS / S3 / MinIO / R2 |
| `crates/tap-faker` | Source | Deterministic synthetic data generator (`users`, `orders`, `events`) for demos, CI, and load testing |
| `crates/target-object-store` | Target | Delta Lake writer (`deltalake v0.22.3`, ACID Parquet + `_delta_log`, `append`/`overwrite`, schema evolution `merge`) default, plus optional `jsonl`/`json`, `info` inspection, and post-write state updates |

## Current Status

| Component | Status |
| --- | --- |
| SQLx schema & migrations (`migrations/0001_initial.sql`) | Ready |
| NATS wire protocol (`StreamEnvelope`, `StreamWriter::write_batched`, `StreamListener`) | Ready |
| `target-object-store` (Delta Lake default on Local FS & S3/MinIO/R2, verified live on MinIO AIStor) | Ready |
| `tap-object-store` (Delta Lake default + `--version` time travel, verified live on MinIO AIStor) | Ready |
| `tap-postgres` (`datafusion-table-providers`, verified live on Postgres) | Ready *(note: `v0.2.4` does not yet support `jsonb` columns)* |
| `tap-csv`, `tap-faker`, `tap-acumatica` | Ready |
| `dstreams` CLI (`migrate`, `state`, `catalog`) | Ready (`discover`/`sync`/`tap`/`target` orchestration stubs; run connector binaries directly) |
| NATS JetStream durable consumers, `jsonb` fallback in `tap-postgres`, `target-postgres` | Planned |

## Quick Start

### 1. Zero-infra local round-trip (`tap-faker → target-object-store (Delta) → tap-object-store`)

```bash
# Generate synthetic records and commit a Delta Lake table under ./data/lake/raw/dstream/users
cargo run -p tap-faker -- generate --stream users --rows 25 | \
  cargo run -p target-object-store -- write \
    --config crates/target-object-store/example-config.local.json \
    --table users \
    --stream-id 1 \
    --input -

# Inspect Delta table version, schema, and Parquet files
cargo run -p target-object-store -- info \
  --config crates/target-object-store/example-config.local.json \
  --table users

# Discover, read latest snapshot, or time-travel to an earlier version
cargo run -p tap-object-store -- discover \
  --config crates/tap-object-store/example-config.local.json
cargo run -p tap-object-store -- read \
  --config crates/tap-object-store/example-config.local.json
cargo run -p tap-object-store -- read \
  --config crates/tap-object-store/example-config.local.json \
  --version 1
```

### 2. PostgreSQL RDBMS tap (`tap-postgres` via `datafusion-table-providers`)

Uses `DATABASE_URL` or standard `PGHOST`/`PGPORT`/`PGDATABASE`/`PGUSER`/`PGPASSWORD` env vars (read-only):

```bash
export DATABASE_URL=postgres://user:pass@localhost:5432/mydb

# Discover tables, column types, and primary keys
cargo run -p tap-postgres -- discover --schema public

# Read via DataFusion PostgresTableFactory (use --sslmode disable for local non-TLS Postgres)
cargo run -p tap-postgres -- --sslmode disable read --table users --limit 5

# Custom DataFusion SQL pushdown
cargo run -p tap-postgres -- --sslmode disable read --table users --query "SELECT id, email FROM users LIMIT 5"

# Publish batched envelopes to NATS
cargo run -p tap-postgres -- --sslmode disable sync \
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

### 4. Full local infrastructure stack (Postgres + NATS + MinIO / MinIO AIStor)

```bash
cp .env.example .env
docker compose up -d

# For MinIO AIStor with a license file:
MINIO_LICENSE_PATH=/path/to/minio.license \
  docker compose -f docker-compose.yml -f docker-compose.aistor.yml up -d
```

Stream into Delta Lake on MinIO:

```bash
export DATABASE_URL=postgres://dstream:dstream@localhost:5432/dstream
export NATS_URL=nats://localhost:4222
export AWS_ACCESS_KEY_ID=minioadmin
export AWS_SECRET_ACCESS_KEY=minioadmin
export AWS_REGION=us-east-1
export AWS_ENDPOINT_URL=http://localhost:9000

cargo run -p dstreams -- migrate

# Terminal 1: listen on NATS and commit Delta Lake transactions to MinIO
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
cargo test --workspace -j 1
```

See [docs/architecture.md](docs/architecture.md) for the NATS envelope spec, database schema, and object key layout.

## License

MIT — see [LICENSE](LICENSE).
