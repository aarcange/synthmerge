// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2025-2026  Red Hat, Inc.

use crate::config::{
    EndpointConfig, EndpointGrammar, EndpointJson, EndpointTypeConfig, EndpointVariants,
};
use crate::lmdb_cache::{ApiCache, LmdbCacheImpl};
use crate::markers::PatchedCodeMarkers;
use crate::prob;
use crate::sse_parser::SseParser;
use crate::stream_accumulator::StreamAccumulator;
use anyhow::{Context, Result, bail};
use futures::StreamExt;
use reqwest::Certificate;
use serde_json::Value;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

pub use crate::message::{Message, MessageRole, RequestPayload};

/// The payloads sent to the endpoint chain. The outer index is the
/// endpoint in the chain: 0 is the endpoint itself, 1.. are its
/// fallbacks in configuration order. The inner list holds one payload
/// per variant; a missing entry falls back to the last one, so one
/// payload can be shared by all variants.
///
/// The fallbacks are part of the request because `query` tries them
/// automatically, and each fallback may have its own context
/// configuration (layout, no_diff, no_training): the caller composes
/// the conversation of every endpoint it may reach.
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub payloads: Vec<Vec<RequestPayload>>,
}

impl ApiRequest {
    /// A request sending the same conversation to every variant of the
    /// endpoint, and to every fallback.
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            payloads: vec![vec![RequestPayload::Messages(messages)]],
        }
    }

    /// The payloads of an endpoint of the chain. A missing entry falls
    /// back to the last one, so a request built with `new` is shared by
    /// every endpoint of the chain.
    pub fn endpoint_payloads(&self, endpoint: usize) -> Option<&[RequestPayload]> {
        let last = self.payloads.len().saturating_sub(1);
        self.payloads.get(endpoint.min(last)).map(Vec::as_slice)
    }

    pub fn payload(&self, endpoint: usize, variant: usize) -> Option<&RequestPayload> {
        let payloads = self.endpoint_payloads(endpoint)?;
        let last = payloads.len().saturating_sub(1);
        payloads.get(variant.min(last))
    }

    /// The conversation of a chat variant, or no messages for an empty
    /// request or a non-chat payload. Query dispatch validates payload types.
    pub fn messages(&self, endpoint: usize, variant: usize) -> &[Message] {
        match self.payload(endpoint, variant) {
            Some(RequestPayload::Messages(messages)) => messages,
            _ => &[],
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApiResponseEntry {
    pub response: String,
    pub logprob: Option<f64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub duration: f64,
}

/// The response of a single variant of a single, concrete endpoint.
///
/// The variant is named explicitly because the caller may want to
/// query it again on its own (e.g. to retry an answer it could not
/// use): the index is the configured one, so the caller can name the
/// model that answered and reuse the very payload it was queried with.
#[derive(Debug)]
pub struct VariantResponse {
    /// The variant index: `ApiRequest::payload(endpoint, variant)` is
    /// the very payload this variant was queried with.
    pub variant: usize,
    /// The entries of the variant. For OpenAI-compatible endpoints the
    /// entries after the first one are the perplexity beams derived
    /// from it.
    pub entries: Vec<Result<ApiResponseEntry>>,
}

#[derive(Debug)]
pub enum ApiRequestError {
    ExceedContextSize,
    UsageLimitExceeded(Option<String>),
    ContentFilterRecitation,
    IncompleteGeneration,
    InvalidMessageRole,
}

impl fmt::Display for ApiRequestError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ApiRequestError::ExceedContextSize => write!(f, "Exceed context size"),
            ApiRequestError::UsageLimitExceeded(detail) => match detail {
                Some(detail) => write!(f, "Usage limit exceeded: {}", detail),
                None => write!(f, "Usage limit exceeded"),
            },
            ApiRequestError::ContentFilterRecitation => write!(f, "Content filter: recitation"),
            ApiRequestError::IncompleteGeneration => write!(f, "Incomplete generation"),
            ApiRequestError::InvalidMessageRole => write!(f, "Invalid message role"),
        }
    }
}

pub type ApiResponse = Vec<Vec<Result<ApiResponseEntry>>>;

pub struct ApiClient {
    endpoint: EndpointConfig,
    client: reqwest::Client,
    lmdb_cache: Option<Arc<LmdbCacheImpl>>,
    markers: PatchedCodeMarkers,
    /// Product token sent as User-Agent ("name/version"), before the
    /// optional user_agent_suffix.
    user_agent: String,
    /// Whether `query` may fall back to the `fallbacks` endpoints of the
    /// configuration. A runtime policy, see `with_fallbacks`.
    fallbacks: bool,
}

impl ApiClient {
    pub fn new(
        endpoint: EndpointConfig,
        lmdb_cache: Option<Arc<LmdbCacheImpl>>,
        markers: PatchedCodeMarkers,
    ) -> Self {
        let client = Self::create_client(&endpoint);

        ApiClient {
            endpoint,
            client: client.expect("Failed to create client"),
            lmdb_cache,
            markers,
            user_agent: format!("{}/{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
            fallbacks: true,
        }
    }

    /// Override the User-Agent product token (e.g. "synthmerge/0.4.3")
    /// so requests are attributed to the consumer program instead of
    /// this crate. Fallback clients inherit it.
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// Enable or disable the fallback endpoints at runtime.
    ///
    /// When disabled, `query` behaves as if the endpoint declared no
    /// fallbacks: only the endpoint itself is queried, and its variants
    /// are the only ones that can answer. This is a runtime policy and
    /// not a configuration knob: the `fallbacks` list of the endpoint
    /// configuration is left untouched, so the same configuration can
    /// be used with and without fallbacks (e.g. a benchmark must
    /// measure one model, never a fallback that answered in its place).
    pub fn with_fallbacks(mut self, fallbacks: bool) -> Self {
        self.fallbacks = fallbacks;
        self
    }

    /// The fallbacks to try, empty when they are disabled at runtime.
    fn fallbacks(&self) -> &[EndpointConfig] {
        if self.fallbacks {
            &self.endpoint.fallbacks
        } else {
            &[]
        }
    }

    pub fn create_client(endpoint: &EndpointConfig) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .tcp_keepalive_retries(Some(3))
            .tcp_keepalive_interval(Duration::from_secs(15))
            .tcp_user_timeout(Duration::from_secs(50))
            .timeout(Duration::from_millis(endpoint.timeout));

        // Add root certificate if specified
        if let Some(cert_path) = &endpoint.root_certificate_pem {
            let cert_path = shellexpand::full(cert_path)?;
            let mut buf = Vec::new();
            File::open(cert_path.as_ref())
                .and_then(|mut file| file.read_to_end(&mut buf))
                .map_err(|e| {
                    anyhow::anyhow!("Failed to read certificate file {}: {}", cert_path, e)
                })?;
            let cert = Certificate::from_pem(&buf).map_err(|e| {
                anyhow::anyhow!("Failed to parse certificate from {}: {}", cert_path, e)
            })?;
            builder = builder.add_root_certificate(cert);
            log::trace!("Root certificate loaded successfully from {}", cert_path);
        }

        if let Some(read_timeout) = endpoint.read_timeout {
            // read_timeout bounds the idle time between chunks, so it
            // also bounds the wait before the first chunk/event (e.g.
            // the prefill time). Note that for Anthropic, message_start
            // is sent before prefill completes: the real prefill
            // wait is between message_start and the first
            // content_block_delta (or the periodic pings while
            // thinking), so read_timeout must cover that interval.
            // `timeout` still caps the whole request, including the
            // full streamed body.
            builder = builder.read_timeout(Duration::from_millis(read_timeout));
        }

        builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build client: {}", e))
    }

