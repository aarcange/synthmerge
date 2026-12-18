// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2025-2026  Red Hat, Inc.

pub mod bench;
pub mod bench_args;
pub mod conflict_resolver;
pub mod context;
#[cfg(feature = "telemetry")]
pub mod telemetry;

#[cfg(test)]
mod tests {
    use synthllm::config::Config;

    /// Syntax and shape check for the shipped `synthmerge.yaml`.
    ///
    /// `Config::load_from_str` runs the same parsing and semantic
    /// validation as `Config::load` at startup (duplicate names,
    /// delay checks, `primary` consistency, variant keys, and so on).
    #[test]
    fn test_synthmerge_yaml_parses() {
        let yaml = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/synthmerge.yaml"));
        let config = Config::load_from_str(yaml, std::path::Path::new("synthmerge.yaml"))
            .expect("synthmerge.yaml must be a valid configuration");

        let endpoints = config.get_all_endpoints();
        assert_eq!(endpoints.len(), 14);
        assert_eq!(endpoints[0].name, "Gemini 4 Carbon");
        assert_eq!(endpoints[1].name, "Gemini 3.8 Flash");
        assert_eq!(endpoints[1].fallbacks[0].name, "fallback Gemini 3.7 Flash");
        assert_eq!(endpoints[1].fallbacks.len(), 1);
        assert_eq!(endpoints[2].name, "gpt-6.1-sol");
        assert_eq!(endpoints[2].fallbacks[0].name, "fallback gpt-5.6-sol");
        assert_eq!(endpoints[2].fallbacks[1].name, "fallback gpt-5.5");
        assert_eq!(endpoints[2].fallbacks.len(), 2);
        assert_eq!(endpoints[3].name, "gpt-5.5");
        assert_eq!(endpoints[4].name, "Claude Opus 5.5");
        assert_eq!(endpoints[5].name, "Vertex Claude Opus 5");
        assert_eq!(endpoints[6].name, "Claude Sonnet 5");
        assert_eq!(endpoints[7].name, "Vertex Claude Sonnet 5");
        assert_eq!(endpoints[8].name, "Vertex Gateway Claude Sonnet 4.0");
        assert_eq!(endpoints[9].name, "vllm");
        assert_eq!(endpoints[10].name, "llama.cpp vulkan minimal");
        assert_eq!(endpoints[11].name, "llama.cpp vulkan");
        assert_eq!(endpoints[12].name, "llama.cpp vulkan no_chat");
        assert_eq!(endpoints[13].name, "Patchpal AI");
        // No endpoint sets `primary`, so all endpoints and their
        // fallbacks default to primary.
        assert!(
            endpoints
                .iter()
                .all(|e| e.primary && e.fallbacks.iter().all(|f| f.primary))
        );
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
