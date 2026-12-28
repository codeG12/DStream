use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Configuration for the object-store target connector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectStoreTargetConfig {
    /// Storage backend (local filesystem or S3-compatible store such as AWS S3 / MinIO / R2).
    pub backend: BackendConfig,

    /// Output serialization format (`jsonl` or `json`).
    #[serde(default)]
    pub format: OutputFormat,

    /// Optional key prefix (e.g. `"raw/dstream"`).
    #[serde(default)]
    pub prefix: Option<String>,

    /// Partition objects by UTC ingestion date (`dt=YYYY-MM-DD`).
    #[serde(default = "default_true")]
    pub partition_by_date: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackendConfig {
    /// Write objects to a local directory using `object_store::local::LocalFileSystem`.
    Local { path: String },

    /// Write objects to AWS S3 or an S3-compatible store (MinIO, Cloudflare R2, etc.).
    S3 {
        bucket: String,
        #[serde(default)]
        region: Option<String>,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default)]
        access_key_id: Option<String>,
        #[serde(default)]
        secret_access_key: Option<String>,
        #[serde(default)]
        allow_http: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Jsonl,
    Json,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::Jsonl => "jsonl",
            OutputFormat::Json => "json",
        }
    }
}

fn default_true() -> bool {
    true
}

/// Sanitize a single path segment so table names cannot inject directory traversal.
fn sanitize_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

impl ObjectStoreTargetConfig {
    /// Load and validate configuration from a JSON file.
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let contents = std::fs::read_to_string(path_ref)
            .with_context(|| format!("Failed to read config file: {}", path_ref.display()))?;
        let config: Self =
            serde_json::from_str(&contents).context("Failed to parse object-store config JSON")?;
        config.validate()?;
        Ok(config)
    }

    /// Validate required fields for the selected backend.
    pub fn validate(&self) -> Result<()> {
        match &self.backend {
            BackendConfig::Local { path } => {
                anyhow::ensure!(
                    !path.trim().is_empty(),
                    "backend.path is required for local backend"
                );
            }
            BackendConfig::S3 { bucket, .. } => {
                anyhow::ensure!(
                    !bucket.trim().is_empty(),
                    "backend.bucket is required for s3 backend"
                );
            }
        }
        Ok(())
    }

    /// Build a Hive-style object key for a batch.
    ///
    /// Example:
    /// `raw/dstream/Customer/dt=2026-03-16/stream_id=7/01JABC...jsonl`
    pub fn build_object_key(
        &self,
        table_name: &str,
        stream_id: i32,
        message_id: &str,
        timestamp: DateTime<Utc>,
    ) -> String {
        let mut parts: Vec<String> = Vec::new();

        if let Some(ref prefix) = self.prefix {
            for seg in prefix.trim_matches('/').split('/') {
                if !seg.is_empty() {
                    parts.push(sanitize_segment(seg));
                }
            }
        }

        parts.push(sanitize_segment(table_name));

        if self.partition_by_date {
            parts.push(format!("dt={}", timestamp.format("%Y-%m-%d")));
        }

        parts.push(format!("stream_id={}", stream_id));
        parts.push(format!(
            "{}.{}",
            sanitize_segment(message_id),
            self.format.extension()
        ));

        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn builds_hive_partitioned_key_with_prefix() {
        let cfg = ObjectStoreTargetConfig {
            backend: BackendConfig::Local {
                path: "./data".to_string(),
            },
            format: OutputFormat::Jsonl,
            prefix: Some("/raw/dstream/".to_string()),
            partition_by_date: true,
        };

        let ts = Utc.with_ymd_and_hms(2026, 3, 16, 10, 0, 0).unwrap();
        let key = cfg.build_object_key("Customer", 7, "01TEST", ts);
        assert_eq!(
            key,
            "raw/dstream/Customer/dt=2026-03-16/stream_id=7/01TEST.jsonl"
        );
    }

    #[test]
    fn builds_key_without_prefix_or_date_partition_and_sanitizes_segments() {
        let cfg = ObjectStoreTargetConfig {
            backend: BackendConfig::S3 {
                bucket: "lake".to_string(),
                region: None,
                endpoint: None,
                access_key_id: None,
                secret_access_key: None,
                allow_http: false,
            },
            format: OutputFormat::Json,
            prefix: None,
            partition_by_date: false,
        };

        let ts = Utc.with_ymd_and_hms(2026, 3, 16, 10, 0, 0).unwrap();
        let key = cfg.build_object_key("sales/orders", 1, "msg 01", ts);
        assert_eq!(key, "sales_orders/stream_id=1/msg_01.json");
    }

    #[test]
    fn validate_rejects_empty_local_path_and_bucket() {
        let bad_local = ObjectStoreTargetConfig {
            backend: BackendConfig::Local {
                path: "   ".to_string(),
            },
            format: OutputFormat::Jsonl,
            prefix: None,
            partition_by_date: true,
        };
        assert!(bad_local.validate().is_err());

        let bad_s3 = ObjectStoreTargetConfig {
            backend: BackendConfig::S3 {
                bucket: String::new(),
                region: None,
                endpoint: None,
                access_key_id: None,
                secret_access_key: None,
                allow_http: false,
            },
            format: OutputFormat::Jsonl,
            prefix: None,
            partition_by_date: true,
        };
        assert!(bad_s3.validate().is_err());
    }
}
