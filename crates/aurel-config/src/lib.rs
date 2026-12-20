//! Configuration and OS path handling for AUREL.
//!
//! Settings live in a TOML file under the OS user config directory. Missing
//! files load the documented defaults; invalid files fail loudly and are never
//! silently replaced by defaults. Environment variables hold secrets such as
//! API keys and are never written into the config file.

use aurel_protocol::{DefaultPolicy, ExecutionMode};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_DIR_ENV: &str = "AUREL_CONFIG_DIR";
pub const DATA_DIR_ENV: &str = "AUREL_DATA_DIR";
pub const KNOWN_THEMES: [&str; 3] = ["obsidian", "graphite", "ivory"];

/// Errors from loading, validating or saving configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("could not determine the OS config or data directory; set {CONFIG_DIR_ENV} and {DATA_DIR_ENV}")]
    NoConfigDir,
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid TOML in {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("invalid configuration: {}", .0.join("; "))]
    Validation(Vec<String>),
    #[error("could not serialize configuration: {0}")]
    Serialize(String),
}

/// Conventional locations used by AUREL. Environment overrides exist for
/// portable installs and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AurelPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl AurelPaths {
    /// Resolve paths for the current user. `AUREL_CONFIG_DIR` and
    /// `AUREL_DATA_DIR` override the OS defaults when set and non-empty.
    pub fn discover() -> Result<Self, ConfigError> {
        let config_dir = match non_empty_env(CONFIG_DIR_ENV) {
            Some(value) => PathBuf::from(value),
            None => dirs::config_dir()
                .ok_or(ConfigError::NoConfigDir)?
                .join("aurel"),
        };
        let data_dir = match non_empty_env(DATA_DIR_ENV) {
            Some(value) => PathBuf::from(value),
            None => dirs::data_local_dir()
                .ok_or(ConfigError::NoConfigDir)?
                .join("aurel"),
        };
        Ok(Self {
            config_dir,
            data_dir,
        })
    }

    /// Explicit paths, useful for tests and embedded use.
    pub fn custom(config_dir: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            data_dir: data_dir.into(),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("aurel.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn log_file(&self) -> PathBuf {
        self.logs_dir().join("aurel.log")
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// General product defaults.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    pub default_provider: String,
    pub default_model: String,
    pub theme: String,
    pub execution_mode: ExecutionMode,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_provider: "ollama".into(),
            default_model: "qwen2.5-coder".into(),
            theme: "obsidian".into(),
            execution_mode: ExecutionMode::Approval,
        }
    }
}

/// Context assembly settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    pub max_context_ratio: f64,
    pub indexing: bool,
    pub persistent_memory: bool,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_context_ratio: 0.75,
            indexing: true,
            persistent_memory: true,
        }
    }
}

/// Hard execution limits.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionConfig {
    pub max_iterations: u32,
    pub command_timeout_seconds: u64,
    pub max_output_bytes: usize,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            max_iterations: 12,
            command_timeout_seconds: 120,
            max_output_bytes: 65_536,
        }
    }
}

/// Permission boundary policy. Default-deny means nothing runs without an
/// approval, a session/project grant, or an explicit auto-mode opt-in.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    pub default_policy: DefaultPolicy,
    pub allow_network: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            default_policy: DefaultPolicy::Ask,
            allow_network: false,
        }
    }
}

/// Verification settings. Phases 1 and 2 use `enabled` for response checks;
/// independent review arrives with the verification engine.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct VerificationConfig {
    pub enabled: bool,
    pub independent_review: bool,
}

impl Default for VerificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            independent_review: false,
        }
    }
}

/// Provider endpoints and explicitly asserted capabilities.
///
/// OpenAI-compatible endpoints do not expose model capabilities. AUREL never
/// assumes tool calling works there: set `*_tool_calling = true` only when your
/// endpoint and model really support it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ProvidersConfig {
    pub ollama_host: String,
    pub openai_base_url: String,
    pub openai_tool_calling: bool,
    pub openai_context_window: Option<u64>,
    pub openai_compatible_base_url: String,
    pub openai_compatible_tool_calling: bool,
    pub openai_compatible_context_window: Option<u64>,
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            ollama_host: "http://localhost:11434".into(),
            openai_base_url: "https://api.openai.com/v1".into(),
            openai_tool_calling: false,
            openai_context_window: None,
            openai_compatible_base_url: String::new(),
            openai_compatible_tool_calling: false,
            openai_compatible_context_window: None,
        }
    }
}

