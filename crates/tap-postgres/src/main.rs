use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};
use serde_json::{json, Map, Value};
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{PgPool, Row};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};

use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::core::stream::writer::{StreamWriter, DEFAULT_BATCH_SIZE};

/// tap-postgres — Read-only PostgreSQL RDBMS source connector for DStream.
///
/// Uses `row_to_json(t)` so any Postgres column type (uuid, numeric, jsonb,
/// timestamptz, arrays, enums) extracts cleanly without losing precision.
#[derive(Parser)]
#[command(name = "tap-postgres", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Optional Postgres connection URL (defaults to `DATABASE_URL` or `PG*` env vars).
    #[arg(long, global = true)]
    database_url: Option<String>,

    /// Enable verbose / debug logging
    #[arg(long, short, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Discover tables, columns, and primary keys from `information_schema`.
    Discover {
        #[arg(long, default_value = "public")]
        schema: String,
    },

    /// Read rows from a table and emit JSONL to stdout or a file (read-only).
    Read {
        #[arg(long)]
        table: String,

        #[arg(long, default_value = "public")]
        schema: String,

        #[arg(long)]
        limit: Option<i64>,

        /// Optional column for incremental ordering (`WHERE col::text > $1 ORDER BY col ASC`).
        #[arg(long)]
        replication_key: Option<String>,

        /// Optional starting bookmark value (used with `--replication-key`).
        #[arg(long)]
        since: Option<String>,

        /// Output file path (use `-` or omit for stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Extract rows from a table and publish batched envelopes to NATS (read-only).
    Sync {
        #[arg(long)]
        table: String,

        #[arg(long)]
        stream_id: i32,

        #[arg(long, default_value = "public")]
        schema: String,

        #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
        batch_size: usize,

        #[arg(long)]
        replication_key: Option<String>,

        #[arg(long)]
        since: Option<String>,
    },
}

/// Strictly validate a Postgres identifier (schema, table, or column name).
pub(crate) fn validate_identifier(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    anyhow::ensure!(
        !trimmed.is_empty() && trimmed.len() <= 63,
        "Invalid SQL identifier '{}'",
        name
    );

    let mut chars = trimmed.chars();
    let first = chars.next().unwrap();
    anyhow::ensure!(
        first.is_ascii_alphabetic() || first == '_',
        "SQL identifier '{}' must start with an ASCII letter or underscore",
        name
    );
    anyhow::ensure!(
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "SQL identifier '{}' contains invalid characters",
        name
    );
    Ok(trimmed)
}

/// Build the Postgres connection URL from CLI arg, `DATABASE_URL`, `POSTGRES_DB`,
/// or standard `PGHOST`/`PGPORT`/`PGDATABASE`/`PGUSER`/`PGPASSWORD` environment variables.
fn resolve_database_url(cli_override: Option<&str>) -> Result<String> {
    if let Some(url) = cli_override {
        return Ok(url.to_string());
    }
    if let Ok(url) = std::env::var("DATABASE_URL") {
        if !url.trim().is_empty() {
            return Ok(url);
        }
    }
    if let Ok(url) = std::env::var("POSTGRES_DB") {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            return Ok(url);
        }
    }

    let host = std::env::var("PGHOST").unwrap_or_else(|_| "localhost".to_string());
    let port = std::env::var("PGPORT").unwrap_or_else(|_| "5432".to_string());
    let db = std::env::var("PGDATABASE").context(
        "No database URL configured: pass --database-url or set DATABASE_URL / PGDATABASE",
    )?;
    let user = std::env::var("PGUSER").unwrap_or_else(|_| "postgres".to_string());
    let password = std::env::var("PGPASSWORD").unwrap_or_default();

    let mut parsed = url::Url::parse(&format!("postgres://{}:{}/{}", host, port, db))
        .context("Failed to construct Postgres URL from PG* env vars")?;
    parsed
        .set_username(&user)
        .map_err(|_| anyhow::anyhow!("Invalid PGUSER"))?;
    if !password.is_empty() {
        parsed
            .set_password(Some(&password))
            .map_err(|_| anyhow::anyhow!("Invalid PGPASSWORD"))?;
    }
    Ok(parsed.to_string())
}

async fn connect(database_url: &str) -> Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(4)
        .connect(database_url)
        .await
        .context("Failed to connect to PostgreSQL")
}

