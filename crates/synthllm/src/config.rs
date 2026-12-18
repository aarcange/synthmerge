// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2025-2026  Red Hat, Inc.

use crate::gcp_auth;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    endpoints: Vec<EndpointConfig>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EndpointConfig {
    pub name: String,
    pub url: String,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default = "default_retries")]
    pub retries: u32,
    #[serde(default = "default_delay")]
    pub delay: u64,
    #[serde(default = "default_max_delay")]
    pub max_delay: u64,
    #[serde(default)]
    pub wait: u64,
    pub root_certificate_pem: Option<String>,
    pub api_key_file: Box<Option<String>>,
    pub x_api_key_file: Box<Option<String>>,
    pub gcp_service_account_file: Box<Option<String>>,
    #[serde(skip)]
    pub gcp_token_provider: Option<std::sync::Arc<gcp_auth::GcpTokenProvider>>,
    pub context: Option<EndpointContext>,
    pub json: Option<EndpointJson>,
    pub headers: Option<EndpointHeaders>,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub no_user_agent: bool,
    #[serde(default)]
    pub user_agent_suffix: Box<Option<String>>,
    pub read_timeout: Option<u64>,
    #[serde(flatten)]
    pub config: EndpointTypeConfig,
    #[serde(default)]
    pub fallbacks: Vec<EndpointConfig>,
}

fn default_timeout() -> u64 {
    3600000
}

fn default_retries() -> u32 {
    100
}

fn default_delay() -> u64 {
    10000
}

fn default_max_delay() -> u64 {
    600000
}

