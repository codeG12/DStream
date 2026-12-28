# DStream Architecture

DStream decouples **taps** (source connectors) from **targets** (destination connectors) over NATS while persisting connector configs, discovered catalogs, pipeline configuration, and incremental sync bookmarks in Postgres.

## Data Flow

```mermaid
flowchart LR
    subgraph Sources
        AC["Acumatica ERP REST API"]
    end

    subgraph Taps
        TAP["tap-acumatica<br/>(async reqwest + batching)"]
    end

    subgraph Bus
        NATS["NATS<br/>ETL.data.&lt;stream_id&gt;.&lt;table&gt;"]
    end

    subgraph Targets
        OBJ["target-object-store<br/>(Apache object_store)"]
    end

    subgraph Destinations
        LOCAL["Local Filesystem"]
        S3["AWS S3 / MinIO / R2"]
    end

    subgraph Metadata
        PG["Postgres<br/>(SQLx migrations & DAL)"]
    end

    AC --> TAP
    TAP -->|"StreamEnvelope (JSON)"| NATS
    NATS --> OBJ
    OBJ --> LOCAL
    OBJ --> S3
    TAP -->|"stream_configuration"| PG
    OBJ -->|"state bookmark<br/>(after successful put)"| PG
```

## NATS Wire Format (`StreamEnvelope`)

Subject: `ETL.data.<stream_id>.<table_name>`

```json
{
  "id": "01JABCDEF1234567890XYZ",
  "source": "acumatica",
  "stream_name": "Customer",
  "schema_version": "1.0.0",
  "created_at": "2026-03-16T12:05:00Z",
  "data": [
    { "CustomerID": { "value": "C001" } }
  ],
  "state": {
    "bookmarks": {
      "Customer": { "LastModifiedDateTime": "2026-03-16T12:05:00Z" }
    }
  },
  "trace_id": "550e8400-e29b-41d4-a716-446655440000"
}
```

When publishing large tables via `StreamWriter::write_batched`, the bookmark `state` is attached **only** to the final batch so consumers advance bookmarks strictly after writing every preceding batch.

## Postgres Schema (`migrations/0001_initial.sql`)

- `connectors` — registered tap/target configs (`connector_type` in `('tap', 'target')`)
- `streams` — pipeline definitions linking `source_connector_id` → `target_connector_id`
- `catalog` — discovered tables, schemas, key properties, and replication defaults
- `stream_configuration` — per-stream selection and replication overrides
- `state` — incremental sync bookmarks keyed by `(stream_id, table_name)`

## Object Storage Key Layout

`target-object-store` writes Hive-style partitioned keys:

```text
[<prefix>/]<table_name>/[dt=YYYY-MM-DD/]stream_id=<id>/<message_id>.<ext>
```

Example:

```text
raw/dstream/Customer/dt=2026-03-16/stream_id=7/01JABCDEF1234567890XYZ.jsonl
```
