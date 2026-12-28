use anyhow::{Context, Result};
use futures::StreamExt;
use serde_json::Value;
use std::io::Read;
use std::path::Path;

use dstreams::core::db;
use dstreams::core::stream::listener::StreamListener;
use dstreams::core::stream::message::StreamEnvelope;
use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::dal::models::UpsertState;
use dstreams::dal::state as state_dal;

use crate::config::{ObjectStoreTargetConfig, OutputFormat};
use crate::delta::write_delta_batch;
use crate::store::ObjectStoreWriter;

struct UploadStats {
    location: String,
    records: usize,
    bytes: usize,
}

async fn persist_envelope(
    config: &ObjectStoreTargetConfig,
    file_writer: Option<&ObjectStoreWriter>,
    stream_id: i32,
    table_name: &str,
    envelope: &StreamEnvelope,
) -> Result<UploadStats> {
    match config.format {
        OutputFormat::Delta => {
            let outcome = write_delta_batch(config, table_name, &envelope.data).await?;
            Ok(UploadStats {
                location: format!(
                    "{} (v{}, {} files)",
                    outcome.uri, outcome.version, outcome.files
                ),
                records: outcome.records,
                bytes: 0,
            })
        }
        OutputFormat::Jsonl | OutputFormat::Json => {
            let writer = file_writer.context("ObjectStoreWriter not initialized")?;
            let outcome = writer.write_envelope(stream_id, envelope).await?;
            Ok(UploadStats {
                location: outcome.key,
                records: outcome.records,
                bytes: outcome.bytes,
            })
        }
    }
}

/// Listen on NATS (`ETL.data.<stream_id>.<table_name>`) and commit each
/// received [`StreamEnvelope`] to Delta Lake or JSONL/JSON object storage.
pub async fn listen(
    config: ObjectStoreTargetConfig,
    stream_id: i32,
    table_name: &str,
    max_messages: Option<usize>,
    update_state: bool,
) -> Result<()> {
    config.validate()?;
    let file_writer = match config.format {
        OutputFormat::Delta => None,
        OutputFormat::Jsonl | OutputFormat::Json => {
            Some(ObjectStoreWriter::from_config(config.clone())?)
        }
    };

    let pool = if update_state {
        Some(
            db::client()
                .await
                .context("Failed to connect to Postgres")?,
        )
    } else {
        None
    };

    let nats_cfg = NatsConfig::from_env();
    let nats_client = NatsClient::connect(&nats_cfg)
        .await
        .context("Failed to connect to NATS")?;
    let listener = StreamListener::new(nats_client);
    let mut stream = listener.listen(stream_id, table_name).await?;

    let mut received: usize = 0;
    let mut total_records: u64 = 0;
    let mut total_bytes: u64 = 0;

    tracing::info!(
        stream_id,
        table = %table_name,
        format = ?config.format,
        update_state,
        "Waiting for stream envelopes"
    );

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Received Ctrl+C — shutting down target listener");
                break;
            }
            maybe_msg = stream.next() => {
                let Some(envelope_res) = maybe_msg else {
                    tracing::info!("NATS subscription stream closed");
                    break;
                };

                let envelope = envelope_res.context("Failed to decode stream envelope")?;
                let stats = persist_envelope(
                    &config,
                    file_writer.as_ref(),
                    stream_id,
                    table_name,
                    &envelope,
                )
                .await
                .context("Failed to persist envelope to object store")?;

                received += 1;
                total_records += stats.records as u64;
                total_bytes += stats.bytes as u64;
                tracing::debug!(location = %stats.location, records = stats.records, "Batch persisted");

                // Persist state strictly AFTER a successful commit/upload.
                if let Some(ref db_pool) = pool {
                    persist_bookmark_if_present(
                        db_pool,
                        stream_id,
                        table_name,
                        &envelope.state,
                        total_records as i64,
                    )
                    .await?;
                }

                if let Some(limit) = max_messages {
                    if received >= limit {
                        tracing::info!(received, "Reached --max-messages limit");
                        break;
                    }
                }
            }
        }
    }

    tracing::info!(
        messages = received,
        records = total_records,
        bytes = total_bytes,
        "Target listener finished"
    );
    Ok(())
}

/// Read JSONL or a JSON array from a file (or `-` for stdin) and write directly
/// to Delta Lake or JSONL/JSON object storage.
pub async fn write_from_input(
    config: ObjectStoreTargetConfig,
    stream_id: i32,
    table_name: &str,
    input: &str,
) -> Result<()> {
    config.validate()?;
    let raw = if input == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("Failed to read from stdin")?;
        buf
    } else {
        std::fs::read_to_string(Path::new(input))
            .with_context(|| format!("Failed to read input file '{}'", input))?
    };

    let records = parse_input_records(&raw)?;
    let envelope = StreamEnvelope::new(
        "cli-input".to_string(),
        table_name.to_string(),
        records,
        Value::Object(serde_json::Map::new()),
    );

    let file_writer = match config.format {
        OutputFormat::Delta => None,
        OutputFormat::Jsonl | OutputFormat::Json => {
            Some(ObjectStoreWriter::from_config(config.clone())?)
        }
    };

    let stats = persist_envelope(
        &config,
        file_writer.as_ref(),
        stream_id,
        table_name,
        &envelope,
    )
    .await?;
    println!("{}", stats.location);
    Ok(())
}

/// Parse either a JSON array (`[{...}, ...]`) or JSONL (one JSON value per non-empty line).
pub(crate) fn parse_input_records(raw: &str) -> Result<Vec<Value>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if trimmed.starts_with('[') {
        let arr: Vec<Value> =
            serde_json::from_str(trimmed).context("Failed to parse input as JSON array")?;
        return Ok(arr);
    }

    let mut records = Vec::new();
    for (idx, line) in trimmed.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(line)
            .with_context(|| format!("Failed to parse JSONL line {}", idx + 1))?;
        records.push(val);
    }
    Ok(records)
}

async fn persist_bookmark_if_present(
    pool: &sqlx::PgPool,
    stream_id: i32,
    table_name: &str,
    state: &Value,
    records_synced: i64,
) -> Result<()> {
    let bookmark = state
        .get("bookmarks")
        .and_then(|b| b.get(table_name))
        .and_then(|m| m.as_object())
        .and_then(|m| m.iter().next());

    let Some((bookmark_column, bookmark_value)) = bookmark.map(|(col, val)| {
        (
            col.clone(),
            val.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| val.to_string()),
        )
    }) else {
        return Ok(());
    };

    state_dal::upsert(
        pool,
        UpsertState {
            stream_id,
            table_name: table_name.to_string(),
            bookmark_column: Some(bookmark_column),
            bookmark_value: Some(bookmark_value),
            bookmark_type: Some("string".to_string()),
            records_synced: Some(records_synced),
        },
    )
    .await
    .context("Failed to upsert state bookmark")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_input_accepts_json_array_and_jsonl() {
        let arr = parse_input_records(r#"[{"id":1},{"id":2}]"#).unwrap();
        assert_eq!(arr.len(), 2);

        let jsonl = parse_input_records("{\"id\":1}\n\n{\"id\":2}\n").unwrap();
        assert_eq!(jsonl.len(), 2);

        let empty = parse_input_records("   \n  ").unwrap();
        assert!(empty.is_empty());
    }
}
