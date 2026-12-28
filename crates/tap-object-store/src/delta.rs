use anyhow::{Context, Result};
use arrow::json::LineDelimitedWriter;
use deltalake::DeltaTableBuilder;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Serialize;
use serde_json::Value;

use crate::config::ObjectStoreSourceConfig;

#[derive(Debug, Clone, Serialize)]
pub struct DeltaDiscovery {
    pub uri: String,
    pub version: i64,
    pub files: Vec<String>,
    pub partition_columns: Vec<String>,
    pub fields: Vec<DeltaField>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeltaField {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
}

async fn load_table(
    config: &ObjectStoreSourceConfig,
    prefix_override: Option<&str>,
    version: Option<i64>,
) -> Result<(String, deltalake::DeltaTable)> {
    let uri = config.delta_table_uri(prefix_override);
    let storage_options = config.delta_storage_options();

    let mut builder = DeltaTableBuilder::from_uri(&uri).with_storage_options(storage_options);
    if let Some(v) = version {
        builder = builder.with_version(v);
    }

    let table = builder
        .load()
        .await
        .with_context(|| format!("Failed to load Delta table at '{}'", uri))?;
    Ok((uri, table))
}

/// Inspect a Delta Lake table's version, schema, partition columns, and active Parquet files.
pub async fn discover_delta(
    config: &ObjectStoreSourceConfig,
    prefix_override: Option<&str>,
    version: Option<i64>,
) -> Result<DeltaDiscovery> {
    let (uri, table) = load_table(config, prefix_override, version).await?;
    let schema = table.get_schema().context("Delta table has no schema")?;
    let fields = schema
        .fields()
        .map(|f| DeltaField {
            name: f.name().clone(),
            data_type: format!("{:?}", f.data_type()),
            nullable: f.is_nullable(),
        })
        .collect();

    let partition_columns = table
        .metadata()
        .map(|m| m.partition_columns.clone())
        .unwrap_or_default();
    let files: Vec<String> = table
        .get_files_iter()
        .context("Failed to list Delta table files")?
        .map(|p| p.to_string())
        .collect();

    Ok(DeltaDiscovery {
        uri,
        version: table.version(),
        files,
        partition_columns,
        fields,
    })
}

/// Read all active Parquet files from a Delta Lake table (optionally time-traveling to `version`).
pub async fn read_delta_records(
    config: &ObjectStoreSourceConfig,
    prefix_override: Option<&str>,
    version: Option<i64>,
) -> Result<(i64, Vec<Value>)> {
    let (uri, table) = load_table(config, prefix_override, version).await?;
    let table_version = table.version();
    let store = table.object_store();
    let files: Vec<_> = table
        .get_files_iter()
        .context("Failed to list Delta table files")?
        .collect();

    let mut records = Vec::new();
    for path in files {
        let bytes = store
            .get(&path)
            .await
            .with_context(|| format!("Failed to read Parquet file '{}' from '{}'", path, uri))?
            .bytes()
            .await
            .with_context(|| format!("Failed to collect bytes for '{}'", path))?;

        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
            .with_context(|| format!("Invalid Parquet file '{}'", path))?
            .build()
            .context("Failed to build Parquet reader")?;

        let mut buf = Vec::new();
        {
            let mut writer = LineDelimitedWriter::new(&mut buf);
            for batch_res in reader {
                let batch = batch_res.context("Failed to read Parquet RecordBatch")?;
                writer
                    .write(&batch)
                    .context("Failed to encode Parquet batch to JSONL")?;
            }
            writer.finish()?;
        }

        let text = String::from_utf8(buf).context("Encoded JSONL is not valid UTF-8")?;
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                records.push(serde_json::from_str(trimmed)?);
            }
        }
    }

    Ok((table_version, records))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BackendConfig, InputFormat};
    use arrow::json::reader::infer_json_schema;
    use arrow::json::ReaderBuilder;
    use deltalake::kernel::{Action, Protocol, StructType};
    use deltalake::protocol::SaveMode;
    use deltalake::writer::{DeltaWriter, RecordBatchWriter, WriteMode};
    use deltalake::DeltaOps;
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn json_to_batches(records: &[Value]) -> Vec<arrow::record_batch::RecordBatch> {
        let mut jsonl = Vec::new();
        for r in records {
            serde_json::to_writer(&mut jsonl, r).unwrap();
            jsonl.push(b'\n');
        }
        let (schema, _) = infer_json_schema(Cursor::new(&jsonl), None).unwrap();
        ReaderBuilder::new(Arc::new(schema))
            .build(Cursor::new(&jsonl))
            .unwrap()
            .map(|b| b.unwrap())
            .collect()
    }

    #[tokio::test]
    async fn discovers_reads_and_time_travels_delta_table() {
        let dir = tempdir().unwrap();
        let table_dir = dir.path().join("bronze/events");
        std::fs::create_dir_all(&table_dir).unwrap();
        let uri = table_dir.to_string_lossy().to_string();

        let b0 = json_to_batches(&[json!({"id": 1, "kind": "view"})]);
        let delta_schema: StructType = b0[0].schema().as_ref().try_into().unwrap();
        let mut table = DeltaOps::try_from_uri(&uri)
            .await
            .unwrap()
            .create()
            .with_columns(delta_schema.fields().cloned())
            .with_location(&uri)
            .with_actions([Action::Protocol(Protocol::new(1, 1))])
            .with_save_mode(SaveMode::Ignore)
            .await
            .unwrap();

        let mut w0 = RecordBatchWriter::for_table(&table).unwrap();
        w0.write_with_mode(b0[0].clone(), WriteMode::MergeSchema)
            .await
            .unwrap();
        w0.flush_and_commit(&mut table).await.unwrap();
        let v_first = table.version();

        let b1 = json_to_batches(&[json!({"id": 2, "kind": "click", "region": "us-east-1"})]);
        let mut w1 = RecordBatchWriter::for_table(&table).unwrap();
        w1.write_with_mode(b1[0].clone(), WriteMode::MergeSchema)
            .await
            .unwrap();
        w1.flush_and_commit(&mut table).await.unwrap();
        let v_second = table.version();

        let cfg = ObjectStoreSourceConfig {
            backend: BackendConfig::Local {
                path: dir.path().to_string_lossy().to_string(),
            },
            prefix: Some("bronze/events".to_string()),
            format: InputFormat::Delta,
        };

        let disc = discover_delta(&cfg, None, None).await.unwrap();
        assert_eq!(disc.version, v_second);

        let (v_latest, latest_rows) = read_delta_records(&cfg, None, None).await.unwrap();
        assert_eq!(v_latest, v_second);
        assert_eq!(latest_rows.len(), 2);

        let (v0, v0_rows) = read_delta_records(&cfg, None, Some(v_first)).await.unwrap();
        assert_eq!(v0, v_first);
        assert_eq!(v0_rows.len(), 1);
    }
}
