use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};
use serde_json::{json, Map, Value};
use std::io::{self, Write};
use std::path::Path;

use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::core::stream::writer::{StreamWriter, DEFAULT_BATCH_SIZE};

/// tap-csv — Extract rows from CSV files with optional scalar type inference.
#[derive(Parser)]
#[command(name = "tap-csv", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Enable verbose / debug logging
    #[arg(long, short, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect a CSV header row and emit a JSON catalog schema.
    Discover {
        #[arg(short, long)]
        input: String,

        #[arg(long)]
        stream: String,

        #[arg(long, default_value_t = ',')]
        delimiter: char,
    },

    /// Read a CSV file and emit records as JSONL to stdout or a file.
    Read {
        #[arg(short, long)]
        input: String,

        #[arg(long, default_value_t = ',')]
        delimiter: char,

        /// Keep all fields as raw strings instead of inferring bool/int/float/null.
        #[arg(long, default_value_t = false)]
        raw_strings: bool,

        /// Output file path (use `-` or omit for stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Read a CSV file and publish batched envelopes to NATS.
    Sync {
        #[arg(short, long)]
        input: String,

        #[arg(long)]
        stream: String,

        #[arg(long)]
        stream_id: i32,

        #[arg(long, default_value_t = ',')]
        delimiter: char,

        #[arg(long, default_value_t = false)]
        raw_strings: bool,

        #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
        batch_size: usize,

        #[arg(long)]
        replication_key: Option<String>,
    },
}

/// Convert a single CSV cell into a typed JSON scalar.
pub(crate) fn infer_value(raw: &str, raw_strings: bool) -> Value {
    if raw_strings {
        return Value::String(raw.to_string());
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::Null;
    }

    if trimmed.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }

    if let Ok(i) = trimmed.parse::<i64>() {
        return Value::from(i);
    }

    if let Ok(f) = trimmed.parse::<f64>() {
        if f.is_finite() {
            if let Some(num) = serde_json::Number::from_f64(f) {
                return Value::Number(num);
            }
        }
    }

    Value::String(raw.to_string())
}

fn build_reader(input: &str, delimiter: char) -> Result<csv::Reader<std::fs::File>> {
    anyhow::ensure!(
        delimiter.is_ascii(),
        "Delimiter must be a single ASCII byte"
    );
    csv::ReaderBuilder::new()
        .delimiter(delimiter as u8)
        .has_headers(true)
        .from_path(Path::new(input))
        .with_context(|| format!("Failed to open CSV file '{}'", input))
}

pub(crate) fn read_csv_records(
    input: &str,
    delimiter: char,
    raw_strings: bool,
) -> Result<Vec<Value>> {
    let mut reader = build_reader(input, delimiter)?;
    let headers: Vec<String> = reader
        .headers()
        .context("Failed to read CSV headers")?
        .iter()
        .map(str::to_string)
        .collect();

    let mut records = Vec::new();
    for (row_idx, row_res) in reader.records().enumerate() {
        let row = row_res.with_context(|| format!("Failed to parse CSV row {}", row_idx + 1))?;
        let mut obj = Map::with_capacity(headers.len());
        for (col_idx, header) in headers.iter().enumerate() {
            let cell = row.get(col_idx).unwrap_or("");
            obj.insert(header.clone(), infer_value(cell, raw_strings));
        }
        records.push(Value::Object(obj));
    }

    Ok(records)
}

pub(crate) fn discover_csv(input: &str, stream: &str, delimiter: char) -> Result<Value> {
    let mut reader = build_reader(input, delimiter)?;
    let headers: Vec<String> = reader
        .headers()
        .context("Failed to read CSV headers")?
        .iter()
        .map(str::to_string)
        .collect();

    let mut props = Map::new();
    for h in &headers {
        props.insert(
            h.clone(),
            json!({ "type": ["string", "number", "boolean", "null"] }),
        );
    }

    Ok(json!({
        "streams": [
            {
                "stream": stream,
                "schema_json": {
                    "type": "object",
                    "properties": props
                },
                "replication_method": "FULL_TABLE",
                "selected": true,
                "metadata": {
                    "source_file": input,
                    "column_count": headers.len()
                }
            }
        ],
        "metadata": {
            "generated_at": Utc::now().to_rfc3339(),
            "tap_version": env!("CARGO_PKG_VERSION"),
        }
    }))
}

fn find_max_scalar(records: &[Value], key: &str) -> Option<Value> {
    records
        .iter()
        .filter_map(|r| r.get(key))
        .filter(|v| !v.is_null())
        .max_by(|a, b| match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            _ => a.to_string().cmp(&b.to_string()),
        })
        .cloned()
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
        Commands::Discover {
            input,
            stream,
            delimiter,
        } => {
            let catalog = discover_csv(&input, &stream, delimiter)?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
        }
        Commands::Read {
            input,
            delimiter,
            raw_strings,
            output,
        } => {
            let records = read_csv_records(&input, delimiter, raw_strings)?;
            write_jsonl(&records, output.as_deref())?;
        }
        Commands::Sync {
            input,
            stream,
            stream_id,
            delimiter,
            raw_strings,
            batch_size,
            replication_key,
        } => {
            anyhow::ensure!(batch_size > 0, "batch_size must be greater than 0");
            let records = read_csv_records(&input, delimiter, raw_strings)?;

            let state = replication_key
                .as_deref()
                .and_then(|key| {
                    find_max_scalar(&records, key).map(|val| {
                        json!({
                            "bookmarks": {
                                &stream: {
                                    key: val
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
                .write_batched(stream_id, &stream, "tap-csv", &records, batch_size, state)
                .await?;
            writer.flush().await?;

            tracing::info!(
                stream = %stream,
                stream_id,
                records = records.len(),
                batches,
                "Published CSV records to NATS"
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn infer_value_parses_scalars() {
        assert_eq!(infer_value("42", false), json!(42));
        assert_eq!(infer_value("3.5", false), json!(3.5));
        assert_eq!(infer_value("true", false), json!(true));
        assert_eq!(infer_value("  ", false), Value::Null);
        assert_eq!(infer_value("hello", false), json!("hello"));
        assert_eq!(infer_value("42", true), json!("42"));
    }

    #[test]
    fn reads_csv_with_quotes_and_custom_delimiter() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "id;name;active;score").unwrap();
        writeln!(f, "1;\"Patel, A\";true;98.5").unwrap();
        writeln!(f, "2;Bob;false;").unwrap();

        let records = read_csv_records(f.path().to_str().unwrap(), ';', false).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["id"], json!(1));
        assert_eq!(records[0]["name"], json!("Patel, A"));
        assert_eq!(records[0]["active"], json!(true));
        assert_eq!(records[0]["score"], json!(98.5));
        assert!(records[1]["score"].is_null());
    }

    #[test]
    fn discover_reports_column_count_and_properties() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "id,email").unwrap();
        writeln!(f, "1,a@example.com").unwrap();

        let catalog = discover_csv(f.path().to_str().unwrap(), "contacts", ',').unwrap();
        assert_eq!(catalog["streams"][0]["stream"], "contacts");
        assert_eq!(catalog["streams"][0]["metadata"]["column_count"], 2);
    }
}
