use anyhow::{Context, Result};
use chrono::{DateTime, Duration, TimeZone, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::io::{self, Write};

use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::core::stream::writer::{StreamWriter, DEFAULT_BATCH_SIZE};

/// tap-faker — Generate deterministic synthetic records for DStream demos and testing.
#[derive(Parser)]
#[command(name = "tap-faker", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Enable verbose / debug logging
    #[arg(long, short, global = true)]
    verbose: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FakeStream {
    Users,
    Orders,
    Events,
}

impl FakeStream {
    fn as_str(self) -> &'static str {
        match self {
            FakeStream::Users => "users",
            FakeStream::Orders => "orders",
            FakeStream::Events => "events",
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Print a JSON catalog describing available synthetic streams.
    Discover,

    /// Generate synthetic records as JSONL to stdout or a file.
    Generate {
        #[arg(long, value_enum, default_value_t = FakeStream::Users)]
        stream: FakeStream,

        #[arg(short, long, default_value_t = 100)]
        rows: usize,

        #[arg(long, default_value_t = 42)]
        seed: u64,

        /// Output file path (use `-` or omit for stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Generate synthetic records and publish batched envelopes to NATS.
    Sync {
        #[arg(long, value_enum, default_value_t = FakeStream::Users)]
        stream: FakeStream,

        #[arg(long)]
        stream_id: i32,

        #[arg(short, long, default_value_t = 1000)]
        rows: usize,

        #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
        batch_size: usize,

        #[arg(long, default_value_t = 42)]
        seed: u64,
    },
}

/// Lightweight deterministic SplitMix64 PRNG so no extra RNG dependency is needed.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        let idx = (self.next_u64() as usize) % items.len();
        items[idx]
    }
}

const FIRST_NAMES: &[&str] = &[
    "aarav", "ananya", "liam", "maya", "noah", "priya", "sofia", "lucas", "hana", "dev",
];
const LAST_NAMES: &[&str] = &[
    "patel", "sharma", "garcia", "kim", "miller", "chen", "nair", "brown", "singh", "sato",
];
const REGIONS: &[&str] = &["ap-south-1", "us-east-1", "eu-west-1", "ap-southeast-1"];
const ORDER_STATUSES: &[&str] = &["pending", "paid", "shipped", "delivered", "cancelled"];
const EVENT_TYPES: &[&str] = &["page_view", "signup", "add_to_cart", "checkout", "logout"];

fn base_timestamp() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .single()
        .expect("valid base timestamp")
}

pub(crate) fn generate_records(stream: FakeStream, rows: usize, seed: u64) -> Vec<Value> {
    let mut rng = Rng(seed);
    let base = base_timestamp();
    let mut out = Vec::with_capacity(rows);

    for i in 1..=rows {
        let ts = (base + Duration::seconds((i as i64) * 37)).to_rfc3339();
        let record = match stream {
            FakeStream::Users => {
                let first = rng.pick(FIRST_NAMES);
                let last = rng.pick(LAST_NAMES);
                let region = rng.pick(REGIONS);
                json!({
                    "id": i,
                    "name": format!("{} {}", first, last),
                    "email": format!("{}.{}.{}@example.com", first, last, i),
                    "region": region,
                    "is_active": !rng.next_u64().is_multiple_of(10),
                    "updated_at": ts,
                })
            }
            FakeStream::Orders => {
                let user_id = (rng.next_u64() % 500) + 1;
                let amount_cents = (rng.next_u64() % 25_000) + 500;
                let status = rng.pick(ORDER_STATUSES);
                json!({
                    "order_id": i,
                    "user_id": user_id,
                    "amount": (amount_cents as f64) / 100.0,
                    "currency": "USD",
                    "status": status,
                    "updated_at": ts,
                })
            }
            FakeStream::Events => {
                let user_id = (rng.next_u64() % 500) + 1;
                let event_type = rng.pick(EVENT_TYPES);
                let region = rng.pick(REGIONS);
                json!({
                    "event_id": i,
                    "user_id": user_id,
                    "event_type": event_type,
                    "region": region,
                    "occurred_at": ts,
                })
            }
        };
        out.push(record);
    }

    out
}