/// Complete AUREL configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub context: ContextConfig,
    pub execution: ExecutionConfig,
    pub security: SecurityConfig,
    pub verification: VerificationConfig,
    pub providers: ProvidersConfig,
}

impl AppConfig {
    /// Build a default configuration (used when no config file exists yet).
    pub fn defaults() -> Self {
        Self::default()
    }

    /// Validate every field and return all problems at once.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut errors = Vec::new();
        let g = &self.general;

        if g.default_provider.trim().is_empty() {
            errors.push("general.default_provider must not be empty".into());
        } else if !g
            .default_provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            errors.push(format!(
                "general.default_provider '{}' may contain only letters, digits, '-' and '_'",
                g.default_provider
            ));
        }
        if g.default_model.trim().is_empty() {
            errors.push("general.default_model must not be empty".into());
        }
        if g.default_model.chars().any(char::is_whitespace) {
            errors.push("general.default_model must not contain whitespace".into());
        }
        if !KNOWN_THEMES.contains(&g.theme.as_str()) {
            errors.push(format!(
                "general.theme '{}' is unknown (known themes: {})",
                g.theme,
                KNOWN_THEMES.join(", ")
            ));
        }

        let c = &self.context;
        if !c.max_context_ratio.is_finite()
            || c.max_context_ratio < 0.10
            || c.max_context_ratio > 0.95
        {
            errors.push("context.max_context_ratio must be between 0.10 and 0.95".into());
        }

        let e = &self.execution;
        if !(1..=100).contains(&e.max_iterations) {
            errors.push("execution.max_iterations must be between 1 and 100".into());
        }
        if !(1..=3600).contains(&e.command_timeout_seconds) {
            errors.push("execution.command_timeout_seconds must be between 1 and 3600".into());
        }
        if !(1024..=104_857_600).contains(&e.max_output_bytes) {
            errors.push("execution.max_output_bytes must be between 1024 and 104857600".into());
        }

        let p = &self.providers;
        if let Err(reason) = validate_http_url(&p.ollama_host) {
            errors.push(format!("providers.ollama_host is invalid: {reason}"));
        }
        if let Err(reason) = validate_http_url(&p.openai_base_url) {
            errors.push(format!("providers.openai_base_url is invalid: {reason}"));
        }
        if !p.openai_compatible_base_url.trim().is_empty() {
            if let Err(reason) = validate_http_url(&p.openai_compatible_base_url) {
                errors.push(format!(
                    "providers.openai_compatible_base_url is invalid: {reason}"
                ));
            }
        }
        for (name, value) in [
            ("providers.openai_context_window", p.openai_context_window),
            (
                "providers.openai_compatible_context_window",
                p.openai_compatible_context_window,
            ),
        ] {
            if matches!(value, Some(0)) {
                errors.push(format!("{name} must be greater than zero when set"));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Validation(errors))
        }
    }

    /// Load from `path`. A missing file yields defaults. Existing files with
    /// syntax errors, unknown keys or invalid values are reported as errors.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let config = Self::default();
                config.validate()?;
                return Ok(config);
            }
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let config: Self = toml::from_str(&text).map_err(|err| ConfigError::Parse {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Validate, then write the config as pretty TOML. On Unix the rename is
    /// atomic; Windows replaces the destination explicitly.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let rendered = self.to_toml()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let tmp = temp_path_for(path);
        fs::write(&tmp, &rendered).map_err(|source| ConfigError::Write {
            path: tmp.clone(),
            source,
        })?;
        #[cfg(windows)]
        if path.exists() {
            fs::remove_file(path).map_err(|source| ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })?;
        }
        fs::rename(&tmp, path).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Serialize with a short header comment. Secrets are never part of config.
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        let body =
            toml::to_string_pretty(self).map_err(|err| ConfigError::Serialize(err.to_string()))?;
        Ok(format!(
            "# AUREL configuration\n# Secrets (API keys) belong in environment variables, not this file.\n\n{body}"
        ))
    }
}

