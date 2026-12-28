mod config;
mod delta;
mod store;
mod target;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::ObjectStoreTargetConfig;

/// target-object-store — Write DStream batches to Delta Lake (default) or JSONL/JSON on Local FS / S3 / MinIO / R2.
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
    /// Subscribe to a NATS stream subject and commit incoming envelopes to Delta Lake or object storage.
    Listen {
        #[arg(short, long)]
        config: String,

        #[arg(long)]
        stream_id: i32,

        #[arg(long)]
        table: String,

        #[arg(long)]
        max_messages: Option<usize>,

        #[arg(long, default_value_t = false)]
        update_state: bool,
    },

    /// Upload a local JSON/JSONL file (or stdin with `-`) directly to Delta Lake or object storage.
    Write {
        #[arg(short, long)]
        config: String,

        #[arg(long)]
        table: String,

        #[arg(short, long)]
        input: String,

        #[arg(long, default_value_t = 0)]
        stream_id: i32,
    },

    /// Inspect metadata, schema, version, and Parquet file count of a Delta Lake table.
    Info {
        #[arg(short, long)]
        config: String,

        #[arg(long)]
        table: String,

        /// Optional Delta table version for time-travel inspection.
        #[arg(long)]
        version: Option<i64>,
    },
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
        Commands::Info {
            config,
            table,
            version,
        } => {
            let cfg = ObjectStoreTargetConfig::from_file(&config)?;
            let info = delta::inspect_delta_table(&cfg, &table, version).await?;
            println!("{}", serde_json::to_string_pretty(&info)?);
        }
    }

    Ok(())
}
