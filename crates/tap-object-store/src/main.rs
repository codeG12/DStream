mod config;
mod delta;
mod store;

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};
use serde_json::json;
use std::io::{self, Write};

use config::{InputFormat, ObjectStoreSourceConfig};
use delta::{discover_delta, read_delta_records};
use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::core::stream::writer::{StreamWriter, DEFAULT_BATCH_SIZE};
use store::{build_store, list_objects, read_object_records};

/// tap-object-store — Read Delta Lake tables (with time travel) or JSONL/JSON/CSV from Local FS or S3/MinIO/R2.
#[derive(Parser)]
#[command(name = "tap-object-store", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Enable verbose / debug logging
    #[arg(long, short, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect a Delta Lake table or list matching objects as JSON.
    Discover {
        #[arg(short, long)]
        config: String,

        /// Override the prefix / relative table path from the config file.
        #[arg(long)]
        prefix: Option<String>,

        /// Optional Delta table version for time-travel discovery.
        #[arg(long)]
        version: Option<i64>,
    },

    /// Read a Delta table or matching objects and emit records as JSONL.
    Read {
        #[arg(short, long)]
        config: String,

        #[arg(long)]
        prefix: Option<String>,

        /// Optional Delta table version for time-travel reads.
        #[arg(long)]
        version: Option<i64>,

        /// Output file path (use `-` or omit for stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Read a Delta table or objects and publish batched envelopes to NATS.
    Sync {
        #[arg(short, long)]
        config: String,

        #[arg(long)]
        stream_id: i32,

        #[arg(long)]
        table: String,

        #[arg(long)]
        prefix: Option<String>,

        #[arg(long)]
        version: Option<i64>,

        #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
        batch_size: usize,
    },
}

fn use_delta(cfg: &ObjectStoreSourceConfig, prefix_override: Option<&str>) -> bool {
    matches!(cfg.format, InputFormat::Delta)
        || (matches!(cfg.format, InputFormat::Auto) && cfg.is_local_delta_table(prefix_override))
}

fn open_output(output: Option<&str>) -> Result<Box<dyn Write>> {
    match output {
        Some(path) if path != "-" => Ok(Box::new(
            std::fs::File::create(path)
                .with_context(|| format!("Failed to create output file '{}'", path))?,
        )),
        _ => Ok(Box::new(io::stdout().lock())),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    deltalake::aws::register_handlers(None);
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

    match cli.command {
        Commands::Discover {
            config,
            prefix,
            version,
        } => {
            let cfg = ObjectStoreSourceConfig::from_file(&config)?;
            if use_delta(&cfg, prefix.as_deref()) {
                let disc = discover_delta(&cfg, prefix.as_deref(), version).await?;
                println!("{}", serde_json::to_string_pretty(&disc)?);
            } else {
                let store = build_store(&cfg.backend)?;
                let pref = prefix.as_deref().or(cfg.prefix.as_deref());
                let objects = list_objects(store.as_ref(), pref, cfg.format).await?;
                let out = json!({
                    "objects": objects,
                    "count": objects.len(),
                    "generated_at": Utc::now().to_rfc3339(),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
        }
        Commands::Read {
            config,
            prefix,
            version,
            output,
        } => {
            let cfg = ObjectStoreSourceConfig::from_file(&config)?;
            let mut out = open_output(output.as_deref())?;

            if use_delta(&cfg, prefix.as_deref()) {
                let (tbl_ver, records) =
                    read_delta_records(&cfg, prefix.as_deref(), version).await?;
                for record in &records {
                    serde_json::to_writer(&mut out, record)?;
                    out.write_all(b"\n")?;
                }
                out.flush()?;
                tracing::info!(
                    version = tbl_ver,
                    records = records.len(),
                    "Delta read complete"
                );
            } else {
                let store = build_store(&cfg.backend)?;
                let pref = prefix.as_deref().or(cfg.prefix.as_deref());
                let objects = list_objects(store.as_ref(), pref, cfg.format).await?;

                let mut total = 0usize;
                for entry in &objects {
                    let records =
                        read_object_records(store.as_ref(), &entry.key, cfg.format).await?;
                    for record in &records {
                        serde_json::to_writer(&mut out, record)?;
                        out.write_all(b"\n")?;
                        total += 1;
                    }
                }
                out.flush()?;
                tracing::info!(objects = objects.len(), records = total, "Read complete");
            }
        }
        Commands::Sync {
            config,
            stream_id,
            table,
            prefix,
            version,
            batch_size,
        } => {
            anyhow::ensure!(batch_size > 0, "batch_size must be greater than 0");
            let cfg = ObjectStoreSourceConfig::from_file(&config)?;

            let nats_cfg = NatsConfig::from_env();
            let nats_client = NatsClient::connect(&nats_cfg)
                .await
                .context("Failed to connect to NATS")?;
            let writer = StreamWriter::new(nats_client);

            if use_delta(&cfg, prefix.as_deref()) {
                let (tbl_ver, records) =
                    read_delta_records(&cfg, prefix.as_deref(), version).await?;
                let state = json!({
                    "bookmarks": {
                        &table: {
                            "delta_version": tbl_ver
                        }
                    }
                });
                let batches = writer
                    .write_batched(
                        stream_id,
                        &table,
                        "tap-object-store",
                        &records,
                        batch_size,
                        state,
                    )
                    .await?;
                writer.flush().await?;
                tracing::info!(
                    version = tbl_ver,
                    records = records.len(),
                    batches,
                    "Published Delta Lake table to NATS"
                );
            } else {
                let store = build_store(&cfg.backend)?;
                let pref = prefix.as_deref().or(cfg.prefix.as_deref());
                let objects = list_objects(store.as_ref(), pref, cfg.format).await?;

                let mut total_records = 0usize;
                let mut total_batches = 0usize;
                let last_idx = objects.len().saturating_sub(1);

                for (idx, entry) in objects.iter().enumerate() {
                    let records =
                        read_object_records(store.as_ref(), &entry.key, cfg.format).await?;
                    let state = if idx == last_idx {
                        json!({
                            "bookmarks": {
                                &table: {
                                    "last_object_key": entry.key
                                }
                            }
                        })
                    } else {
                        json!({})
                    };

                    let batches = writer
                        .write_batched(
                            stream_id,
                            &table,
                            "tap-object-store",
                            &records,
                            batch_size,
                            state,
                        )
                        .await?;
                    total_records += records.len();
                    total_batches += batches;
                }
                writer.flush().await?;
                tracing::info!(
                    objects = objects.len(),
                    records = total_records,
                    batches = total_batches,
                    "Published object-store records to NATS"
                );
            }
        }
    }

    Ok(())
}
