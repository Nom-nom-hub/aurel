//! Provider registry: builds adapters from configuration and environment
//! without ever switching providers or storing secrets in the config file.

use crate::ollama::OllamaProvider;
use crate::openai::{OpenAiConfig, OpenAiProvider};
use aurel_config::AppConfig;
use aurel_protocol::Provider;
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
pub const OPENAI_BASE_URL_ENV: &str = "OPENAI_BASE_URL";
pub const OLLAMA_HOST_ENV: &str = "OLLAMA_HOST";
pub const AUREL_BASE_URL_ENV: &str = "AUREL_BASE_URL";
pub const AUREL_API_KEY_ENV: &str = "AUREL_API_KEY";

/// Availability of a provider in this build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderAvailability {
    Available,
    /// Known provider, but required credentials are missing.
    MissingAuth,
    /// Known provider, but endpoint configuration is missing or invalid.
    Misconfigured,
    /// Named on the roadmap; not implemented in this build.
    Planned,
}

impl ProviderAvailability {
    pub fn label(&self) -> &'static str {
        match self {
            ProviderAvailability::Available => "available",
            ProviderAvailability::MissingAuth => "missing auth",
            ProviderAvailability::Misconfigured => "misconfigured",
            ProviderAvailability::Planned => "planned",
        }
    }
}

/// Public description of a provider for `aurel providers` and `doctor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub id: String,
    pub display_name: String,
    pub availability: ProviderAvailability,
    pub endpoint: Option<String>,
    pub auth: String,
    pub note: String,
}