    /// Query the AI endpoint with the given prompt
    pub async fn query(&self, api_request: &ApiRequest) -> Result<(ApiResponse, Option<usize>)> {
        let result = self.query_endpoint(api_request, 0).await;
        let fallbacks = self.fallbacks();

        let mut last_error = match result {
            Ok(response) => {
                if fallbacks.is_empty() || !response.iter().flatten().all(Result::is_err) {
                    return Ok((response, None));
                };
                anyhow::anyhow!("All variants failed, trying fallbacks")
            }
            Err(e) => e,
        };
        for (fallback_index, fallback) in fallbacks.iter().enumerate() {
            let client = ApiClient::new(
                fallback.clone(),
                self.lmdb_cache.clone(),
                self.markers.clone(),
            )
            .with_user_agent(self.user_agent.clone());
            match client.query_endpoint(api_request, fallback_index + 1).await {
                Ok(response) => {
                    if !response.iter().flatten().all(Result::is_err) {
                        return Ok((response, Some(fallback_index)));
                    }
                    last_error =
                        anyhow::anyhow!("All variants failed for fallback {}", fallback.name);
                }
                Err(e) => last_error = e,
            }
        }

        Err(last_error)
    }

    /// Query exactly one configured variant of one endpoint of the
    /// chain, with a compatible typed payload.
    ///
    /// `endpoint` indexes the chain as `ApiRequest` does: 0 is the
    /// endpoint itself, 1.. are its fallbacks in configuration order.
    /// The fallbacks are resolved through `with_fallbacks`, so an index
    /// beyond the enabled chain is rejected without sending a request.
    ///
    /// The returned index is the original configured variant index, so
    /// the caller can name the model that answered and query the very
    /// same variant again. OpenAI perplexity beams are included after
    /// the initial entry.
    ///
    /// This performs the usual transport retries, but it never walks
    /// the chain: the caller decides which endpoint to query, and when.
    /// An out-of-range endpoint or variant index is rejected without
    /// sending a request; request failures for OpenAI and Anthropic are
    /// returned as `Err` entries.
    pub async fn query_variant(
        &self,
        payload: &RequestPayload,
        endpoint: usize,
        variant: usize,
    ) -> Result<VariantResponse> {
        if endpoint == 0 {
            return self.query_endpoint_variant(payload, variant).await;
        }
        let Some(fallback) = self.fallbacks().get(endpoint - 1) else {
            bail!(
                "Endpoint index {} out of range for endpoint {}",
                endpoint,
                self.endpoint.name
            );
        };
        ApiClient::new(
            fallback.clone(),
            self.lmdb_cache.clone(),
            self.markers.clone(),
        )
        .with_user_agent(self.user_agent.clone())
        .query_endpoint_variant(payload, variant)
        .await
    }

    /// Query exactly one configured variant of this endpoint, see
    /// [`Self::query_variant`].
    async fn query_endpoint_variant(
        &self,
        payload: &RequestPayload,
        variant: usize,
    ) -> Result<VariantResponse> {
        // The variant list is the single source of truth: an index
        // beyond it is rejected before any request is sent.
        let Some(parameters) = self.endpoint.variants().nth(variant) else {
            bail!(
                "Variant index {} out of range for endpoint {}",
                variant,
                self.endpoint.name
            );
        };
        let parameters = parameters.into_owned();
        let messages = match (&self.endpoint.config, payload) {
            (EndpointTypeConfig::Patchpal { .. }, RequestPayload::Patchpal { patch, code }) => {
                let mut response = self.query_patchpal(patch, code).await?;
                assert_eq!(response.len(), 1);
                return Ok(VariantResponse {
                    variant: 0,
                    entries: response.remove(0),
                });
            }
            (EndpointTypeConfig::Patchpal { .. }, _) => {
                bail!("Patchpal requires a typed patch/code payload");
            }
            (_, RequestPayload::Messages(messages)) => messages.as_slice(),
            (_, RequestPayload::Patchpal { .. }) => bail!("Chat endpoint requires messages"),
        };
        let entries = match &self.endpoint.config {
            EndpointTypeConfig::OpenAI {
                no_chat, grammar, ..
            } => {
                let mut perplexity = Vec::new();
                let mut entries = Vec::new();
                loop {
                    entries.push(
                        self.query_openai_variant(
                            messages,
                            &parameters,
                            no_chat,
                            grammar,
                            &mut perplexity,
                        )
                        .await,
                    );
                    if perplexity.is_empty() {
                        break;
                    }
                    // Consume the beams derived from the first answer one
                    // per request. Never clear the queue: that would query
                    // the original payload and generate the beams again.
                }
                entries
            }
            EndpointTypeConfig::Anthropic { .. } => {
                vec![self.query_anthropic_variant(messages, &parameters).await]
            }
            EndpointTypeConfig::Patchpal { .. } => unreachable!("handled above"),
        };
        Ok(VariantResponse { variant, entries })
    }

    async fn query_endpoint(
        &self,
        api_request: &ApiRequest,
        endpoint_index: usize,
    ) -> Result<ApiResponse> {
        match &self.endpoint.config {
            EndpointTypeConfig::OpenAI { .. } => {
                Self::require_messages(api_request, endpoint_index)?;
                self.query_openai(api_request, endpoint_index).await
            }
            EndpointTypeConfig::Anthropic { .. } => {
                Self::require_messages(api_request, endpoint_index)?;
                self.query_anthropic(api_request, endpoint_index).await
            }
            EndpointTypeConfig::Patchpal { .. } => {
                Self::require_patchpal(api_request, endpoint_index)?;
                let Some(RequestPayload::Patchpal { patch, code }) =
                    api_request.payload(endpoint_index, 0)
                else {
                    unreachable!("require_patchpal validated the payload");
                };
                self.query_patchpal(patch, code).await
            }
        }
    }

    /// A chat endpoint only accepts conversations: the caller composes
    /// the messages, this crate never sees patches, code or diffs.
    fn require_messages(api_request: &ApiRequest, endpoint_index: usize) -> Result<()> {
        if api_request.payloads.is_empty() {
            bail!("Request is missing a payload");
        }
        if !matches!(
            api_request.payload(endpoint_index, 0),
            Some(RequestPayload::Messages(_))
        ) {
            bail!("Chat endpoint requires messages");
        }
        Ok(())
    }

    /// Patchpal is a flat JSON-RPC protocol that takes the raw patch and
    /// code: it has no conversation to compose.
    fn require_patchpal(api_request: &ApiRequest, endpoint_index: usize) -> Result<()> {
        if api_request.payloads.is_empty() {
            bail!("Request is missing a payload");
        }
        if !matches!(
            api_request.payload(endpoint_index, 0),
            Some(RequestPayload::Patchpal { .. })
        ) {
            bail!("Patchpal requires a typed patch/code payload");
        }
        Ok(())
    }

    async fn read_api_key(&self, api_key_file: &String) -> Result<String> {
        Ok(
            std::fs::read_to_string(shellexpand::full(api_key_file)?.as_ref())
                .context("Failed to read API key file")?
                .trim()
                .to_string(),
        )
    }

