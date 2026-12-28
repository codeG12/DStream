use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Configuration for the object-store source connector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectStoreSourceConfig {
    /// Storage backend (local filesystem or S3-compatible store).
    pub backend: BackendConfig,

    /// Optional object prefix filter (e.g. `"raw/dstream/users"`).
    #[serde(default)]
    pub prefix: Option<String>,

    /// Input format override (`auto`, `jsonl`, `json`, or `csv`).
    #[serde(default)]
    pub format: InputFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackendConfig {
    Local {
        path: String,
    },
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
pub enum InputFormat {
    #[default]
    Auto,
    Jsonl,
    Json,
    Csv,
}

impl InputFormat {
    /// Resolve the effective format for a given object path.
    pub fn resolve(self, key: &str) -> Option<Self> {
        match self {
            InputFormat::Auto => {
                let lower = key.to_ascii_lowercase();
                if lower.ends_with(".jsonl") || lower.ends_with(".ndjson") {
                    Some(InputFormat::Jsonl)
                } else if lower.ends_with(".json") {
                    Some(InputFormat::Json)
                } else if lower.ends_with(".csv") {
                    Some(InputFormat::Csv)
                } else {
                    None
                }
            }
            explicit => Some(explicit),
        }
    }
}

impl ObjectStoreSourceConfig {
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let contents = std::fs::read_to_string(path_ref)
            .with_context(|| format!("Failed to read config file: {}", path_ref.display()))?;
        let config: Self =
            serde_json::from_str(&contents).context("Failed to parse object-store source JSON")?;
        config.validate()?;
        Ok(config)
    }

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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_detects_supported_extensions() {
        assert_eq!(
            InputFormat::Auto.resolve("raw/users/part-1.jsonl"),
            Some(InputFormat::Jsonl)
        );
        assert_eq!(
            InputFormat::Auto.resolve("raw/users/part-1.ndjson"),
            Some(InputFormat::Jsonl)
        );
        assert_eq!(
            InputFormat::Auto.resolve("raw/users/part-1.JSON"),
            Some(InputFormat::Json)
        );
        assert_eq!(
            InputFormat::Auto.resolve("raw/users/part-1.csv"),
            Some(InputFormat::Csv)
        );
        assert_eq!(InputFormat::Auto.resolve("raw/users/README.md"), None);
    }

    #[test]
    fn validate_rejects_empty_backend_fields() {
        let bad_local = ObjectStoreSourceConfig {
            backend: BackendConfig::Local {
                path: "".to_string(),
            },
            prefix: None,
            format: InputFormat::Auto,
        };
        assert!(bad_local.validate().is_err());

        let bad_s3 = ObjectStoreSourceConfig {
            backend: BackendConfig::S3 {
                bucket: "  ".to_string(),
                region: None,
                endpoint: None,
                access_key_id: None,
                secret_access_key: None,
                allow_http: false,
            },
            prefix: None,
            format: InputFormat::Auto,
        };
        assert!(bad_s3.validate().is_err());
    }
}