/// Build a safe, quoted `SELECT row_to_json(t)` query for full or incremental reads.
pub(crate) fn build_select_query(
    schema: &str,
    table: &str,
    replication_key: Option<&str>,
    has_since: bool,
    limit: Option<i64>,
) -> Result<String> {
    let s = validate_identifier(schema)?;
    let t = validate_identifier(table)?;
    let mut sql = format!(
        "SELECT row_to_json(t) AS row_json FROM \"{}\".\"{}\" t",
        s, t
    );

    if let Some(rk) = replication_key {
        let col = validate_identifier(rk)?;
        if has_since {
            sql.push_str(&format!(" WHERE t.\"{}\"::text > $1", col));
        }
        sql.push_str(&format!(" ORDER BY t.\"{}\" ASC", col));
    }

    if let Some(n) = limit {
        anyhow::ensure!(n >= 0, "limit must be non-negative");
        sql.push_str(&format!(" LIMIT {}", n));
    }

    Ok(sql)
}

fn pg_type_to_json_type(pg_type: &str) -> &'static str {
    let lower = pg_type.to_ascii_lowercase();
    if lower.contains("int") || lower == "smallserial" || lower == "serial" || lower == "bigserial"
    {
        "integer"
    } else if lower.contains("numeric")
        || lower.contains("decimal")
        || lower.contains("double")
        || lower.contains("real")
        || lower.contains("float")
    {
        "number"
    } else if lower.contains("bool") {
        "boolean"
    } else if lower.contains("json") {
        "object"
    } else if lower.contains("array") {
        "array"
    } else {
        "string"
    }
}

