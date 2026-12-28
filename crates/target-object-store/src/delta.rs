use anyhow::{Context, Result};
use arrow::json::reader::infer_json_schema;
use arrow::json::ReaderBuilder;
use arrow::record_batch::RecordBatch;
use deltalake::kernel::{Action, Protocol, Remove, StructType};
use deltalake::operations::transaction::{CommitBuilder, CommitProperties};
use deltalake::protocol::{DeltaOperation, SaveMode};
use deltalake::writer::{DeltaWriter, RecordBatchWriter, WriteMode};
use deltalake::{DeltaOps, DeltaTable, DeltaTableBuilder};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

use crate::config::{DeltaSaveMode, DeltaSchemaMode, ObjectStoreTargetConfig};

#[derive(Debug, Clone)]
pub struct DeltaWriteOutcome {
    pub uri: String,
    pub version: i64,
    pub records: usize,
    pub files: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeltaTableInfo {
    pub uri: String,
    pub version: i64,
    pub file_count: usize,
    pub partition_columns: Vec<String>,
    pub fields: Vec<DeltaFieldInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeltaFieldInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
}

/// Convert JSON objects into Arrow [`RecordBatch`]es using Arrow's JSON schema inference.
pub fn records_to_record_batches(records: &[Value]) -> Result<Vec<RecordBatch>> {
    if records.is_empty() {
        return Ok(Vec::new());
    }

    let mut jsonl = Vec::new();
    for record in records {
        serde_json::to_writer(&mut jsonl, record)
            .context("Failed to serialize record for Arrow ingestion")?;
        jsonl.push(b'\n');
    }

    let (schema, _) = infer_json_schema(Cursor::new(&jsonl), None)
        .context("Failed to infer Arrow schema from JSON records")?;
    let schema_ref = Arc::new(schema);

    let reader = ReaderBuilder::new(schema_ref)
        .build(Cursor::new(&jsonl))
        .context("Failed to build Arrow JSON Reader")?;

    let mut batches = Vec::new();
    for batch_res in reader {
        batches.push(batch_res.context("Failed to decode Arrow RecordBatch")?);
    }
    Ok(batches)
}

async fn open_or_create_table(
    uri: &str,
    storage_options: &HashMap<String, String>,
    arrow_schema: &arrow::datatypes::SchemaRef,
    partition_columns: &[String],
) -> Result<DeltaTable> {
    let is_local_existing =
        !uri.contains("://") && std::path::Path::new(uri).join("_delta_log").is_dir();

    if is_local_existing || uri.contains("://") {
        let builder =
            DeltaTableBuilder::from_uri(uri).with_storage_options(storage_options.clone());
        match builder.load().await {
            Ok(table) => return Ok(table),
            Err(deltalake::DeltaTableError::NotATable(_)) if uri.contains("://") => {}
            Err(e) => {
                anyhow::bail!("Failed to load existing Delta table at '{}': {}", uri, e);
            }
        }
    }

    let delta_schema: StructType = arrow_schema
        .as_ref()
        .try_into()
        .context("Failed to convert Arrow schema to Delta StructType")?;

    let mut create = DeltaOps::try_from_uri_with_storage_options(uri, storage_options.clone())
        .await
        .with_context(|| format!("Failed to initialize DeltaOps at '{}'", uri))?
        .create()
        .with_columns(delta_schema.fields().cloned())
        .with_location(uri)
        .with_storage_options(storage_options.clone())
        .with_actions([Action::Protocol(Protocol::new(1, 1))])
        .with_save_mode(SaveMode::Ignore);

    if !partition_columns.is_empty() {
        create = create.with_partition_columns(partition_columns.to_vec());
    }

    let table = create
        .await
        .with_context(|| format!("Failed to create Delta table at '{}'", uri))?;
    Ok(table)
}

/// Write JSON records into an ACID Delta Lake table (Parquet + `_delta_log`).
pub async fn write_delta_batch(
    config: &ObjectStoreTargetConfig,
    table_name: &str,
    records: &[Value],
) -> Result<DeltaWriteOutcome> {
    let uri = config.delta_table_uri(table_name)?;
    let storage_options = config.delta_storage_options();

    if records.is_empty() {
        tracing::warn!(uri = %uri, "Skipping empty Delta write batch");
        return Ok(DeltaWriteOutcome {
            uri,
            version: -1,
            records: 0,
            files: 0,
        });
    }

    let batches = records_to_record_batches(records)?;
    let schema_ref = batches[0].schema();
    let mut table = open_or_create_table(
        &uri,
        &storage_options,
        &schema_ref,
        &config.partition_columns,
    )
    .await?;

    let write_mode = match config.schema_mode {
        DeltaSchemaMode::Merge => WriteMode::MergeSchema,
        DeltaSchemaMode::Overwrite => WriteMode::Default,
    };

    let mut writer = RecordBatchWriter::for_table(&table)
        .with_context(|| format!("Failed to initialize RecordBatchWriter for '{}'", uri))?;

    for batch in batches {
        writer
            .write_with_mode(batch, write_mode)
            .await
            .context("Failed to buffer Arrow RecordBatch for Delta write")?;
    }

    let version = match config.save_mode {
        DeltaSaveMode::Append => {
            writer
                .flush_and_commit(&mut table)
                .await
                .with_context(|| format!("Failed to commit Delta append at '{}'", uri))?;
            table.version()
        }
        DeltaSaveMode::Overwrite => {
            let new_adds = writer
                .flush()
                .await
                .context("Failed to flush Parquet files for Delta overwrite")?;
            let snapshot = table.snapshot()?;
            let now_ms = chrono::Utc::now().timestamp_millis();
            let mut actions: Vec<Action> = snapshot
                .file_actions()?
                .into_iter()
                .map(|add| {
                    Action::Remove(Remove {
                        path: add.path,
                        deletion_timestamp: Some(now_ms),
                        data_change: true,
                        ..Default::default()
                    })
                })
                .collect();
            actions.extend(new_adds.into_iter().map(Action::Add));

            let partition_by = if !config.partition_columns.is_empty() {
                Some(config.partition_columns.clone())
            } else {
                None
            };
            let op = DeltaOperation::Write {
                mode: SaveMode::Overwrite,
                partition_by,
                predicate: None,
            };
            CommitBuilder::from(CommitProperties::default())
                .with_actions(actions)
                .build(Some(snapshot), table.log_store(), op)
                .await
                .with_context(|| format!("Failed to commit Delta overwrite at '{}'", uri))?;
            table.update().await?;
            table.version()
        }
    };

    let files = table.get_files_iter().map(|it| it.count()).unwrap_or(0);

    tracing::info!(
        uri = %uri,
        version,
        records = records.len(),
        files,
        "Committed Delta Lake transaction"
    );

    Ok(DeltaWriteOutcome {
        uri,
        version,
        records: records.len(),
        files,
    })
}

/// Inspect metadata, version, schema, and active Parquet file count of a Delta table.
pub async fn inspect_delta_table(
    config: &ObjectStoreTargetConfig,
    table_name: &str,
    version: Option<i64>,
) -> Result<DeltaTableInfo> {
    let uri = config.delta_table_uri(table_name)?;
    let storage_options = config.delta_storage_options();

    let mut builder = DeltaTableBuilder::from_uri(&uri).with_storage_options(storage_options);
    if let Some(v) = version {
        builder = builder.with_version(v);
    }

    let table = builder
        .load()
        .await
        .with_context(|| format!("Failed to load Delta table at '{}'", uri))?;

    let schema = table.get_schema().context("Delta table has no schema")?;
    let fields = schema
        .fields()
        .map(|f| DeltaFieldInfo {
            name: f.name().clone(),
            data_type: format!("{:?}", f.data_type()),
            nullable: f.is_nullable(),
        })
        .collect();

    let partition_columns = table
        .metadata()
        .map(|m| m.partition_columns.clone())
        .unwrap_or_default();
    let file_count = table.get_files_iter().map(|it| it.count()).unwrap_or(0);

    Ok(DeltaTableInfo {
        uri,
        version: table.version(),
        file_count,
        partition_columns,
        fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BackendConfig, OutputFormat};
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn writes_delta_table_with_append_and_schema_evolution() {
        let dir = tempdir().unwrap();
        let cfg = ObjectStoreTargetConfig {
            backend: BackendConfig::Local {
                path: dir.path().to_string_lossy().to_string(),
            },
            format: OutputFormat::Delta,
            prefix: Some("bronze".to_string()),
            partition_by_date: false,
            save_mode: DeltaSaveMode::Append,
            schema_mode: DeltaSchemaMode::Merge,
            partition_columns: Vec::new(),
        };

        let out0 = write_delta_batch(
            &cfg,
            "users",
            &[
                json!({"id": 1, "name": "alice"}),
                json!({"id": 2, "name": "bob"}),
            ],
        )
        .await
        .expect("write initial");
        assert!(out0.version >= 1);

        // Append with an extra column to verify MergeSchema evolution.
        let out1 = write_delta_batch(
            &cfg,
            "users",
            &[json!({"id": 3, "name": "carol", "region": "ap-south-1"})],
        )
        .await
        .expect("write evolved");
        assert!(
            out1.version > out0.version,
            "expected out1.version ({}) > out0.version ({})",
            out1.version,
            out0.version
        );

        let info = inspect_delta_table(&cfg, "users", None)
            .await
            .expect("inspect latest");
        assert_eq!(info.version, out1.version);
        assert!(info.file_count >= 2);

        let info_prev = inspect_delta_table(&cfg, "users", Some(out0.version))
            .await
            .expect("inspect previous version");
        assert_eq!(info_prev.version, out0.version);
    }
}
