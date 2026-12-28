use anyhow::{Context, Result};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, PutPayload};
use serde_json::Value;
use std::sync::Arc;

use dstreams::core::stream::message::StreamEnvelope;

use crate::config::{BackendConfig, ObjectStoreTargetConfig, OutputFormat};

/// Metadata returned after a batch is successfully written to object storage.
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub key: String,
    pub bytes: usize,
    pub records: usize,
}

/// Wrapper around an [`ObjectStore`] implementation with DStream key/format logic.
pub struct ObjectStoreWriter {
    store: Arc<dyn ObjectStore>,
    config: ObjectStoreTargetConfig,
}

impl ObjectStoreWriter {
    /// Construct a writer backed by the configured storage backend.
    pub fn from_config(config: ObjectStoreTargetConfig) -> Result<Self> {
        config.validate()?;
        let store = build_store(&config.backend)?;
        Ok(Self { store, config })
    }

    /// Construct a writer with an injected [`ObjectStore`] (useful for tests).
    #[cfg(test)]
    pub fn with_store(store: Arc<dyn ObjectStore>, config: ObjectStoreTargetConfig) -> Self {
        Self { store, config }
    }

    /// Serialize and upload a [`StreamEnvelope`] batch to object storage.
    pub async fn write_envelope(
        &self,
        stream_id: i32,
        envelope: &StreamEnvelope,
    ) -> Result<WriteOutcome> {
        self.write_batch(
            stream_id,
            &envelope.stream_name,
            &envelope.id,
            envelope.created_at,
            &envelope.data,
        )
        .await
    }

    /// Serialize and upload a raw batch of records to object storage.
    pub async fn write_batch(
        &self,
        stream_id: i32,
        table_name: &str,
        message_id: &str,
        timestamp: DateTime<Utc>,
        records: &[Value],
    ) -> Result<WriteOutcome> {
        let key = self
            .config
            .build_object_key(table_name, stream_id, message_id, timestamp);
        let payload_bytes = serialize_records(records, self.config.format)?;
        let byte_len = payload_bytes.len();
        let path = ObjectPath::from(key.as_str());

        self.store
            .put(&path, PutPayload::from_bytes(payload_bytes))
            .await
            .with_context(|| format!("Failed to write object '{}'", key))?;

        tracing::info!(
            key = %key,
            records = records.len(),
            bytes = byte_len,
            format = ?self.config.format,
            "Uploaded batch to object store"
        );

        Ok(WriteOutcome {
            key,
            bytes: byte_len,
            records: records.len(),
        })
    }
}

/// Build an [`ObjectStore`] client from backend config (with env-var fallbacks for S3).
pub fn build_store(backend: &BackendConfig) -> Result<Arc<dyn ObjectStore>> {
    match backend {
        BackendConfig::Local { path } => {
            std::fs::create_dir_all(path)
                .with_context(|| format!("Failed to create local output directory '{}'", path))?;
            let fs = LocalFileSystem::new_with_prefix(path)
                .with_context(|| format!("Failed to initialize LocalFileSystem at '{}'", path))?;
            Ok(Arc::new(fs))
        }
        BackendConfig::S3 {
            bucket,
            region,
            endpoint,
            access_key_id,
            secret_access_key,
            allow_http,
        } => {
            let mut builder = AmazonS3Builder::new().with_bucket_name(bucket);

            if let Some(r) = region.clone().or_else(|| std::env::var("AWS_REGION").ok()) {
                builder = builder.with_region(r);
            }

            if let Some(ep) = endpoint
                .clone()
                .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok())
            {
                builder = builder.with_endpoint(ep);
            }

            if let Some(ak) = access_key_id
                .clone()
                .or_else(|| std::env::var("AWS_ACCESS_KEY_ID").ok())
            {
                builder = builder.with_access_key_id(ak);
            }

            if let Some(sk) = secret_access_key
                .clone()
                .or_else(|| std::env::var("AWS_SECRET_ACCESS_KEY").ok())
            {
                builder = builder.with_secret_access_key(sk);
            }

            if *allow_http {
                builder = builder.with_allow_http(true);
            }

            let s3 = builder
                .build()
                .with_context(|| format!("Failed to build S3 client for bucket '{}'", bucket))?;
            Ok(Arc::new(s3))
        }
    }
}