async fn discover(pool: &PgPool, schema: &str) -> Result<Value> {
    let schema = validate_identifier(schema)?;

    let col_rows = sqlx::query(
        r#"
        SELECT table_name, column_name, data_type, is_nullable
        FROM information_schema.columns
        WHERE table_schema = $1
        ORDER BY table_name, ordinal_position
        "#,
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .context("Failed to inspect information_schema.columns")?;

    let pk_rows = sqlx::query(
        r#"
        SELECT tc.table_name, kcu.column_name
        FROM information_schema.table_constraints tc
        JOIN information_schema.key_column_usage kcu
          ON tc.constraint_name = kcu.constraint_name
         AND tc.table_schema = kcu.table_schema
        WHERE tc.constraint_type = 'PRIMARY KEY'
          AND tc.table_schema = $1
        ORDER BY tc.table_name, kcu.ordinal_position
        "#,
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .context("Failed to inspect primary keys")?;

    let mut pks: HashMap<String, Vec<String>> = HashMap::new();
    for row in pk_rows {
        let table: String = row.try_get("table_name")?;
        let col: String = row.try_get("column_name")?;
        pks.entry(table).or_default().push(col);
    }

    let mut tables: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for row in col_rows {
        let table: String = row.try_get("table_name")?;
        let col: String = row.try_get("column_name")?;
        let data_type: String = row.try_get("data_type")?;
        let nullable: String = row.try_get("is_nullable")?;

        let json_type = pg_type_to_json_type(&data_type);
        let type_val = if nullable == "YES" {
            json!([json_type, "null"])
        } else {
            json!(json_type)
        };

        tables
            .entry(table)
            .or_default()
            .insert(col, json!({ "type": type_val, "pg_type": data_type }));
    }

    let streams: Vec<Value> = tables
        .into_iter()
        .map(|(table_name, props)| {
            let key_properties = pks.remove(&table_name).unwrap_or_default();
            json!({
                "stream": table_name,
                "tap_stream_id": format!("{}.{}", schema, table_name),
                "key_properties": key_properties,
                "replication_method": "FULL_TABLE",
                "selected": true,
                "schema_json": {
                    "type": "object",
                    "properties": props
                },
                "metadata": {
                    "schema_name": schema,
                    "table_name": table_name
                }
            })
        })
        .collect();

    Ok(json!({
        "streams": streams,
        "metadata": {
            "generated_at": Utc::now().to_rfc3339(),
            "tap_version": env!("CARGO_PKG_VERSION"),
            "schema": schema
        }
    }))
}

async fn fetch_rows(
    pool: &PgPool,
    schema: &str,
    table: &str,
    replication_key: Option<&str>,
    since: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<Value>> {
    let sql = build_select_query(schema, table, replication_key, since.is_some(), limit)?;
    let mut query = sqlx::query(&sql);
    if replication_key.is_some() {
        if let Some(val) = since {
            query = query.bind(val);
        }
    }

    let rows: Vec<PgRow> = query
        .fetch_all(pool)
        .await
        .with_context(|| format!("Query failed: {}", sql))?;

    rows.into_iter()
        .map(|row| row.try_get::<Value, _>("row_json").map_err(Into::into))
        .collect()
}

fn find_last_bookmark(records: &[Value], key: &str) -> Option<Value> {
    records.last().and_then(|r| r.get(key)).cloned()
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let log_level = if cli.verbose { "debug" } else { "info" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level)),
        )
        .with_target(false)
        .with_writer(io::stderr)
        .init();

    let db_url = resolve_database_url(cli.database_url.as_deref())?;
    let pool = connect(&db_url).await?;

    match cli.command {
        Commands::Discover { schema } => {
            let catalog = discover(&pool, &schema).await?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
        }
        Commands::Read {
            table,
            schema,
            limit,
            replication_key,
            since,
            output,
        } => {
            let records = fetch_rows(
                &pool,
                &schema,
                &table,
                replication_key.as_deref(),
                since.as_deref(),
                limit,
            )
            .await?;

            let mut out: Box<dyn Write> = match output.as_deref() {
                Some(path) if path != "-" => Box::new(
                    std::fs::File::create(path)
                        .with_context(|| format!("Failed to create output file '{}'", path))?,
                ),
                _ => Box::new(io::stdout().lock()),
            };

            for record in &records {
                serde_json::to_writer(&mut out, record)?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
            tracing::info!(schema = %schema, table = %table, rows = records.len(), "Read complete");
        }
        Commands::Sync {
            table,
            stream_id,
            schema,
            batch_size,
            replication_key,
            since,
        } => {
            anyhow::ensure!(batch_size > 0, "batch_size must be greater than 0");
            let records = fetch_rows(
                &pool,
                &schema,
                &table,
                replication_key.as_deref(),
                since.as_deref(),
                None,
            )
            .await?;

            let state = replication_key
                .as_deref()
                .and_then(|rk| {
                    find_last_bookmark(&records, rk).map(|val| {
                        json!({
                            "bookmarks": {
                                &table: {
                                    rk: val
                                }
                            }
                        })
                    })
                })
                .unwrap_or_else(|| json!({}));

            let nats_cfg = NatsConfig::from_env();
            let nats_client = NatsClient::connect(&nats_cfg)
                .await
                .context("Failed to connect to NATS")?;
            let writer = StreamWriter::new(nats_client);
            let batches = writer
                .write_batched(
                    stream_id,
                    &table,
                    "tap-postgres",
                    &records,
                    batch_size,
                    state,
                )
                .await?;
            writer.flush().await?;

            tracing::info!(
                schema = %schema,
                table = %table,
                stream_id,
                rows = records.len(),
                batches,
                "Published Postgres rows to NATS"
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_identifier_allows_safe_and_blocks_injection() {
        assert!(validate_identifier("job_applications").is_ok());
        assert!(validate_identifier("_internal_2").is_ok());
        assert!(validate_identifier("users; DROP TABLE users;--").is_err());
        assert!(validate_identifier("1bad").is_err());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier("a\"b").is_err());
    }

    #[test]
    fn build_select_query_handles_full_and_incremental() {
        let full = build_select_query("public", "job_applications", None, false, Some(5)).unwrap();
        assert_eq!(
            full,
            "SELECT row_to_json(t) AS row_json FROM \"public\".\"job_applications\" t LIMIT 5"
        );

        let inc = build_select_query("public", "job_applications", Some("updated_at"), true, None)
            .unwrap();
        assert_eq!(
            inc,
            "SELECT row_to_json(t) AS row_json FROM \"public\".\"job_applications\" t WHERE t.\"updated_at\"::text > $1 ORDER BY t.\"updated_at\" ASC"
        );
    }

    #[test]
    fn maps_pg_types_to_json_schema_types() {
        assert_eq!(pg_type_to_json_type("integer"), "integer");
        assert_eq!(pg_type_to_json_type("double precision"), "number");
        assert_eq!(pg_type_to_json_type("boolean"), "boolean");
        assert_eq!(pg_type_to_json_type("jsonb"), "object");
        assert_eq!(pg_type_to_json_type("character varying"), "string");
    }
}
