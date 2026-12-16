use std::env;
use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};

#[derive(Debug, Clone)]
pub struct Config {
    pub host: IpAddr,
    pub port: u16,
    pub database_url: String,
    pub database_max_connections: u32,
    pub run_migrations: bool,
    pub migrations_dir: PathBuf,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_source(|key| env::var(key).ok())
    }

    fn from_source(source: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let host = source("HOST")
            .unwrap_or_else(|| "127.0.0.1".to_owned())
            .parse::<IpAddr>()
            .context("HOST must be a valid IP address")?;

        let port = source("PORT")
            .unwrap_or_else(|| "8080".to_owned())
            .parse::<u16>()
            .context("PORT must be a valid TCP port")?;

        let database_url = source("DATABASE_URL").context("DATABASE_URL is required")?;
        if database_url.trim().is_empty() {
            return Err(anyhow!("DATABASE_URL must not be empty"));
        }

        let database_max_connections = source("DATABASE_MAX_CONNECTIONS")
            .unwrap_or_else(|| "10".to_owned())
            .parse::<u32>()
            .context("DATABASE_MAX_CONNECTIONS must be a positive integer")?;
        if database_max_connections == 0 {
            return Err(anyhow!("DATABASE_MAX_CONNECTIONS must be at least 1"));
        }

        let run_migrations = source("RUN_MIGRATIONS")
            .unwrap_or_else(|| "true".to_owned())
            .parse::<bool>()
            .context("RUN_MIGRATIONS must be true or false")?;

        let migrations_dir =
            PathBuf::from(source("MIGRATIONS_DIR").unwrap_or_else(|| "./migrations".to_owned()));

        Ok(Self {
            host,
            port,
            database_url,
            database_max_connections,
            run_migrations,
            migrations_dir,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn source(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let values: HashMap<String, String> = values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();

        move |key| values.get(key).cloned()
    }

    #[test]
    fn uses_safe_defaults_except_for_database_url() {
        let config = Config::from_source(source(&[(
            "DATABASE_URL",
            "postgres://postgres@127.0.0.1:5432/ai_company",
        )]))
        .unwrap();

        assert_eq!(config.host, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(config.port, 8080);
        assert_eq!(
            config.database_url,
            "postgres://postgres@127.0.0.1:5432/ai_company"
        );
        assert_eq!(config.database_max_connections, 10);
        assert!(config.run_migrations);
        assert_eq!(config.migrations_dir, PathBuf::from("./migrations"));
    }

    #[test]
    fn database_url_is_required() {
        let error = Config::from_source(source(&[])).unwrap_err();

        assert!(error.to_string().contains("DATABASE_URL is required"));
    }

    #[test]
    fn empty_database_url_is_rejected() {
        let error = Config::from_source(source(&[("DATABASE_URL", "  ")])).unwrap_err();

        assert!(error.to_string().contains("DATABASE_URL must not be empty"));
    }

    #[test]
    fn custom_values_are_parsed() {
        let config = Config::from_source(source(&[
            ("HOST", "0.0.0.0"),
            ("PORT", "18080"),
            (
                "DATABASE_URL",
                "postgres://postgres@127.0.0.1:55432/ai_company",
            ),
            ("DATABASE_MAX_CONNECTIONS", "3"),
            ("RUN_MIGRATIONS", "false"),
            ("MIGRATIONS_DIR", "./db/migrations"),
        ]))
        .unwrap();

        assert_eq!(config.host, "0.0.0.0".parse::<IpAddr>().unwrap());
        assert_eq!(config.port, 18080);
        assert_eq!(config.database_max_connections, 3);
        assert!(!config.run_migrations);
        assert_eq!(config.migrations_dir, PathBuf::from("./db/migrations"));
    }

    #[test]
    fn zero_database_connections_is_rejected() {
        let error = Config::from_source(source(&[
            (
                "DATABASE_URL",
                "postgres://postgres@127.0.0.1:5432/ai_company",
            ),
            ("DATABASE_MAX_CONNECTIONS", "0"),
        ]))
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("DATABASE_MAX_CONNECTIONS must be at least 1"));
    }
}
