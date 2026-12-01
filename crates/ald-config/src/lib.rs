//! Runtime environment loading.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeploymentMode {
    Prototype,
    ResearchGrade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEnvironment {
    pub deployment_mode: DeploymentMode,
    pub evidence_dir: String,
    pub database_path: String,
    pub log_level: LogLevel,
}

/// # Errors
///
/// Returns an error when a value is malformed, or a direct secret value is supplied instead of a `*_FILE` path.
pub fn load_runtime_environment(
    source: &HashMap<String, String, impl std::hash::BuildHasher>,
) -> Result<RuntimeEnvironment, ConfigError> {
    for forbidden in [
        "ALD_RUN_SIGNER_SEEDS_JSON",
        "ALD_BASE_RPC_URL",
        "ALD_ANCHOR_KEY",
    ] {
        if source.contains_key(forbidden) {
            return Err(ConfigError::Invalid(format!(
                "{forbidden} is a direct secret value; use fort run --mode files"
            )));
        }
    }
    let deployment_mode = match source
        .get("ALD_DEPLOYMENT_MODE")
        .map_or("prototype", String::as_str)
    {
        "prototype" => DeploymentMode::Prototype,
        "research-grade" => DeploymentMode::ResearchGrade,
        other => {
            return Err(ConfigError::Invalid(format!(
                "ALD_DEPLOYMENT_MODE must be one of: prototype, research-grade (got {other})"
            )));
        }
    };
    let log_level = match source.get("ALD_LOG_LEVEL").map_or("info", String::as_str) {
        "debug" => LogLevel::Debug,
        "info" => LogLevel::Info,
        "warn" => LogLevel::Warn,
        "error" => LogLevel::Error,
        other => {
            return Err(ConfigError::Invalid(format!(
                "ALD_LOG_LEVEL must be one of: debug, info, warn, error (got {other})"
            )));
        }
    };
    Ok(RuntimeEnvironment {
        deployment_mode,
        evidence_dir: source
            .get("ALD_EVIDENCE_DIR")
            .cloned()
            .unwrap_or_else(|| "./evidence".to_string()),
        database_path: source
            .get("ALD_DATABASE_PATH")
            .cloned()
            .unwrap_or_else(|| "./evidence/evidence.sqlite".to_string()),
        log_level,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let env = load_runtime_environment(&HashMap::new()).unwrap();
        assert_eq!(env.deployment_mode, DeploymentMode::Prototype);
        assert_eq!(env.evidence_dir, "./evidence");
        assert_eq!(env.log_level, LogLevel::Info);
    }

    #[test]
    fn rejects_direct_secrets() {
        let mut m = HashMap::new();
        m.insert("ALD_ANCHOR_KEY".to_string(), "x".to_string());
        assert!(load_runtime_environment(&m).is_err());
    }
}
