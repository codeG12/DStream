# DStream

A modular, Singer-inspired ETL framework written in Rust. DStream separates **taps** (source connectors) from **targets** (destination connectors) over a NATS streaming protocol, backed by Postgres for metadata/state and Apache `object_store` for data-lake writes.

```mermaid
flowchart LR
    AC["Acumatica ERP"] --> TAP["tap-acumatica"]
    TAP -->|"StreamEnvelope batches"| NATS["NATS<br/>ETL.data.&lt;stream_id&gt;.&lt;table&gt;"]
    NATS --> OBJ["target-object-store"]
    OBJ --> DEST["Local FS / AWS S3 / MinIO / R2"]
    TAP -.->|"stream metadata"| PG["Postgres (SQLx)"]
    OBJ -.->|"state bookmark<br/>(post-write)"| PG
```

## Workspace Crates

| Crate | Binary | Purpose |
| --- | --- | --- |
| `crates/dstreams` | `dstreams` | Core config/protocol types, NATS `StreamWriter`/`StreamListener`, pooled HTTP client, SQLx Postgres DAL & migrations, and CLI |
| `crates/tap-acumatica` | `tap-acumatica` | Async Acumatica ERP REST tap with cookie-session auth, `$top`/`$skip` pagination, and batched NATS publishing |
| `crates/target-object-store` | `target-object-store` | Object-store target powered by Apache `object_store` (Local filesystem, AWS S3, MinIO, Cloudflare R2) with Hive-style partitioning and post-write state persistence |

## Current Status

| Component | Status |
| --- | --- |
| SQLx schema & migrations (`migrations/0001_initial.sql`) | Ready |
| NATS wire protocol (`StreamEnvelope`, `StreamWriter::write_batched`, `StreamListener`) | Ready |
| `dstreams` CLI (`migrate`, `state`, `catalog`, config validation) | Ready (`discover`/`sync`/`tap`/`target` subcommands are framework stubs; use connector binaries directly) |
| `tap-acumatica` (async `reqwest` + chunked NATS publishing) | Ready |
| `target-object-store` (Local FS & S3/MinIO/R2, `jsonl`/`json`) | Ready |
| `target-postgres`, Parquet output, `tap-postgres` / `tap-faker` | Planned |

## Quick Start

### 1. Build the workspace

```bash
cargo build --workspace
```

### 2. Try `target-object-store` locally (no Docker required)

Upload a sample JSON/JSONL payload straight to a local directory:

```bash
echo '[{"id":1,"name":"alice"},{"id":2,"name":"bob"}]' | \
  cargo run -p target-object-store -- write \
    --config crates/target-object-store/example-config.local.json \
    --table users \
    --stream-id 1 \
    --input -
```

This writes a Hive-partitioned file under `./data/lake/raw/dstream/users/dt=YYYY-MM-DD/stream_id=1/<ulid>.jsonl` and prints the object key.

### 3. Run the full local infrastructure stack (Postgres + NATS + MinIO)

```bash
cp .env.example .env
docker compose up -d
```

Services:
- **Postgres**: `localhost:5432` (`dstream` / `dstream`)
- **NATS**: `localhost:4222` (monitoring: `http://localhost:8222`)
- **MinIO S3 API**: `http://localhost:9000` (console: `http://localhost:9001`, bucket `dstream-lake` auto-created)

Apply database migrations:

```bash
export DATABASE_URL=postgres://dstream:dstream@localhost:5432/dstream
cargo run -p dstreams -- migrate
```

### 4. Stream from NATS to MinIO / S3

Start the object-store target listener:

```bash
export NATS_URL=nats://localhost:4222
export AWS_ACCESS_KEY_ID=minioadmin
export AWS_SECRET_ACCESS_KEY=minioadmin

cargo run -p target-object-store -- listen \
  --config crates/target-object-store/example-config.minio.json \
  --stream-id 1 \
  --table Customer \
  --update-state
```

Run `tap-acumatica`:

```bash
# Static catalog discovery (no ERP connection needed)
cargo run -p tap-acumatica -- discover

# Extract & publish chunked envelopes to NATS
cargo run -p tap-acumatica -- sync \
  --config crates/tap-acumatica/example-config.json \
  --source-connector-id 1 \
  --target-connector-id 2
```

## Configuration

### `target-object-store` (Local)

```json
{
  "backend": {
    "type": "local",
    "path": "./data/lake"
  },
  "format": "jsonl",
  "prefix": "raw/dstream",
  "partition_by_date": true
}
```

### `target-object-store` (AWS S3 / MinIO / R2)

```json
{
  "backend": {
    "type": "s3",
    "bucket": "dstream-lake",
    "region": "us-east-1",
    "endpoint": "http://localhost:9000",
    "allow_http": true
  },
  "format": "jsonl",
  "prefix": "raw/dstream",
  "partition_by_date": true
}
```

Credentials can be provided via environment variables (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, `AWS_ENDPOINT_URL`) instead of placing them in config files.

## Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

See [docs/architecture.md](docs/architecture.md) for the NATS envelope spec, database schema, and object key layout.

## License

MIT — see [LICENSE](LICENSE).
