mod client;
mod config;
mod entities;
mod tap;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::AcumaticaConfig;

/// tap-acumatica — Extract data from Acumatica ERP via its REST API.
#[derive(Parser)]
#[command(name = "tap-acumatica", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Enable verbose / debug logging
    #[arg(long, short, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Print the catalog of available streams (no connection needed).
    Discover,

    /// Sync data from Acumatica and publish batched envelopes to NATS.
    Sync {
        /// Path to the JSON config file.
        #[arg(short, long)]
        config: String,

        /// Override source connector ID in Postgres.
        #[arg(long)]
        source_connector_id: Option<i32>,

        /// Override target connector ID in Postgres.
        #[arg(long)]
        target_connector_id: Option<i32>,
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
        Commands::Discover => {
            tap::discover().await?;
        }
        Commands::Sync {
            config,
            source_connector_id,
            target_connector_id,
        } => {
            let cfg = AcumaticaConfig::from_file(&config)?;
            tap::sync(cfg, source_connector_id, target_connector_id).await?;
        }
    }

    Ok(())
}