fn discover_json() -> Value {
    json!({
        "streams": [
            {
                "stream": "users",
                "key_properties": ["id"],
                "replication_method": "INCREMENTAL",
                "replication_key": "updated_at",
                "selected": true
            },
            {
                "stream": "orders",
                "key_properties": ["order_id"],
                "replication_method": "INCREMENTAL",
                "replication_key": "updated_at",
                "selected": true
            },
            {
                "stream": "events",
                "key_properties": ["event_id"],
                "replication_method": "INCREMENTAL",
                "replication_key": "occurred_at",
                "selected": true
            }
        ],
        "metadata": {
            "generated_at": Utc::now().to_rfc3339(),
            "tap_version": env!("CARGO_PKG_VERSION"),
        }
    })
}

fn write_jsonl(records: &[Value], output: Option<&str>) -> Result<()> {
    let mut writer: Box<dyn Write> = match output {
        Some(path) if path != "-" => Box::new(
            std::fs::File::create(path)
                .with_context(|| format!("Failed to create output file '{}'", path))?,
        ),
        _ => Box::new(io::stdout().lock()),
    };

    for record in records {
        serde_json::to_writer(&mut writer, record)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    Ok(())
}

async fn run_sync(
    stream: FakeStream,
    stream_id: i32,
    rows: usize,
    batch_size: usize,
    seed: u64,
) -> Result<()> {
    anyhow::ensure!(batch_size > 0, "batch_size must be greater than 0");

    let nats_cfg = NatsConfig::from_env();
    let nats_client = NatsClient::connect(&nats_cfg)
        .await
        .context("Failed to connect to NATS")?;
    let writer = StreamWriter::new(nats_client);

    let records = generate_records(stream, rows, seed);
    let replication_key = match stream {
        FakeStream::Events => "occurred_at",
        _ => "updated_at",
    };

    let state = records
        .last()
        .and_then(|r| r.get(replication_key))
        .cloned()
        .map(|val| {
            json!({
                "bookmarks": {
                    stream.as_str(): {
                        replication_key: val
                    }
                }
            })
        })
        .unwrap_or_else(|| json!({}));

    let batches = writer
        .write_batched(
            stream_id,
            stream.as_str(),
            "tap-faker",
            &records,
            batch_size,
            state,
        )
        .await
        .context("Failed to publish synthetic batches to NATS")?;

    writer.flush().await?;
    tracing::info!(
        stream = stream.as_str(),
        stream_id,
        rows = records.len(),
        batches,
        "Published synthetic dataset to NATS"
    );
    Ok(())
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

    match cli.command {
        Commands::Discover => {
            println!("{}", serde_json::to_string_pretty(&discover_json())?);
        }
        Commands::Generate {
            stream,
            rows,
            seed,
            output,
        } => {
            let records = generate_records(stream, rows, seed);
            write_jsonl(&records, output.as_deref())?;
        }
        Commands::Sync {
            stream,
            stream_id,
            rows,
            batch_size,
            seed,
        } => {
            run_sync(stream, stream_id, rows, batch_size, seed).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_deterministic_records_for_same_seed() {
        let a = generate_records(FakeStream::Users, 5, 123);
        let b = generate_records(FakeStream::Users, 5, 123);
        let c = generate_records(FakeStream::Users, 5, 999);

        assert_eq!(a.len(), 5);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a[0].get("email").is_some());
        assert!(a[0].get("updated_at").is_some());
    }

    #[test]
    fn supports_orders_and_events_streams() {
        let orders = generate_records(FakeStream::Orders, 3, 7);
        assert_eq!(orders.len(), 3);
        assert!(orders[0].get("amount").is_some());

        let events = generate_records(FakeStream::Events, 3, 7);
        assert_eq!(events.len(), 3);
        assert!(events[0].get("event_type").is_some());
    }

    #[test]
    fn discover_outputs_three_streams() {
        let catalog = discover_json();
        assert_eq!(catalog["streams"].as_array().unwrap().len(), 3);
    }
}