/// Create a default config file only when none exists. Returns `true` when a
/// file was written and `false` when an existing file was left untouched.
pub fn init_default_config(path: &Path) -> Result<bool, ConfigError> {
    if path.exists() {
        return Ok(false);
    }
    AppConfig::default().save(path)?;
    Ok(true)
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

fn validate_http_url(value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("must not be empty".into());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("must not contain whitespace".into());
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| "must start with http:// or https://".to_string())?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err("must include a host".into());
    }
    if authority.starts_with(':') {
        return Err("must include a host before the port".into());
    }
    Ok(())
}

impl fmt::Display for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_toml().unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_product_contract() {
        let c = AppConfig::defaults();
        assert_eq!(c.general.default_provider, "ollama");
        assert_eq!(c.general.default_model, "qwen2.5-coder");
        assert_eq!(c.general.theme, "obsidian");
        assert_eq!(c.general.execution_mode, ExecutionMode::Approval);
        assert_eq!(c.context.max_context_ratio, 0.75);
        assert!(c.context.indexing);
        assert!(c.context.persistent_memory);
        assert_eq!(c.execution.max_iterations, 12);
        assert_eq!(c.execution.command_timeout_seconds, 120);
        assert_eq!(c.execution.max_output_bytes, 65_536);
        assert_eq!(c.security.default_policy, DefaultPolicy::Ask);
        assert!(!c.security.allow_network);
        assert!(c.verification.enabled);
        assert!(!c.verification.independent_review);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.toml");
        let c = AppConfig::load(&path).unwrap();
        assert_eq!(c, AppConfig::defaults());
        assert!(!path.exists());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let mut c = AppConfig::defaults();
        c.general.default_model = "llama3.2".into();
        c.general.theme = "graphite".into();
        c.execution.max_iterations = 7;
        c.context.max_context_ratio = 0.6;
        c.security.allow_network = true;
        c.save(&path).unwrap();
        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(loaded, c);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("AUREL configuration"));
        assert!(text.contains("default_provider = \"ollama\""));
    }

    #[test]
    fn init_never_overwrites_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(init_default_config(&path).unwrap());
        fs::write(&path, "# user edited\n").unwrap();
        assert!(!init_default_config(&path).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "# user edited\n");
    }

    #[test]
    fn partial_toml_uses_defaults_for_missing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[general]\ndefault_model = \"my-model\"\n\n[security]\nallow_network = true\n",
        )
        .unwrap();
        let c = AppConfig::load(&path).unwrap();
        assert_eq!(c.general.default_model, "my-model");
        assert_eq!(c.general.default_provider, "ollama");
        assert_eq!(c.general.execution_mode, ExecutionMode::Approval);
        assert!(c.security.allow_network);
        assert_eq!(c.execution.max_iterations, 12);
    }

    #[test]
    fn unknown_keys_are_rejected_not_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[general]\nmodel = \"typo\"\n").unwrap();
        let err = AppConfig::load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn invalid_values_fail_validation() {
        let mut c = AppConfig::defaults();
        c.context.max_context_ratio = 1.5;
        c.execution.max_iterations = 0;
        c.execution.command_timeout_seconds = 0;
        c.execution.max_output_bytes = 10;
        c.general.theme = "neon".into();
        c.providers.ollama_host = "ftp://localhost".into();
        c.providers.openai_context_window = Some(0);
        let err = c.validate().unwrap_err();
        let text = err.to_string();
        assert!(text.contains("max_context_ratio"));
        assert!(text.contains("max_iterations"));
        assert!(text.contains("command_timeout_seconds"));
        assert!(text.contains("max_output_bytes"));
        assert!(text.contains("theme"));
        assert!(text.contains("ollama_host"));
        assert!(text.contains("openai_context_window"));
    }

    #[test]
    fn invalid_toml_enum_is_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[general]\nexecution_mode = \"yolo\"\n").unwrap();
        assert!(matches!(
            AppConfig::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn empty_custom_base_url_is_allowed() {
        let c = AppConfig::defaults();
        assert!(c.providers.openai_compatible_base_url.is_empty());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn paths_have_platform_conventional_names() {
        let paths = AurelPaths::custom("/tmp/cfg", "/tmp/data");
        assert_eq!(paths.config_file(), PathBuf::from("/tmp/cfg/config.toml"));
        assert_eq!(paths.database_file(), PathBuf::from("/tmp/data/aurel.db"));
        assert_eq!(paths.log_file(), PathBuf::from("/tmp/data/logs/aurel.log"));
    }
}
