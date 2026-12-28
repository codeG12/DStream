use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

/// Configuration for connecting to an Acumatica instance.
#[derive(Debug, Clone, Deserialize)]
pub struct AcumaticaConfig {
    /// Base URL of the Acumatica instance, e.g. "https://mycompany.acumatica.com"
    pub instance_url: String,

    /// Login username
    pub username: String,

    /// Login password
    pub password: String,

    /// Tenant / company name (optional for single-tenant instances)
    #[serde(default)]
    pub tenant: Option<String>,

    /// REST endpoint name (default: "Default")
    #[serde(default = "default_endpoint_name")]
    pub endpoint_name: String,

    /// REST endpoint version (default: "24.200.001")
    #[serde(default = "default_endpoint_version")]
    pub endpoint_version: String,

    /// Page size for OData pagination (default: 100)
    #[serde(default = "default_page_size")]
    pub page_size: usize,

    /// Number of records per NATS message envelope (default: 500)
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,

    /// Registered source connector ID in Postgres `connectors` table
    #[serde(default)]
    pub source_connector_id: Option<i32>,

    /// Registered target connector ID in Postgres `connectors` table
    #[serde(default)]
    pub target_connector_id: Option<i32>,

    /// Stream mappings
    #[serde(default)]
    pub tables: HashMap<String, TableConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct TableConfig {
    #[serde(default)]
    pub orderby_columns: Vec<String>,
    #[serde(default)]
    pub filter_conditions: String,
    #[serde(default)]
    pub key_properties: Vec<String>,
    #[serde(default)]
    pub replication_method: String,
    #[serde(default)]
    pub valid_replication_keys: String,
}

fn default_endpoint_name() -> String {
    "Default".to_string()
}

fn default_endpoint_version() -> String {
    "24.200.001".to_string()
}

fn default_page_size() -> usize {
    100
}

fn default_batch_size() -> usize {
    dstreams::core::stream::writer::DEFAULT_BATCH_SIZE
}

impl AcumaticaConfig {
    /// Load config from a JSON file.
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let contents = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("Failed to read config file: {}", path.as_ref().display()))?;
        let config: Self =
            serde_json::from_str(&contents).with_context(|| "Failed to parse config JSON")?;
        config.validate()?;
        Ok(config)
    }

    /// Validate required fields.
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(!self.instance_url.is_empty(), "instance_url is required");
        anyhow::ensure!(!self.username.is_empty(), "username is required");
        anyhow::ensure!(!self.password.is_empty(), "password is required");
        anyhow::ensure!(self.page_size > 0, "page_size must be greater than 0");
        anyhow::ensure!(self.batch_size > 0, "batch_size must be greater than 0");
        Ok(())
    }

    /// Build the base entity API URL.
    /// e.g. "https://instance.com/entity/Default/24.200.001"
    pub fn entity_base_url(&self) -> String {
        let base = self.instance_url.trim_end_matches('/');
        format!(
            "{}/entity/{}/{}",
            base, self.endpoint_name, self.endpoint_version
        )
    }

    /// Build the auth login URL.
    pub fn login_url(&self) -> String {
        let base = self.instance_url.trim_end_matches('/');
        format!("{}/entity/auth/login", base)
    }

    /// Build the auth logout URL.
    pub fn logout_url(&self) -> String {
        let base = self.instance_url.trim_end_matches('/');
        format!("{}/entity/auth/logout", base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> AcumaticaConfig {
        AcumaticaConfig {
            instance_url: "https://erp.example.com/".to_string(),
            username: "api".to_string(),
            password: "secret".to_string(),
            tenant: Some("Main".to_string()),
            endpoint_name: "Default".to_string(),
            endpoint_version: "24.200.001".to_string(),
            page_size: 100,
            batch_size: 500,
            source_connector_id: Some(1),
            target_connector_id: Some(2),
            tables: HashMap::new(),
        }
    }

    #[test]
    fn url_builders_trim_trailing_slash() {
        let cfg = sample_config();
        assert_eq!(
            cfg.entity_base_url(),
            "https://erp.example.com/entity/Default/24.200.001"
        );
        assert_eq!(cfg.login_url(), "https://erp.example.com/entity/auth/login");
        assert_eq!(
            cfg.logout_url(),
            "https://erp.example.com/entity/auth/logout"
        );
    }

    #[test]
    fn validate_rejects_empty_and_zero_values() {
        let cfg = sample_config();
        assert!(cfg.validate().is_ok());

        let mut bad = cfg.clone();
        bad.page_size = 0;
        assert!(bad.validate().is_err());

        let mut bad_url = cfg;
        bad_url.instance_url.clear();
        assert!(bad_url.validate().is_err());
    }
}
