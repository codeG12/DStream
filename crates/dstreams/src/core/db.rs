use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::env;

use crate::core::errors::{ConfigError, DStreamError, Result};

/// Connect to the Postgres metadata/state database.
///
/// Reads `DATABASE_URL` first, falling back to `POSTGRES_DB` for backwards compatibility.
pub async fn client() -> Result<PgPool> {
    let database_url = env::var("DATABASE_URL")
        .or_else(|_| env::var("POSTGRES_DB"))
        .map_err(|_| {
            DStreamError::Config(ConfigError::MissingField(
                "DATABASE_URL (or POSTGRES_DB) environment variable not set".to_string(),
            ))
        })?;

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&database_url)
        .await
        .map_err(|e| DStreamError::Custom(format!("Database connection failed: {}", e)))?;

    Ok(pool)
}

/// Run embedded SQLx migrations from the workspace `migrations/` directory.
pub async fn run_migrations(pool: &PgPool) -> Result<()> {
    sqlx::migrate!("../../migrations")
        .run(pool)
        .await
        .map_err(|e| DStreamError::Custom(format!("Migration failed: {}", e)))
}
