mod config;
mod store;
mod target;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::ObjectStoreTargetConfig;

/// target-object-store — Write DStream batches to local filesystem, AWS S3, or MinIO/R2.
#[derive(Parser)]
#[command(name = "target-object-store", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Enable verbose / debug logging
    #[arg(long, short, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Subscribe to a NATS stream subject and write incoming envelopes to object storage.
    Listen {
        /// Path to the JSON object-store target configuration file.
        #[arg(short, long)]
        config: String,

        /// Stream ID used in the NATS subject `ETL.data.<stream_id>.<table>`.
        #[arg(long)]
        stream_id: i32,

        /// Table / stream name used in the NATS subject and object key path.
        #[arg(long)]
        table: String,

        /// Optional cap on the number of envelopes to process before exiting.
        #[arg(long)]
        max_messages: Option<usize>,

        /// Update Postgres `state` bookmarks after each successful upload.
        #[arg(long, default_value_t = false)]
        update_state: bool,
    },

    /// Upload a local JSON/JSONL file (or stdin with `-`) directly to object storage.
    Write {
        /// Path to the JSON object-store target configuration file.
        #[arg(short, long)]
        config: String,

        /// Table / stream name used in the object key path.
        #[arg(long)]
        table: String,

        /// Input file path (JSON array or JSONL), or `-` for stdin.
        #[arg(short, long)]
        input: String,

        /// Stream ID tag embedded in the output object path.
        #[arg(long, default_value_t = 0)]
        stream_id: i32,
    },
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
        .with_writer(std::io::stderr)
        .init();

    match cli.command {
        Commands::Listen {
            config,
            stream_id,
            table,
            max_messages,
            update_state,
        } => {
            let cfg = ObjectStoreTargetConfig::from_file(&config)?;
            target::listen(cfg, stream_id, &table, max_messages, update_state).await?;
        }
        Commands::Write {
            config,
            table,
            input,
            stream_id,
        } => {
            let cfg = ObjectStoreTargetConfig::from_file(&config)?;
            target::write_from_input(cfg, stream_id, &table, &input).await?;
        }
    }

    Ok(())
}
