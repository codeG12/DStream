use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as ObjectPath;
use object_store::ObjectStore;
use serde::Serialize;
use serde_json::{Map, Value};
use std::sync::Arc;

use crate::config::{BackendConfig, InputFormat};

#[derive(Debug, Clone, Serialize)]
pub struct ObjectEntry {
    pub key: String,
    pub size: usize,
    pub last_modified: DateTime<Utc>,
}

pub fn build_store(backend: &BackendConfig) -> Result<Arc<dyn ObjectStore>> {
    match backend {
        BackendConfig::Local { path } => {
            let fs = LocalFileSystem::new_with_prefix(path)
                .with_context(|| format!("Failed to open LocalFileSystem at '{}'", path))?;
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

/// List objects matching the optional prefix and configured format.
pub async fn list_objects(
    store: &dyn ObjectStore,
    prefix: Option<&str>,
    format: InputFormat,
) -> Result<Vec<ObjectEntry>> {
    let prefix_path = prefix
        .map(|p| p.trim_matches('/'))
        .filter(|p| !p.is_empty())
        .map(ObjectPath::from);

    let mut entries: Vec<ObjectEntry> = store
        .list(prefix_path.as_ref())
        .try_collect::<Vec<_>>()
        .await
        .context("Failed to list objects")?
        .into_iter()
        .filter_map(|meta| {
            let key = meta.location.to_string();
            format.resolve(&key).map(|_| ObjectEntry {
                key,
                size: meta.size,
                last_modified: meta.last_modified,
            })
        })
        .collect();

    entries.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(entries)
}

/// Download and parse an object into JSON records.
pub async fn read_object_records(
    store: &dyn ObjectStore,
    key: &str,
    format: InputFormat,
) -> Result<Vec<Value>> {
    let effective = format
        .resolve(key)
        .with_context(|| format!("Unsupported file extension for object '{}'", key))?;

    let bytes = store
        .get(&ObjectPath::from(key))
        .await
        .with_context(|| format!("Failed to fetch object '{}'", key))?
        .bytes()
        .await
        .with_context(|| format!("Failed to read bytes for '{}'", key))?;

    parse_bytes(&bytes, effective, key)
}

pub fn parse_bytes(bytes: &[u8], format: InputFormat, key: &str) -> Result<Vec<Value>> {
    match format {
        InputFormat::Jsonl => {
            let text = std::str::from_utf8(bytes)
                .with_context(|| format!("Object '{}' is not valid UTF-8", key))?;
            let mut records = Vec::new();
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let val: Value = serde_json::from_str(trimmed)
                    .with_context(|| format!("Invalid JSONL in '{}' line {}", key, idx + 1))?;
                records.push(val);
            }
            Ok(records)
        }
        InputFormat::Json => {
            let val: Value = serde_json::from_slice(bytes)
                .with_context(|| format!("Invalid JSON in '{}'", key))?;
            match val {
                Value::Array(arr) => Ok(arr),
                single => Ok(vec![single]),
            }
        }
        InputFormat::Csv => {
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(true)
                .from_reader(bytes);
            let headers: Vec<String> = reader
                .headers()
                .with_context(|| format!("Failed to read CSV headers in '{}'", key))?
                .iter()
                .map(str::to_string)
                .collect();

            let mut records = Vec::new();
            for (row_idx, row_res) in reader.records().enumerate() {
                let row = row_res
                    .with_context(|| format!("Invalid CSV row {} in '{}'", row_idx + 1, key))?;
                let mut obj = Map::with_capacity(headers.len());
                for (col_idx, h) in headers.iter().enumerate() {
                    let cell = row.get(col_idx).unwrap_or("");
                    obj.insert(h.clone(), infer_scalar(cell));
                }
                records.push(Value::Object(obj));
            }
            Ok(records)
        }
        InputFormat::Auto | InputFormat::Delta => {
            anyhow::bail!("Use delta::read_delta_records for Delta tables and resolve Auto before parsing '{}'", key)
        }
    }
}

fn infer_scalar(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Value::Null
    } else if trimmed.eq_ignore_ascii_case("true") {
        Value::Bool(true)
    } else if trimmed.eq_ignore_ascii_case("false") {
        Value::Bool(false)
    } else if let Ok(i) = trimmed.parse::<i64>() {
        Value::from(i)
    } else if let Ok(f) = trimmed.parse::<f64>() {
        serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(raw.to_string()))
    } else {
        Value::String(raw.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use object_store::memory::InMemory;
    use object_store::PutPayload;
    use serde_json::json;

    #[tokio::test]
    async fn lists_and_reads_jsonl_json_and_csv_from_memory_store() {
        let store = InMemory::new();
        store
            .put(
                &ObjectPath::from("raw/users/part1.jsonl"),
                PutPayload::from_bytes(Bytes::from("{\"id\":1}\n{\"id\":2}\n")),
            )
            .await
            .unwrap();
        store
            .put(
                &ObjectPath::from("raw/users/part2.json"),
                PutPayload::from_bytes(Bytes::from(r#"[{"id":3}]"#)),
            )
            .await
            .unwrap();
        store
            .put(
                &ObjectPath::from("raw/users/part3.csv"),
                PutPayload::from_bytes(Bytes::from("id,active\n4,true\n")),
            )
            .await
            .unwrap();
        store
            .put(
                &ObjectPath::from("raw/users/ignore.txt"),
                PutPayload::from_bytes(Bytes::from("skip")),
            )
            .await
            .unwrap();

        let entries = list_objects(&store, Some("raw/users"), InputFormat::Auto)
            .await
            .unwrap();
        assert_eq!(entries.len(), 3);

        let mut all = Vec::new();
        for e in &entries {
            all.extend(
                read_object_records(&store, &e.key, InputFormat::Auto)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(all.len(), 4);
        assert_eq!(all[3]["id"], json!(4));
        assert_eq!(all[3]["active"], json!(true));
    }
}