macro_rules! check_conflicting_context_fields {
    ($endpoint_context:expr, $variant_context:expr, $variant_name:expr, $endpoint_index:expr, $path:expr, $j:expr, $($field:ident),*) => {
        $(
            if $endpoint_context.$field.is_some() && $variant_context.$field.is_some() {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has conflicting context configuration in variant {} at index {}: {} is defined in both endpoint and variant",
                    $endpoint_index,
                    $path.display(),
                    $variant_name,
                    $j,
                    stringify!($field)
                ));
            }
        )*
    };
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub enum EndpointGrammar {
    Gbnf,
    Ebnf,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum EndpointTypeConfig {
    #[serde(rename = "openai")]
    OpenAI {
        variants: Option<Vec<EndpointVariants>>,
        #[serde(default)]
        no_chat: bool, // false: /v1/chat/completions true /v1/completions
        #[serde(default)]
        grammar: Option<EndpointGrammar>,
    },
    #[serde(rename = "anthropic")]
    Anthropic {
        variants: Option<Vec<EndpointVariants>>,
    },
    #[serde(rename = "patchpal")]
    Patchpal {
        #[serde(default)]
        telemetry: bool,
        #[serde(default = "default_n_beams")]
        n_beams: u32,
    },
}

fn default_n_beams() -> u32 {
    3
}

impl EndpointTypeConfig {
    /// Whether the protocol supports multi-turn conversations, that is
    /// whether a model answer can be stacked as an assistant turn and
    /// the exchange continued with another user message.
    ///
    /// Patchpal is a flat JSON-RPC protocol without conversation
    /// history, and the legacy OpenAI completions (`no_chat`) receive a
    /// single concatenated prompt, where a stacked assistant turn would
    /// be flattened into the prompt text: neither can be continued.
    pub fn supports_multi_turn(&self) -> bool {
        match self {
            EndpointTypeConfig::OpenAI { no_chat, .. } => !*no_chat,
            EndpointTypeConfig::Anthropic { .. } => true,
            EndpointTypeConfig::Patchpal { .. } => false,
        }
    }
}

impl EndpointConfig {
    /// Whether the endpoint supports multi-turn conversations, see
    /// [`EndpointTypeConfig::supports_multi_turn`].
    pub fn supports_multi_turn(&self) -> bool {
        self.config.supports_multi_turn()
    }

    /// The endpoint followed by its fallbacks, in the order they are
    /// meant to be tried.
    pub fn chain(&self) -> impl Iterator<Item = &EndpointConfig> {
        std::iter::once(self).chain(self.fallbacks.iter())
    }

    /// The variants of the endpoint, in configuration order.
    ///
    /// An endpoint that declares no variants has a single default one,
    /// so the iterator is never empty. `Config::load` rejects an empty
    /// `variants` list, but a directly deserialized `EndpointConfig`
    /// may still carry one: it is treated like an absent list.
    ///
    /// The declared variants are borrowed; only the implicit default
    /// one is owned.
    pub fn variants(&self) -> impl Iterator<Item = Cow<'_, EndpointVariants>> + '_ {
        let declared = match &self.config {
            EndpointTypeConfig::OpenAI { variants, .. }
            | EndpointTypeConfig::Anthropic { variants, .. } => variants.as_deref(),
            EndpointTypeConfig::Patchpal { .. } => None,
        };
        let declared = declared.filter(|variants| !variants.is_empty());
        let nr = declared.map_or(1, <[EndpointVariants]>::len);
        (0..nr).map(move |i| match declared {
            Some(variants) => Cow::Borrowed(&variants[i]),
            None => Cow::Owned(EndpointVariants::default()),
        })
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct EndpointVariants {
    pub name: Box<Option<String>>,
    pub context: Option<EndpointContext>,
    pub json: Option<EndpointJson>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EndpointContext {
    #[serde(default)]
    pub layout: Option<EndpointContextLayout>,
    #[serde(default)]
    pub no_diff: Option<bool>,
    #[serde(default)]
    pub no_training: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EndpointContextLayout {
    #[serde(default)]
    pub system_message: Vec<EndpointContextElement>,
    #[serde(default)]
    pub user_message: Vec<EndpointContextElement>,
}

impl Default for EndpointContextLayout {
    fn default() -> Self {
        EndpointContextLayout {
            system_message: vec![
                EndpointContextElement::Training,
                EndpointContextElement::Diff,
                EndpointContextElement::Prompt,
            ],
            user_message: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub enum EndpointContextElement {
    Prompt,
    Training,
    Diff,
}

// impl EndpointContextElement {
//     fn to_string(&self) -> &'static str {
//         match self {
//             EndpointContextElement::Prompt => "prompt",
//             EndpointContextElement::Training => "training",
//             EndpointContextElement::Diff => "diff",
//         }
//     }
//}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EndpointJson {
    #[serde(flatten)]
    pub json: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EndpointHeaders {
    #[serde(flatten)]
    pub headers: std::collections::HashMap<String, serde_json::Value>,
}

impl Config {
    const FORBIDDEN_CHARS: &str = "()|,#$[]";

    pub fn load(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        Self::load_from_str(&contents, path)
    }

    /// Parse and validate a configuration from a string.
    ///
    /// `path` is used only for diagnostics. Accepting a string lets
    /// integration tests run the exact same validation against embedded
    /// fixtures (e.g. the shipped `synthmerge.yaml`).
    pub fn load_from_str(contents: &str, path: &Path) -> Result<Self> {
        let mut config: Config = serde_yaml::from_str(contents)
            .with_context(|| format!("Failed to parse config file as YAML: {}", path.display()))?;

        if config.endpoints.is_empty() {
            return Err(anyhow::anyhow!(
                "No endpoints configured in config file: {}",
                path.display()
            ));
        }

        Self::initialize_primary(&mut config.endpoints);

        // Trim whitespace from endpoint
        Self::trim_endpoint_whitespace(&mut config.endpoints);

        // Check that each endpoint has required fields
        Self::check_endpoints(&config.endpoints, path)?;

        Self::check_seen_names(&config.endpoints, path)?;

        Self::initialize_gcp_token_providers(&mut config.endpoints, path)?;

        log::debug!("{:?}", config);

        Ok(config)
    }

    fn check_seen_names(endpoints: &[EndpointConfig], path: &Path) -> Result<()> {
        let mut seen_names = std::collections::HashSet::new();
        for (i, endpoint) in endpoints.iter().enumerate() {
            if !seen_names.insert(&endpoint.name) {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has duplicate name '{}'",
                    i,
                    path.display(),
                    endpoint.name
                ));
            }
            for (j, fallback) in endpoint.fallbacks.iter().enumerate() {
                if !seen_names.insert(&fallback.name) {
                    return Err(anyhow::anyhow!(
                        "Endpoint {} in config file {} has duplicate fallback name '{}' at index {}",
                        i,
                        path.display(),
                        fallback.name,
                        j
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_endpoints(endpoints: &[EndpointConfig], path: &Path) -> Result<()> {
        for (i, endpoint) in endpoints.iter().enumerate() {
            if endpoint.name.is_empty() {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has empty name",
                    i,
                    path.display()
                ));
            }
            if endpoint
                .name
                .chars()
                .any(|c| Self::FORBIDDEN_CHARS.contains(c))
            {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has invalid name '{}' contains {} chars",
                    i,
                    path.display(),
                    endpoint.name,
                    Self::FORBIDDEN_CHARS
                ));
            }
            if endpoint.url.is_empty() {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has empty url",
                    i,
                    path.display()
                ));
            }
            if endpoint.max_delay < endpoint.delay {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has max_delay ({}) less than delay ({})",
                    i,
                    path.display(),
                    endpoint.max_delay,
                    endpoint.delay
                ));
            }

            // Validate OpenAI endpoint configuration
            Self::validate_endpoint(endpoint, i, path)?;
            Self::check_endpoints(&endpoint.fallbacks, path)?;
        }
        Ok(())
    }

    fn initialize_primary(endpoints: &mut [EndpointConfig]) {
        let has_primary = endpoints
            .iter()
            .any(|e| e.primary || e.fallbacks.iter().any(|f| f.primary));
        if !has_primary {
            for endpoint in endpoints.iter_mut() {
                endpoint.primary = true;
                for fallback in endpoint.fallbacks.iter_mut() {
                    fallback.primary = true;
                }
            }
        }
    }

    fn initialize_gcp_token_providers(endpoints: &mut [EndpointConfig], path: &Path) -> Result<()> {
        for (i, endpoint) in endpoints.iter_mut().enumerate() {
            if endpoint.api_key_file.as_deref().is_some()
                && endpoint.gcp_service_account_file.as_deref().is_some()
            {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has both api_key_file and gcp_service_account_file set",
                    i,
                    path.display()
                ));
            }
            if let Some(gcp_service_account_file) = &*endpoint.gcp_service_account_file {
                endpoint.gcp_token_provider = Some(std::sync::Arc::new(
                    gcp_auth::GcpTokenProvider::from_file(gcp_service_account_file.clone()),
                ));
            }
            Self::initialize_gcp_token_providers(&mut endpoint.fallbacks, path)?;
        }
        Ok(())
    }

    fn trim_endpoint_whitespace(endpoints: &mut [EndpointConfig]) {
        for endpoint in endpoints {
            endpoint.name = endpoint.name.trim().to_string();
            endpoint.url = endpoint.url.trim().to_string();
            Self::trim_variants_whitespace(&mut endpoint.config);
            Self::trim_endpoint_whitespace(&mut endpoint.fallbacks);
        }
    }

    fn trim_variants_whitespace(config: &mut EndpointTypeConfig) {
        if let EndpointTypeConfig::OpenAI { variants, .. }
        | EndpointTypeConfig::Anthropic { variants, .. } = config
            && let Some(variant_list) = variants
        {
            for variant in variant_list {
                if let Some(variant) = &mut *variant.name {
                    *variant = variant.trim().to_string();
                }
            }
        }
    }

    fn validate_endpoint(endpoint: &EndpointConfig, index: usize, path: &Path) -> Result<()> {
        if endpoint.read_timeout.is_some()
            && !matches!(
                endpoint.config,
                EndpointTypeConfig::OpenAI { .. } | EndpointTypeConfig::Anthropic { .. }
            )
        {
            return Err(anyhow::anyhow!(
                "Endpoint {} in config file {} has read_timeout set but streaming is not supported for this endpoint type",
                index,
                path.display()
            ));
        }
        if endpoint.context.is_some()
            && matches!(endpoint.config, EndpointTypeConfig::Patchpal { .. })
        {
            return Err(anyhow::anyhow!(
                "Endpoint {} in config file {} has context set but context layout is not supported for patchpal endpoints",
                index,
                path.display()
            ));
        }
        if let EndpointTypeConfig::OpenAI { variants, .. }
        | EndpointTypeConfig::Anthropic { variants, .. } = &endpoint.config
        {
            // Check that all variant names are unique
            Self::validate_variants(variants, index, path, &endpoint.json, &endpoint.context)?;
        }
        Self::validate_fallbacks(&endpoint.fallbacks, index, path, endpoint.primary)?;
        Self::validate_headers(endpoint, index, path)?;
        Ok(())
    }

    fn validate_headers(endpoint: &EndpointConfig, index: usize, path: &Path) -> Result<()> {
        if endpoint.no_user_agent && endpoint.user_agent_suffix.as_deref().is_some() {
            return Err(anyhow::anyhow!(
                "Endpoint {} in config file {} has no_user_agent set to true but user_agent_suffix is also set",
                index,
                path.display()
            ));
        }
        if let Some(headers) = &endpoint.headers
            && !endpoint.no_user_agent
        {
            for key in headers.headers.keys() {
                if *key.to_lowercase() == reqwest::header::USER_AGENT {
                    return Err(anyhow::anyhow!(
                        "Endpoint {} in config file {} has header 'user-agent' set but no_user_agent is set to false",
                        index,
                        path.display()
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_fallbacks(
        fallbacks: &[EndpointConfig],
        endpoint_index: usize,
        path: &Path,
        endpoint_primary: bool,
    ) -> Result<()> {
        for (j, fallback) in fallbacks.iter().enumerate() {
            if !fallback.fallbacks.is_empty() {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has fallback '{}' at index {} with nested fallbacks",
                    endpoint_index,
                    path.display(),
                    fallback.name,
                    j
                ));
            }
            if fallback.primary != endpoint_primary {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has fallback '{}' at index {} with primary set to {} but endpoint primary is {}",
                    endpoint_index,
                    path.display(),
                    fallback.name,
                    j,
                    fallback.primary,
                    endpoint_primary
                ));
            }
        }
        Ok(())
    }

    fn validate_variants(
        variants_list: &Option<Vec<EndpointVariants>>,
        endpoint_index: usize,
        path: &Path,
        endpoint_json: &Option<EndpointJson>,
        endpoint_context: &Option<EndpointContext>,
    ) -> Result<()> {
        if let Some(variants_list) = variants_list {
            if variants_list.is_empty() {
                return Err(anyhow::anyhow!(
                    "Endpoint {} in config file {} has an empty variants list; omit variants to use the default variant",
                    endpoint_index,
                    path.display()
                ));
            }
            // Check that all variant names are unique
            let mut seen_variants = std::collections::HashSet::new();
            // Collect all keys from endpoint.json
            let mut seen_keys = std::collections::HashSet::new();
            if let Some(endpoint_json) = endpoint_json {
                for key in endpoint_json.json.keys() {
                    if !seen_keys.insert(key) {
                        return Err(anyhow::anyhow!(
                            "Endpoint {} in config file {} has duplicate key '{}' in endpoint.json",
                            endpoint_index,
                            path.display(),
                            key
                        ));
                    }
                }
            }
            for (j, variant) in variants_list.iter().enumerate() {
                let variant_name = if let Some(v) = &*variant.name {
                    v.to_string()
                } else {
                    "".to_string()
                };
                if variant_name
                    .chars()
                    .any(|c| Self::FORBIDDEN_CHARS.contains(c))
                {
                    return Err(anyhow::anyhow!(
                        "Endpoint {} in config file {} has invalid variant name '{}' at index {} contains {} chars",
                        endpoint_index,
                        path.display(),
                        variant_name,
                        j,
                        Self::FORBIDDEN_CHARS
                    ));
                }
                if !seen_variants.insert(variant_name) {
                    return Err(anyhow::anyhow!(
                        "Endpoint {} in config file {} has duplicate variant name '{}' at index {}",
                        endpoint_index,
                        path.display(),
                        variant.name.as_deref().unwrap_or(""),
                        j
                    ));
                }
                // Check for duplicate keys between endpoint.json and variant.json
                if let Some(variant_json) = &variant.json {
                    for key in variant_json.json.keys() {
                        if seen_keys.contains(key) {
                            return Err(anyhow::anyhow!(
                                "Endpoint {} in config file {} has duplicate key '{}' in variant {} at index {}",
                                endpoint_index,
                                path.display(),
                                key,
                                variant.name.clone().unwrap_or("\"\"".to_string()),
                                j
                            ));
                        }
                    }
                }
                // Check if endpoint_context.is_some() and variant.context.is_some(),
                // then a field can be Some only in either the endpoint.context or the
                // variant.context but not in both
                if let (Some(endpoint_context), Some(variant_context)) =
                    (&endpoint_context, &variant.context)
                {
                    check_conflicting_context_fields!(
                        endpoint_context,
                        variant_context,
                        variant.name.clone().unwrap_or("\"\"".to_string()),
                        endpoint_index,
                        path,
                        j,
                        layout,
                        no_diff,
                        no_training
                    );
                }
            }
        }
        Ok(())
    }

    pub fn get_all_endpoints(&self) -> &[EndpointConfig] {
        &self.endpoints
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(yaml: &str) -> EndpointConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn test_variants_iterator() {
        // An endpoint that declares no variants has a single default one.
        for yaml in [
            "name: e\nurl: u\ntype: openai\n",
            "name: e\nurl: u\ntype: anthropic\n",
            "name: e\nurl: u\ntype: patchpal\n",
        ] {
            let endpoint = make(yaml);
            let variants: Vec<_> = endpoint.variants().collect();
            assert_eq!(variants.len(), 1, "{yaml}");
            assert_eq!(variants[0].name.as_deref(), None);
        }

        // The declared variants are yielded in configuration order.
        let endpoint =
            make("name: e\nurl: u\ntype: openai\nvariants:\n  - name: first\n  - name: second\n");
        let names: Vec<String> = endpoint
            .variants()
            .map(|variant| variant.name.as_deref().unwrap_or("").to_string())
            .collect();
        assert_eq!(names, ["first", "second"]);

        // An empty list is rejected by Config::load, but a directly
        // deserialized endpoint must not yield zero variants.
        let endpoint = make("name: e\nurl: u\ntype: openai\nvariants: []\n");
        assert_eq!(endpoint.variants().count(), 1);
    }

    #[test]
    fn test_supports_multi_turn() {
        // Chat endpoints can stack an assistant turn and continue.
        for yaml in [
            "name: e\nurl: u\ntype: openai\n",
            "name: e\nurl: u\ntype: anthropic\n",
        ] {
            assert!(make(yaml).supports_multi_turn(), "{yaml}");
        }
        // Legacy completions and patchpal cannot.
        assert!(!make("name: e\nurl: u\ntype: openai\nno_chat: true\n").supports_multi_turn());
        assert!(!make("name: e\nurl: u\ntype: patchpal\n").supports_multi_turn());
        // The fallbacks are independent endpoints with their own protocol.
        let endpoint = make(
            "name: e\nurl: u\ntype: openai\nfallbacks:\n  - name: f\n    url: u\n    type: patchpal\n",
        );
        let chain: Vec<bool> = endpoint.chain().map(|e| e.supports_multi_turn()).collect();
        assert_eq!(chain, [true, false]);
    }

    #[test]
    fn test_config_loading_minimal() {
        // The full shipped example config is validated by the
        // synthmerge unit test in synthmerge/src/lib.rs
        // since that file belongs to the synthmerge crate. Here we only
        // check that Config::load_from_str accepts a minimal but complete
        // configuration and returns the parsed endpoints.
        let yaml = r#"
endpoints:
  - name: one
    url: https://example.com/v1
    type: openai
    variants:
      - name: v1
        json:
          temperature: 0.2
      - name: v2
        json:
          temperature: 0.7
  - name: two
    url: https://example.com/anthropic
    type: anthropic
  - name: three
    url: https://example.com/patchpal
    type: patchpal
    n_beams: 5
"#;
        let config = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap();
        assert_eq!(config.endpoints.len(), 3);
        assert_eq!(config.endpoints[0].name, "one");
        assert_eq!(config.endpoints[1].name, "two");
        assert_eq!(config.endpoints[2].name, "three");
        assert!(config.endpoints.iter().all(|e| e.primary));
        match &config.endpoints[0].config {
            EndpointTypeConfig::OpenAI { variants, .. } => {
                let variants = variants.as_ref().unwrap();
                assert_eq!(variants.len(), 2);
                assert_eq!(variants[0].name.as_deref(), Some("v1"));
                assert_eq!(variants[1].name.as_deref(), Some("v2"));
            }
            _ => panic!("expected OpenAI endpoint"),
        }
        match &config.endpoints[2].config {
            EndpointTypeConfig::Patchpal { n_beams, .. } => assert_eq!(*n_beams, 5),
            _ => panic!("expected Patchpal endpoint"),
        }
    }

    #[test]
    fn test_config_loading_empty_endpoints() {
        let yaml = "endpoints: []\n";
        let err = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap_err();
        assert!(err.to_string().contains("No endpoints configured"));
    }

    #[test]
    fn test_config_loading_duplicate_name() {
        let yaml = r#"
endpoints:
  - name: dup
    url: https://example.com/1
    type: openai
  - name: dup
    url: https://example.com/2
    type: openai
"#;
        let err = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap_err();
        assert!(err.to_string().contains("duplicate name"));
    }

    #[test]
    fn test_config_loading_bad_delay() {
        let yaml = r#"
endpoints:
  - name: bad
    url: https://example.com
    type: openai
    delay: 10000
    max_delay: 100
"#;
        let err = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap_err();
        assert!(err.to_string().contains("max_delay"));
    }

    #[test]
    fn test_config_loading_forbidden_chars_in_name() {
        let yaml = r#"
endpoints:
  - name: "bad (name)"
    url: https://example.com
    type: openai
"#;
        let err = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap_err();
        assert!(err.to_string().contains("invalid name"));
    }

    #[test]
    fn test_config_loading_fallbacks() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    fallbacks:
      - name: fallback one
        url: https://example.com/1
        type: openai
      - name: fallback two
        url: https://example.com/2
        type: openai
"#;
        let config = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap();
        assert_eq!(config.endpoints.len(), 1);
        let fallbacks = &config.endpoints[0].fallbacks;
        assert_eq!(fallbacks.len(), 2);
        assert_eq!(fallbacks[0].name, "fallback one");
        assert_eq!(fallbacks[1].name, "fallback two");
        assert!(fallbacks.iter().all(|f| f.primary));
    }

    #[test]
    fn test_stream_json_accepted() {
        // stream in the endpoint json is accepted: it is set by the
        // user through the json field.
        let endpoint = make(
            r#"
name: test
url: https://example.com
type: openai
json:
  stream: true
"#,
        );
        assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_ok());

        // stream in a variant json is accepted too.
        let endpoint = make(
            r#"
name: test
url: https://example.com
type: openai
variants:
  - name: v1
    json:
      stream: true
"#,
        );
        assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_ok());

        // stream in the endpoint json is accepted for anthropic as well.
        let endpoint = make(
            r#"
name: test
url: https://example.com
type: anthropic
json:
  stream: true
"#,
        );
        assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_ok());
    }

    #[test]
    fn test_stream_options_json_accepted() {
        // stream_options in the endpoint json is accepted: it is set
        // by the user through the json field.
        let endpoint = make(
            r#"
name: test
url: https://example.com
type: openai
json:
  stream: true
  stream_options:
    include_usage: true
"#,
        );
        assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_ok());

        // stream_options in a variant json is accepted too.
        let endpoint = make(
            r#"
name: test
url: https://example.com
type: openai
variants:
  - name: v1
    json:
      stream: true
      stream_options:
        include_usage: true
"#,
        );
        assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_ok());
    }

    #[test]
    fn test_read_timeout_requires_streaming_capable_type() {
        // read_timeout is accepted for openai and anthropic endpoints.
        for type_ in ["openai", "anthropic"] {
            let endpoint = make(&format!(
                r#"
name: test
url: https://example.com
type: {type_}
read_timeout: 1000
json:
  stream: true
"#
            ));
            assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_ok());
        }

        // read_timeout is rejected for endpoint types that do not
        // support streaming.
        let endpoint = make(
            r#"
name: test
url: https://example.com
type: patchpal
read_timeout: 1000
"#,
        );
        assert!(Config::validate_endpoint(&endpoint, 0, Path::new("test.yaml")).is_err());
    }

    #[test]
    fn test_context_rejected_for_patchpal() {
        // no_diff in context
        let yaml = r#"
endpoints:
  - name: test
    url: https://example.com
    type: patchpal
    context:
      no_diff: true
"#;
        let err = load_err(yaml);
        assert!(
            err.to_string()
                .contains("context layout is not supported for patchpal"),
            "{err}"
        );

        // layout in context
        let yaml = r#"
endpoints:
  - name: test
    url: https://example.com
    type: patchpal
    context:
      layout:
        system_message: [prompt]
        user_message: [training, diff]
"#;
        let err = load_err(yaml);
        assert!(
            err.to_string()
                .contains("context layout is not supported for patchpal"),
            "{err}"
        );

        // no_training in context
        let yaml = r#"
endpoints:
  - name: test
    url: https://example.com
    type: patchpal
    context:
      no_training: true
"#;
        let err = load_err(yaml);
        assert!(
            err.to_string()
                .contains("context layout is not supported for patchpal"),
            "{err}"
        );
    }

    fn load_err(yaml: &str) -> anyhow::Error {
        Config::load_from_str(yaml, Path::new("config.yaml")).expect_err("config must fail")
    }

    #[test]
    fn test_config_loading_complete_example() {
        let yaml = r#"
endpoints:
  - name: openai
    url: https://example.com/v1/chat/completions
    type: openai
    primary: true
    headers:
      x-custom: "yes"
    json:
      model: example
      temperature: 0.2
    context:
      no_diff: true
    variants:
      - name: fast
        json:
          top_p: 0.9
      - name: thorough
        context:
          no_training: true
    fallbacks:
      - name: fallback
        url: https://example.com/v1/chat/completions
        type: openai
        primary: true
  - name: anthropic
    url: https://example.com/v1/messages
    type: anthropic
    x_api_key_file: "~/.keys/anthropic.api-key"
    json:
      max_tokens: 1024
    headers:
      anthropic-version: "2023-06-01"
  - name: patchpal
    url: https://example.com/v1
    type: patchpal
    n_beams: 5
"#;
        let config = Config::load_from_str(yaml, Path::new("config.yaml")).unwrap();
        let endpoints = config.get_all_endpoints();
        assert_eq!(endpoints.len(), 3);

        assert_eq!(endpoints[0].name, "openai");
        assert!(endpoints[0].primary);
        assert_eq!(endpoints[0].fallbacks.len(), 1);
        assert_eq!(endpoints[0].fallbacks[0].name, "fallback");
        assert!(endpoints[0].fallbacks[0].primary);
        match &endpoints[0].config {
            EndpointTypeConfig::OpenAI {
                variants,
                no_chat,
                grammar,
            } => {
                let variants = variants.as_ref().expect("variants");
                assert_eq!(variants.len(), 2);
                assert_eq!(variants[0].name.as_deref(), Some("fast"));
                assert_eq!(variants[1].name.as_deref(), Some("thorough"));
                assert!(!no_chat);
                assert!(grammar.is_none());
            }
            _ => panic!("expected OpenAI endpoint"),
        }
        match &endpoints[1].config {
            EndpointTypeConfig::Anthropic { variants } => assert!(variants.is_none()),
            _ => panic!("expected Anthropic endpoint"),
        }
        match &endpoints[2].config {
            EndpointTypeConfig::Patchpal { n_beams, .. } => assert_eq!(*n_beams, 5),
            _ => panic!("expected Patchpal endpoint"),
        }
    }

    #[test]
    fn test_duplicate_fallback_name_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    fallbacks:
      - name: fallback
        url: https://example.com/1
        type: openai
      - name: fallback
        url: https://example.com/2
        type: openai
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("duplicate fallback name"), "{err}");
    }

    #[test]
    fn test_forbidden_chars_in_variant_name_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    variants:
      - name: "bad (variant)"
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("invalid variant name"), "{err}");
    }

    #[test]
    fn test_empty_variants_rejected() {
        for protocol in ["openai", "anthropic"] {
            for fallback in [false, true] {
                let yaml = if !fallback {
                    format!(
                        r#"
endpoints:
  - name: main
    url: https://example.com
    type: {protocol}
    variants: []
"#
                    )
                } else {
                    format!(
                        r#"
endpoints:
  - name: main
    url: https://example.com
    type: {protocol}
    fallbacks:
      - name: fallback
        url: https://example.com
        type: {protocol}
        variants: []
"#
                    )
                };
                let err = load_err(&yaml);
                assert!(err.to_string().contains("empty variants list"), "{err:#}");
            }
        }
    }

    #[test]
    fn test_duplicate_variant_name_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    variants:
      - name: v
      - name: v
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("duplicate variant name"), "{err}");
    }

    #[test]
    fn test_duplicate_json_key_between_endpoint_and_variant_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    json:
      model: shared
    variants:
      - name: v
        json:
          model: shadowed
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("duplicate key"), "{err}");
    }

    #[test]
    fn test_conflicting_context_field_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    context:
      no_diff: true
    variants:
      - name: v
        context:
          no_diff: true
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("no_diff"), "{err}");
    }

    #[test]
    fn test_nested_fallbacks_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    fallbacks:
      - name: f1
        url: https://example.com/1
        type: openai
        fallbacks:
          - name: f2
            url: https://example.com/2
            type: openai
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("nested fallbacks"), "{err}");
    }

    #[test]
    fn test_primary_and_non_primary_fallback_rejected() {
        // Only the fallback `f1` sets `primary: true`, so the "all
        // primary" default is not applied and `main` stays non-primary:
        // the validator must reject the mismatch.
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    fallbacks:
      - name: f1
        url: https://example.com/1
        type: openai
        primary: true
"#;
        let err = load_err(yaml);
        assert!(
            err.to_string().contains("primary") && err.to_string().contains("primary is"),
            "{err}"
        );
    }

    #[test]
    fn test_user_agent_suffix_without_user_agent_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    no_user_agent: true
    user_agent_suffix: " (+partner)"
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("user_agent_suffix"), "{err}");
    }

    #[test]
    fn test_custom_user_agent_header_rejected() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: openai
    headers:
      user-agent: "custom"
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("user-agent"), "{err}");
    }

    #[test]
    fn test_api_key_and_gcp_service_account_mutually_exclusive() {
        let yaml = r#"
endpoints:
  - name: main
    url: https://example.com
    type: anthropic
    api_key_file: "~/.keys/api"
    gcp_service_account_file: "~/.keys/gcp"
"#;
        let err = load_err(yaml);
        assert!(err.to_string().contains("api_key_file"), "{err}");
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