/// Serialize records as either newline-delimited JSON (`jsonl`) or a JSON array (`json`).
pub fn serialize_records(records: &[Value], format: OutputFormat) -> Result<Bytes> {
    match format {
        OutputFormat::Jsonl => {
            let mut buf = Vec::new();
            for record in records {
                serde_json::to_writer(&mut buf, record)
                    .context("Failed to serialize record as JSONL")?;
                buf.push(b'\n');
            }
            Ok(Bytes::from(buf))
        }
        OutputFormat::Json => {
            let json = serde_json::to_vec_pretty(records)
                .context("Failed to serialize records as JSON")?;
            Ok(Bytes::from(json))
        }
        OutputFormat::Delta => {
            anyhow::bail!("Use delta::write_delta_batch for Delta Lake output format")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use object_store::memory::InMemory;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn serialize_records_outputs_valid_jsonl_and_json() {
        let records = vec![json!({"id": 1, "name": "a"}), json!({"id": 2, "name": "b"})];

        let jsonl = serialize_records(&records, OutputFormat::Jsonl).unwrap();
        let lines: Vec<&str> = std::str::from_utf8(&jsonl).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(lines[0]).unwrap(),
            json!({"id": 1, "name": "a"})
        );

        let json_arr = serialize_records(&records, OutputFormat::Json).unwrap();
        let parsed: Vec<Value> = serde_json::from_slice(&json_arr).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[tokio::test]
    async fn writes_and_reads_back_from_in_memory_store() {
        let mem = Arc::new(InMemory::new());
        let cfg = ObjectStoreTargetConfig {
            backend: BackendConfig::Local {
                path: "./unused".to_string(),
            },
            format: OutputFormat::Jsonl,
            prefix: Some("bronze".to_string()),
            partition_by_date: true,
            save_mode: crate::config::DeltaSaveMode::Append,
            schema_mode: crate::config::DeltaSchemaMode::Merge,
            partition_columns: Vec::new(),
        };
        let writer = ObjectStoreWriter::with_store(mem.clone(), cfg);

        let ts = Utc.with_ymd_and_hms(2026, 3, 16, 0, 0, 0).unwrap();
        let records = vec![json!({"id": 1}), json!({"id": 2})];

        let outcome = writer
            .write_batch(5, "users", "msg1", ts, &records)
            .await
            .expect("put batch");

        assert_eq!(
            outcome.key,
            "bronze/users/dt=2026-03-16/stream_id=5/msg1.jsonl"
        );
        assert_eq!(outcome.records, 2);

        let fetched = mem
            .get(&ObjectPath::from(outcome.key.as_str()))
            .await
            .expect("get object")
            .bytes()
            .await
            .expect("read bytes");
        let lines: Vec<&str> = std::str::from_utf8(&fetched).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
    }

    #[tokio::test]
    async fn writes_to_local_filesystem_backend() {
        let dir = tempdir().unwrap();
        let out_dir = dir.path().join("lake");

        let cfg = ObjectStoreTargetConfig {
            backend: BackendConfig::Local {
                path: out_dir.to_string_lossy().to_string(),
            },
            format: OutputFormat::Json,
            prefix: None,
            partition_by_date: false,
            save_mode: crate::config::DeltaSaveMode::Append,
            schema_mode: crate::config::DeltaSchemaMode::Merge,
            partition_columns: Vec::new(),
        };

        let writer = ObjectStoreWriter::from_config(cfg).expect("build local writer");
        let ts = Utc.with_ymd_and_hms(2026, 3, 16, 0, 0, 0).unwrap();
        let outcome = writer
            .write_batch(1, "orders", "batch0", ts, &[json!({"order_id": 99})])
            .await
            .expect("write local file");

        let file_path = out_dir.join(&outcome.key);
        assert!(file_path.exists());
        let contents = std::fs::read_to_string(file_path).unwrap();
        assert!(contents.contains("\"order_id\": 99"));
    }
}
