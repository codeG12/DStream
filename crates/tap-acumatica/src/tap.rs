use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{json, Value};

use dstreams::core::db;
use dstreams::core::stream::nats::{NatsClient, NatsConfig};
use dstreams::core::stream::writer::StreamWriter;
use dstreams::dal::models::{CatalogRow, CreateStream, CreateStreamConfiguration};

use crate::client::AcumaticaClient;
use crate::config::AcumaticaConfig;
use crate::entities::supported_streams;

/// Print a JSON catalog of available streams to stdout.
///
/// This does **not** require a live Acumatica connection — it returns
/// the statically-known stream definitions.
pub async fn discover() -> Result<()> {
    let streams = supported_streams();

    let entries: Vec<Value> = streams
        .iter()
        .map(|s| {
            json!({
                "stream": s.stream_name,
                "tap_stream_id": s.entity_name,
                "replication_method": if s.replication_key.is_some() {
                    "INCREMENTAL"
                } else {
                    "FULL_TABLE"
                },
                "key_properties": s.key_properties,
                "replication_key": s.replication_key,
                "selected": true,
                "metadata": {
                    "table_name": s.entity_name,
                }
            })
        })
        .collect();

    let catalog = json!({
        "streams": entries,
        "metadata": {
            "generated_at": Utc::now().to_rfc3339(),
            "tap_version": env!("CARGO_PKG_VERSION"),
        }
    });

    let output = serde_json::to_string_pretty(&catalog)?;
    println!("{}", output);
    Ok(())
}

/// Authenticate, fetch records for each configured stream, persist
/// `stream_configuration`, and publish chunked envelopes to NATS.
pub async fn sync(
    config: AcumaticaConfig,
    source_connector_id_override: Option<i32>,
    target_connector_id_override: Option<i32>,
) -> Result<()> {
    let source_connector_id = source_connector_id_override
        .or(config.source_connector_id)
        .context("source_connector_id must be set in config or via --source-connector-id")?;
    let target_connector_id = target_connector_id_override
        .or(config.target_connector_id)
        .context("target_connector_id must be set in config or via --target-connector-id")?;

    let pool = db::client()
        .await
        .context("Failed to connect to Postgres")?;
    let nats_cfg = NatsConfig::from_env();
    let nats_client = NatsClient::connect(&nats_cfg)
        .await
        .context("Failed to connect to NATS")?;
    let writer = StreamWriter::new(nats_client);

    let mut acumatica_client = AcumaticaClient::new(config.clone())?;
    acumatica_client.login().await?;

    let result = run_tables(
        &pool,
        &writer,
        &acumatica_client,
        &config,
        source_connector_id,
        target_connector_id,
    )
    .await;

    let _ = writer.flush().await;
    acumatica_client.logout().await;
    result
}

async fn run_tables(
    pool: &sqlx::PgPool,
    writer: &StreamWriter,
    acumatica_client: &AcumaticaClient,
    config: &AcumaticaConfig,
    source_connector_id: i32,
    target_connector_id: i32,
) -> Result<()> {
    let stream_name = format!("acumatica_sync_{}", Utc::now().timestamp());
    let stream = dstreams::dal::stream::create(
        pool,
        CreateStream {
            stream_name,
            source_connector_id,
            target_connector_id,
        },
    )
    .await
    .context("Failed to create stream entry")?;

    tracing::info!(
        stream_id = stream.stream_id,
        stream_name = %stream.stream_name,
        "Created stream record"
    );

    for (table_name, table_cfg) in &config.tables {
        tracing::info!(table_name = %table_name, "Processing configured table");

        let catalog_item =
            sqlx::query_as::<_, CatalogRow>("SELECT * FROM catalog WHERE table_name = $1")
                .bind(table_name)
                .fetch_optional(pool)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("Table '{}' not found in Postgres catalog", table_name)
                })?;

        dstreams::dal::stream_configuration::create(
            pool,
            CreateStreamConfiguration {
                stream_id: stream.stream_id,
                catalog_item_id: catalog_item.catalog_id,
                is_selected: true,
                replication_method: if table_cfg.replication_method.is_empty() {
                    "FULL_TABLE".to_string()
                } else {
                    table_cfg.replication_method.clone()
                },
                replication_key: if table_cfg.valid_replication_keys.is_empty() {
                    None
                } else {
                    Some(table_cfg.valid_replication_keys.clone())
                },
            },
        )
        .await
        .context("Failed to create stream_configuration entry")?;

        let records = acumatica_client.get_all_entity_records(table_name).await?;

        let mut state = json!({});
        if !table_cfg.valid_replication_keys.is_empty() {
            if let Some(last) = find_max_field(&records, &table_cfg.valid_replication_keys) {
                state = json!({
                    "bookmarks": {
                        table_name: {
                            &table_cfg.valid_replication_keys: last
                        }
                    }
                });
            }
        }

        let batches = writer
            .write_batched(
                stream.stream_id,
                table_name,
                "acumatica",
                &records,
                config.batch_size,
                state,
            )
            .await
            .context("Failed to publish batched envelopes to NATS")?;

        tracing::info!(
            table_name = %table_name,
            records = records.len(),
            batches,
            "Sync complete for table"
        );
    }

    Ok(())
}

/// Find the maximum string value for a given Acumatica-style field
/// across a set of records.
pub(crate) fn find_max_field(records: &[Value], field: &str) -> Option<String> {
    records
        .iter()
        .filter_map(|r| {
            r.get(field)
                .and_then(|f| f.get("value"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_max_field_extracts_latest_acumatica_value() {
        let records = vec![
            json!({"LastModifiedDateTime": {"value": "2026-01-01T00:00:00Z"}}),
            json!({"LastModifiedDateTime": {"value": "2026-03-16T12:30:00Z"}}),
            json!({"OtherField": {"value": "9999"}}),
            json!({"LastModifiedDateTime": {"value": "2026-02-15T08:00:00Z"}}),
        ];

        assert_eq!(
            find_max_field(&records, "LastModifiedDateTime"),
            Some("2026-03-16T12:30:00Z".to_string())
        );
        assert_eq!(find_max_field(&records, "MissingField"), None);
    }
}