impl ProviderStatus {
    pub fn is_available(&self) -> bool {
        self.availability == ProviderAvailability::Available
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RegistryError {
    #[error("provider '{id}' is not available: {reason}")]
    Unavailable { id: String, reason: String },
}

/// Holds the providers that can be selected for this process. Planned
/// providers are listed as statuses but have no selectable adapter.
pub struct ProviderRegistry {
    providers: BTreeMap<String, Arc<dyn Provider>>,
    statuses: BTreeMap<String, ProviderStatus>,
}

/// Process environment values used to construct providers. Kept separate so
/// tests are deterministic and independent of the host environment.
#[derive(Clone, Debug, Default)]
struct RegistryEnv {
    ollama_host: Option<String>,
    openai_base_url: Option<String>,
    openai_api_key: Option<String>,
    compatible_base_url: Option<String>,
    compatible_api_key: Option<String>,
}

impl RegistryEnv {
    fn from_process() -> Self {
        Self {
            ollama_host: env_non_empty(OLLAMA_HOST_ENV),
            openai_base_url: env_non_empty(OPENAI_BASE_URL_ENV),
            openai_api_key: env_non_empty(OPENAI_API_KEY_ENV),
            compatible_base_url: env_non_empty(AUREL_BASE_URL_ENV),
            compatible_api_key: env_non_empty(AUREL_API_KEY_ENV),
        }
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

impl ProviderRegistry {
    /// Build the registry from config plus process environment overrides.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::from_config_with_env(config, RegistryEnv::from_process())
    }

    fn from_config_with_env(config: &AppConfig, env: RegistryEnv) -> Self {
        let mut registry = Self {
            providers: BTreeMap::new(),
            statuses: BTreeMap::new(),
        };

        // Ollama: local-first, no API key.
        let ollama_host = env
            .ollama_host
            .unwrap_or_else(|| config.providers.ollama_host.clone());
        let ollama = OllamaProvider::new(ollama_host.clone());
        registry.providers.insert("ollama".into(), Arc::new(ollama));
        registry.statuses.insert(
            "ollama".into(),
            ProviderStatus {
                id: "ollama".into(),
                display_name: "Ollama".into(),
                availability: ProviderAvailability::Available,
                endpoint: Some(ollama_host),
                auth: "none (local)".into(),
                note: format!("endpoint: config providers.ollama_host or {OLLAMA_HOST_ENV}"),
            },
        );

        // Official OpenAI.
        let openai_base = env
            .openai_base_url
            .clone()
            .unwrap_or_else(|| config.providers.openai_base_url.clone());
        let openai_key = env.openai_api_key.clone();
        let openai_config = OpenAiConfig::new("openai", "OpenAI", openai_base.clone())
            .with_api_key(openai_key.clone())
            .with_auth_required(true, OPENAI_API_KEY_ENV)
            .with_tool_calling(config.providers.openai_tool_calling)
            .with_context_window(config.providers.openai_context_window)
            .with_include_usage(true);
        if openai_key.is_some() {
            registry.providers.insert(
                "openai".into(),
                Arc::new(OpenAiProvider::new(openai_config)),
            );
            registry.statuses.insert(
                "openai".into(),
                ProviderStatus {
                    id: "openai".into(),
                    display_name: "OpenAI".into(),
                    availability: ProviderAvailability::Available,
                    endpoint: Some(openai_base),
                    auth: format!("{OPENAI_API_KEY_ENV} is set"),
                    note: format!(
                        "tools: {} (set providers.openai_tool_calling); usage via stream_options",
                        yes_no(config.providers.openai_tool_calling)
                    ),
                },
            );
        } else {
            registry.statuses.insert(
                "openai".into(),
                ProviderStatus {
                    id: "openai".into(),
                    display_name: "OpenAI".into(),
                    availability: ProviderAvailability::MissingAuth,
                    endpoint: Some(openai_base),
                    auth: format!("{OPENAI_API_KEY_ENV} is not set"),
                    note: format!("set {OPENAI_API_KEY_ENV} to enable this provider"),
                },
            );
        }

        // Generic OpenAI-compatible endpoint. Keys are optional because local
        // servers often run without authentication.
        let compatible_base = env.compatible_base_url.or_else(|| {
            let configured = config.providers.openai_compatible_base_url.trim();
            if configured.is_empty() {
                None
            } else {
                Some(configured.to_string())
            }
        });
        match compatible_base {
            None => {
                registry.statuses.insert(
                    "openai-compatible".into(),
                    ProviderStatus {
                        id: "openai-compatible".into(),
                        display_name: "OpenAI-compatible endpoint".into(),
                        availability: ProviderAvailability::Misconfigured,
                        endpoint: None,
                        auth: format!("optional {AUREL_API_KEY_ENV}"),
                        note: format!(
                            "set {AUREL_BASE_URL_ENV} or providers.openai_compatible_base_url"
                        ),
                    },
                );
            }
            Some(base) => {
                let config_oa = OpenAiConfig::new(
                    "openai-compatible",
                    "OpenAI-compatible endpoint",
                    base.clone(),
                )
                .with_api_key(env.compatible_api_key.clone())
                .with_auth_required(false, AUREL_API_KEY_ENV)
                .with_tool_calling(config.providers.openai_compatible_tool_calling)
                .with_context_window(config.providers.openai_compatible_context_window)
                .with_include_usage(false);
                registry.providers.insert(
                    "openai-compatible".into(),
                    Arc::new(OpenAiProvider::new(config_oa)),
                );
                registry.statuses.insert(
                    "openai-compatible".into(),
                    ProviderStatus {
                        id: "openai-compatible".into(),
                        display_name: "OpenAI-compatible endpoint".into(),
                        availability: ProviderAvailability::Available,
                        endpoint: Some(base),
                        auth: if env.compatible_api_key.is_some() {
                            format!("{AUREL_API_KEY_ENV} is set")
                        } else {
                            format!("no key (optional {AUREL_API_KEY_ENV})")
                        },
                        note: format!(
                            "tools: {} (set providers.openai_compatible_tool_calling); capabilities are not discoverable",
                            yes_no(config.providers.openai_compatible_tool_calling)
                        ),
                    },
                );
            }
        }

        // Providers planned for later phases are listed honestly.
        for (id, name, note) in [
            ("anthropic", "Anthropic", "adapter arrives in a later phase"),
            ("gemini", "Gemini", "adapter arrives in a later phase"),
            (
                "openrouter",
                "OpenRouter",
                "use openai-compatible with AUREL_BASE_URL until the dedicated adapter arrives",
            ),
        ] {
            registry.statuses.insert(
                id.into(),
                ProviderStatus {
                    id: id.into(),
                    display_name: name.into(),
                    availability: ProviderAvailability::Planned,
                    endpoint: None,
                    auth: "not available in this build".into(),
                    note: note.into(),
                },
            );
        }

        registry
    }

    /// Register an additional provider (used by tests and future adapters).
    /// A registered provider is available under its own `id()`.
    pub fn register(&mut self, provider: Arc<dyn Provider>) {
        let id = provider.id().to_string();
        self.statuses.insert(
            id.clone(),
            ProviderStatus {
                id: id.clone(),
                display_name: provider.display_name().to_string(),
                availability: ProviderAvailability::Available,
                endpoint: None,
                auth: "custom registration".into(),
                note: "registered at runtime".into(),
            },
        );
        self.providers.insert(id, provider);
    }

    /// Return the provider with this exact id or an explanatory error. There is
    /// no fallback to another provider.
    pub fn provider(&self, id: &str) -> Result<Arc<dyn Provider>, RegistryError> {
        if let Some(provider) = self.providers.get(id) {
            return Ok(provider.clone());
        }
        let reason = self
            .statuses
            .get(id)
            .map(|status| format!("{}: {}", status.availability.label(), status.note))
            .unwrap_or_else(|| {
                format!(
                    "unknown provider; available: {}",
                    self.providers
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
        Err(RegistryError::Unavailable {
            id: id.to_string(),
            reason,
        })
    }

    pub fn is_available(&self, id: &str) -> bool {
        self.providers.contains_key(id)
    }

    pub fn available_ids(&self) -> Vec<String> {
        self.providers.keys().cloned().collect()
    }

    pub fn status(&self, id: &str) -> Option<&ProviderStatus> {
        self.statuses.get(id)
    }

    /// All providers in stable id order: available and planned alike.
    pub fn statuses(&self) -> Vec<ProviderStatus> {
        self.statuses.values().cloned().collect()
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "enabled"
    } else {
        "disabled (capability not assumed)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockProvider;

    fn env_clear() -> RegistryEnv {
        RegistryEnv::default()
    }

    #[test]
    fn default_config_exposes_ollama_and_reports_missing_openai_auth() {
        let config = AppConfig::defaults();
        let registry = ProviderRegistry::from_config_with_env(&config, env_clear());
        assert!(registry.is_available("ollama"));
        assert!(!registry.is_available("openai"));
        assert!(!registry.is_available("openai-compatible"));
        let statuses = registry.statuses();
        let ids: Vec<&str> = statuses.iter().map(|s| s.id.as_str()).collect();
        for expected in [
            "anthropic",
            "gemini",
            "ollama",
            "openai",
            "openai-compatible",
            "openrouter",
        ] {
            assert!(
                ids.contains(&expected),
                "missing provider status {expected}"
            );
        }
        assert_eq!(
            registry.status("openai").unwrap().availability,
            ProviderAvailability::MissingAuth
        );
        assert_eq!(
            registry.status("openai-compatible").unwrap().availability,
            ProviderAvailability::Misconfigured
        );
        assert_eq!(
            registry.status("anthropic").unwrap().availability,
            ProviderAvailability::Planned
        );
        let ollama = registry.status("ollama").unwrap();
        assert_eq!(ollama.endpoint.as_deref(), Some("http://localhost:11434"));
    }

    #[test]
    fn configured_openai_becomes_available_without_leaking_key() {
        let config = AppConfig::defaults();
        let env = RegistryEnv {
            openai_api_key: Some("sk-test-secret".into()),
            openai_base_url: None,
            ..RegistryEnv::default()
        };
        let registry = ProviderRegistry::from_config_with_env(&config, env);
        assert!(registry.is_available("openai"));
        let status = registry.status("openai").unwrap();
        assert_eq!(status.availability, ProviderAvailability::Available);
        assert!(status.auth.contains("OPENAI_API_KEY is set"));
        assert!(!status.auth.contains("sk-test-secret"));
        assert!(!status.note.contains("sk-test-secret"));
    }

    #[test]
    fn compatible_endpoint_is_available_without_key_and_honors_env_override() {
        let config = AppConfig::defaults();
        let env = RegistryEnv {
            compatible_base_url: Some("http://localhost:8080/v1".into()),
            ..RegistryEnv::default()
        };
        let registry = ProviderRegistry::from_config_with_env(&config, env);
        assert!(registry.is_available("openai-compatible"));
        assert_eq!(
            registry
                .status("openai-compatible")
                .unwrap()
                .endpoint
                .as_deref(),
            Some("http://localhost:8080/v1")
        );
        assert!(registry.provider("openai-compatible").is_ok());
    }

    #[test]
    fn unknown_or_unavailable_provider_never_falls_back() {
        let config = AppConfig::defaults();
        let registry = ProviderRegistry::from_config_with_env(&config, env_clear());
        let err = match registry.provider("openai") {
            Ok(_) => panic!("openai is missing auth"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("OPENAI_API_KEY"));
        let err = match registry.provider("does-not-exist") {
            Ok(_) => panic!("unknown provider must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("unknown provider"));
        assert!(err.to_string().contains("ollama"));
    }

    #[test]
    fn custom_registration_works() {
        let config = AppConfig::defaults();
        let mut registry = ProviderRegistry::from_config_with_env(&config, env_clear());
        registry.register(std::sync::Arc::new(MockProvider::single_model()));
        assert!(registry.is_available("mock"));
        assert_eq!(
            registry.provider("mock").unwrap().display_name(),
            "Mock (mock)"
        );
    }
}