    async fn create_headers(&self) -> Result<reqwest::header::HeaderMap> {
        let mut headers = reqwest::header::HeaderMap::new();
        if !self.endpoint.no_user_agent {
            let user_agent = &self.user_agent;
            let user_agent = if let Some(suffix) = &*self.endpoint.user_agent_suffix {
                format!("{} ({})", user_agent, suffix)
            } else {
                user_agent.to_string()
            };
            headers.insert(
                reqwest::header::USER_AGENT,
                reqwest::header::HeaderValue::from_str(&user_agent)
                    .context("Invalid User-Agent")?,
            );
        }
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        if let Some(gcp_token_provider) = &self.endpoint.gcp_token_provider {
            let token = gcp_token_provider.get_token().await?;
            headers.insert(
                reqwest::header::AUTHORIZATION,
                reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token))
                    .context("Invalid GCP token")?,
            );
        } else if let Some(api_key_file) = &*self.endpoint.api_key_file {
            // Only add the Authorization header if an API key file is specified
            let api_key = self.read_api_key(api_key_file).await?;
            headers.insert(
                reqwest::header::AUTHORIZATION,
                reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key))
                    .context("Invalid API key")?,
            );
        }
        if let Some(x_api_key_file) = &*self.endpoint.x_api_key_file {
            // Only add the X-API-Key header if an API key file is specified
            let api_key = self.read_api_key(x_api_key_file).await?;
            headers.insert(
                reqwest::header::HeaderName::from_static("x-api-key"),
                reqwest::header::HeaderValue::from_str(&api_key).context("Invalid X-API-Key")?,
            );
        }
        if let Some(endpoint_headers) = &self.endpoint.headers {
            for (key, value) in &endpoint_headers.headers {
                headers.insert(
                    reqwest::header::HeaderName::from_bytes(key.as_bytes())
                        .with_context(|| format!("Invalid header name: {}", key))?,
                    reqwest::header::HeaderValue::from_str(value.as_str().ok_or_else(|| {
                        anyhow::anyhow!("Header '{}' value must be a string", key)
                    })?)
                    .with_context(|| format!("Invalid header value for: {}", key))?,
                );
            }
        }
        log::trace!("Headers: {:?}", headers);
        Ok(headers)
    }

    fn clear_signature_fields(json: &mut serde_json::Value) {
        match json {
            serde_json::Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if key.to_lowercase().contains("signature") {
                        *value = serde_json::Value::Null;
                    } else {
                        Self::clear_signature_fields(value);
                    }
                }
            }
            serde_json::Value::Array(arr) => {
                for item in arr.iter_mut() {
                    Self::clear_signature_fields(item);
                }
            }
            _ => {}
        }
    }

    fn log_response_json(&self, response_text: &str, json_response: &mut serde_json::Value) {
        Self::clear_signature_fields(json_response);
        log::trace!(
            "Response JSON ({}):\n{}",
            self.endpoint.name,
            serde_json::to_string_pretty(json_response).unwrap_or(response_text.to_string())
        );
    }

    /// Whether the payload requests streaming: the user enables it
    /// through the `stream` key of the `json` field.
    fn is_streaming(payload: &Value) -> bool {
        payload
            .get("stream")
            .and_then(Value::as_bool)
            .is_some_and(|stream| stream)
    }

    /// Read the response body, decoding SSE events when streaming.
    /// Returns the SSE events rebuilt into a non-streaming JSON body.
    async fn read_response(&self, payload: &Value, response: reqwest::Response) -> Result<String> {
        let is_sse = Self::is_streaming(payload)
            && response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .eq_ignore_ascii_case("text/event-stream")
                });
        if !is_sse {
            // error bodies (JSON) or non-streaming requests
            return Ok(response.text().await?);
        }

        let mut acc = StreamAccumulator::new(matches!(
            self.endpoint.config,
            EndpointTypeConfig::Anthropic { .. }
        ));
        let mut stream = response.bytes_stream();
        let mut parser = SseParser::default();
        while let Some(chunk) = stream.next().await {
            parser.feed(&mut acc, &chunk?);
        }
        parser.finish(&mut acc);
        acc.finish()
    }

    async fn query_openai_variant(
        &self,
        messages: &[Message],
        variant: &EndpointVariants,
        no_chat: &bool,
        grammar: &Option<EndpointGrammar>,
        perplexity: &mut Vec<String>,
    ) -> Result<ApiResponseEntry> {
        // The perplexity re-query is the original request with the
        // alternative text prefilled: without it the model would
        // generate a different continuation and the prefix prepended
        // to the response would be meaningless.
        let mut perplexity_search = None;
        if !perplexity.is_empty() {
            perplexity_search = Some(perplexity.remove(0));
        }
        let mut payload = if !*no_chat {
            let mut payload = serde_json::json!({ "messages": [] });
            let payload_messages = payload["messages"].as_array_mut().unwrap();
            for msg in messages {
                let role = match msg.role {
                    MessageRole::System => "system",
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                };
                payload_messages.push(serde_json::json!({
                    "role": role,
                    "content": msg.content,
                }));
            }
            if let Some(prefix) = &perplexity_search {
                payload_messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": prefix,
                }));
            }
            payload
        } else {
            // Legacy non-chat path: concatenate all messages with
            // newlines, as before multi-turn was supported. The role
            // is not spelled out: stock weights are not trained on
            // role prefixes and the prompt is the same for every
            // non-chat endpoint.
            let mut prompt = messages
                .iter()
                .map(|msg| msg.content.clone())
                .collect::<Vec<_>>()
                .join("\n\n")
                + "\n\n";
            // Legacy completions have no assistant turn: the prefill
            // is appended to the prompt.
            if let Some(prefix) = &perplexity_search {
                prompt.push_str(prefix);
            }
            serde_json::json!({ "prompt": prompt })
        };

        self.apply_parameters(&mut payload, &self.endpoint.json)?;
        self.apply_parameters(&mut payload, &variant.json)?;
        if perplexity_search.is_some() {
            payload.as_object_mut().unwrap().remove("n_probs");
        } else if let Some(grammar) = grammar {
            let (key, value) = match grammar {
                EndpointGrammar::Gbnf => (
                    "grammar",
                    serde_json::json!(format!(r#"root ::= "{}\n" .*"#, self.markers.start)),
                ),
                EndpointGrammar::Ebnf => (
                    "structured_outputs",
                    serde_json::json!({
                        "grammar": format!(
                            r#"root ::= "{}\n" [^]*"#,
                            self.markers.start
                        ),
                    }),
                ),
            };
            self.apply_parameters(
                &mut payload,
                &Some(EndpointJson {
                    json: std::collections::HashMap::from([(key.to_string(), value)]),
                }),
            )?;
        }

        self.retry_request_perplexity_search(
            &self.endpoint.url,
            &payload,
            perplexity,
            |response_text: &str,
            perplexity: &mut Vec<String>,
            duration: f64| -> Result<ApiResponseEntry> {
                // Parse JSON response to extract the content
                let mut json_response: serde_json::Value = serde_json::from_str(response_text)
                    .map_err(|e| {
                        if response_text.contains("Usage limit exceeded") {
                            anyhow::anyhow!(ApiRequestError::UsageLimitExceeded(None))
                        } else {
                            log::warn!("Failed to parse JSON response:\n{}", response_text);
                            anyhow::anyhow!("Failed to parse JSON response: {}", e)
                        }
                    })?;
                self.log_response_json(response_text, &mut json_response);

                // Usage limit exceeded with stream: true
                if let Some(error) = json_response.get("error").and_then(|v| v.as_str())
                    && (error.contains("token budget exceeded")
                        || error.contains("rate limit exceeded"))
                {
                    let detail = json_response
                        .get("detail")
                        .and_then(|v| v.as_str())
                        .map(|detail| format!("{}: {}", error, detail));
                    bail!(ApiRequestError::UsageLimitExceeded(detail))
                }

                // Check for context size error in OpenAI responses
                if let Some(error) = json_response.get("error")
                    && let Some(error_type) = error.get("type").and_then(|v| v.as_str())
                    && error_type == "exceed_context_size_error"
                {
                    log::warn!(
                        "Context size error for endpoint {}. Not retrying.",
                        self.endpoint.name
                    );
                    bail!(ApiRequestError::ExceedContextSize);
                }

                // Check for context size error in Gemini responses (array format)
                if let Some(errors) = json_response.as_array()
                    && let Some(first_error) = errors.first()
                    && let Some(error_obj) = first_error.get("error")
                    && let Some(message) = error_obj.get("message").and_then(|v| v.as_str())
                    && message.contains("exceeds the maximum number of tokens allowed")
                {
                    log::warn!(
                        "Context size error for endpoint {}. Not retrying.",
                        self.endpoint.name
                    );
                    bail!(ApiRequestError::ExceedContextSize);
                }

		if json_response.get("object").and_then(|v| v.as_str()) == Some("error")
		    && json_response.get("message").and_then(|v| v.as_str())
		    .is_some_and(|m| m.contains("maximum context length"))
		{
		    log::warn!(
			"Context size error for endpoint {}. Not retrying.",
			self.endpoint.name
		    );
		    bail!(ApiRequestError::ExceedContextSize);
		}

                // Check for content filter recitation error in OpenAI responses
                if let Some(choices) = json_response.get("choices").and_then(|c| c.as_array())
                    && let Some(choice) = choices.first()
                    && let Some(finish_reason) =
                    choice.get("finish_reason").and_then(|v| v.as_str())
                    && finish_reason == "content_filter: RECITATION"
                {
                    log::warn!(
                        "Content filter recitation error for endpoint {}. Not retrying.",
                        self.endpoint.name
                    );
                    bail!(ApiRequestError::ContentFilterRecitation);
                }

                // Check for incomplete generation in OpenAI responses
                if let Some(choices) = json_response.get("choices").and_then(|c| c.as_array())
                    && let Some(choice) = choices.first()
                    && let Some(finish_reason) =
                    choice.get("finish_reason").and_then(|v| v.as_str())
                    && finish_reason != "stop"
                {
                    log::warn!(
                        "Incomplete generation error for endpoint {}. Not retrying. Finish reason: {}",
                        self.endpoint.name,
                        finish_reason
                    );
                    log::warn!(
                        "Response JSON ({}):\n{}",
                        self.endpoint.name,
                        serde_json::to_string_pretty(&json_response).unwrap()
                    );
                    bail!(ApiRequestError::IncompleteGeneration);
                }

                // A response with finish_reason "stop" and no content
                // (zero completion tokens) is a valid, if useless,
                // response: the model chose to emit nothing. Treat it
                // as an empty string instead of a transport error so it
                // is not retried with backoff; the caller decides what
                // an empty answer means.
                let choice = json_response
                    .get("choices")
                    .and_then(|choices| choices.as_array())
                    .and_then(|choices| choices.first())
                    .with_context(|| {
                        log::warn!(
                            "Failed to extract choices from response:\n{}",
                            serde_json::to_string_pretty(&json_response).unwrap()
                        );
                        "Failed to extract choices from response"
                    })?;
                let content = choice
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .or_else(|| choice.get("text"))
                    .and_then(|content| content.as_str())
                    .unwrap_or_else(|| {
                        log::info!(
                            "Endpoint {} returned finish_reason stop with no tokens",
                            self.endpoint.name
                        );
                        ""
                    });

                let logprob = if perplexity_search.is_some() {
                    None
                } else {
                    prob::logprob(&json_response, perplexity, &self.markers)
                };

                let input_tokens = json_response
                    .get("usage")
                    .and_then(|usage| usage.get("prompt_tokens"))
                    .and_then(|tokens| tokens.as_u64());

                let output_tokens = json_response
                    .get("usage")
                    .and_then(|usage| usage.get("total_tokens"))
                    .and_then(|tokens|
                              tokens.as_u64()
                              .map(|total| total.saturating_sub(input_tokens.unwrap_or(0))));

                let completion_tokens = json_response
                    .get("usage")
                    .and_then(|usage| usage.get("completion_tokens"))
                    .and_then(|tokens| tokens.as_u64());
                if completion_tokens != output_tokens {
                    log::info!(
                        "Completion tokens ({:?}) don't match output_tokens ({:?})",
                        completion_tokens,
                        output_tokens
                    );
                }

                let mut response_entry = ApiResponseEntry {
                    response: content.to_string(),
                    logprob,
                    input_tokens,
                    output_tokens,
                    duration,
                };
                if let Some(prefix) = &perplexity_search {
                    response_entry.response = format!("{}{}", prefix, response_entry.response);
                }
                Ok(response_entry)
            },
        )
            .await
    }

    async fn query_openai(
        &self,
        request: &ApiRequest,
        endpoint_index: usize,
    ) -> Result<ApiResponse> {
        let (variants, no_chat, grammar) = match &self.endpoint.config {
            EndpointTypeConfig::OpenAI {
                variants,
                no_chat,
                grammar,
                ..
            } => (variants, no_chat, grammar),
            _ => panic!("cannot happen"),
        };

        // Handle EndpointVariants - if None, create a single entry with no parameters
        let variants_list = match variants {
            Some(variants) => variants,
            None => &vec![EndpointVariants::default()],
        };

        let mut responses = Vec::new();

        for (variant_index, variant) in variants_list.iter().enumerate() {
            let messages = request.messages(endpoint_index, variant_index);
            let mut perplexity = Vec::<String>::new();
            let mut variant_responses = Vec::new();
            loop {
                variant_responses.push(
                    self.query_openai_variant(messages, variant, no_chat, grammar, &mut perplexity)
                        .await,
                );
                if perplexity.is_empty() {
                    break;
                }
            }
            responses.push(variant_responses)
        }

        Ok(responses)
    }

    async fn query_anthropic_variant(
        &self,
        messages: &[Message],
        variant: &EndpointVariants,
    ) -> Result<ApiResponseEntry> {
        // Anthropic expects a system message and a messages array.
        // Extract system message from the first system-role message if present.
        let mut system_msg = String::new();
        let mut chat_messages: Vec<(&str, String)> = Vec::new();
        for msg in messages {
            let role_str = match msg.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
            };
            if msg.role == MessageRole::System {
                if !system_msg.is_empty() {
                    system_msg.push_str("\n\n");
                }
                system_msg.push_str(&msg.content);
            } else {
                chat_messages.push((role_str, msg.content.clone()));
            }
        }
        let mut payload = serde_json::json!({
            "system": system_msg,
            "messages": [],
        });
        let payload_messages = payload["messages"].as_array_mut().unwrap();
        for (i, (role, content)) in chat_messages.iter().enumerate() {
            let anthropic_role = if i % 2 == 0 { "user" } else { "assistant" };
            if anthropic_role != *role {
                bail!(ApiRequestError::InvalidMessageRole);
            }
            payload_messages.push(serde_json::json!({
                "role": anthropic_role,
                "content": [{"type": "text", "text": content}]
            }));
        }

        self.apply_parameters(&mut payload, &self.endpoint.json)?;
        self.apply_parameters(&mut payload, &variant.json)?;

        self.retry_request(
            &self.endpoint.url,
            &payload,
            |response_text: &str, _: &mut Vec<String>, duration: f64| -> Result<ApiResponseEntry> {
                // Parse JSON response to extract the content
                let mut json_response: serde_json::Value = serde_json::from_str(response_text)
                    .map_err(|e| {
                        if response_text.contains("Usage limit exceeded") {
                            anyhow::anyhow!(ApiRequestError::UsageLimitExceeded(None))
                        } else {
                            log::warn!("Failed to parse JSON response:\n{}", response_text);
                            anyhow::anyhow!("Failed to parse JSON response: {}", e)
                        }
                    })?;
                self.log_response_json(response_text, &mut json_response);

                // Check for context size error in Anthropic responses
                if let Some(error) = json_response.get("error")
                    && let Some(error_type) = error.get("type").and_then(|v| v.as_str())
                    && error_type == "invalid_request_error"
                    && let Some(message) = error.get("message").and_then(|v| v.as_str())
                    && (message.contains("Request size exceeds model context window") ||
                        message.contains("prompt is too long"))
                {
                    log::warn!(
                        "Context size error for endpoint {}. Not retrying.",
                        self.endpoint.name
                    );
                    bail!(ApiRequestError::ExceedContextSize);
                }

                // Check for incomplete generation in Anthropic responses
                if let Some(stop_reason) = json_response.get("stop_reason").and_then(|v| v.as_str())
                    && stop_reason != "end_turn"
                {
                    log::warn!(
                        "Incomplete generation error for endpoint {}. Not retrying. Stop reason: {}",
                        self.endpoint.name,
                        stop_reason
                    );
                    log::warn!(
                        "Response JSON ({}):\n{}",
                        self.endpoint.name,
                        serde_json::to_string_pretty(&json_response).unwrap()
                    );
                    bail!(ApiRequestError::IncompleteGeneration);
                }

                // A response with stop_reason "end_turn" and no text
                // block (e.g. zero output tokens) is a valid, if
                // useless, response: treat it as an empty string
                // instead of a transport error so it is not retried
                // with backoff; the caller decides what an empty
                // answer means.
                let content = json_response
                    .get("content")
                    .and_then(|choices| choices.as_array())
                    .and_then(|choices| {
                        choices.iter().find(|choice| {
                            choice.get("type").and_then(|v| v.as_str()) == Some("text")
                        })
                        .and_then(|choice| {
                            choice.get("text").and_then(|text| text.as_str())
                        })
                    })
                    .unwrap_or_else(|| {
                        log::info!(
                            "Endpoint {} returned stop_reason end_turn with no tokens",
                            self.endpoint.name
                        );
                        ""
                    });

                let mut perplexity = Vec::<String>::new();
                let logprob = prob::logprob(&json_response, &mut perplexity, &self.markers);

                let input_tokens = json_response
                    .get("usage")
                    .and_then(|usage| usage.get("input_tokens"))
                    .and_then(|tokens| tokens.as_u64());
                let output_tokens = json_response
                    .get("usage")
                    .and_then(|usage| usage.get("output_tokens"))
                    .and_then(|tokens| tokens.as_u64());

                Ok(ApiResponseEntry {
                    response: content.to_string(),
                    logprob,
                    input_tokens,
                    output_tokens,
                    duration,
                })
            },
        ).await
    }

    async fn query_anthropic(
        &self,
        request: &ApiRequest,
        endpoint_index: usize,
    ) -> Result<ApiResponse> {
        let variants = match &self.endpoint.config {
            EndpointTypeConfig::Anthropic { variants, .. } => variants,
            _ => panic!("cannot happen"),
        };

        // Handle EndpointVariants - if None, create a single entry with no parameters
        let variants_list = match variants {
            Some(variants) => variants,
            None => &vec![EndpointVariants::default()],
        };

        let mut responses = Vec::new();

        for (variant_index, variant) in variants_list.iter().enumerate() {
            let messages = request.messages(endpoint_index, variant_index);
            responses.push(vec![self.query_anthropic_variant(messages, variant).await]);
        }

        Ok(responses)
    }

    fn apply_parameters(
        &self,
        payload: &mut serde_json::Value,
        json: &Option<EndpointJson>,
    ) -> Result<()> {
        // Apply parameters from EndpointVariants JSON
        if let Some(json) = json {
            for (key, value) in &json.json {
                if payload.get(key).is_some() {
                    return Err(anyhow::anyhow!("Key {} already present in payload", key));
                }
                payload[key] = value.clone();
            }
        }
        Ok(())
    }

    async fn query_patchpal(&self, patch: &str, code: &str) -> Result<ApiResponse> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        // Serialize raw input directly, preserving every byte, including
        // empty code and absent final newlines. Markers have no meaning here.
        if patch.is_empty() {
            bail!("Patchpal request requires a nonempty patch");
        }

        let payload = serde_json::json!({"jsonrpc": "2.0",
                                         "method": "inference",
                                         "params" : {"patch" : patch,
                                                     "code" : code}});

        let response_handler = |response_text: &str,
                                _: &mut Vec<String>,
                                duration: f64|
         -> Result<ApiResponse> {
            // Try to parse as JSON and extract content
            let mut json_response: serde_json::Value = serde_json::from_str(response_text)
                .map_err(|e| {
                    if response_text.contains("Usage limit exceeded") {
                        anyhow::anyhow!(ApiRequestError::UsageLimitExceeded(None))
                    } else {
                        log::warn!("Failed to parse JSON response:\n{}", response_text);
                        anyhow::anyhow!("Failed to parse JSON response: {}", e)
                    }
                })?;
            self.log_response_json(response_text, &mut json_response);

            if json_response.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
                log::warn!(
                    "Invalid patchpal jsonrpc version:\n{}",
                    serde_json::to_string_pretty(&json_response).unwrap()
                );
                return Err(anyhow::anyhow!("Invalid patchpal jsonrpc version"));
            }

            // Check for RPC errors in the response
            if let Some(error) = json_response.get("error") {
                let error_code = error.get("code").and_then(|v| v.as_i64());
                let error_message = error.get("message").and_then(|v| v.as_str());
                if error_message.is_some_and(|msg| msg.contains("out of memory")) {
                    log::error!(
                        "Patchpal RPC error: code={}, message={}",
                        error_code.map_or("".to_string(), |c| c.to_string()),
                        error_message.unwrap_or("unknown error")
                    );
                    return Err(anyhow::anyhow!(ApiRequestError::ExceedContextSize));
                }
                log::error!(
                    "Patchpal RPC error: code={}, message={}",
                    error_code.map_or("-1".to_string(), |c| c.to_string()),
                    error_message.unwrap_or("unknown error")
                );
                return Err(anyhow::anyhow!(
                    "Patchpal RPC error: {}",
                    error_message.unwrap_or("unknown error")
                ));
            }

            let n_beams = match &self.endpoint.config {
                EndpointTypeConfig::Patchpal { n_beams, .. } => *n_beams,
                _ => panic!("cannot happen"),
            };
            let responses: Vec<_> = json_response
                .get("result")
                .and_then(|v| v.as_array())
                .context("Failed to extract content from patchpal response")?
                .iter()
                .take(n_beams as usize)
                .map(|v| {
                    (
                        v.get(0)
                            .and_then(|v| v.as_str())
                            .context("Failed to extract patched code from patchpal response"),
                        v.get(1)
                            .and_then(|v| v.as_f64())
                            .context("Failed to extract logprobs from patchpal response"),
                    )
                })
                .map(|s| -> Result<ApiResponseEntry> {
                    Ok(ApiResponseEntry {
                        response: format!("{}\n{}{}", self.markers.start, s.0?, self.markers.end),
                        logprob: s.1.ok(),
                        input_tokens: None,
                        output_tokens: None,
                        duration,
                    })
                })
                .collect();
            if responses.iter().any(Result::is_err) {
                log::warn!(
                    "Failed to extract content from patchpal response:\n{}",
                    serde_json::to_string_pretty(&json_response).unwrap()
                );
            }

            Ok(vec![responses])
        };

        self.retry_request(&self.endpoint.url, &payload, response_handler)
            .await
    }

    async fn retry_request_perplexity_search<F, R>(
        &self,
        url: &str,
        payload: &serde_json::Value,
        perplexity: &mut Vec<String>,
        response_handler: F,
    ) -> Result<R>
    where
        F: Fn(&str, &mut Vec<String>, f64) -> Result<R>,
    {
        // TEMPORARY DEBUG BREAK — forces a non-retriable error on every
        // request to exercise the endpoint-failure path. Revert to remove.
        //bail!(ApiRequestError::ExceedContextSize);

        let start = std::time::Instant::now();
        let mut last_error = None;
        let mut delay = Duration::from_millis(self.endpoint.delay);
        let max_delay = Duration::from_millis(self.endpoint.max_delay);

        log::trace!(
            "Request JSON ({}):\n{}",
            self.endpoint.name,
            serde_json::to_string_pretty(payload).unwrap()
        );

        let cache_key = match &self.lmdb_cache {
            Some(cache) => {
                let key = cache.get_cache_key(&[url, &serde_json::to_string(payload).unwrap()]);
                if let Some(response_text) = cache.get_cached_response(&key) {
                    let api_response = response_handler(&response_text, perplexity, 0.);
                    match api_response {
                        Ok(r) => return Ok(r),
                        Err(e) => {
                            if let Some(
                                ApiRequestError::ExceedContextSize
                                | ApiRequestError::ContentFilterRecitation
                                | ApiRequestError::IncompleteGeneration,
                            ) = e.downcast_ref::<ApiRequestError>()
                            {
                                return Err(e);
                            } else {
                                bail!(
                                    "Cached response failed with recoverable error for {}: {}",
                                    self.endpoint.name,
                                    e
                                );
                            }
                        }
                    }
                }
                Some(key)
            }
            None => None,
        };

        for _ in 0..=self.endpoint.retries {
            let headers = match self.create_headers().await {
                Ok(headers) => headers,
                Err(e) => {
                    log::warn!(
                        "Failed to create headers for endpoint {}: {}",
                        self.endpoint.name,
                        e
                    );
                    self.apply_delay(&mut delay, max_delay, &e, start.elapsed())
                        .await;
                    last_error = Some(e);
                    continue;
                }
            };
            let response = self
                .client
                .post(url.to_string())
                .headers(headers)
                .json(payload)
                .send()
                .await;

            match response {
                Ok(response) => {
                    let response_text = match self.read_response(payload, response).await {
                        Ok(text) => text,
                        Err(e) => {
                            if Self::is_request_timeout(&*e) {
                                log::warn!(
                                    "Stream timeout for endpoint {} after {:.1}s (timeout: {}ms, read_timeout: {}): {e:?}",
                                    self.endpoint.name,
                                    start.elapsed().as_secs_f64(),
                                    self.endpoint.timeout,
                                    self.endpoint
                                        .read_timeout
                                        .map_or("none".to_string(), |t| format!("{t}ms")),
                                );
                                self.apply_wait().await;
                                return Err(e);
                            }
                            self.apply_delay(&mut delay, max_delay, &e, start.elapsed())
                                .await;
                            last_error = Some(e);
                            continue;
                        }
                    };
                    let duration = start.elapsed().as_secs_f64();
                    match response_handler(&response_text, perplexity, duration) {
                        Ok(api_response) => {
                            if let (Some(cache), Some(key)) = (&self.lmdb_cache, &cache_key) {
                                cache.cache_response(key, response_text)?;
                            }
                            self.apply_wait().await;
                            return Ok(api_response);
                        }
                        Err(e) => {
                            if let Some(api_error) = e.downcast_ref::<ApiRequestError>() {
                                match api_error {
                                    ApiRequestError::ExceedContextSize
                                    | ApiRequestError::ContentFilterRecitation
                                    | ApiRequestError::IncompleteGeneration
                                    | ApiRequestError::InvalidMessageRole => {
                                        // If it's a context size error, don't retry
                                        if let (Some(cache), Some(key)) =
                                            (&self.lmdb_cache, &cache_key)
                                        {
                                            cache.cache_response(key, response_text)?;
                                        }
                                        self.apply_wait().await;
                                        return Err(e);
                                    }
                                    ApiRequestError::UsageLimitExceeded(_) => {}
                                }
                            }
                            self.apply_delay(&mut delay, max_delay, &e, start.elapsed())
                                .await;
                            last_error = Some(e);
                        }
                    }
                }
                Err(e) => {
                    if Self::is_request_timeout(&e) {
                        // Don't retry on timeout errors or it may waste energy
                        log::warn!(
                            "Timeout error for endpoint {} after {:.1}s (timeout: {}ms): {e:?}",
                            self.endpoint.name,
                            start.elapsed().as_secs_f64(),
                            self.endpoint.timeout
                        );
                        self.apply_wait().await;
                        return Err(e.into());
                    }
                    let err = last_error.insert(e.into());
                    self.apply_delay(&mut delay, max_delay, err, start.elapsed())
                        .await;
                }
            }
        }
        Err(last_error.context("Failed to send request after retries")?)
    }

    async fn retry_request<F, R>(
        &self,
        url: &str,
        payload: &serde_json::Value,
        response_handler: F,
    ) -> Result<R>
    where
        F: Fn(&str, &mut Vec<String>, f64) -> Result<R>,
    {
        let mut perplexity = Vec::<String>::new();
        self.retry_request_perplexity_search(url, payload, &mut perplexity, response_handler)
            .await
    }

    async fn apply_wait(&self) {
        if self.endpoint.wait != 0 {
            log::trace!("Waiting {}ms before next request", self.endpoint.wait);
            tokio::time::sleep(Duration::from_millis(self.endpoint.wait)).await;
        }
    }

    async fn apply_delay(
        &self,
        delay: &mut Duration,
        max_delay: Duration,
        error: &anyhow::Error,
        elapsed: Duration,
    ) {
        log::warn!(
            "Retrying endpoint {} in {:?} after error (elapsed: {:.1}s): {:?}",
            self.endpoint.name,
            delay,
            elapsed.as_secs_f64(),
            error,
        );
        tokio::time::sleep(*delay).await;
        *delay = std::cmp::min(*delay * 2, max_delay);
    }

    /// Returns true if the error was caused by a reqwest timeout (the
    /// overall `timeout` or `read_timeout`). Timeouts raised by the OS
    /// or the connector (e.g. `tcp_user_timeout` on a dead socket) are
    /// excluded so they are still retried.
    fn is_request_timeout(error: &(dyn std::error::Error + 'static)) -> bool {
        let chain = || std::iter::successors(Some(error), |e| e.source());
        chain().any(|c| {
            c.downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
        }) && !chain().any(|c| {
            c.is::<hyper_util::client::legacy::Error>()
                || c.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_request_timeout() {
        // OS-level timeouts (e.g. tcp_user_timeout on a dead socket)
        // must not be treated as request timeouts: they are retried.
        let error = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(!ApiClient::is_request_timeout(&error));

        // Other io errors are not timeouts.
        let error = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(!ApiClient::is_request_timeout(&error));

        // A plain error is not a timeout.
        let error = anyhow::anyhow!("not a timeout");
        assert!(!ApiClient::is_request_timeout(&*error));
    }

    #[test]
    fn test_api_request_messages_per_variant() {
        let messages = vec![Message::new(MessageRole::User, "shared")];
        let request = ApiRequest::new(messages.clone());
        // A single conversation is shared by every variant.
        for variant in 0..3 {
            assert_eq!(request.messages(0, variant), messages.as_slice());
        }

        let v0 = vec![Message::new(MessageRole::User, "v0")];
        let v1 = vec![Message::new(MessageRole::User, "v1")];
        let request = ApiRequest {
            payloads: vec![vec![
                RequestPayload::Messages(v0.clone()),
                RequestPayload::Messages(v1.clone()),
            ]],
        };
        assert_eq!(request.messages(0, 0), v0.as_slice());
        assert_eq!(request.messages(0, 1), v1.as_slice());
        // A variant beyond the list falls back to the last conversation.
        assert_eq!(request.messages(0, 2), v1.as_slice());
    }

    #[test]
    fn test_api_request_messages_per_endpoint() {
        // Each endpoint of the chain may have its own context, so the
        // request carries a distinct conversation per endpoint.
        let primary = vec![Message::new(MessageRole::User, "primary")];
        let fallback = vec![Message::new(MessageRole::User, "fallback")];
        let request = ApiRequest {
            payloads: vec![
                vec![RequestPayload::Messages(primary.clone())],
                vec![RequestPayload::Messages(fallback.clone())],
            ],
        };
        assert_eq!(request.messages(0, 0), primary.as_slice());
        assert_eq!(request.messages(1, 0), fallback.as_slice());
        // An endpoint beyond the list falls back to the last one, so a
        // request built with `new` is shared by every endpoint.
        assert_eq!(request.messages(2, 0), fallback.as_slice());
        assert!(ApiRequest::new(primary).payload(5, 0).is_some());
    }

    fn test_markers() -> PatchedCodeMarkers {
        PatchedCodeMarkers::new("<|start|>", "<|/start|>")
    }

    /// Bind a listener on an ephemeral port of 127.0.0.1 and return
    /// the listener with the port it got.
    ///
    /// A hardcoded port would make the test suite flaky: a port can be
    /// taken by another process or by a previous run of the tests.
    fn bind() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    struct TestServer {
        requests: Arc<std::sync::Mutex<Vec<Value>>>,
        stop: std::sync::mpsc::Sender<()>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            self.thread.take().unwrap().join().unwrap();
        }
    }

    /// Serve, on the bound listener, a reply echoing the conversation
    /// it received, so that a test can tell what every request carried.
    ///
    /// With `answer` set to "perplexity", the reply carries the
    /// logprobs the client-side perplexity search needs, and the
    /// prefill re-query answers with the end marker only.
    ///
    /// A plain std thread is used on purpose: the tokio runtime of the
    /// test could otherwise block on the same thread the fake server
    /// is scheduled on. The URL is 127.0.0.1, so that a proxy, if
    /// configured in the environment, cannot intercept the request.
    fn serve(
        listener: std::net::TcpListener,
        mode: &'static str,
        answer: &'static str,
    ) -> TestServer {
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = std::sync::mpsc::channel();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = requests.clone();
        let thread = std::thread::spawn(move || {
            while stopped.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        use std::io::{Read, Write};
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        socket
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut data = Vec::new();
                        let mut buf = [0u8; 8192];
                        let header_end = loop {
                            let n = socket.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                break 0;
                            }
                            data.extend_from_slice(&buf[..n]);
                            if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&data[..header_end]).to_lowercase();
                        let content_length: usize = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map(|l| l.trim().parse().unwrap())
                            .unwrap_or(0);
                        while data.len() < header_end + content_length {
                            let n = socket.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            data.extend_from_slice(&buf[..n]);
                        }
                        let body = String::from_utf8_lossy(&data[header_end..]).to_string();
                        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                        received.lock().unwrap().push(json.clone());
                        let fields = if mode == "openai" {
                            json["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|m| {
                                    format!(
                                        "{}={}",
                                        m["role"].as_str().unwrap(),
                                        m["content"].as_str().unwrap()
                                    )
                                })
                                .collect::<Vec<_>>()
                        } else if mode == "patchpal" {
                            Vec::new()
                        } else {
                            let mut fields =
                                vec![format!("system={}", json["system"].as_str().unwrap())];
                            for m in json["messages"].as_array().unwrap() {
                                fields.push(format!(
                                    "{}={}",
                                    m["role"].as_str().unwrap(),
                                    m["content"][0]["text"].as_str().unwrap()
                                ));
                            }
                            fields
                        };
                        let echo = fields.join("|");
                        let response = match mode {
                            "patchpal" => serde_json::json!({
                                "jsonrpc": "2.0", "result": [["inserted\n", -0.1]]
                            })
                            .to_string(),
                            "openai" if answer == "perplexity" => {
                                if json.get("n_probs").is_some() {
                                    serde_json::json!({
                                        "choices": [{
                                            "message": {"role": "assistant", "content": "<|start|>\na<|/start|>"},
                                            "finish_reason": "stop",
                                            "logprobs": {"content": [
                                                {"token": "<|start|>\n", "logprob": 0.0},
                                                {"token": "a", "logprob": -0.1, "top_logprobs": [
                                                    {"token": "a", "logprob": -0.1},
                                                    {"token": "b", "logprob": -0.2}
                                                ]},
                                                {"token": "<|/start|>", "logprob": 0.0}
                                            ]}
                                        }]
                                    }).to_string()
                                } else {
                                    serde_json::json!({"choices": [{
                                        "message": {"role": "assistant", "content": "<|/start|>"},
                                        "finish_reason": "stop"
                                    }]})
                                    .to_string()
                                }
                            }
                            "openai" => format!(
                                r#"{{"choices":[{{"index":0,"message":{{"role":"assistant","content":{}}},"finish_reason":"stop"}}]}}"#,
                                serde_json::to_string(&echo).unwrap()
                            ),
                            _ => format!(
                                r#"{{"type":"message","role":"assistant","content":[{{"type":"text","text":{}}}],"stop_reason":"end_turn"}}"#,
                                serde_json::to_string(&echo).unwrap()
                            ),
                        };
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            response.len(),
                            response
                        );
                        let _ = socket.write_all(reply.as_bytes());
                        let _ = socket.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5))
                    }
                    Err(_) => return,
                }
            }
        });
        TestServer {
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn variant_messages() -> Vec<Message> {
        vec![
            Message::new(MessageRole::System, "SYS"),
            Message::new(MessageRole::User, "USR"),
        ]
    }

    async fn check_query_variant(mode: &'static str) {
        let (listener, port) = bind();
        let server = serve(listener, mode, "");
        let yaml = format!(
            "name: {mode}
url: http://127.0.0.1:{port}/v1
type: {mode}
variants:
  - name: first
    json:
      model: first
  - name: selected
    json:
      model: selected
  - name: last
    json:
      model: last
fallbacks:
  - name: fallback
    type: {mode}
    url: http://127.0.0.1:{port}/fallback
"
        );
        let endpoint: EndpointConfig = serde_yaml::from_str(&yaml).unwrap();
        let mut client = ApiClient::new(endpoint, None, test_markers());
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        let payload = RequestPayload::Messages(variant_messages());
        let response = client.query_variant(&payload, 0, 1).await.unwrap();
        assert_eq!(response.variant, 1);
        assert_eq!(response.entries.len(), 1);
        assert_eq!(
            response.entries[0].as_ref().unwrap().response,
            "system=SYS|user=USR"
        );
        // An index beyond the configured variants is rejected without
        // sending a request.
        assert!(client.query_variant(&payload, 0, 3).await.is_err());
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "only the selected variant is queried");
        assert_eq!(requests[0]["model"], "selected");
    }

    #[tokio::test]
    async fn test_query_variant_openai_exact_selection_and_index() {
        check_query_variant("openai").await;
    }

    #[tokio::test]
    async fn test_query_variant_anthropic_exact_selection_and_index() {
        check_query_variant("anthropic").await;
    }

    #[tokio::test]
    async fn test_query_variant_does_not_try_fallbacks() {
        // The fallbacks are the caller's business: a single variant
        // query must not walk the chain by itself.
        let (listener, port) = bind();
        let server = serve(listener, "openai", "");
        let endpoint: EndpointConfig = serde_yaml::from_str(&format!(
            "name: primary
url: http://127.0.0.1:{port}/v1
type: openai
fallbacks:
  - name: fallback
    url: http://127.0.0.1:{port}/v1
    type: openai
"
        ))
        .unwrap();
        let mut client = ApiClient::new(endpoint, None, test_markers());
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        let payload = RequestPayload::Messages(variant_messages());
        assert!(client.query_variant(&payload, 0, 0).await.unwrap().entries[0].is_ok());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    /// An endpoint whose fallback declares two variants with distinct
    /// `model` parameters, so that a request tells which one answered.
    fn fallback_with_variants(port: u16) -> EndpointConfig {
        serde_yaml::from_str(&format!(
            "name: primary
url: http://127.0.0.1:{port}/v1
type: openai
variants:
  - name: main
    json:
      model: main
fallbacks:
  - name: fallback
    url: http://127.0.0.1:{port}/fallback
    type: openai
    variants:
      - name: first
        json:
          model: fallback-first
      - name: second
        json:
          model: fallback-second
"
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn test_query_variant_of_a_fallback() {
        // A variant of a fallback is addressable like a variant of the
        // endpoint: the chain index selects the endpoint, the variant
        // index selects its own variant and parameters.
        let (listener, port) = bind();
        let server = serve(listener, "openai", "");
        let endpoint = fallback_with_variants(port);
        let mut client = ApiClient::new(endpoint, None, test_markers());
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        let payload = RequestPayload::Messages(variant_messages());
        let response = client.query_variant(&payload, 1, 1).await.unwrap();
        assert_eq!(response.variant, 1);
        assert_eq!(
            response.entries[0].as_ref().unwrap().response,
            "system=SYS|user=USR"
        );
        {
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 1, "only the selected variant is queried");
            assert_eq!(requests[0]["model"], "fallback-second");
        }

        // The variant index is checked against the fallback's own
        // variants, and the endpoint index against the chain.
        assert!(client.query_variant(&payload, 1, 2).await.is_err());
        assert!(client.query_variant(&payload, 2, 0).await.is_err());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_query_variant_of_a_disabled_fallback_is_rejected() {
        // With the fallbacks disabled at runtime the chain has a single
        // endpoint: a fallback variant cannot be queried, and no request
        // is sent.
        let (listener, port) = bind();
        let server = serve(listener, "openai", "");
        let endpoint = fallback_with_variants(port);
        let mut client = ApiClient::new(endpoint, None, test_markers()).with_fallbacks(false);
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        let payload = RequestPayload::Messages(variant_messages());
        assert!(client.query_variant(&payload, 1, 0).await.is_err());
        assert!(server.requests.lock().unwrap().is_empty());
        // The endpoint itself is still reachable.
        assert!(client.query_variant(&payload, 0, 0).await.unwrap().entries[0].is_ok());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_query_variant_openai_preserves_perplexity_beams() {
        // The beams derived from the first answer are returned after it,
        // and the re-query prefills the alternative as an assistant
        // turn without repeating `n_probs`.
        let (listener, port) = bind();
        let server = serve(listener, "openai", "perplexity");
        let yaml = format!(
            "name: openai
url: http://127.0.0.1:{port}/v1
type: openai
variants:
  - name: first
  - name: selected
    json:
      model: selected
      n_probs: 2
"
        );
        let endpoint: EndpointConfig = serde_yaml::from_str(&yaml).unwrap();
        let mut client = ApiClient::new(endpoint, None, test_markers());
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        let payload = RequestPayload::Messages(variant_messages());
        let response = client.query_variant(&payload, 0, 1).await.unwrap();
        assert_eq!(response.variant, 1);
        assert_eq!(response.entries.len(), 2);
        assert_eq!(
            response.entries[0].as_ref().unwrap().response,
            "<|start|>\na<|/start|>"
        );
        assert_eq!(
            response.entries[1].as_ref().unwrap().response,
            "<|start|>\nb<|/start|>"
        );
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request["model"], "selected");
            assert_eq!(request["messages"][1]["content"], "USR");
        }
        assert_eq!(requests[0]["n_probs"], 2);
        assert!(requests[1].get("n_probs").is_none());
        assert_eq!(
            requests[1]["messages"][2],
            serde_json::json!({
                "role": "assistant", "content": "<|start|>\nb"
            })
        );
    }

    #[tokio::test]
    async fn test_patchpal_invalid_payload_is_rejected_without_http() {
        let (listener, port) = bind();
        let server = serve(listener, "patchpal", "");
        let endpoint: EndpointConfig = serde_yaml::from_str(&format!(
            "name: patchpal
url: http://127.0.0.1:{port}/v1
type: patchpal
retries: 0
"
        ))
        .unwrap();
        let mut client = ApiClient::new(endpoint, None, test_markers());
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (payload, expected) in [
            (
                RequestPayload::Messages(variant_messages()),
                "Patchpal requires a typed patch/code payload",
            ),
            (
                RequestPayload::Patchpal {
                    patch: String::new(),
                    code: String::new(),
                },
                "Patchpal request requires a nonempty patch",
            ),
        ] {
            assert_eq!(
                client
                    .query_variant(&payload, 0, 0)
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        assert!(server.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_patchpal_preserves_raw_patch_and_code_on_the_wire() {
        let (listener, port) = bind();
        let server = serve(listener, "patchpal", "");
        let endpoint: EndpointConfig = serde_yaml::from_str(&format!(
            "name: patchpal
url: http://127.0.0.1:{port}/v1
type: patchpal
retries: 0
"
        ))
        .unwrap();
        let mut client = ApiClient::new(endpoint, None, test_markers());
        client.client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cases = [
            ("@@ -0,0 +1 @@\n+inserted\n", ""),
            ("unterminated patch", "terminated code\n"),
            ("terminated patch\n", "unterminated code"),
            ("unterminated patch", "unterminated code"),
            ("patch\n\n", "code\n\n"),
            (
                "<|patch|>\n<|/patch|>\n<|code|>\n<|/code|>\nmore patch",
                "<|patch|>\n<|/patch|>\n<|code|>\n<|/code|>\nmore code",
            ),
            ("+\"<|/patch|>\"\r\n+é\t\0", "\"<|/code|>\"\r\n代码\t\0"),
        ];
        for (patch, code) in cases {
            let payload = RequestPayload::Patchpal {
                patch: patch.to_owned(),
                code: code.to_owned(),
            };
            let response = client.query_variant(&payload, 0, 0).await.unwrap();
            assert!(response.entries[0].is_ok());
        }
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), cases.len());
        for (request, (patch, code)) in requests.iter().zip(cases) {
            assert_eq!(
                request["params"]["patch"].as_str().unwrap().as_bytes(),
                patch.as_bytes()
            );
            assert_eq!(
                request["params"]["code"].as_str().unwrap().as_bytes(),
                code.as_bytes()
            );
        }
    }

    #[tokio::test]
    async fn test_chat_rejects_patchpal_payload_without_http() {
        for mode in ["openai", "anthropic"] {
            let (listener, port) = bind();
            let server = serve(listener, mode, "");
            let endpoint: EndpointConfig = serde_yaml::from_str(&format!(
                "name: chat
url: http://127.0.0.1:{port}/v1
type: {mode}
retries: 0
"
            ))
            .unwrap();
            let client = ApiClient::new(endpoint, None, test_markers());
            let payload = RequestPayload::Patchpal {
                patch: "patch".into(),
                code: "".into(),
            };
            assert_eq!(
                client
                    .query_variant(&payload, 0, 0)
                    .await
                    .unwrap_err()
                    .to_string(),
                "Chat endpoint requires messages"
            );
            assert!(server.requests.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn test_is_streaming() {
        let payload = serde_json::json!({ "stream": true });
        assert!(ApiClient::is_streaming(&payload));

        let payload = serde_json::json!({ "stream": false });
        assert!(!ApiClient::is_streaming(&payload));

        let payload = serde_json::json!({});
        assert!(!ApiClient::is_streaming(&payload));
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
