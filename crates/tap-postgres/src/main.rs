use anyhow::{Context, Result};
use arrow::json::LineDelimitedWriter;
use arrow::record_batch::RecordBatch;
use chrono::Utc;
use clap::{Parser, Subcommand};
use datafusion::prelude::SessionContext;
use datafusion::sql::TableReference;
use datafusion_table_providers::postgres::PostgresTableFactory;
use datafusion_table_providers::sql::db_connection_pool::postgrespool::PostgresConnectionPool;
use datafusion_table_providers::util::secrets::to_secret_map;
use serde_json::{json, Map, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::sync::Arc;

use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::core::stream::writer::{StreamWriter, DEFAULT_BATCH_SIZE};

/// tap-postgres — PostgreSQL RDBMS source connector powered by
/// `datafusion-table-providers` and Apache Arrow.
#[derive(Parser)]
#[command(name = "tap-postgres", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Optional Postgres connection URL (defaults to `DATABASE_URL` or `PG*` env vars).
    #[arg(long, global = true)]
    database_url: Option<String>,

    /// SSL mode passed to `PostgresConnectionPool` (`disable`, `prefer`, `require`, `verify-full`).
    #[arg(long, global = true, default_value = "prefer")]
    sslmode: String,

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

    /// Read rows via DataFusion `PostgresTableFactory` and emit JSONL (read-only).
    Read {
        #[arg(long)]
        table: String,

        #[arg(long, default_value = "public")]
        schema: String,

        #[arg(long)]
        limit: Option<i64>,

        /// Optional column for incremental ordering (`WHERE col > 'since' ORDER BY col ASC`).
        #[arg(long)]
        replication_key: Option<String>,

        /// Optional starting bookmark value (used with `--replication-key`).
        #[arg(long)]
        since: Option<String>,

        /// Optional custom DataFusion SQL query over the registered table.
        #[arg(long)]
        query: Option<String>,

        /// Output file path (use `-` or omit for stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Extract rows via DataFusion `PostgresTableFactory` and publish batched envelopes to NATS.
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

/// Escape single quotes for DataFusion SQL literal safety.
fn escape_sql_literal(val: &str) -> String {
    val.replace('\'', "''")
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

/// Build parameter map for `datafusion_table_providers::PostgresConnectionPool`.
fn build_pg_pool_params(database_url: &str, sslmode: &str) -> Result<HashMap<String, String>> {
    let parsed = url::Url::parse(database_url).context("Invalid Postgres URL")?;
    let mut params = HashMap::new();

    if let Some(host) = parsed.host_str() {
        params.insert("host".to_string(), host.to_string());
    }
    if let Some(port) = parsed.port() {
        params.insert("port".to_string(), port.to_string());
    }
    let db_name = parsed.path().trim_start_matches('/');
    if !db_name.is_empty() {
        params.insert("db".to_string(), db_name.to_string());
    }
    if !parsed.username().is_empty() {
        params.insert("user".to_string(), parsed.username().to_string());
    }
    if let Some(pass) = parsed.password() {
        params.insert("pass".to_string(), pass.to_string());
    }

    let query_ssl = parsed
        .query_pairs()
        .find(|(k, _)| k == "sslmode")
        .map(|(_, v)| v.to_string());
    params.insert(
        "sslmode".to_string(),
        query_ssl.unwrap_or_else(|| sslmode.to_string()),
    );

    Ok(params)
}

/// Build a safe DataFusion SQL query over the registered table provider.
pub(crate) fn build_datafusion_query(
    table: &str,
    replication_key: Option<&str>,
    since: Option<&str>,
    limit: Option<i64>,
) -> Result<String> {
    let t = validate_identifier(table)?;
    let mut sql = format!("SELECT * FROM \"{}\"", t);

    if let Some(rk) = replication_key {
        let col = validate_identifier(rk)?;
        if let Some(val) = since {
            sql.push_str(&format!(
                " WHERE CAST(\"{}\" AS VARCHAR) > '{}'",
                col,
                escape_sql_literal(val)
            ));
        }
        sql.push_str(&format!(" ORDER BY \"{}\" ASC", col));
    }

    if let Some(n) = limit {
        anyhow::ensure!(n >= 0, "limit must be non-negative");
        sql.push_str(&format!(" LIMIT {}", n));
    }

    Ok(sql)
}

/// Convert Arrow [`RecordBatch`]es into JSON [`Value`] objects via Arrow's JSON writer.
fn batches_to_json_values(batches: &[RecordBatch]) -> Result<Vec<Value>> {
    if batches.is_empty() {
        return Ok(Vec::new());
    }

    let mut buf = Vec::new();
    {
        let mut writer = LineDelimitedWriter::new(&mut buf);
        for batch in batches {
            writer
                .write(batch)
                .context("Failed to encode Arrow RecordBatch to JSONL")?;
        }
        writer
            .finish()
            .context("Failed to finalize Arrow JSONL writer")?;
    }

    let text = String::from_utf8(buf).context("Encoded JSONL is not valid UTF-8")?;
    let mut records = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        records.push(serde_json::from_str(trimmed)?);
    }
    Ok(records)
}

async fn query_via_datafusion(
    database_url: &str,
    sslmode: &str,
    schema: &str,
    table: &str,
    sql: &str,
) -> Result<Vec<RecordBatch>> {
    let schema = validate_identifier(schema)?;
    let table = validate_identifier(table)?;

    let raw_params = build_pg_pool_params(database_url, sslmode)?;
    let secret_params = to_secret_map(raw_params);
    let pool = Arc::new(
        PostgresConnectionPool::new(secret_params)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to initialize PostgresConnectionPool: {}", e))?,
    );

    let factory = PostgresTableFactory::new(pool);
    let table_ref = TableReference::partial(schema, table);
    let provider = factory
        .table_provider(table_ref)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create DataFusion TableProvider: {}", e))?;

    let ctx = SessionContext::new();
    ctx.register_table(table, provider)
        .context("Failed to register Postgres TableProvider in DataFusion")?;

    tracing::debug!(sql = %sql, "Executing DataFusion SQL over PostgresTableFactory");
    let df = ctx
        .sql(sql)
        .await
        .context("DataFusion SQL planning failed")?;
    let batches = df
        .collect()
        .await
        .context("DataFusion SQL execution failed")?;
    Ok(batches)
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
                    "table_name": table_name,
                    "engine": "datafusion-table-providers"
                }
            })
        })
        .collect();

    Ok(json!({
        "streams": streams,
        "metadata": {
            "generated_at": Utc::now().to_rfc3339(),
            "tap_version": env!("CARGO_PKG_VERSION"),
            "schema": schema,
            "engine": "datafusion-table-providers"
        }
    }))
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

    match cli.command {
        Commands::Discover { schema } => {
            let pool = PgPoolOptions::new()
                .max_connections(2)
                .connect(&db_url)
                .await
                .context("Failed to connect to PostgreSQL")?;
            let catalog = discover(&pool, &schema).await?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
        }
        Commands::Read {
            table,
            schema,
            limit,
            replication_key,
            since,
            query,
            output,
        } => {
            let sql = match query {
                Some(q) => q,
                None => build_datafusion_query(
                    &table,
                    replication_key.as_deref(),
                    since.as_deref(),
                    limit,
                )?,
            };

            let batches =
                query_via_datafusion(&db_url, &cli.sslmode, &schema, &table, &sql).await?;
            let records = batches_to_json_values(&batches)?;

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
            tracing::info!(
                schema = %schema,
                table = %table,
                batches = batches.len(),
                rows = records.len(),
                "Read complete via datafusion-table-providers"
            );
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
            let sql =
                build_datafusion_query(&table, replication_key.as_deref(), since.as_deref(), None)?;
            let batches =
                query_via_datafusion(&db_url, &cli.sslmode, &schema, &table, &sql).await?;
            let records = batches_to_json_values(&batches)?;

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
            let nats_batches = writer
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
                batches = nats_batches,
                "Published Postgres rows to NATS via datafusion-table-providers"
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
    fn build_datafusion_query_handles_full_and_incremental() {
        let full = build_datafusion_query("job_applications", None, None, Some(5)).unwrap();
        assert_eq!(full, "SELECT * FROM \"job_applications\" LIMIT 5");

        let inc = build_datafusion_query(
            "job_applications",
            Some("updated_at"),
            Some("2026-01-01'x"),
            None,
        )
        .unwrap();
        assert_eq!(
            inc,
            "SELECT * FROM \"job_applications\" WHERE CAST(\"updated_at\" AS VARCHAR) > '2026-01-01''x' ORDER BY \"updated_at\" ASC"
        );
    }

    #[test]
    fn build_pg_pool_params_parses_url_and_sslmode() {
        let params =
            build_pg_pool_params("postgres://alice:secret@localhost:5432/mydb", "disable").unwrap();
        assert_eq!(params.get("host").map(String::as_str), Some("localhost"));
        assert_eq!(params.get("port").map(String::as_str), Some("5432"));
        assert_eq!(params.get("db").map(String::as_str), Some("mydb"));
        assert_eq!(params.get("user").map(String::as_str), Some("alice"));
        assert_eq!(params.get("pass").map(String::as_str), Some("secret"));
        assert_eq!(params.get("sslmode").map(String::as_str), Some("disable"));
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
