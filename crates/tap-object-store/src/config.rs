use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// Configuration for the object-store source connector (Delta Lake + JSONL/JSON/CSV).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectStoreSourceConfig {
    /// Storage backend (local filesystem or S3-compatible store).
    pub backend: BackendConfig,

    /// Optional object prefix or relative Delta table path (e.g. `"raw/dstream/users"`).
    #[serde(default)]
    pub prefix: Option<String>,

    /// Input format override (`delta`, `auto`, `jsonl`, `json`, or `csv`).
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
    Delta,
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

    /// Build the Delta table URI from backend + prefix override.
    pub fn delta_table_uri(&self, prefix_override: Option<&str>) -> String {
        let rel = prefix_override
            .or(self.prefix.as_deref())
            .map(|p| p.trim_matches('/'))
            .filter(|p| !p.is_empty());

        match &self.backend {
            BackendConfig::Local { path } => match rel {
                Some(r) => Path::new(path).join(r).to_string_lossy().to_string(),
                None => path.clone(),
            },
            BackendConfig::S3 { bucket, .. } => match rel {
                Some(r) => format!("s3://{}/{}", bucket, r),
                None => format!("s3://{}", bucket),
            },
        }
    }

    /// Build `deltalake` storage options from config + standard AWS env vars.
    pub fn delta_storage_options(&self) -> HashMap<String, String> {
        let mut opts = HashMap::new();
        if let BackendConfig::S3 {
            region,
            endpoint,
            access_key_id,
            secret_access_key,
            allow_http,
            ..
        } = &self.backend
        {
            if let Some(r) = region.clone().or_else(|| std::env::var("AWS_REGION").ok()) {
                opts.insert("AWS_REGION".to_string(), r);
            }
            if let Some(ep) = endpoint
                .clone()
                .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok())
            {
                opts.insert("AWS_ENDPOINT_URL".to_string(), ep);
            }
            if let Some(ak) = access_key_id
                .clone()
                .or_else(|| std::env::var("AWS_ACCESS_KEY_ID").ok())
            {
                opts.insert("AWS_ACCESS_KEY_ID".to_string(), ak);
            }
            if let Some(sk) = secret_access_key
                .clone()
                .or_else(|| std::env::var("AWS_SECRET_ACCESS_KEY").ok())
            {
                opts.insert("AWS_SECRET_ACCESS_KEY".to_string(), sk);
            }
            if *allow_http {
                opts.insert("AWS_ALLOW_HTTP".to_string(), "true".to_string());
            }
        }
        opts
    }

    /// Detect whether a local path contains a `_delta_log` directory.
    pub fn is_local_delta_table(&self, prefix_override: Option<&str>) -> bool {
        if let BackendConfig::Local { .. } = &self.backend {
            let uri = self.delta_table_uri(prefix_override);
            return Path::new(&uri).join("_delta_log").is_dir();
        }
        false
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
    fn builds_delta_uri_for_s3_and_local() {
        let s3 = ObjectStoreSourceConfig {
            backend: BackendConfig::S3 {
                bucket: "lake".to_string(),
                region: None,
                endpoint: None,
                access_key_id: None,
                secret_access_key: None,
                allow_http: false,
            },
            prefix: Some("/raw/users/".to_string()),
            format: InputFormat::Delta,
        };
        assert_eq!(s3.delta_table_uri(None), "s3://lake/raw/users");
        assert_eq!(
            s3.delta_table_uri(Some("silver/orders")),
            "s3://lake/silver/orders"
        );
    }

    #[test]
    fn validate_rejects_empty_backend_fields() {
        let bad_local = ObjectStoreSourceConfig {
            backend: BackendConfig::Local {
                path: "".to_string(),
            },
            prefix: None,
            format: InputFormat::Delta,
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
            format: InputFormat::Delta,
        };
        assert!(bad_s3.validate().is_err());
    }
}
