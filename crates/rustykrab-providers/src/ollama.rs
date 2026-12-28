use crate::backoff::retry_delay;
use crate::line_buffer::LineBuffer;
use async_trait::async_trait;
use rustykrab_core::error::Result;
use rustykrab_core::model::{
    CallOptions, ModelCheck, ModelProvider, ModelResponse, StopReason, StreamEvent, Usage,
};
use rustykrab_core::tool_block::{self, ToolBlockObservation, ToolBlockTracker};
use rustykrab_core::types::{Message, MessageContent, Role, ToolCall, ToolSchema};
use rustykrab_core::Error;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Duration;
use uuid::Uuid;

/// Maximum number of retries for transient errors (429, 5xx).
const MAX_RETRIES: u32 = 3;
/// Base delay for exponential backoff (doubles each retry, with jitter).
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);

/// Context window RustyKrab pins by default when the operator hasn't chosen
/// one.
///
/// Pinning matters for KV-cache reuse. Ollama sizes a model runner's KV cache
/// from the `num_ctx` of the request that loads it; a later request asking for
/// a different `num_ctx` forces the scheduler to tear the runner down and
/// reload it, discarding every cached prefix. Omitting `num_ctx` entirely is
/// worse still: the client then has no idea how much context the server
/// actually allocated, so its own input budget (below) is a guess, and a
/// prompt that overshoots gets silently truncated server-side — which moves
/// the truncation point every turn and defeats prefix caching completely.
///
/// 128k matches `DEFAULT_CONTEXT_CEILING` in the agent's compaction config, so
/// the provider's window and the compaction budget agree instead of one
/// silently capping the other. It is clamped down to the model's own native
/// length at startup, so a smaller model still gets a sane value.
///
/// This costs VRAM — but far less than the linear intuition suggests, at
/// least for the architectures we target. Measured on gemma4:26b (Q4_K_M,
/// M1 Max), resident size against window:
///
/// ```text
///   4k → 17.38 GB     32k → 17.66 GB     128k → 18.57 GB
///   8k → 17.61 GB     64k → 18.30 GB
/// ```
///
/// 32× the context for 1.2 GB, because Gemma interleaves local and global
/// attention and only the global layers hold a full-length cache. Generation
/// throughput was flat at ~51 t/s across that whole range; the only cost that
/// grows is prompt processing on proportionally larger prompts (~517 → ~413
/// tokens/s). A dense-attention model will not be this cheap.
///
/// The daemon sets a model's window in `models.toml` (`context_window`);
/// lower it there if the model won't fit, or halve the cache with
/// `OLLAMA_KV_CACHE_TYPE=q8_0` (see README).
const DEFAULT_NUM_CTX: u32 = 131_072;

/// Default `keep_alive` sent with every request: how long Ollama keeps the
/// model (and its KV cache) resident after the request finishes. Ollama's own
/// default is 5 minutes, which is far too short for a chat gateway that sees
/// sporadic traffic — every message after a quiet spell pays a full model
/// reload plus a cold-cache prompt eval. The daemon sets it per model in
/// `models.toml` (`keep_alive`).
const DEFAULT_KEEP_ALIVE: &str = "30m";

/// Configuration for Ollama model inference.
#[derive(Debug, Clone)]
pub struct OllamaConfig {
    /// Temperature for sampling (0.0 = deterministic, 0.7 = creative).
    pub temperature: f32,
    /// Explicit context-window size sent to the Ollama server as
    /// `options.num_ctx`. Defaults to [`DEFAULT_NUM_CTX`] so client and
    /// server agree on one stable window; see that constant for why pinning
    /// beats deferring. `None` restores the old behaviour of omitting the
    /// field so the server's `OLLAMA_CONTEXT_LENGTH` (or the per-model
    /// default) wins.
    pub num_ctx: Option<u32>,
    /// How long Ollama should keep the model resident after a request, in
    /// Ollama's duration syntax (`"30m"`, `"1h"`, `"-1"` for forever).
    /// `None` omits the field and takes the server's 5-minute default.
    pub keep_alive: Option<String>,
    /// Top-p nucleus sampling threshold.
    pub top_p: f32,
    /// Number of tokens to predict (-1 = unlimited, 0 = fill context).
    pub num_predict: i32,
    /// Enable thinking mode. `None` (the default) decides per model via
    /// [`think_support`]; `Some(_)` forces the answer. Ollama rejects
    /// `think` outright for models that don't support it, so this must not
    /// be sent unconditionally.
    pub think: Option<bool>,
}

/// Rough UTF-8 bytes-per-token ratio used for client-side context budgeting.
/// This is a heuristic, not the model's tokenizer. Count bytes, not Unicode
/// characters: treating every four CJK characters as one token badly understates
/// their cost. The runner additionally anchors its estimates on actual usage.
const CHARS_PER_TOKEN: usize = 4;

/// Per-message overhead (role tag, framing) the server adds on top of content.
const PER_MESSAGE_OVERHEAD_TOKENS: u32 = 4;

/// Tokens reserved for chat-template framing the client can't measure:
/// role tags, the tool-call preamble most templates emit, BOS/EOS scaffolding.
///
/// Tool schemas used to be lumped in here at a flat 2048. They aren't any
/// more — they're measured per request, because the real figure moves by an
/// order of magnitude as the model loads tools (~1.8k tokens for the set
/// seeded at turn 0, ~10k with the full catalog loaded). A flat guess
/// over-reserved on a fresh conversation and badly under-reserved on a
/// tool-heavy one, which is how a "trimmed" prompt could still overflow.
const FRAMING_OVERHEAD_TOKENS: u32 = 512;

/// Stand-in for the tool-schema block used by [`OllamaProvider::context_limit`],
/// which is called without knowing the conversation's active tool set. Sized
/// for a typical mid-conversation set; the per-request path measures the real
/// thing instead.
const ASSUMED_TOOL_TOKENS: u32 = 2048;

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            temperature: 0.1,
            num_ctx: Some(DEFAULT_NUM_CTX),
            keep_alive: Some(DEFAULT_KEEP_ALIVE.to_string()),
            top_p: 0.9,
            num_predict: 4096,
            think: None,
        }
    }
}

impl OllamaConfig {
    /// Configuration optimized for tool-calling tasks (low temperature).
    pub fn tool_calling() -> Self {
        Self {
            temperature: 0.0,
            num_predict: 4096,
            ..Self::default()
        }
    }

    /// Configuration for creative drafting (higher temperature).
    ///
    /// Note that `num_predict` is a sampling parameter, so varying it
    /// between presets does not force Ollama to reload the model runner —
    /// unlike `num_ctx`, which is deliberately shared across all presets so
    /// a process that mixes them keeps hitting the same warm KV cache.
    pub fn creative() -> Self {
        Self {
            temperature: 0.7,
            top_p: 0.95,
            num_predict: 16384,
            ..Self::default()
        }
    }
}

/// Ollama provider for local models (Gemma, Qwen, Llama, Mistral, etc.).
pub struct OllamaProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    config: OllamaConfig,
    /// Model's native context length discovered from `/api/show`.  Used to
    /// clamp the pinned `num_ctx` down to something the model can actually
    /// serve, and as the client-side input budget when `num_ctx`
    /// has been explicitly set to defer to the server.
    detected_ctx: Option<u32>,
    /// What Ollama itself reports the model can do, from `/api/show`.
    /// `None` when it could not be read (server unreachable, or a release
    /// predating the `capabilities` field), in which case the tag-matching
    /// heuristics stand in.
    detected_caps: Option<ModelCapabilities>,
    /// The tool block each conversation sent last, so a change can be
    /// reported against the conversation that made it. See
    /// [`OllamaProvider::note_tool_block`].
    tool_blocks: ToolBlockTracker,
}

impl OllamaProvider {
    pub fn new(model: impl Into<String>) -> Self {
        // Large prompts can easily take more than five minutes for prompt
        // evaluation on a local GPU, so allow up to 15 minutes per request
        // before we give up.  Can be overridden via `OLLAMA_TIMEOUT_SECS`.
        let timeout_secs = std::env::var("OLLAMA_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(900);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build HTTP client");
        Self {
            client,
            base_url: "http://localhost:11434".to_string(),
            model: model.into(),
            config: OllamaConfig::default(),
            detected_ctx: None,
            detected_caps: None,
            tool_blocks: ToolBlockTracker::new(),
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    pub fn with_config(mut self, config: OllamaConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.config.temperature = temperature;
        self
    }

    /// Get the model name.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Get the explicit `num_ctx` that will be sent to the server, if any.
    /// `None` means the server's own configuration is used.
    pub fn num_ctx(&self) -> Option<u32> {
        self.config.num_ctx
    }

    /// Get the `keep_alive` that will be sent with each request, if any.
    pub fn keep_alive(&self) -> Option<&str> {
        self.config.keep_alive.as_deref()
    }

    /// Whether the model will be asked to think.
    ///
    /// An explicit `config.think` wins, then `OLLAMA_THINK`, then what Ollama
    /// reports for the model, and only then the model-tag heuristic.
    pub fn resolved_think(&self) -> bool {
        self.config
            .think
            .unwrap_or_else(|| think_support(&self.model, self.detected_caps))
    }

    /// The value of the `think` field to send with a request, or `None` to
    /// omit it.
    ///
    /// Omitting is not the same as disabling. Ollama defaults a
    /// thinking-capable model to thinking, so leaving the field out asks for
    /// thinking; only an explicit `false` turns it off. Sending `false` to a
    /// model that cannot think is a 400, so it is omitted there — where
    /// omission genuinely does mean off.
    ///
    /// This is why `OLLAMA_THINK=false` used to be silently ineffective: the
    /// send sites read `if resolved_think() { think = true }`, so "off"
    /// produced no field at all and the model went on thinking.
    fn think_field(&self) -> Option<bool> {
        let wanted = self.resolved_think();
        if wanted {
            // `resolved_think` is only true when the model can think, or when
            // the operator forced it; either way, ask.
            Some(true)
        } else if model_can_think(&self.model, self.detected_caps) {
            // Capable, but told not to. This is the case that has to be
            // explicit.
            Some(false)
        } else {
            // Incapable: the field would be rejected, and omitting it is
            // already off.
            None
        }
    }

    /// Effective context window used for client-side input validation.
    /// Prefers the user's explicit `num_ctx`, then the value detected from
    /// the model via `/api/show`, else `None` (budget unknown).
    /// `think` for one call: the call's own choice where the model can
    /// think (sending the field to one that cannot is a 400), else the
    /// provider's.
    fn think_field_for(&self, wanted: Option<bool>) -> Option<bool> {
        match wanted {
            Some(think) if model_can_think(&self.model, self.detected_caps) => Some(think),
            _ => self.think_field(),
        }
    }

    /// The real chat implementation. `options.num_ctx` serves this one
    /// call at a different context window: both the client-side validation and
    /// the `num_ctx` sent to the server use it, so an expanded
    /// summarization call is not incorrectly refused against the everyday
    /// window before the model ever sees it. `options.max_output_tokens`
    /// and `options.think` replace the configured `num_predict` and
    /// thinking for this call.
    async fn chat_at(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        options: CallOptions,
    ) -> Result<ModelResponse> {
        let window_override = options.num_ctx;
        let window = window_override.or(self.effective_ctx());
        Self::validate_tool_history(messages)?;
        let ollama_messages = Self::build_messages(messages, self.supports_vision())?;
        // Fix #200: validate non-empty messages.
        if ollama_messages.is_empty() {
            return Err(Error::ModelBadRequest(
                "cannot call Ollama API with an empty message list".into(),
            ));
        }

        let ollama_tools = Self::build_tools(tools);
        let tool_tokens = estimate_tool_tokens(&ollama_tools);
        self.note_tool_block(&ollama_tools, tool_tokens);

        let configured = options
            .max_output_tokens
            .map_or(self.config.num_predict, |n| {
                i32::try_from(n).unwrap_or(i32::MAX)
            });
        let num_predict = clamp_num_predict(window, configured);
        Self::validate_input_budget(&ollama_messages, window, num_predict, tool_tokens)?;
        let think = self.think_field_for(options.think);

        let mut options = serde_json::json!({
            "temperature": self.config.temperature,
            "top_p": self.config.top_p,
            "num_predict": num_predict,
        });
        // Only override the server's context length when the user has asked
        // for it explicitly — otherwise leave `num_ctx` out so `OLLAMA_CONTEXT_LENGTH`
        // (or the model default) wins.
        if let Some(num_ctx) = window_override.or(self.config.num_ctx) {
            options["num_ctx"] = serde_json::json!(num_ctx);
        }

        let mut body = serde_json::json!({
            "model": self.model,
            "messages": ollama_messages,
            "stream": false,
            "options": options,
        });
        // `think` is rejected outright by models that don't support it, so
        // the field is omitted there. For a capable model both polarities are
        // sent explicitly — omitting it would leave thinking on.
        if let Some(think) = think {
            body["think"] = serde_json::json!(think);
        }
        // Keep the model — and with it the KV cache built from this prompt —
        // resident between turns. Without this Ollama evicts after five idle
        // minutes and the next message pays a reload plus a cold prompt eval.
        if let Some(keep_alive) = &self.config.keep_alive {
            body["keep_alive"] = serde_json::json!(keep_alive);
        }

        if !ollama_tools.is_empty() {
            body["tools"] = serde_json::to_value(&ollama_tools).map_err(Error::Serialization)?;
        }

        tracing::debug!(
            model = %self.model,
            base_url = %self.base_url,
            num_messages = ollama_messages.len(),
            num_ctx = ?self.config.num_ctx,
            num_tools = ollama_tools.len(),
            tool_tokens,
            trace_id = ?rustykrab_core::prompt_trace::current_trace_id(),
            "calling Ollama chat API"
        );
        rustykrab_core::prompt_trace::record_prompt(
            self.name(),
            &self.model,
            false,
            messages,
            tools,
        );

        let url = format!("{}/api/chat", self.base_url);

        let request_start = std::time::Instant::now();
        let mut last_err = None;
        for attempt in 0..=MAX_RETRIES {
            if attempt > 0 {
                let delay = retry_delay(RETRY_BASE_DELAY, attempt);
                tracing::warn!(attempt, "retrying Ollama API after {delay:?}");
                tokio::time::sleep(delay).await;
            }

            let resp = match self.client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    // Don't retry timeouts: retrying the same 99K-token prompt
                    // would just burn another 15-minute budget for the same
                    // failure.  The caller (agent loop) needs to reduce context
                    // or abort before re-trying.
                    if e.is_timeout() {
                        tracing::warn!(
                            model = %self.model,
                            num_messages = ollama_messages.len(),
                            num_ctx = ?self.config.num_ctx,
                            "Ollama request timed out — not retrying (reduce context or raise OLLAMA_TIMEOUT_SECS)"
                        );
                        return Err(Error::ModelProvider(format!(
                            "Ollama request timed out after the configured HTTP timeout. \
                             Reduce prompt size or raise OLLAMA_TIMEOUT_SECS: {e}"
                        )));
                    }
                    last_err = Some(Error::ModelProvider(format!(
                        "failed to connect to Ollama at {}: {e}. Is Ollama running?",
                        self.base_url
                    )));
                    continue;
                }
            };

            let status = resp.status();
            if status.is_success() {
                let raw_body = resp.text().await.map_err(|e| {
                    Error::ModelProvider(format!("failed to read Ollama response body: {e}"))
                })?;
                let ollama_resp: OllamaResponse = serde_json::from_str(&raw_body).map_err(|e| {
                    Error::ModelProvider(format!("failed to parse Ollama response: {e}"))
                })?;
                let timings = ollama_resp.timings;
                let response = Self::parse_response(&self.model, ollama_resp)?;
                timings.log(
                    &self.model,
                    &response.usage,
                    None,
                    request_start.elapsed().as_millis() as u64,
                );

                // Debug: dump raw response when message text is empty
                // despite having completion tokens.
                if response.usage.completion_tokens > 0
                    && !response.message.content.has_tool_calls()
                    && response
                        .message
                        .content
                        .as_text()
                        .is_none_or(|t| t.is_empty())
                {
                    tracing::warn!(
                        completion_tokens = response.usage.completion_tokens,
                        ?response.stop_reason,
                        "empty message text with completion tokens — dumping raw response"
                    );
                    tracing::warn!(raw_body = %raw_body, "raw Ollama API response");
                }

                rustykrab_core::prompt_trace::record_response(
                    self.name(),
                    &self.model,
                    false,
                    &response.message,
                    &response.usage,
                    &response.stop_reason,
                    request_start.elapsed().as_millis() as u64,
                );
                return Ok(response);
            }

            let error_body = resp.text().await.unwrap_or_default();
            tracing::warn!(
                status = %status,
                num_ctx = ?self.config.num_ctx,
                num_messages = ollama_messages.len(),
                error_body = %error_body,
                "Ollama API error"
            );
            // Fix #186: map status codes to specific error variants.
            let error = Self::map_status_error(status, &error_body);
            let is_retryable = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 529)
                && !matches!(error, Error::ModelMalformedOutput(_));
            last_err = Some(error);

            if !is_retryable {
                break;
            }
        }

        Err(last_err.unwrap_or_else(|| Error::ModelProvider("request failed".into())))
    }

    pub fn effective_ctx(&self) -> Option<u32> {
        self.config.num_ctx.or(self.detected_ctx)
    }

    /// Query Ollama's `/api/show` endpoint for the loaded model's native
    /// context length.  Returns `Ok(None)` if the response shape is
    /// unfamiliar (e.g. an architecture we don't recognize).  Network and
    /// HTTP errors are propagated so the caller can decide how to react.
    pub async fn detect_context_window(&self) -> Result<Option<u32>> {
        Ok(self.detect_model_shape().await?.ctx)
    }

    /// Query `/api/show` for the model's native context length, the
    /// attention geometry needed to size its KV cache, and the capabilities
    /// Ollama reports for it.
    async fn detect_model_shape(&self) -> Result<ModelShape> {
        let url = format!("{}/api/show", self.base_url);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "model": self.model }))
            .send()
            .await
            .map_err(|e| Error::ModelProvider(format!("failed to query Ollama /api/show: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::map_status_error(status, &body));
        }

        let raw: serde_json::Value = resp.json().await.map_err(|e| {
            Error::ModelProvider(format!("failed to parse /api/show response: {e}"))
        })?;
        Ok(ModelShape {
            ctx: parse_context_length_from_show(&raw),
            geometry: parse_kv_geometry_from_show(&raw),
            caps: parse_capabilities_from_show(&raw),
        })
    }

    /// Report what the pinned window will cost in KV cache.
    ///
    /// Choosing `num_ctx` is a VRAM decision, and without this the operator
    /// has no way to make it except trial and error against an OOM. Logged at
    /// startup for the window actually in use, plus the model's native
    /// maximum so the gap between "what it supports" and "what it costs" is
    /// visible in one place.
    fn log_kv_cache_estimate(&self, geometry: KvGeometry, native_ctx: Option<u32>) {
        let Some(window) = self.effective_ctx() else {
            return;
        };
        // f16 is Ollama's default; OLLAMA_KV_CACHE_TYPE=q8_0 halves it.
        const F16: u64 = 2;
        let gib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0 * 1024.0);

        tracing::info!(
            num_ctx = window,
            layers = geometry.layers,
            kv_heads = geometry.kv_heads,
            kv_cache_gib_f16 = format!("{:.1}", gib(geometry.cache_bytes(window, F16))),
            kv_cache_gib_q8_0 = format!("{:.1}", gib(geometry.cache_bytes(window, 1))),
            native_ctx_kv_cache_gib_f16 = native_ctx
                .map(|n| format!("{:.1}", gib(geometry.cache_bytes(n, F16))))
                .unwrap_or_else(|| "unknown".to_string()),
            "estimated KV cache footprint (upper bound; sliding-window layers cost less)"
        );
    }

    /// Detect the model's native context length and cache it for client-side
    /// prompt-trimming purposes.  If the user has set an explicit `num_ctx`
    /// that exceeds the detected value, clamp it down so we don't OOM the
    /// server.  On any failure the cached value stays `None` and a warning
    /// is logged — startup must not fail just because Ollama is momentarily
    /// unreachable.
    pub async fn with_detected_context_window(mut self) -> Self {
        let ModelShape {
            ctx: detected,
            geometry,
            caps,
        } = match self.detect_model_shape().await {
            Ok(shape) => shape,
            Err(e) => {
                tracing::warn!(
                    model = %self.model,
                    num_ctx = ?self.config.num_ctx,
                    error = %e,
                    "failed to query /api/show"
                );
                return self;
            }
        };

        match detected {
            Some(detected) => {
                self.detected_ctx = Some(detected);
                match self.config.num_ctx {
                    Some(requested) if requested > detected => {
                        tracing::info!(
                            model = %self.model,
                            requested_num_ctx = requested,
                            detected_num_ctx = detected,
                            "clamping num_ctx to model's native context length"
                        );
                        self.config.num_ctx = Some(detected);
                    }
                    Some(requested) => {
                        tracing::debug!(
                            model = %self.model,
                            num_ctx = requested,
                            detected_num_ctx = detected,
                            "num_ctx fits within model's native context length"
                        );
                    }
                    None => {
                        tracing::debug!(
                            model = %self.model,
                            detected_num_ctx = detected,
                            "no explicit num_ctx set; deferring to server while using detected value for client-side trimming"
                        );
                    }
                }
            }
            None => {
                tracing::warn!(
                    model = %self.model,
                    num_ctx = ?self.config.num_ctx,
                    "could not detect model context length from /api/show"
                );
            }
        }

        match geometry {
            Some(geometry) => self.log_kv_cache_estimate(geometry, detected),
            None => tracing::debug!(
                model = %self.model,
                "could not read attention geometry from /api/show; skipping KV cache estimate"
            ),
        }

        self.detected_caps = caps;
        match caps {
            Some(caps) => tracing::info!(
                model = %self.model,
                vision = caps.vision,
                thinking = caps.thinking,
                "capabilities reported by Ollama"
            ),
            None => tracing::debug!(
                model = %self.model,
                "Ollama reported no capability list; falling back to model-tag heuristics"
            ),
        }
        self
    }

    /// Strip `<think>…</think>` blocks from assistant content so that
    /// model thinking is not re-submitted in conversation history.
    /// Gemma 4 and other thinking models embed reasoning inside these tags;
    /// re-sending them degrades output quality (see model card best practices).
    fn strip_thinking(text: &str) -> String {
        let mut result = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("<think>") {
            result.push_str(&rest[..start]);
            match rest[start..].find("</think>") {
                Some(end) => {
                    rest = &rest[start + end + "</think>".len()..];
                }
                None => {
                    // Unclosed <think> tag — drop everything from here.
                    rest = "";
                    break;
                }
            }
        }
        result.push_str(rest);
        result
    }

    /// Fix #195: returns Result to propagate serialization errors.
    fn build_messages(messages: &[Message], supports_vision: bool) -> Result<Vec<OllamaMessage>> {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        use rustykrab_core::types::ContentBlock;

        let mut out = Vec::with_capacity(messages.len());
        for msg in messages {
            let role = match msg.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };

            match &msg.content {
                MessageContent::Text(text) => {
                    // Strip <think> blocks from assistant messages so
                    // model thinking is not re-submitted in history.
                    let content = if msg.role == Role::Assistant && text.contains("<think>") {
                        let stripped = Self::strip_thinking(text);
                        tracing::debug!(
                            original_len = text.len(),
                            stripped_len = stripped.len(),
                            "stripped thinking blocks from assistant message"
                        );
                        stripped
                    } else {
                        text.clone()
                    };
                    out.push(OllamaMessage {
                        role: role.to_string(),
                        content: Some(content),
                        tool_calls: None,
                        images: None,
                    });
                }
                MessageContent::ToolCall(call) => out.push(OllamaMessage {
                    role: role.to_string(),
                    content: None,
                    tool_calls: Some(vec![OllamaToolCall {
                        function: OllamaFunction {
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        },
                    }]),
                    images: None,
                }),
                MessageContent::MultiToolCall(calls) => out.push(OllamaMessage {
                    role: role.to_string(),
                    content: None,
                    tool_calls: Some(
                        calls
                            .iter()
                            .map(|c| OllamaToolCall {
                                function: OllamaFunction {
                                    name: c.name.clone(),
                                    arguments: c.arguments.clone(),
                                },
                            })
                            .collect(),
                    ),
                    images: None,
                }),
                MessageContent::ToolResult(result) => {
                    // Fix #182: avoid double-serialization of string values.
                    // Fix #195: propagate serialization errors.
                    let content = match &result.output {
                        serde_json::Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).map_err(Error::Serialization)?,
                    };
                    out.push(OllamaMessage {
                        role: role.to_string(),
                        content: Some(content),
                        tool_calls: None,
                        images: None,
                    });
                    // Ollama's chat API has no image slot on a `tool` message,
                    // so surface any tool-produced images (e.g. screenshots)
                    // as a follow-up user message — but only for vision models.
                    if supports_vision && !result.images.is_empty() {
                        let imgs: Vec<String> = result
                            .images
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::Image { data, .. } => Some(STANDARD.encode(data)),
                                _ => None,
                            })
                            .collect();
                        if !imgs.is_empty() {
                            out.push(OllamaMessage {
                                role: "user".to_string(),
                                content: Some(
                                    "Images returned by the previous tool call:".to_string(),
                                ),
                                tool_calls: None,
                                images: Some(imgs),
                            });
                        }
                    }
                }
                MessageContent::MultiPart(blocks) => {
                    let text = blocks
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    // Ollama carries images at the message level as a list of
                    // base64 strings (no data-URI prefix). Callers only place
                    // `Image` blocks here for vision-capable models (gated
                    // upstream by `supports_vision`).
                    let images: Vec<String> = blocks
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Image { data, .. } => Some(STANDARD.encode(data)),
                            _ => None,
                        })
                        .collect();
                    out.push(OllamaMessage {
                        role: role.to_string(),
                        content: Some(text),
                        tool_calls: None,
                        images: (!images.is_empty()).then_some(images),
                    });
                }
            }
        }
        // The runner persists ordinary accompanying text separately from its
        // calls. Rejoin that one assistant turn on the wire, preserving the
        // text in the prefix instead of replacing it with content:null.
        let mut joined: Vec<OllamaMessage> = Vec::with_capacity(out.len());
        for mut message in out {
            if message.role == "assistant" && message.tool_calls.is_some() {
                if let Some(previous) = joined.last_mut().filter(|previous| {
                    previous.role == "assistant"
                        && previous.tool_calls.is_none()
                        && previous.images.is_none()
                }) {
                    previous.tool_calls = message.tool_calls.take();
                    continue;
                }
            }
            joined.push(message);
        }
        Ok(joined)
    }

    fn build_tools(tools: &[ToolSchema]) -> Vec<OllamaTool> {
        tools
            .iter()
            .map(|t| OllamaTool {
                r#type: "function".to_string(),
                function: OllamaToolDef {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: t.parameters.clone(),
                },
            })
            .collect()
    }

    /// Normalize tool-call arguments: some models (notably Gemma) return
    /// arguments as a JSON-encoded string rather than an object. Detect
    /// that case and parse it into a proper `Value::Object`.
    fn normalize_arguments(args: serde_json::Value) -> serde_json::Value {
        if let serde_json::Value::String(ref s) = args {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                if parsed.is_object() {
                    return parsed;
                }
            }
        }
        args
    }

    fn parse_response(model: &str, resp: OllamaResponse) -> Result<ModelResponse> {
        let cache_read_tokens = resp
            .timings
            .cached(resp.prompt_eval_count.unwrap_or(0))
            .unwrap_or(0);
        let msg = resp.message;

        // Fix #192: parse done_reason to detect truncation.
        let stop_reason = match resp.done_reason.as_deref() {
            Some("length") => StopReason::MaxTokens,
            _ => StopReason::EndTurn, // "stop" or absent → normal end
        };

        // Collect all tool calls.
        if let Some(tool_calls) = msg.tool_calls {
            if !tool_calls.is_empty() {
                let calls: Vec<ToolCall> = tool_calls
                    .into_iter()
                    .map(|tc| ToolCall {
                        id: Uuid::new_v4().to_string(),
                        name: tc.function.name,
                        arguments: Self::normalize_arguments(tc.function.arguments),
                    })
                    .collect();

                let content = if calls.len() == 1 {
                    MessageContent::ToolCall(calls.into_iter().next().unwrap())
                } else {
                    MessageContent::MultiToolCall(calls)
                };

                return Ok(ModelResponse {
                    message: Message::stamped(Role::Assistant, content),
                    usage: Usage {
                        prompt_tokens: resp.prompt_eval_count.unwrap_or(0),
                        completion_tokens: resp.eval_count.unwrap_or(0),
                        cache_read_tokens,
                        ..Default::default()
                    },
                    stop_reason: StopReason::ToolUse,
                    text: msg
                        .content
                        .map(|text| Self::strip_thinking(&text))
                        .filter(|text| !text.trim().is_empty()),
                });
            }
        }

        let text = msg.content.unwrap_or_default();
        if is_empty_generation(&text, resp.eval_count) {
            return Err(empty_response_error(
                model,
                resp.prompt_eval_count,
                resp.done_reason.as_deref(),
            ));
        }

        Ok(ModelResponse {
            message: Message::stamped(Role::Assistant, MessageContent::Text(text)),
            usage: Usage {
                prompt_tokens: resp.prompt_eval_count.unwrap_or(0),
                completion_tokens: resp.eval_count.unwrap_or(0),
                cache_read_tokens,
                ..Default::default()
            },
            stop_reason,
            text: None,
        })
    }

    /// Enforce the negotiated budget without changing the conversation.
    ///
    /// The former oldest-first trimmer could discard the objective, a date
    /// correction, or a tool call's matching result while the runner believed
    /// all of them were still present. Only the runner owns semantic compaction
    /// and durable recall; the wire adapter must either send the whole prepared
    /// request or refuse it before HTTP. In particular, it must not send an
    /// oversized last-user turn and rely on Ollama's silent truncation.
    ///
    /// Estimates are not native tokenizer counts, and images have model-specific
    /// costs not measured here. An unknown window cannot be enforced locally.
    fn validate_input_budget(
        messages: &[OllamaMessage],
        total_ctx: Option<u32>,
        num_predict: i32,
        tool_tokens: u32,
    ) -> Result<()> {
        let Some(total_ctx) = total_ctx else {
            return Ok(());
        };
        let budget = input_budget(total_ctx, num_predict, tool_tokens);
        let estimated = messages.iter().fold(0u32, |total, message| {
            total.saturating_add(estimate_message_tokens(message))
        });
        if budget == 0 || estimated > budget {
            tracing::warn!(
                num_ctx = total_ctx,
                tool_tokens,
                budget,
                estimated_input_tokens = estimated,
                messages = messages.len(),
                "refusing oversized Ollama request without dropping history; runner must compact"
            );
            return Err(Error::ContextBudgetExceeded {
                estimated_input_tokens: estimated as usize,
                input_budget_tokens: budget as usize,
            });
        }
        Ok(())
    }

    /// Validate pairing while core call ids are still available. Ollama's wire
    /// format omits ids, so validating after conversion cannot distinguish two
    /// parallel calls with identical names. Never repair by silently deleting
    /// an orphan result: it may be the only evidence of a completed action.
    fn validate_tool_history(messages: &[Message]) -> Result<()> {
        let mut pending = HashSet::new();
        for (index, message) in messages.iter().enumerate() {
            if let MessageContent::ToolResult(result) = &message.content {
                if message.role != Role::Tool || !pending.remove(result.call_id.as_str()) {
                    return Err(Error::ModelBadRequest(format!(
                        "Ollama tool history has an unmatched or duplicate result at message {index}"
                    )));
                }
                continue;
            }
            if !pending.is_empty() {
                return Err(Error::ModelBadRequest(format!(
                    "Ollama tool history has {} unresolved call(s) before message {index}",
                    pending.len()
                )));
            }
            let calls = message.content.tool_calls();
            if !calls.is_empty() && message.role != Role::Assistant {
                return Err(Error::ModelBadRequest(format!(
                    "Ollama tool calls must have assistant role at message {index}"
                )));
            }
            for call in calls {
                if call.id.is_empty() || !pending.insert(call.id.as_str()) {
                    return Err(Error::ModelBadRequest(format!(
                        "Ollama tool history has empty or duplicate call ids at message {index}"
                    )));
                }
            }
            if message.role == Role::Tool {
                return Err(Error::ModelBadRequest(format!(
                    "Ollama tool message {index} does not carry a paired tool result"
                )));
            }
        }
        if !pending.is_empty() {
            return Err(Error::ModelBadRequest(format!(
                "Ollama tool history ends with {} unresolved call(s)",
                pending.len()
            )));
        }
        Ok(())
    }

    /// Record the tool block about to be sent, log its fingerprint against
    /// the conversation sending it, and report when it differs from that
    /// conversation's previous request.
    ///
    /// This is not bookkeeping for its own sake. Chat templates render tool
    /// definitions into the prompt *prefix*, ahead of the conversation, so
    /// changing the tool set moves every subsequent token — the cached prefix
    /// stops matching at the tool block and the server re-evaluates the whole
    /// prompt. On a long conversation that is by far the most expensive thing
    /// that can happen to a turn, and it is invisible without this log line.
    ///
    /// Every request logs `tool block sent` with a fingerprint of the tools
    /// array it carries (`rustykrab_core::tool_block`), its conversation and
    /// trace ids, so "no tool-block change after turn 0" can be checked per
    /// run. The comparison is per conversation: a provider-wide one could not
    /// tell a mid-run load from runs interleaving on one model. Since the
    /// append path (plan section 12) a run's block is fixed from its first
    /// request; a change within a conversation is compaction folding its
    /// appended tools in, or a provider without the append capability.
    fn note_tool_block(&self, tools: &[OllamaTool], tool_tokens: u32) -> ToolBlockObservation {
        let seen = self.tool_blocks.observe(tool_block::fingerprint(tools));
        crate::log_tool_block("ollama", &seen, tools.len(), Some(tool_tokens));
        if seen.changed() {
            // Message text kept as it was, so older logs stay comparable.
            tracing::info!(
                conversation_id = %tool_block::display_id(seen.conversation_id),
                trace_id = %tool_block::display_id(
                    rustykrab_core::prompt_trace::current_trace_id()
                ),
                num_tools = tools.len(),
                tool_tokens,
                "tool set changed since the last request — Ollama must re-evaluate                  the whole prompt, since tool definitions sit in the cached prefix"
            );
        }

        // The runner uses context_limit_for_tools() for this exact tool set.
        // Keep a diagnostic when schema loading materially reduces the older
        // tool-independent budget; this is now compaction pressure, never
        // permission for the provider to discard history.
        if let Some(window) = self.effective_ctx() {
            let reserve = clamp_num_predict(Some(window), self.config.num_predict);
            let assumed = input_budget(window, reserve, ASSUMED_TOOL_TOKENS);
            let actual = input_budget(window, reserve, tool_tokens);
            let compaction_threshold = assumed / 100 * 85;
            if actual < compaction_threshold {
                tracing::warn!(
                    num_ctx = window,
                    tool_tokens,
                    input_budget = actual,
                    assumed_compaction_threshold = compaction_threshold,
                    "loaded tool schemas materially reduce context available for history"
                );
            }
        }
        seen
    }

    /// Map an HTTP status code to a specific error variant (#186).
    fn map_status_error(status: reqwest::StatusCode, body: &str) -> Error {
        // Ollama answers 500 when it cannot parse the model's own output as a
        // tool call. Typed, so the agent loop can tell the model rather than
        // resend a request that would fail the same way.
        if status.as_u16() == 500
            && [
                "XML syntax error",
                "error parsing tool call",
                "failed to parse tool call",
            ]
            .iter()
            .any(|marker| body.contains(marker))
        {
            return Error::ModelMalformedOutput(format!("Ollama API: {body}"));
        }
        match status.as_u16() {
            400 => Error::ModelBadRequest(format!("Ollama API: {body}")),
            401 | 403 => Error::ModelAuthError(format!("Ollama API: {body}")),
            // Model not pulled or unknown: retrying will not make it appear.
            404 => Error::NotFound(format!("Ollama API: {body}")),
            429 => Error::ModelRateLimit(format!("Ollama API: {body}")),
            _ => Error::ModelProvider(format!("Ollama API returned {status}: {body}")),
        }
    }
}

#[async_trait]
impl ModelProvider for OllamaProvider {
    fn name(&self) -> &str {
        "ollama"
    }

    fn local_model_tag(&self) -> Option<&str> {
        Some(&self.model)
    }

    /// A tool-independent input budget for callers without a concrete tool set.
    /// Actual turns use context_limit_for_tools(), including the same output
    /// clamp and schema reservation as the send path. Zero means no usable
    /// input budget; an invented floor would advertise space that cannot fit.
    fn context_limit(&self) -> Option<usize> {
        self.effective_ctx().map(|window| {
            let reserve = clamp_num_predict(Some(window), self.config.num_predict);
            input_budget(window, reserve, ASSUMED_TOOL_TOKENS) as usize
        })
    }

    fn context_limit_for_tools(&self, tools: &[ToolSchema]) -> Option<usize> {
        self.effective_ctx().map(|window| {
            let reserve = clamp_num_predict(Some(window), self.config.num_predict);
            let schema_tokens = estimate_tool_tokens(&Self::build_tools(tools));
            input_budget(window, reserve, schema_tokens) as usize
        })
    }

    /// The raw pinned window, as distinct from the input budget above.
    /// Actual usage (`prompt_eval_count` + `eval_count`) is measured
    /// against this figure — Ollama reports the *full* prompt token count
    /// even on a prefix-cache hit, so callers can anchor context
    /// accounting to it.
    fn total_context_window(&self) -> Option<usize> {
        self.effective_ctx().map(|w| w as usize)
    }

    fn output_reserve_tokens(&self) -> usize {
        clamp_num_predict(self.effective_ctx(), self.config.num_predict).max(0) as usize
    }

    fn supports_vision(&self) -> bool {
        vision_support(&self.model, self.detected_caps)
    }

    /// Ollama's gemma4 and qwen3.5-family parsers return a call to any
    /// name, declared or not, and both default models called a tool first
    /// seen as JSON in a tool result 12 of 12 times (late binding
    /// experiment, 2026-09-24). A model whose template path rejects
    /// undeclared names sets `late_tool_binding = "rerender"` in its
    /// harness profile; that is data, not a branch here.
    fn accepts_undeclared_tool_calls(&self) -> bool {
        true
    }

    /// Asks `/api/show`, which reads the model's metadata without loading
    /// it. Ollama answers 404 for a model it does not have; any other
    /// failure (server down, a 500) leaves the answer unknown.
    async fn check_model(&self) -> ModelCheck {
        let url = format!("{}/api/show", self.base_url);
        // The chat client's timeout is sized for generation; a health probe
        // on a wedged Ollama must not hold the registry's refresh or startup.
        let resp = match self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(5))
            .json(&serde_json::json!({ "model": self.model }))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!(model = %self.model, error = %e, "could not ask Ollama about the model");
                return ModelCheck::Unknown;
            }
        };
        match resp.status() {
            s if s.is_success() => ModelCheck::Available,
            reqwest::StatusCode::NOT_FOUND => ModelCheck::Missing(format!(
                "Ollama at {} has no model `{}`",
                self.base_url, self.model
            )),
            s => {
                tracing::warn!(model = %self.model, status = %s, "Ollama /api/show did not say whether the model exists");
                ModelCheck::Unknown
            }
        }
    }

    async fn chat(&self, messages: &[Message], tools: &[ToolSchema]) -> Result<ModelResponse> {
        self.chat_at(messages, tools, CallOptions::default()).await
    }

    async fn chat_with_ctx(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        num_ctx: u32,
    ) -> Result<ModelResponse> {
        self.chat_at(
            messages,
            tools,
            CallOptions {
                num_ctx: Some(num_ctx),
                ..CallOptions::default()
            },
        )
        .await
    }

    async fn chat_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        options: CallOptions,
    ) -> Result<ModelResponse> {
        self.chat_at(messages, tools, options).await
    }

    /// Fix #175: streaming implementation using Ollama NDJSON.
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        on_event: &(dyn Fn(StreamEvent) + Send + Sync),
    ) -> Result<ModelResponse> {
        Self::validate_tool_history(messages)?;
        let ollama_messages = Self::build_messages(messages, self.supports_vision())?;

        if ollama_messages.is_empty() {
            return Err(Error::ModelBadRequest(
                "cannot call Ollama API with an empty message list".into(),
            ));
        }

        let ollama_tools = Self::build_tools(tools);
        let tool_tokens = estimate_tool_tokens(&ollama_tools);
        self.note_tool_block(&ollama_tools, tool_tokens);

        // Same clamp as chat_at and context_limit_for_tools.
        let num_predict = clamp_num_predict(self.effective_ctx(), self.config.num_predict);

        Self::validate_input_budget(
            &ollama_messages,
            self.effective_ctx(),
            num_predict,
            tool_tokens,
        )?;

        let mut options = serde_json::json!({
            "temperature": self.config.temperature,
            "top_p": self.config.top_p,
            "num_predict": num_predict,
        });
        if let Some(num_ctx) = self.config.num_ctx {
            options["num_ctx"] = serde_json::json!(num_ctx);
        }

        let mut body = serde_json::json!({
            "model": self.model,
            "messages": ollama_messages,
            "stream": true,
            "options": options,
        });
        // `think` is rejected outright by models that don't support it, so
        // the field is omitted there. For a capable model both polarities are
        // sent explicitly — omitting it would leave thinking on.
        if let Some(think) = self.think_field() {
            body["think"] = serde_json::json!(think);
        }
        // Keep the model — and with it the KV cache built from this prompt —
        // resident between turns. Without this Ollama evicts after five idle
        // minutes and the next message pays a reload plus a cold prompt eval.
        if let Some(keep_alive) = &self.config.keep_alive {
            body["keep_alive"] = serde_json::json!(keep_alive);
        }

        if !ollama_tools.is_empty() {
            body["tools"] = serde_json::to_value(&ollama_tools).map_err(Error::Serialization)?;
        }

        tracing::debug!(
            model = %self.model,
            base_url = %self.base_url,
            num_messages = ollama_messages.len(),
            num_ctx = ?self.config.num_ctx,
            num_tools = ollama_tools.len(),
            tool_tokens,
            trace_id = ?rustykrab_core::prompt_trace::current_trace_id(),
            "calling Ollama chat API (streaming)"
        );
        rustykrab_core::prompt_trace::record_prompt(
            self.name(),
            &self.model,
            true,
            messages,
            tools,
        );

        let url = format!("{}/api/chat", self.base_url);

        // Retry the initial connection with the same backoff as the non-streaming path.
        let mut last_err = None;
        let mut resp = None;
        let request_start = std::time::Instant::now();
        for attempt in 0..=MAX_RETRIES {
            if attempt > 0 {
                let delay = retry_delay(RETRY_BASE_DELAY, attempt);
                tracing::warn!(attempt, "retrying Ollama streaming API after {delay:?}");
                tokio::time::sleep(delay).await;
            }

            let r = match self.client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    // Don't retry timeouts — see `chat` for rationale.
                    if e.is_timeout() {
                        tracing::warn!(
                            model = %self.model,
                            num_messages = ollama_messages.len(),
                            num_ctx = ?self.config.num_ctx,
                            "Ollama streaming request timed out — not retrying"
                        );
                        return Err(Error::ModelProvider(format!(
                            "Ollama streaming request timed out after the configured HTTP timeout. \
                             Reduce prompt size or raise OLLAMA_TIMEOUT_SECS: {e}"
                        )));
                    }
                    last_err = Some(Error::ModelProvider(format!(
                        "failed to connect to Ollama at {}: {e}. Is Ollama running?",
                        self.base_url
                    )));
                    continue;
                }
            };

            let status = r.status();
            if !status.is_success() {
                let error_body = r.text().await.unwrap_or_default();
                tracing::warn!(
                    status = %status,
                    num_ctx = ?self.config.num_ctx,
                    num_messages = ollama_messages.len(),
                    error_body = %error_body,
                    "Ollama streaming API error"
                );
                let error = Self::map_status_error(status, &error_body);
                let is_retryable = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 529)
                    && !matches!(error, Error::ModelMalformedOutput(_));
                last_err = Some(error);
                if !is_retryable {
                    break;
                }
                continue;
            }

            resp = Some(r);
            break;
        }
        let resp = resp.ok_or_else(|| {
            last_err.unwrap_or_else(|| Error::ModelProvider("request failed".into()))
        })?;

        // Parse newline-delimited JSON chunks. Raw bytes are buffered and
        // split on `\n` before UTF-8 decoding, so multi-byte codepoints
        // that span network chunks are reassembled instead of corrupted.
        let mut buffer = LineBuffer::new();
        let mut full_text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut prompt_eval_count: u32 = 0;
        let mut eval_count: u32 = 0;
        let mut timings = OllamaTimings::default();
        let mut first_output_ms: Option<u64> = None;
        let mut done_reason: Option<String> = None;
        // Ollama's last chunk says `done`; a stream that ends without it
        // was cut off.
        let mut saw_done = false;
        let mut flushed = false;

        let mut response = resp;
        let mut chunks_received: u64 = 0;
        let mut bytes_received: u64 = 0;
        let stream_start = std::time::Instant::now();
        loop {
            let read = match response.chunk().await {
                Ok(Some(chunk)) => {
                    chunks_received += 1;
                    bytes_received += chunk.len() as u64;
                    buffer.push_chunk(&chunk);
                    Ok(())
                }
                Ok(None) if saw_done => break, // stream finished normally
                // A last line sent without its newline is still read.
                Ok(None) if !flushed && buffer.len() > 0 => {
                    flushed = true;
                    buffer.push_chunk(b"\n");
                    Ok(())
                }
                Ok(None) => Err("the stream ended before Ollama's final chunk".to_string()),
                Err(e) => Err(format!("stream read error: {e}")),
            };
            match read {
                Ok(()) => {}
                Err(why) => {
                    let elapsed = stream_start.elapsed();
                    tracing::warn!(
                        error = %why,
                        model = %self.model,
                        base_url = %self.base_url,
                        chunks_received,
                        bytes_received,
                        elapsed_ms = elapsed.as_millis() as u64,
                        accumulated_text_len = full_text.len(),
                        tool_calls = tool_calls.len(),
                        buffer_len = buffer.len(),
                        "Ollama stream broke mid-response"
                    );
                    // Nothing generated yet: the empty-generation path below
                    // types it, as before. Once the model has said something,
                    // the partial reply is not an answer: a run that took it
                    // as its last word would end on half a sentence (or half
                    // a tool call) as if the model had finished.
                    if full_text.is_empty() && tool_calls.is_empty() {
                        break;
                    }
                    return Err(stream_cut_error(
                        &self.model,
                        &why,
                        full_text.len(),
                        bytes_received,
                    ));
                }
            }

            while let Some(line) = buffer.next_line() {
                let line = line.trim();

                if line.is_empty() {
                    continue;
                }

                let stream_chunk: OllamaStreamChunk = serde_json::from_str(line).map_err(|e| {
                    Error::ModelProvider(format!("failed to parse Ollama stream chunk: {e}"))
                })?;

                if let Some(ref content) = stream_chunk.message.content {
                    if !content.is_empty() {
                        first_output_ms
                            .get_or_insert_with(|| request_start.elapsed().as_millis() as u64);
                        full_text.push_str(content);
                        on_event(StreamEvent::TextDelta(content.clone()));
                    }
                }

                // Collect tool calls from the final chunk.
                if let Some(tcs) = stream_chunk.message.tool_calls {
                    for tc in tcs {
                        first_output_ms
                            .get_or_insert_with(|| request_start.elapsed().as_millis() as u64);
                        tool_calls.push(ToolCall {
                            id: Uuid::new_v4().to_string(),
                            name: tc.function.name,
                            arguments: Self::normalize_arguments(tc.function.arguments),
                        });
                    }
                }

                if stream_chunk.done {
                    saw_done = true;
                    prompt_eval_count = stream_chunk.prompt_eval_count.unwrap_or(0);
                    eval_count = stream_chunk.eval_count.unwrap_or(0);
                    timings = stream_chunk.timings;
                    done_reason = stream_chunk.done_reason;
                }
            }
        }

        let stream_elapsed = stream_start.elapsed();
        tracing::debug!(
            chunks_received,
            bytes_received,
            elapsed_ms = stream_elapsed.as_millis() as u64,
            text_len = full_text.len(),
            "Ollama stream completed"
        );

        let stop_reason = if !tool_calls.is_empty() {
            StopReason::ToolUse
        } else {
            match done_reason.as_deref() {
                Some("length") => StopReason::MaxTokens,
                _ => StopReason::EndTurn,
            }
        };

        let accompanying_text = (!tool_calls.is_empty())
            .then(|| Self::strip_thinking(&full_text))
            .filter(|text| !text.trim().is_empty());
        let content = if !tool_calls.is_empty() {
            if tool_calls.len() == 1 {
                MessageContent::ToolCall(tool_calls.into_iter().next().unwrap())
            } else {
                MessageContent::MultiToolCall(tool_calls)
            }
        } else {
            // Same silent-empty failure as the non-streaming path; a stream
            // that yields nothing must not read as a successful empty turn.
            if is_empty_generation(&full_text, Some(eval_count)) {
                return Err(empty_response_error(
                    &self.model,
                    Some(prompt_eval_count),
                    done_reason.as_deref(),
                ));
            }
            MessageContent::Text(full_text)
        };

        let response = ModelResponse {
            message: Message::stamped(Role::Assistant, content),
            usage: Usage {
                prompt_tokens: prompt_eval_count,
                completion_tokens: eval_count,
                cache_read_tokens: timings.cached(prompt_eval_count).unwrap_or(0),
                ..Default::default()
            },
            stop_reason,
            text: accompanying_text,
        };
        timings.log(
            &self.model,
            &response.usage,
            first_output_ms,
            request_start.elapsed().as_millis() as u64,
        );

        // Debug: dump response info when message text is empty
        // despite having completion tokens.
        if response.usage.completion_tokens > 0
            && !response.message.content.has_tool_calls()
            && response
                .message
                .content
                .as_text()
                .is_none_or(|t| t.is_empty())
        {
            tracing::warn!(
                completion_tokens = response.usage.completion_tokens,
                ?response.stop_reason,
                "streaming: empty message text with completion tokens"
            );
        }

        rustykrab_core::prompt_trace::record_response(
            self.name(),
            &self.model,
            true,
            &response.message,
            &response.usage,
            &response.stop_reason,
            stream_start.elapsed().as_millis() as u64,
        );
        on_event(StreamEvent::Done(response.clone()));
        Ok(response)
    }
}

/// A streamed reply that broke after the model had begun it: a provider
/// failure (`model provider error`, transient), never a finished turn, so
/// the caller does not take the partial text for the model's answer and
/// the controller's ladder retries it like any other upstream fault.
fn stream_cut_error(model: &str, why: &str, text_len: usize, bytes: u64) -> Error {
    Error::ModelProvider(format!(
        "Ollama stream for model {model} broke mid-response after {bytes} bytes \
         ({text_len} characters of text): {why}; the partial reply was discarded"
    ))
}

// --- Ollama API wire types (private) ---

#[derive(Serialize)]
struct OllamaMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OllamaToolCall>>,
    /// Base64-encoded images attached to this message (no data-URI prefix).
    /// Ollama's chat API takes images at the message level rather than as
    /// individual content blocks. Only populated for vision-capable models.
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct OllamaToolCall {
    function: OllamaFunction,
}

#[derive(Serialize, Deserialize)]
struct OllamaFunction {
    name: String,
    arguments: serde_json::Value,
}

#[derive(Serialize)]
struct OllamaTool {
    r#type: String,
    function: OllamaToolDef,
}

#[derive(Serialize)]
struct OllamaToolDef {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

/// What Ollama says a reply spent its time on, in nanoseconds, and how much of
/// the prompt it had cached. Only logged, so a value of an unexpected type
/// reads as absent and never fails the reply.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct OllamaTimings {
    #[serde(default, deserialize_with = "whole_number")]
    load_duration: Option<u64>,
    #[serde(default, deserialize_with = "whole_number")]
    prompt_eval_duration: Option<u64>,
    #[serde(default, deserialize_with = "whole_number")]
    eval_duration: Option<u64>,
    #[serde(default, deserialize_with = "whole_number")]
    prompt_eval_cached_count: Option<u64>,
}

fn whole_number<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_u64())
}

impl OllamaTimings {
    /// Prompt tokens served from the runner's cache, `None` when this Ollama
    /// does not report them.
    fn cached(&self, prompt_tokens: u32) -> Option<u32> {
        let cached = u32::try_from(self.prompt_eval_cached_count?).unwrap_or(u32::MAX);
        Some(cached.min(prompt_tokens))
    }

    /// One log line per completed reply. Prompt speed counts only the tokens
    /// evaluated, so it is left out when the cached count is not known.
    /// `first_output_ms` is what the caller waited for the first text or tool
    /// call, known only when streaming.
    fn log(&self, model: &str, usage: &Usage, first_output_ms: Option<u64>, elapsed_ms: u64) {
        let ms = |nanos: Option<u64>| nanos.map(|n| n / 1_000_000);
        let cached = self.cached(usage.prompt_tokens);
        let evaluated = cached.map(|cached| usage.prompt_tokens - cached);
        tracing::info!(
            model,
            prompt_tokens = usage.prompt_tokens,
            cached_tokens = cached,
            output_tokens = usage.completion_tokens,
            load_ms = ms(self.load_duration),
            prompt_eval_ms = ms(self.prompt_eval_duration),
            eval_ms = ms(self.eval_duration),
            prompt_tokens_per_sec =
                evaluated.and_then(|tokens| per_second(tokens, self.prompt_eval_duration)),
            output_tokens_per_sec = per_second(usage.completion_tokens, self.eval_duration),
            first_output_ms,
            elapsed_ms,
            "Ollama reply timings"
        );
    }
}

/// Whole tokens per second, or `None` when Ollama gave no duration.
fn per_second(tokens: u32, nanos: Option<u64>) -> Option<u64> {
    let nanos = nanos.filter(|n| *n > 0)?;
    Some((f64::from(tokens) * 1e9 / nanos as f64).round() as u64)
}

#[derive(Deserialize)]
struct OllamaResponse {
    message: OllamaResponseMessage,
    prompt_eval_count: Option<u32>,
    eval_count: Option<u32>,
    #[serde(flatten)]
    timings: OllamaTimings,
    /// Fix #192: parse done_reason to detect truncation.
    #[serde(default)]
    done_reason: Option<String>,
}

#[derive(Deserialize)]
struct OllamaResponseMessage {
    content: Option<String>,
    tool_calls: Option<Vec<OllamaToolCall>>,
}

/// Streaming chunk from Ollama's NDJSON response.
#[derive(Deserialize)]
struct OllamaStreamChunk {
    message: OllamaStreamMessage,
    done: bool,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<u32>,
    #[serde(default)]
    eval_count: Option<u32>,
    #[serde(flatten)]
    timings: OllamaTimings,
}

#[derive(Deserialize)]
struct OllamaStreamMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OllamaToolCall>>,
}

/// Clamp oversized positive generation reservations to half the window, so
/// input is not crowded out by the output setting alone. The same effective
/// reservation is used by context_limit and the request budget validator;
/// tool schemas and framing can still leave zero usable input, reported as such.
///
/// Negative and zero values are Ollama sentinels (unlimited / fill) and
/// pass through untouched.
fn clamp_num_predict(window: Option<u32>, configured: i32) -> i32 {
    match (window, configured) {
        (Some(w), p) if p > 0 && p as u32 >= w / 2 => {
            tracing::warn!(
                num_ctx = w,
                configured_num_predict = p,
                clamped_num_predict = w / 2,
                "num_predict does not fit the context window; clamping to half"
            );
            (w / 2) as i32
        }
        (_, p) => p,
    }
}

fn input_budget(window: u32, num_predict: i32, tool_tokens: u32) -> u32 {
    window
        .saturating_sub(num_predict.max(0) as u32)
        .saturating_sub(tool_tokens)
        .saturating_sub(FRAMING_OVERHEAD_TOKENS)
}

/// Measure the tool-schema block exactly as it will be serialized into the
/// request body. Tool definitions are rendered into the prompt *prefix* by
/// essentially every chat template Ollama ships, so this is both a real cost
/// against the window and — when the set changes mid-conversation — the point
/// at which the cached prefix stops matching.
fn estimate_tool_tokens(tools: &[OllamaTool]) -> u32 {
    let mut w = CountingWriter(0);
    // Serializing into an infallible sink cannot fail.
    let _ = serde_json::to_writer(&mut w, tools);
    w.0.div_ceil(CHARS_PER_TOKEN) as u32
}

/// Approximate the number of prompt tokens an `OllamaMessage` will cost.
/// Errs on the high side so trimming converges instead of oscillating.
fn estimate_message_tokens(msg: &OllamaMessage) -> u32 {
    let mut tokens = PER_MESSAGE_OVERHEAD_TOKENS;
    if let Some(c) = &msg.content {
        tokens = tokens.saturating_add(estimate_text_tokens(c));
    }
    if let Some(tcs) = &msg.tool_calls {
        for tc in tcs {
            tokens = tokens.saturating_add(8);
            tokens = tokens.saturating_add(estimate_text_tokens(&tc.function.name));
            tokens = tokens.saturating_add(estimate_json_tokens(&tc.function.arguments));
        }
    }
    tokens
}

/// `io::Write` sink that counts bytes without storing them, so a JSON
/// value's serialized size can be measured without allocating the string.
struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Estimate tokens for a JSON value from its serialized byte length.
/// Bytes ≥ chars, so multibyte content is over-counted slightly — this
/// errs on the high side, consistent with the trimming policy above.
fn estimate_json_tokens(v: &serde_json::Value) -> u32 {
    let mut w = CountingWriter(0);
    // Serializing a `Value` into an infallible sink cannot fail.
    let _ = serde_json::to_writer(&mut w, v);
    w.0.div_ceil(CHARS_PER_TOKEN) as u32
}

fn estimate_text_tokens(s: &str) -> u32 {
    s.len().div_ceil(CHARS_PER_TOKEN).min(u32::MAX as usize) as u32
}

/// Whether a finished response carries no assistant output whatsoever:
/// no text, no tool calls (checked by the caller), and zero generated
/// tokens.
///
/// The token count is what makes this safe to treat as a failure. A
/// thinking model legitimately returns empty `content` while spending
/// tokens on reasoning, and a tool call legitimately has no text — both
/// report `eval_count > 0`. Zero generated tokens means the server
/// produced nothing at all.
fn is_empty_generation(text: &str, eval_count: Option<u32>) -> bool {
    text.trim().is_empty() && eval_count.unwrap_or(0) == 0
}

/// Ollama can answer HTTP 200 with no output at all — no content, no tool
/// calls, zero generated tokens.
///
/// Observed on Ollama 0.32.15 with `qwen3.8:27b-mlx` whenever the prompt
/// overruns the server's context window: the MLX runner truncates, finds
/// no user turn left, and returns `done_reason: "stop"` with an absent
/// `eval_count`. The llama.cpp runner rejects the same request outright
/// with `no user query found in messages`, so which failure you get is a
/// property of the runner, not of the conversation.
///
/// Passing the empty string on as an assistant turn makes a failed call
/// indistinguishable from a successful one: the agent loop records an
/// empty reply, and a scheduled job "completes" having done nothing. Fail
/// loudly instead, matching the llama.cpp path.
fn empty_response_error(
    model: &str,
    prompt_tokens: Option<u32>,
    done_reason: Option<&str>,
) -> Error {
    Error::ModelEmptyResponse(format!(
        "Ollama returned an empty response from {model}: no content, no tool calls, \
         and zero generated tokens (prompt_eval_count={}, done_reason={}). The prompt \
         most likely overran the model's context window — lower the prompt size or \
         raise the model's context_window in models.toml.",
        prompt_tokens
            .map(|n| n.to_string())
            .unwrap_or_else(|| "absent".to_string()),
        done_reason.unwrap_or("absent"),
    ))
}

/// What Ollama reports a model can do, from `/api/show`'s `capabilities`.
///
/// Ollama knows this authoritatively — it is derived from the model's own
/// files rather than guessed from its name — so it beats any tag-matching
/// heuristic. Notably it distinguishes builds that share a tag prefix,
/// which a substring match cannot: `qwen3.8:27b-mlx` reports `vision`
/// while the plain `qwen3.8` family match says it has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelCapabilities {
    pub vision: bool,
    pub thinking: bool,
}

/// Everything worth reading out of one `/api/show` call.
#[derive(Debug, Clone, Copy, Default)]
struct ModelShape {
    ctx: Option<u32>,
    geometry: Option<KvGeometry>,
    caps: Option<ModelCapabilities>,
}

/// Pull the reported capability list out of an `/api/show` response.
/// Returns `None` when the field is absent, so the caller can tell
/// "Ollama says this model has no vision" apart from "Ollama did not say".
fn parse_capabilities_from_show(raw: &serde_json::Value) -> Option<ModelCapabilities> {
    let listed = raw.get("capabilities")?.as_array()?;
    let has = |name: &str| {
        listed
            .iter()
            .filter_map(|c| c.as_str())
            .any(|c| c.eq_ignore_ascii_case(name))
    };
    Some(ModelCapabilities {
        vision: has("vision"),
        thinking: has("thinking"),
    })
}

/// Attention geometry needed to size a model's KV cache, read from
/// `/api/show`'s `model_info` (which surfaces the GGUF metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvGeometry {
    /// Number of transformer blocks (layers).
    pub layers: u32,
    /// Key/value heads per layer. Smaller than the query head count on any
    /// model using grouped-query attention, which is what makes long
    /// contexts affordable at all.
    pub kv_heads: u32,
    /// Per-head key dimension.
    pub key_length: u32,
    /// Per-head value dimension.
    pub value_length: u32,
}

impl KvGeometry {
    /// Bytes of KV cache a context of `num_ctx` tokens needs, at
    /// `bytes_per_element` per stored scalar (2 for the f16 default, 1 for
    /// `OLLAMA_KV_CACHE_TYPE=q8_0`).
    ///
    /// This is an **upper bound**. Models that interleave sliding-window
    /// local attention with global attention — Gemma's architecture does
    /// exactly this — only allocate the full window for the global layers,
    /// so their real footprint is a fraction of this figure. Treat it as
    /// "no more than", not "exactly".
    pub fn cache_bytes(&self, num_ctx: u32, bytes_per_element: u64) -> u64 {
        let per_token = self.layers as u64
            * self.kv_heads as u64
            * (self.key_length as u64 + self.value_length as u64)
            * bytes_per_element;
        per_token * num_ctx as u64
    }
}

/// Read a `model_info` field that may be stored as a scalar or as a
/// per-layer array. Arrays take the maximum, so the estimate stays an
/// upper bound for models with heterogeneous layers.
fn model_info_u32(info: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<u32> {
    let v = info.get(key)?;
    let n = match v {
        serde_json::Value::Array(items) => items.iter().filter_map(|i| i.as_u64()).max()?,
        other => other.as_u64()?,
    };
    u32::try_from(n).ok().filter(|&n| n > 0)
}

/// Pull the attention geometry out of a `/api/show` response, so the KV
/// cache cost of a given window can be reported rather than guessed at.
/// Returns `None` when the metadata doesn't carry enough to compute it.
fn parse_kv_geometry_from_show(raw: &serde_json::Value) -> Option<KvGeometry> {
    let info = raw.get("model_info")?.as_object()?;
    let arch = info.get("general.architecture")?.as_str()?;

    let layers = model_info_u32(info, &format!("{arch}.block_count"))?;
    let kv_heads = model_info_u32(info, &format!("{arch}.attention.head_count_kv"))?;

    // `key_length`/`value_length` are optional in GGUF; when absent the head
    // dimension is embedding_length / head_count.
    let fallback_head_dim = || {
        let embedding = model_info_u32(info, &format!("{arch}.embedding_length"))?;
        let heads = model_info_u32(info, &format!("{arch}.attention.head_count"))?;
        Some(embedding / heads).filter(|&d| d > 0)
    };
    let key_length =
        model_info_u32(info, &format!("{arch}.attention.key_length")).or_else(fallback_head_dim)?;
    let value_length = model_info_u32(info, &format!("{arch}.attention.value_length"))
        .or_else(fallback_head_dim)?;

    Some(KvGeometry {
        layers,
        kv_heads,
        key_length,
        value_length,
    })
}

/// Pull a context-length value out of a `/api/show` response.  Ollama reports
/// it under `model_info` keyed by architecture (e.g. `llama.context_length`,
/// `qwen3.context_length`).  We accept any key suffixed `.context_length`.
fn parse_context_length_from_show(raw: &serde_json::Value) -> Option<u32> {
    let info = raw.get("model_info")?.as_object()?;

    let arch = raw
        .get("model_info")
        .and_then(|m| m.get("general.architecture"))
        .and_then(|v| v.as_str());

    if let Some(arch) = arch {
        let key = format!("{arch}.context_length");
        if let Some(v) = info.get(&key).and_then(|v| v.as_u64()) {
            return Some(v.min(u32::MAX as u64) as u32);
        }
    }

    // Fallback: any `*.context_length` field.
    for (k, v) in info {
        if k.ends_with(".context_length") {
            if let Some(n) = v.as_u64() {
                return Some(n.min(u32::MAX as u64) as u32);
            }
        }
    }
    None
}

/// Decide whether the configured Ollama model can accept image input.
///
/// Vision is a per-model property in Ollama (the same provider serves both
/// text-only and multimodal models). Resolution order, most to least
/// authoritative: the `OLLAMA_VISION` env var (`true`/`1`/`on` force it on,
/// `false`/`0`/`off` force it off, `auto` defers), then the capability list
/// Ollama reports for the model, then the `model_supports_vision` tag
/// heuristic for servers that report nothing.
fn vision_support(model: &str, reported: Option<ModelCapabilities>) -> bool {
    capability_override("OLLAMA_VISION")
        .or_else(|| reported.map(|c| c.vision))
        .unwrap_or_else(|| model_supports_vision(model))
}

/// Read a `true`/`false`/`auto` capability override from the environment.
/// `None` means "not set, or set to auto" — defer to whatever comes next in
/// the resolution order.
fn capability_override(var: &str) -> Option<bool> {
    match std::env::var(var)
        .ok()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        // "auto" or anything unrecognized: defer.
        _ => None,
    }
}

/// Whether the model is *able* to think, ignoring whether we want it to.
///
/// Ollama returns a 400 for a `think` field of either polarity against a
/// model with no thinking capability, so this gates whether the field can be
/// sent at all. Reported capabilities first, then the tag heuristic.
///
/// Deliberately does not consult `OLLAMA_THINK`: that is a preference, not a
/// capability, and conflating the two is what made the off switch
/// unreachable — "the operator said no" was indistinguishable from "the model
/// cannot", and both produced an omitted field.
fn model_can_think(model: &str, reported: Option<ModelCapabilities>) -> bool {
    reported
        .map(|c| c.thinking)
        .unwrap_or_else(|| model_supports_thinking(model))
}

/// Decide whether to ask the configured Ollama model to think.
///
/// Resolved the same way as vision: `OLLAMA_THINK` first (same
/// `true`/`false`/`auto` vocabulary as `OLLAMA_VISION`), then Ollama's
/// reported capabilities, then the tag heuristic.
fn think_support(model: &str, reported: Option<ModelCapabilities>) -> bool {
    capability_override("OLLAMA_THINK")
        .or_else(|| reported.map(|c| c.thinking))
        .unwrap_or_else(|| model_supports_thinking(model))
}

/// Heuristic match against known thinking-capable Ollama model families.
///
/// Thinking costs output tokens on every turn and its reasoning is stripped
/// from history before the next call, so it is worth enabling only where it
/// measurably helps tool-call accuracy. Users can force the answer either
/// way with `OLLAMA_THINK`.
fn model_supports_thinking(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    const THINKING_FAMILIES: &[&str] = &[
        "gemma4",
        "deepseek-r1",
        "deepseek-v3.1",
        "qwen3",
        "qwq",
        "gpt-oss",
        "magistral",
        "cogito",
        "smallthinker",
    ];
    THINKING_FAMILIES.iter().any(|fam| m.contains(fam))
}

/// Heuristic match against known vision-capable Ollama model families.
///
/// Matches on the model tag (e.g. `gemma4:26b`, `llava:13b`). New multimodal
/// families can be added here; when in doubt users can force the answer with
/// `OLLAMA_VISION`.
fn model_supports_vision(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    const VISION_FAMILIES: &[&str] = &[
        "gemma3",
        "gemma4",
        "llava",
        "bakllava",
        "llama3.2-vision",
        "llama4",
        "qwen2-vl",
        "qwen2.5vl",
        "qwen2.5-vl",
        "qwen3-vl",
        "minicpm-v",
        "moondream",
        "granite3.2-vision",
        "mistral-small3.1",
        "mistral-small3.2",
        "pixtral",
    ];
    VISION_FAMILIES.iter().any(|fam| m.contains(fam))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_timings_are_read_and_never_required() {
        let timed: OllamaResponse = serde_json::from_str(
            r#"{"message":{"content":"hi"},"done":true,"total_duration":9,"load_duration":2000000,
                "prompt_eval_count":1000,"prompt_eval_duration":2000000000,"prompt_eval_cached_count":900,"eval_count":50,"eval_duration":1000000000}"#,
        )
        .unwrap();
        assert_eq!(timed.timings.load_duration, Some(2_000_000));
        assert_eq!(
            per_second(1000, timed.timings.prompt_eval_duration),
            Some(500)
        );
        assert_eq!(per_second(50, timed.timings.eval_duration), Some(50));

        assert_eq!(timed.timings.cached(1000), Some(900));

        for odd in [
            "1.5",
            "1000000000.0",
            "\"1s\"",
            "-1",
            "null",
            "99999999999999999999",
        ] {
            let reply = format!(
                r#"{{"message":{{"content":"hi"}},"done":true,"eval_duration":{odd},"prompt_eval_cached_count":{odd}}}"#
            );
            let whole: OllamaResponse = serde_json::from_str(&reply).expect(odd);
            let chunk: OllamaStreamChunk = serde_json::from_str(&reply).expect(odd);
            assert_eq!(whole.timings.eval_duration, None, "{odd}");
            assert_eq!(chunk.timings.cached(10), None, "{odd}");
        }

        let bare: OllamaStreamChunk =
            serde_json::from_str(r#"{"message":{"content":"hi"},"done":false}"#).unwrap();
        assert_eq!(per_second(50, bare.timings.eval_duration), None);
        assert_eq!(per_second(50, Some(0)), None);
    }
    use chrono::Utc;

    /// Tool-block size used by the trimming tests. Chosen so that
    /// `TEST_TOOL_TOKENS + FRAMING_OVERHEAD_TOKENS` equals the flat 2048 these
    /// cases were originally written against, keeping their arithmetic intact.
    const TEST_TOOL_TOKENS: u32 = 1536;

    #[test]
    fn status_404_maps_to_not_found() {
        let err = OllamaProvider::map_status_error(
            reqwest::StatusCode::NOT_FOUND,
            r#"{"error":"model 'llama9' not found"}"#,
        );
        assert!(matches!(err, Error::NotFound(ref m) if m.contains("llama9")));
        assert_eq!(err.kind(), rustykrab_core::ToolErrorKind::NotFound);
    }

    /// Serves one `/api/chat` request on a loopback port and hands back the
    /// JSON body it was sent.
    async fn capture_one_chat() -> (String, tokio::task::JoinHandle<serde_json::Value>) {
        capture_chat_response(r#"{"model":"m","message":{"role":"assistant","content":"- summary"},"done":true,"done_reason":"stop","prompt_eval_count":10,"eval_count":3}"#).await
    }

    async fn capture_chat_response(
        reply: &'static str,
    ) -> (String, tokio::task::JoinHandle<serde_json::Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 8192];
            let body = loop {
                let n = socket.read(&mut buf).await.unwrap();
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let length: usize = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + length {
                        break text[split + 4..split + 4 + length].to_string();
                    }
                }
            };
            let reply = format!("{reply}\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            serde_json::from_str(&body).unwrap()
        });
        (url, served)
    }

    #[tokio::test]
    async fn a_summary_call_sends_its_own_allowance_with_thinking_off() {
        let (url, served) = capture_one_chat().await;
        let provider = OllamaProvider::new("qwen3.8:27b-mlx".to_string())
            .with_base_url(url)
            .with_config(OllamaConfig {
                num_ctx: Some(32_768),
                num_predict: 4_096,
                think: Some(true),
                ..OllamaConfig::default()
            });
        let messages = vec![Message {
            id: uuid::Uuid::new_v4(),
            role: Role::User,
            content: MessageContent::Text("summarize this".into()),
            created_at: Utc::now(),
            agent_version: None,
        }];
        let options = CallOptions {
            max_output_tokens: Some(7_680),
            think: Some(false),
            ..CallOptions::default()
        };
        let response = provider
            .chat_with_options(&messages, &[], options)
            .await
            .unwrap();
        assert_eq!(response.message.content.as_text(), Some("- summary"));
        let body = served.await.unwrap();
        assert_eq!(body["options"]["num_predict"], 7_680);
        assert_eq!(
            body["think"], false,
            "the call's choice, not the provider's"
        );
    }

    #[test]
    fn an_unparseable_reply_maps_to_malformed_output() {
        let err = OllamaProvider::map_status_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"XML syntax error on line 41: unexpected EOF"}"#,
        );
        assert!(matches!(err, Error::ModelMalformedOutput(ref m) if m.contains("line 41")));
        let err = OllamaProvider::map_status_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"llama runner process has terminated"}"#,
        );
        assert!(
            matches!(err, Error::ModelProvider(_)),
            "an ordinary 500 stays retryable"
        );
    }

    fn user_msg(content: &str) -> OllamaMessage {
        OllamaMessage {
            role: "user".to_string(),
            content: Some(content.to_string()),
            tool_calls: None,
            images: None,
        }
    }

    fn system_msg(content: &str) -> OllamaMessage {
        OllamaMessage {
            role: "system".to_string(),
            content: Some(content.to_string()),
            tool_calls: None,
            images: None,
        }
    }

    fn tool_msg(content: &str) -> OllamaMessage {
        OllamaMessage {
            role: "tool".to_string(),
            content: Some(content.to_string()),
            tool_calls: None,
            images: None,
        }
    }

    #[test]
    fn model_supports_vision_matches_known_families() {
        assert!(model_supports_vision("gemma4:26b"));
        assert!(model_supports_vision("gemma3:12b"));
        assert!(model_supports_vision("llava:13b"));
        assert!(model_supports_vision("llama3.2-vision:11b"));
        assert!(model_supports_vision("QWEN2.5VL:7B")); // case-insensitive

        assert!(!model_supports_vision("llama3.1:8b"));
        assert!(!model_supports_vision("mistral:7b"));
        assert!(!model_supports_vision("qwen2.5:7b")); // text-only sibling
    }

    #[test]
    fn build_messages_carries_images_for_multipart() {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        use rustykrab_core::types::ContentBlock;

        let png = vec![0x89u8, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let msg = Message {
            id: Uuid::new_v4(),
            role: Role::User,
            content: MessageContent::MultiPart(vec![
                ContentBlock::Text {
                    text: "what is this?".to_string(),
                },
                ContentBlock::Image {
                    media_type: "image/png".to_string(),
                    data: png.clone(),
                },
            ]),
            created_at: Utc::now(),
            agent_version: None,
        };

        let built = OllamaProvider::build_messages(&[msg], true).expect("build_messages");
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].content.as_deref(), Some("what is this?"));
        let images = built[0].images.as_ref().expect("images present");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0], STANDARD.encode(&png));
        // Images must serialize as a bare base64 string with no data-URI prefix.
        assert!(!images[0].starts_with("data:"));
    }

    #[test]
    fn build_messages_omits_images_when_none() {
        let msg = Message {
            id: Uuid::new_v4(),
            role: Role::User,
            content: MessageContent::Text("hello".to_string()),
            created_at: Utc::now(),
            agent_version: None,
        };
        let built = OllamaProvider::build_messages(&[msg], false).expect("build_messages");
        assert!(built[0].images.is_none());
        // `images` must be skipped entirely in the wire payload when absent.
        let json = serde_json::to_value(&built[0]).unwrap();
        assert!(json.get("images").is_none());
    }

    fn tool_result_with_image(png: &[u8]) -> Message {
        use rustykrab_core::types::{ContentBlock, ToolResult};
        Message {
            id: Uuid::new_v4(),
            role: Role::Tool,
            content: MessageContent::ToolResult(ToolResult {
                call_id: "call-1".to_string(),
                output: serde_json::json!({ "ok": true }),
                is_error: false,
                images: vec![ContentBlock::Image {
                    media_type: "image/png".to_string(),
                    data: png.to_vec(),
                }],
            }),
            created_at: Utc::now(),
            agent_version: None,
        }
    }

    #[test]
    fn tool_result_images_become_followup_user_message_for_vision_models() {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;

        let png = vec![0x89u8, 0x50, 0x4e, 0x47];
        let built =
            OllamaProvider::build_messages(&[tool_result_with_image(&png)], true).expect("build");
        // One `tool` message plus an injected `user` message carrying the image.
        assert_eq!(built.len(), 2);
        assert_eq!(built[0].role, "tool");
        assert!(built[0].images.is_none());
        assert_eq!(built[1].role, "user");
        let imgs = built[1].images.as_ref().expect("follow-up images");
        assert_eq!(imgs, &vec![STANDARD.encode(&png)]);
    }

    #[test]
    fn tool_result_images_dropped_for_text_only_models() {
        let png = vec![0x89u8, 0x50, 0x4e, 0x47];
        let built =
            OllamaProvider::build_messages(&[tool_result_with_image(&png)], false).expect("build");
        // No follow-up user message when the model can't see images.
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].role, "tool");
    }

    #[test]
    fn parses_context_length_from_architecture_keyed_field() {
        let raw = serde_json::json!({
            "model_info": {
                "general.architecture": "llama",
                "llama.context_length": 32768u64,
            }
        });
        assert_eq!(parse_context_length_from_show(&raw), Some(32768));
    }

    #[test]
    fn parses_context_length_from_unknown_architecture_via_suffix_match() {
        let raw = serde_json::json!({
            "model_info": {
                "general.architecture": "novel-arch",
                "novel-arch.context_length": 16384u64,
            }
        });
        assert_eq!(parse_context_length_from_show(&raw), Some(16384));
    }

    #[test]
    fn parses_kv_geometry_from_explicit_key_value_lengths() {
        let raw = serde_json::json!({
            "model_info": {
                "general.architecture": "gemma4",
                "gemma4.block_count": 62u64,
                "gemma4.attention.head_count_kv": 8u64,
                "gemma4.attention.key_length": 256u64,
                "gemma4.attention.value_length": 256u64,
            }
        });
        assert_eq!(
            parse_kv_geometry_from_show(&raw),
            Some(KvGeometry {
                layers: 62,
                kv_heads: 8,
                key_length: 256,
                value_length: 256,
            })
        );
    }

    #[test]
    fn kv_geometry_falls_back_to_embedding_over_head_count() {
        // key_length/value_length are optional in GGUF; the head dimension
        // is then embedding_length / head_count.
        let raw = serde_json::json!({
            "model_info": {
                "general.architecture": "llama",
                "llama.block_count": 32u64,
                "llama.attention.head_count_kv": 8u64,
                "llama.attention.head_count": 32u64,
                "llama.embedding_length": 4096u64,
            }
        });
        let geo = parse_kv_geometry_from_show(&raw).expect("geometry");
        assert_eq!(geo.key_length, 128);
        assert_eq!(geo.value_length, 128);
    }

    #[test]
    fn kv_geometry_takes_the_max_of_per_layer_arrays() {
        // Some GGUFs store head_count_kv per layer. Taking the max keeps the
        // estimate an upper bound rather than an optimistic one.
        let raw = serde_json::json!({
            "model_info": {
                "general.architecture": "novel",
                "novel.block_count": 4u64,
                "novel.attention.head_count_kv": [2u64, 8u64, 2u64, 4u64],
                "novel.attention.key_length": 64u64,
                "novel.attention.value_length": 64u64,
            }
        });
        assert_eq!(parse_kv_geometry_from_show(&raw).unwrap().kv_heads, 8);
    }

    #[test]
    fn kv_geometry_is_none_without_enough_metadata() {
        let raw = serde_json::json!({
            "model_info": { "general.architecture": "llama", "llama.block_count": 32u64 }
        });
        assert_eq!(parse_kv_geometry_from_show(&raw), None);
    }

    #[test]
    fn kv_cache_bytes_scale_linearly_with_window_and_element_size() {
        let geo = KvGeometry {
            layers: 62,
            kv_heads: 8,
            key_length: 256,
            value_length: 256,
        };
        // 62 layers * 8 heads * 512 dims * 2 bytes = 507,904 bytes per token.
        assert_eq!(geo.cache_bytes(1, 2), 507_904);
        assert_eq!(geo.cache_bytes(1024, 2), 507_904 * 1024);
        // q8_0 halves it.
        assert_eq!(geo.cache_bytes(1024, 1), 507_904 * 512);
    }

    #[test]
    fn returns_none_when_no_context_length_present() {
        let raw = serde_json::json!({
            "model_info": {
                "general.architecture": "llama",
            }
        });
        assert_eq!(parse_context_length_from_show(&raw), None);
    }

    #[test]
    fn returns_none_when_model_info_missing() {
        let raw = serde_json::json!({});
        assert_eq!(parse_context_length_from_show(&raw), None);
    }

    fn assistant_msg(content: &str) -> OllamaMessage {
        OllamaMessage {
            role: "assistant".into(),
            content: Some(content.into()),
            tool_calls: None,
            images: None,
        }
    }

    #[test]
    fn budget_guard_preserves_fitting_messages() {
        let messages = vec![
            system_msg("sys"),
            user_msg("objective"),
            assistant_msg("direction"),
            user_msg("latest correction"),
        ];
        let before = serde_json::to_value(&messages).unwrap();
        OllamaProvider::validate_input_budget(&messages, Some(8192), 1024, TEST_TOOL_TOKENS)
            .unwrap();
        assert_eq!(serde_json::to_value(&messages).unwrap(), before);
    }

    #[test]
    fn unknown_window_does_not_claim_budget_enforcement() {
        let messages = vec![user_msg(&"x".repeat(40000))];
        OllamaProvider::validate_input_budget(&messages, None, 1024, TEST_TOOL_TOKENS).unwrap();
    }

    #[test]
    fn oversized_history_refuses_without_discarding_objective_or_correction() {
        let messages = vec![
            system_msg("sys"),
            user_msg("original objective"),
            assistant_msg(&"x".repeat(40000)),
            user_msg("latest correction"),
            tool_msg("terminal evidence"),
        ];
        let before = serde_json::to_value(&messages).unwrap();
        assert!(matches!(
            OllamaProvider::validate_input_budget(&messages, Some(4096), 1024, TEST_TOOL_TOKENS),
            Err(Error::ContextBudgetExceeded { .. })
        ));
        assert_eq!(serde_json::to_value(&messages).unwrap(), before);
    }

    #[test]
    fn oversized_latest_message_is_never_sent_anyway() {
        let messages = vec![system_msg("sys"), user_msg(&"x".repeat(40000))];
        assert!(matches!(
            OllamaProvider::validate_input_budget(&messages, Some(4096), 1024, TEST_TOOL_TOKENS),
            Err(Error::ContextBudgetExceeded { .. })
        ));
    }

    #[test]
    fn zero_usable_budget_is_not_a_fictitious_floor() {
        assert!(matches!(
            OllamaProvider::validate_input_budget(&[], Some(1024), 512, 4096),
            Err(Error::ContextBudgetExceeded {
                input_budget_tokens: 0,
                ..
            })
        ));
    }

    #[test]
    fn unicode_estimate_counts_utf8_bytes_not_scalars() {
        assert_eq!(estimate_text_tokens("日本語"), 3);
        assert_eq!(estimate_text_tokens("abcd"), 1);
    }

    fn history_message(role: Role, content: MessageContent) -> Message {
        Message {
            id: Uuid::new_v4(),
            role,
            content,
            created_at: Utc::now(),
            agent_version: None,
        }
    }

    #[test]
    fn parallel_tool_pairs_are_validated_before_ids_are_erased() {
        use rustykrab_core::types::ToolResult;
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "browser".into(),
            arguments: serde_json::json!({}),
        };
        let result = |id: &str| {
            history_message(
                Role::Tool,
                MessageContent::ToolResult(ToolResult {
                    call_id: id.into(),
                    output: serde_json::json!({"outcome":"unknown"}),
                    is_error: true,
                    images: vec![],
                }),
            )
        };
        let calls = history_message(
            Role::Assistant,
            MessageContent::MultiToolCall(vec![call("a"), call("b")]),
        );
        let complete = vec![calls.clone(), result("b"), result("a")];
        OllamaProvider::validate_tool_history(&complete).unwrap();
        for invalid in [
            vec![calls.clone()],
            vec![result("a")],
            vec![calls.clone(), result("a"), result("a")],
            vec![
                calls,
                result("a"),
                history_message(Role::User, MessageContent::Text("followup".into())),
                result("b"),
            ],
        ] {
            assert!(OllamaProvider::validate_tool_history(&invalid).is_err());
        }
    }

    // ---- Empty-generation guard ------------------------------------------

    fn parse_raw(v: serde_json::Value) -> Result<ModelResponse> {
        OllamaProvider::parse_response("test-model", serde_json::from_value(v).unwrap())
    }

    #[test]
    fn mixed_text_survives_persistence_and_the_next_wire_request() {
        for count in [1, 2] {
            let calls: Vec<_> = (0..count)
                .map(|_| {
                    serde_json::json!({
                        "function":{"name":"exec","arguments":{"command":"git status"}}
                    })
                })
                .collect();
            let response = parse_raw(serde_json::json!({
                "message":{"content":"<think>private</think>Preserve broad Bash; resolve, test and commit.","tool_calls":calls},
                "prompt_eval_count":100,"eval_count":75,"done_reason":"stop"
            })).unwrap();
            let text = response
                .text
                .expect("ordinary accompanying content retained");
            assert_eq!(text, "Preserve broad Bash; resolve, test and commit.");
            let history = vec![
                Message::stamped(Role::Assistant, MessageContent::Text(text.clone())),
                response.message,
            ];
            let persisted: Vec<Message> =
                serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
            let wire = OllamaProvider::build_messages(&persisted, false).unwrap();
            assert_eq!(wire.len(), 1);
            assert_eq!(wire[0].content.as_deref(), Some(text.as_str()));
            assert_eq!(wire[0].tool_calls.as_ref().unwrap().len(), count);
            assert!(!serde_json::to_string(&wire).unwrap().contains("private"));
        }
    }

    #[tokio::test]
    async fn streamed_mixed_text_is_returned_for_durable_history() {
        let (url,served)=capture_chat_response(r#"{"model":"m","message":{"content":"Preserve the new policy.","tool_calls":[{"function":{"name":"exec","arguments":{"command":"git status"}}}]},"done":true,"done_reason":"stop","prompt_eval_count":100,"eval_count":75}"#).await;
        let provider = OllamaProvider::new("fixture").with_base_url(url);
        let response = provider
            .chat_stream(
                &[Message::stamped(
                    Role::User,
                    MessageContent::Text("resolve".into()),
                )],
                &[],
                &|_| {},
            )
            .await
            .unwrap();
        served.await.unwrap();
        assert_eq!(response.text.as_deref(), Some("Preserve the new policy."));
        assert_eq!(response.message.content.tool_calls().len(), 1);
    }

    /// Serve one HTTP response written as `raw` (head and body), then close
    /// the connection, whatever the head promised.
    async fn serve_raw(raw: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 65536];
            let mut seen = Vec::new();
            // Read the request head and body before answering.
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let length: usize = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if seen.len() >= split + 4 + length {
                        break;
                    }
                }
            }
            socket.write_all(raw.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            // Dropped: the connection closes here.
        });
        url
    }

    fn ask(text: &str) -> Vec<Message> {
        vec![Message::stamped(
            Role::User,
            MessageContent::Text(text.into()),
        )]
    }

    /// A stream that breaks after the model began its reply is a provider
    /// error, not a finished turn ending on the partial text (item
    /// f26aee16 closed done on half an answer this way).
    #[tokio::test]
    async fn a_stream_cut_mid_response_is_an_error_not_a_normal_end() {
        let body =
            "{\"message\":{\"content\":\"I edited src/lib.rs and will now\"},\"done\":false}\n";
        // The head promises far more than is sent: the body is cut off.
        let raw = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len() + 4096
        );
        let provider = OllamaProvider::new("fixture").with_base_url(serve_raw(raw).await);
        let err = provider
            .chat_stream(&ask("fix it"), &[], &|_| {})
            .await
            .expect_err("a cut stream must not read as the model's answer");
        assert!(matches!(err, Error::ModelProvider(_)), "{err:?}");
        assert!(err.to_string().contains("mid-response"), "{err}");
        assert!(err.kind().retryable(), "transient, for the ladder to retry");

        // A connection that closes cleanly before Ollama's final `done`
        // chunk was cut off just the same.
        let raw = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\nconnection: close\r\n\r\n{body}"
        );
        let provider = OllamaProvider::new("fixture").with_base_url(serve_raw(raw).await);
        let err = provider
            .chat_stream(&ask("fix it"), &[], &|_| {})
            .await
            .expect_err("no final chunk: cut off");
        assert!(matches!(err, Error::ModelProvider(_)), "{err:?}");
    }

    /// A stream that breaks before the model said anything keeps its old
    /// typing (an empty generation), and a complete stream whose last line
    /// lacks its newline still ends normally.
    #[tokio::test]
    async fn a_stream_cut_before_content_or_ending_without_a_newline_keeps_its_old_meaning() {
        let raw = "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ncontent-length: 4096\r\nconnection: close\r\n\r\n".to_string();
        let provider = OllamaProvider::new("fixture").with_base_url(serve_raw(raw).await);
        let err = provider
            .chat_stream(&ask("fix it"), &[], &|_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ModelEmptyResponse(_)), "{err:?}");

        let body = "{\"message\":{\"content\":\"All \"},\"done\":false}\n{\"message\":{\"content\":\"done.\"},\"done\":true,\"done_reason\":\"stop\",\"eval_count\":3}";
        let raw = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let provider = OllamaProvider::new("fixture").with_base_url(serve_raw(raw).await);
        let response = provider
            .chat_stream(&ask("fix it"), &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(response.message.content.as_text(), Some("All done."));
        assert_eq!(response.stop_reason, StopReason::EndTurn);
    }

    /// The exact shape `qwen3.8:27b-mlx` returns when the prompt overruns
    /// its context window: 200 OK, `done_reason: "stop"`, no content and no
    /// `eval_count`. It must not become a successful empty assistant turn.
    #[test]
    fn empty_generation_is_an_error_not_an_empty_turn() {
        let err = parse_raw(serde_json::json!({
            "message": { "content": "" },
            "prompt_eval_count": 15045,
            "done_reason": "stop",
        }))
        .expect_err("a response with zero generated tokens must be an error");

        assert!(
            matches!(err, rustykrab_core::Error::ModelEmptyResponse(_)),
            "typed so the agent loop can tell silence from a failed call: {err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("empty response"), "got: {text}");
        assert!(
            text.contains("15045"),
            "prompt size must be reported: {text}"
        );
    }

    /// A tool call carries no text by design — the guard must not fire on it.
    #[test]
    fn tool_call_without_text_is_not_treated_as_empty() {
        let resp = parse_raw(serde_json::json!({
            "message": {
                "content": "",
                "tool_calls": [{ "function": { "name": "get_weather",
                                               "arguments": { "city": "Paris" } } }]
            },
            "prompt_eval_count": 100,
            "eval_count": 75,
            "done_reason": "stop",
        }))
        .expect("a tool call is real output");
        assert_eq!(resp.stop_reason, StopReason::ToolUse);
    }

    /// A thinking model can spend its whole budget reasoning and emit no
    /// visible text. Tokens were generated, so this is a truncation, not the
    /// silent-empty failure — it must still come back as a response.
    #[test]
    fn empty_text_with_generated_tokens_is_not_treated_as_empty() {
        let resp = parse_raw(serde_json::json!({
            "message": { "content": "" },
            "prompt_eval_count": 100,
            "eval_count": 8,
            "done_reason": "length",
        }))
        .expect("tokens were generated, so this is not the empty-response failure");
        assert_eq!(resp.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn is_empty_generation_predicate() {
        assert!(is_empty_generation("", None));
        assert!(is_empty_generation("", Some(0)));
        assert!(is_empty_generation("   \n ", Some(0)));
        assert!(!is_empty_generation("hi", Some(0))); // text without a count
        assert!(!is_empty_generation("", Some(1))); // count without text
    }

    // ---- Reported capabilities -------------------------------------------

    /// Run `f` with `var` set to `value` (or removed when `None`).
    /// `std::env` is process-global and `cargo test` is multi-threaded, so
    /// these serialise on one mutex and restore the prior value on the way
    /// out.
    fn with_env<T>(var: &str, value: Option<&str>, f: impl FnOnce() -> T) -> T {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var(var).ok();
        // SAFETY: all writers of these vars hold ENV_LOCK for the duration.
        unsafe {
            match value {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
        let out = f();
        unsafe {
            match saved {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
        out
    }

    #[test]
    fn capabilities_are_read_from_show() {
        let caps = parse_capabilities_from_show(&serde_json::json!({
            "capabilities": ["completion", "vision", "tools", "thinking"]
        }))
        .expect("a capability list must parse");
        assert!(caps.vision);
        assert!(caps.thinking);

        let caps = parse_capabilities_from_show(&serde_json::json!({
            "capabilities": ["completion", "tools", "thinking"]
        }))
        .expect("a capability list must parse");
        assert!(!caps.vision);
        assert!(caps.thinking);
    }

    /// An Ollama release predating `capabilities` must be distinguishable
    /// from one reporting no vision, so the heuristic can stand in.
    #[test]
    fn absent_capability_list_is_none_not_empty() {
        assert!(parse_capabilities_from_show(&serde_json::json!({ "model_info": {} })).is_none());
    }

    /// The two real cases that motivated reading capabilities at all. Both
    /// tags are misclassified by the substring heuristic, in opposite
    /// directions — verified against Ollama 0.32.15.
    #[test]
    fn reported_vision_overrules_the_tag_heuristic_both_ways() {
        with_env("OLLAMA_VISION", None, || {
            // qwen3.8:27b-mlx accepts images; the heuristic says it does not.
            let seen = ModelCapabilities {
                vision: true,
                thinking: true,
            };
            assert!(!model_supports_vision("qwen3.8:27b-mlx"));
            assert!(vision_support("qwen3.8:27b-mlx", Some(seen)));

            // The other direction, which is why extending the family list
            // would not have been enough: a build can report *less* than
            // its family implies. `gemma4:26b-mlx` rejects images with
            // "this model does not support image input" while the `gemma4`
            // family match says it accepts them. (Not a deployed model —
            // it is the cheapest reproduction of the false positive.)
            let seen = ModelCapabilities {
                vision: false,
                thinking: true,
            };
            assert!(model_supports_vision("gemma4:26b-mlx"));
            assert!(!vision_support("gemma4:26b-mlx", Some(seen)));
        });
    }

    /// The supported `gemma4:26b` build is not affected by any of this:
    /// what Ollama reports and what the tag heuristic concludes already
    /// agree, so reading capabilities changes nothing for it. Asserted so
    /// the fix cannot start moving the default model's behaviour.
    #[test]
    fn supported_gemma4_behaviour_is_unchanged() {
        // Exactly what `/api/show` returns for gemma4:26b on Ollama 0.32.15.
        let reported = ModelCapabilities {
            vision: true,
            thinking: true,
        };
        with_env("OLLAMA_VISION", None, || {
            assert_eq!(
                vision_support("gemma4:26b", Some(reported)),
                model_supports_vision("gemma4:26b")
            );
            assert!(vision_support("gemma4:26b", Some(reported)));
        });
        with_env("OLLAMA_THINK", None, || {
            assert_eq!(
                think_support("gemma4:26b", Some(reported)),
                model_supports_thinking("gemma4:26b")
            );
            assert!(think_support("gemma4:26b", Some(reported)));
        });
    }

    #[test]
    fn tag_heuristic_stands_in_when_nothing_is_reported() {
        with_env("OLLAMA_VISION", None, || {
            assert!(vision_support("gemma4:26b", None));
            assert!(!vision_support("llama3.1:8b", None));
        });
    }

    #[test]
    fn env_override_beats_reported_capabilities() {
        let no_vision = ModelCapabilities {
            vision: false,
            thinking: false,
        };
        with_env("OLLAMA_VISION", Some("true"), || {
            assert!(vision_support("gemma4:26b-mlx", Some(no_vision)));
        });
        let vision = ModelCapabilities {
            vision: true,
            thinking: true,
        };
        with_env("OLLAMA_VISION", Some("false"), || {
            assert!(!vision_support("qwen3.8:27b-mlx", Some(vision)));
        });
        // "auto" defers to the reported list.
        with_env("OLLAMA_VISION", Some("auto"), || {
            assert!(vision_support("gemma4:26b-mlx", Some(vision)));
        });
    }

    #[test]
    fn reported_thinking_resolves_the_same_way() {
        with_env("OLLAMA_THINK", None, || {
            let no_think = ModelCapabilities {
                vision: false,
                thinking: false,
            };
            assert!(model_supports_thinking("qwen3.8:27b-mlx"));
            assert!(!think_support("qwen3.8:27b-mlx", Some(no_think)));
            assert!(think_support("qwen3.8:27b-mlx", None));
        });
    }

    // ---- Live tests against a real Ollama daemon -------------------------
    //
    // Ignored by default: they need a running Ollama and the model named by
    // RK_LIVE_MODEL (default qwen3.8:27b-mlx, the deployed build). Run with:
    //
    //   cargo test -p rustykrab-providers --  --ignored --test-threads=1
    //
    // These exist because the failure they cover is not reproducible in a
    // unit test: it lives in the model's chat template, server-side. Note
    // that the rejection is template-specific, NOT a blanket Ollama
    // behaviour — both qwen3.8:27b builds reject a user-less message array
    // while gemma4:26b, qwen3:32b and qwen3:30b-a3b all accept one.
    //
    // The runner matters as well as the template: on the GGUF build an
    // over-budget prompt is rejected outright, while the MLX build returns
    // 200 with nothing generated. Tests that turn on the difference say so.

    fn live_model() -> String {
        std::env::var("RK_LIVE_MODEL").unwrap_or_else(|_| "qwen3.8:27b-mlx".to_string())
    }

    fn live_provider() -> OllamaProvider {
        let mut cfg = OllamaConfig {
            num_predict: 8,
            ..Default::default()
        };
        cfg.num_ctx = Some(8192);
        OllamaProvider::new(live_model())
            .with_base_url("http://127.0.0.1:11434")
            .with_config(cfg)
    }

    fn core_msg(role: Role, text: &str) -> Message {
        Message {
            id: Uuid::new_v4(),
            role,
            content: MessageContent::Text(text.to_string()),
            created_at: Utc::now(),
            agent_version: None,
        }
    }

    /// Negative control. The exact array a resumed job conversation produced
    /// before the fix — system + assistant, no user turn — must still be
    /// rejected by the live model. If this ever starts passing, the premise
    /// behind the fix has changed and the other live tests prove nothing.
    #[tokio::test]
    #[ignore = "requires a live Ollama daemon"]
    async fn live_resumed_job_shape_without_a_user_turn_is_rejected() {
        let provider = live_provider();
        let msgs = vec![
            core_msg(Role::System, "You are a helpful assistant."),
            core_msg(Role::Assistant, "result of the previous scheduled run"),
        ];

        let err = provider
            .chat(&msgs, &[])
            .await
            .expect_err("a user-less array must be rejected by the live model");

        let text = err.to_string();
        assert!(
            text.contains("no user query found in messages"),
            "expected the documented provider rejection, got: {text}"
        );
    }

    /// Fix 1, end to end: the same conversation with the scheduled prompt
    /// appended as a real user turn goes through the live model.
    #[tokio::test]
    #[ignore = "requires a live Ollama daemon"]
    async fn live_resumed_job_shape_with_a_user_turn_succeeds() {
        let provider = live_provider();
        let msgs = vec![
            core_msg(Role::System, "You are a helpful assistant."),
            core_msg(Role::Assistant, "result of the previous scheduled run"),
            core_msg(
                Role::User,
                "[Scheduled task] Execute it and reply concisely.",
            ),
        ];

        provider
            .chat(&msgs, &[])
            .await
            .expect("appending the scheduled user turn must make the request valid");
    }

    /// A long history whose newest message is a scheduled user turn must be
    /// refused without deleting older input. No live request should occur.
    #[tokio::test]
    async fn overlong_history_ending_in_a_user_turn_is_refused() {
        let provider = live_provider();
        let big = "x".repeat(40_000); // ~10k tokens each

        let mut msgs = vec![core_msg(Role::System, "You are a helpful assistant.")];
        msgs.push(core_msg(Role::User, "an old user turn"));
        for _ in 0..3 {
            msgs.push(core_msg(Role::Assistant, &big));
        }
        // Fix 1 puts the scheduled prompt last; this is the live shape.
        msgs.push(core_msg(
            Role::User,
            "[Scheduled task] Execute it and reply concisely.",
        ));

        let error = provider
            .chat(&msgs, &[])
            .await
            .expect_err("oversized history must be refused before HTTP");
        assert!(matches!(error, Error::ContextBudgetExceeded { .. }));
    }

    /// The point of reading capabilities: whether an image reaches the
    /// model must follow what Ollama says the model can do.
    ///
    /// The agent gates images on `supports_vision()` before they ever reach
    /// the provider (`MessageContent::from_parts`), so this drives both
    /// halves through that gate rather than around it.
    ///
    /// Skips when the server reports no capability list at all (Ollama
    /// releases predating the field), since there is then nothing to check.
    #[tokio::test]
    #[ignore = "requires a live Ollama daemon"]
    async fn live_images_follow_the_reported_vision_capability() {
        use rustykrab_core::types::{ContentBlock, ContentPart};

        let provider = live_provider().with_detected_context_window().await;
        let Some(caps) = provider.detected_caps else {
            eprintln!("server reported no capabilities; nothing to verify");
            return;
        };
        assert_eq!(
            provider.supports_vision(),
            caps.vision,
            "the provider must honour what Ollama reports"
        );

        // 8x8 solid red PNG.
        const RED_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEklEQVR4nGP4\
                                   z8CAFWEXHbQSACj/P8Fu7N9hAAAAAElFTkSuQmCC";
        let red_png = {
            use base64::engine::general_purpose::STANDARD;
            use base64::Engine;
            STANDARD
                .decode(RED_PNG_B64.replace(char::is_whitespace, ""))
                .expect("the fixture is valid base64")
        };

        let parts = vec![
            ContentPart::Text {
                text: "What is in this image? Answer in one word.".to_string(),
            },
            ContentPart::Image {
                media_type: "image/png".to_string(),
                data: red_png,
            },
        ];
        let content = MessageContent::from_parts(&parts, provider.supports_vision());
        let carries_image = matches!(&content, MessageContent::MultiPart(blocks)
            if blocks.iter().any(|b| matches!(b, ContentBlock::Image { .. })));
        assert_eq!(
            carries_image, caps.vision,
            "the image must survive the gate for a vision model and be dropped otherwise"
        );

        let msg = Message {
            id: Uuid::new_v4(),
            role: Role::User,
            content,
            created_at: Utc::now(),
            agent_version: None,
        };

        // Either way the request must go through: with the image for a model
        // that can see, without it for one that cannot. Before capabilities
        // were read, qwen3.8:27b-mlx silently lost every image a user sent.
        provider
            .chat(&[msg], &[])
            .await
            .expect("the gated request must be accepted by the model");
    }

    /// Regression: refuse an oversized old-user history locally instead of
    /// silently truncating it or relying on a server's missing-user error.
    #[tokio::test]
    async fn old_user_turn_followed_by_bulk_is_explicitly_refused() {
        let provider = live_provider();
        let big = "x".repeat(40_000);

        let mut msgs = vec![
            core_msg(Role::System, "You are a helpful assistant."),
            core_msg(Role::User, "the only user turn"),
        ];
        for _ in 0..3 {
            msgs.push(core_msg(Role::Assistant, &big));
        }

        let err = provider
            .chat(&msgs, &[])
            .await
            .expect_err("oversized history must fail before dispatch");
        assert!(matches!(err, Error::ContextBudgetExceeded { .. }), "{err}");
    }

    #[test]
    fn default_config_pins_one_window_and_reads_no_environment() {
        // Pinning one stable window is what lets Ollama keep a warm runner
        // across requests, so every preset lands on the same value. The
        // daemon sets a model's window in models.toml; the retired
        // RUSTYKRAB_NUM_CTX / OLLAMA_NUM_CTX / OLLAMA_KEEP_ALIVE change
        // nothing here even when they are set.
        for config in [
            OllamaConfig::default(),
            OllamaConfig::tool_calling(),
            OllamaConfig::creative(),
        ] {
            assert_eq!(config.num_ctx, Some(DEFAULT_NUM_CTX));
            assert_eq!(config.keep_alive.as_deref(), Some(DEFAULT_KEEP_ALIVE));
        }
    }

    #[test]
    fn model_supports_thinking_matches_known_families() {
        assert!(model_supports_thinking("gemma4:26b"));
        assert!(model_supports_thinking("qwen3:32b"));
        assert!(model_supports_thinking("DeepSeek-R1:14b")); // case-insensitive

        // Sending `think` to these would be a 400 from Ollama.
        assert!(!model_supports_thinking("llama3.1:8b"));
        assert!(!model_supports_thinking("mistral:7b"));
        assert!(!model_supports_thinking("qwen2.5:7b"));
    }

    #[test]
    fn compaction_threshold_sits_below_the_refusal_budget() {
        // The regression this guards: compaction (summarize + archive) must
        // fire before the provider's unchanged-input refusal. The runner
        // compacts at 85% of what `context_limit()` reports, so that figure
        // has to be the *usable* budget, not the raw window — otherwise the
        // threshold would otherwise land above the provider's input budget.
        for window in [8_192u32, 16_384, 32_768, 65_536, 131_072] {
            let provider = OllamaProvider::new("probe").with_config(OllamaConfig {
                num_ctx: Some(window),
                num_predict: 4096,
                ..OllamaConfig::default()
            });

            let reported = provider.context_limit().expect("limit") as u32;
            let compaction_threshold = (reported as f64 * 0.85) as u32;
            let trim_budget = input_budget(window, 4096, ASSUMED_TOOL_TOKENS);

            assert!(
                compaction_threshold < trim_budget,
                "window {window}: compaction at {compaction_threshold} must precede \
                 trimming at {trim_budget}"
            );
        }
    }

    #[test]
    fn context_limit_excludes_output_and_overhead_reservations() {
        let provider = OllamaProvider::new("probe").with_config(OllamaConfig {
            num_ctx: Some(32_768),
            num_predict: 4096,
            ..OllamaConfig::default()
        });
        let expected = 32_768 - 4096 - ASSUMED_TOOL_TOKENS - FRAMING_OVERHEAD_TOKENS;
        assert_eq!(provider.context_limit(), Some(expected as usize));
    }

    #[test]
    fn context_limit_reports_zero_when_reservations_exceed_the_window() {
        // Neither None nor an invented floor can honestly represent this
        // known window: there is no remaining input budget.
        let provider = OllamaProvider::new("probe").with_config(OllamaConfig {
            num_ctx: Some(1024),
            num_predict: 4096,
            ..OllamaConfig::default()
        });
        let limit = provider
            .context_limit()
            .expect("a configured window reports something");
        assert_eq!(limit, 0, "no usable budget must be reported honestly");
    }

    #[test]
    fn context_limit_uses_the_clamped_output_reservation() {
        let provider = OllamaProvider::new("probe").with_config(OllamaConfig {
            num_ctx: Some(6144),
            num_predict: 4096,
            ..OllamaConfig::default()
        });
        assert_eq!(
            provider.context_limit(),
            Some(input_budget(
                6144,
                clamp_num_predict(Some(6144), 4096),
                ASSUMED_TOOL_TOKENS
            ) as usize)
        );
    }

    #[test]
    fn input_budget_shrinks_as_the_tool_block_grows() {
        // Tool schemas are part of the prompt, so loading more tools has to
        // leave less room for history. The old flat 2048 reservation missed
        // this entirely: a conversation with the full catalog loaded could be
        // "trimmed" and still overflow the window.
        let big = "x".repeat(4000); // ~1000 tokens each
        let build = || {
            let mut msgs = vec![system_msg("sys")];
            for _ in 0..10 {
                msgs.push(user_msg(&big));
            }
            msgs.push(user_msg("latest"));
            msgs
        };

        OllamaProvider::validate_input_budget(&build(), Some(16_384), 1024, 500).unwrap();
        assert!(matches!(
            OllamaProvider::validate_input_budget(&build(), Some(16_384), 1024, 10_000),
            Err(Error::ContextBudgetExceeded { .. })
        ));
    }

    #[test]
    fn estimate_tool_tokens_tracks_serialized_size() {
        let tools = vec![OllamaTool {
            r#type: "function".to_string(),
            function: OllamaToolDef {
                name: "read".to_string(),
                description: "Read a file".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"],
                }),
            },
        }];
        let serialized_len = serde_json::to_string(&tools).unwrap().len();
        assert_eq!(
            estimate_tool_tokens(&tools),
            serialized_len.div_ceil(CHARS_PER_TOKEN) as u32
        );
    }

    #[test]
    fn estimate_handles_multibyte_characters() {
        // Ten UTF-8 bytes, not four scalar values: ceil(10/4) = 3.
        let tokens = estimate_text_tokens("日本語x");
        assert_eq!(tokens, 3);
    }

    #[test]
    fn estimate_json_tokens_matches_serialized_length_without_allocating() {
        let v = serde_json::json!({ "path": "/tmp/file.txt", "recursive": true });
        let serialized_len = v.to_string().len();
        assert_eq!(
            estimate_json_tokens(&v),
            serialized_len.div_ceil(CHARS_PER_TOKEN) as u32
        );
    }

    #[test]
    fn ndjson_stream_survives_chunk_split_inside_multibyte_char() {
        // Two NDJSON chunks whose content contains multi-byte characters,
        // delivered with a network-chunk boundary inside a codepoint. The
        // byte-level line buffer must reassemble it without U+FFFD.
        let payload = "{\"message\":{\"content\":\"héllo\"},\"done\":false}\n\
                       {\"message\":{\"content\":\" wörld\"},\"done\":true,\"done_reason\":\"stop\"}\n";
        let bytes = payload.as_bytes();
        // Split one byte into the "é" (0xC3 0xA9).
        let split = payload.find('é').unwrap() + 1;

        let mut buffer = LineBuffer::new();
        let mut full_text = String::new();
        let mut done_reason: Option<String> = None;
        for chunk in [&bytes[..split], &bytes[split..]] {
            buffer.push_chunk(chunk);
            while let Some(line) = buffer.next_line() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let stream_chunk: OllamaStreamChunk = serde_json::from_str(line).expect("parse");
                if let Some(content) = stream_chunk.message.content {
                    full_text.push_str(&content);
                }
                if stream_chunk.done {
                    done_reason = stream_chunk.done_reason;
                }
            }
        }
        assert_eq!(full_text, "héllo wörld");
        assert_eq!(done_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn ndjson_multiple_lines_in_one_chunk_parse_in_order() {
        let payload = "{\"message\":{\"content\":\"a\"},\"done\":false}\n\
                       {\"message\":{\"content\":\"b\"},\"done\":false}\n\
                       {\"message\":{\"content\":\"c\"},\"done\":true}\n";
        let mut buffer = LineBuffer::new();
        buffer.push_chunk(payload.as_bytes());

        let mut full_text = String::new();
        let mut saw_done = false;
        while let Some(line) = buffer.next_line() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let stream_chunk: OllamaStreamChunk = serde_json::from_str(line).expect("parse");
            if let Some(content) = stream_chunk.message.content {
                full_text.push_str(&content);
            }
            saw_done |= stream_chunk.done;
        }
        assert_eq!(full_text, "abc");
        assert!(saw_done);
        assert_eq!(buffer.len(), 0);
    }
}

#[cfg(test)]
mod num_predict_clamp_tests {
    use super::*;

    #[test]
    fn a_num_predict_that_cannot_fit_is_clamped_to_half_the_window() {
        // 4096 predict in a 4096 window leaves zero input budget; the trim
        // then strips the conversation while the server truncates the rest.
        assert_eq!(clamp_num_predict(Some(4096), 4096), 2048);
        assert_eq!(clamp_num_predict(Some(4096), 8192), 2048);
    }

    #[test]
    fn a_num_predict_that_fits_passes_through() {
        assert_eq!(clamp_num_predict(Some(65536), 4096), 4096);
        assert_eq!(clamp_num_predict(None, 4096), 4096);
    }

    #[test]
    fn ollama_sentinels_are_never_clamped() {
        // -1 = unlimited, 0 = fill-context; both are server-side semantics
        // the clamp must not reinterpret.
        assert_eq!(clamp_num_predict(Some(4096), -1), -1);
        assert_eq!(clamp_num_predict(Some(4096), 0), 0);
    }
}

#[cfg(test)]
mod think_field_tests {
    use super::*;

    fn provider_with(model: &str, think: Option<bool>) -> OllamaProvider {
        let config = OllamaConfig {
            think,
            ..OllamaConfig::default()
        };
        OllamaProvider::new(model).with_config(config)
    }

    /// The bug: the send sites read `if resolved_think() { think = true }`,
    /// so asking for no thinking produced a request with no `think` field.
    /// Ollama defaults a thinking-capable model to thinking, so that request
    /// still thought — and `OLLAMA_THINK=false` looked like it did nothing.
    #[test]
    fn a_capable_model_told_not_to_think_is_told_explicitly() {
        let p = provider_with("qwen3:8b", Some(false));
        assert_eq!(
            p.think_field(),
            Some(false),
            "off must be sent, not implied by omission"
        );
    }

    #[test]
    fn a_capable_model_asked_to_think_is_asked() {
        let p = provider_with("qwen3:8b", Some(true));
        assert_eq!(p.think_field(), Some(true));
    }

    /// Ollama 400s on a `think` field of either polarity for a model without
    /// the capability, and for such a model omission genuinely is off.
    #[test]
    fn an_incapable_model_is_sent_no_think_field_at_all() {
        let p = provider_with("llama3.1:8b", Some(false));
        assert_eq!(p.think_field(), None);
        let p = provider_with("llama3.1:8b", None);
        assert_eq!(p.think_field(), None);
    }

    /// With no opinion expressed, a capable model still thinks — this change
    /// is about making "off" reachable, not about changing the default.
    #[test]
    fn the_default_for_a_capable_model_is_unchanged() {
        let p = provider_with("qwen3:8b", None);
        assert_eq!(p.think_field(), Some(true));
    }

    /// Capability detection must not consult the preference variable, or the
    /// two collapse back together and off becomes unreachable again.
    #[test]
    fn capability_detection_ignores_the_preference_variable() {
        let capable = ModelCapabilities {
            vision: false,
            thinking: true,
        };
        assert!(model_can_think("llama3.1:8b", Some(capable)));
        assert!(!model_can_think(
            "qwen3:8b",
            Some(ModelCapabilities {
                vision: false,
                thinking: false,
            })
        ));
    }
}

#[cfg(test)]
mod tool_block_tests {
    use super::*;
    use rustykrab_core::active_tools::{
        ActiveToolsRegistry, SessionToolContext, SESSION_TOOL_CONTEXT,
    };
    use rustykrab_core::tool_block::ToolBlockObservation;
    use rustykrab_core::{CapabilitySet, RecallStore, TodoStore};
    use std::sync::Arc;

    fn wire(names: &[&str]) -> Vec<OllamaTool> {
        OllamaProvider::build_tools(&schemas(names))
    }

    fn schemas(names: &[&str]) -> Vec<ToolSchema> {
        names
            .iter()
            .map(|n| ToolSchema {
                name: (*n).into(),
                description: format!("{n} tool"),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            })
            .collect()
    }

    /// Note a block as a request from inside `conversation`'s runner does.
    async fn send(
        provider: &OllamaProvider,
        conversation: Uuid,
        tools: &[OllamaTool],
    ) -> ToolBlockObservation {
        let ctx = SessionToolContext {
            conversation_id: conversation,
            capabilities: Arc::new(CapabilitySet::default_safe()),
            all_tools: Arc::new(Vec::new()),
            active_tools: Arc::new(ActiveToolsRegistry::new()),
            recall: Arc::new(RecallStore::new()),
            todos: Arc::new(TodoStore::new()),
        };
        SESSION_TOOL_CONTEXT
            .scope(ctx, async {
                provider.note_tool_block(tools, estimate_tool_tokens(tools))
            })
            .await
    }

    #[tokio::test]
    async fn a_change_is_attributed_to_the_conversation_that_made_it() {
        let provider = OllamaProvider::new("gemma4:26b");
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let base = wire(&["tools_list", "memory_search"]);
        let other = wire(&["read", "write"]);
        let grown = wire(&["tools_list", "memory_search", "browser"]);

        // Two runs interleaving on one model, each with its own fixed
        // block: no change for either, where the old provider-wide
        // comparison reported one on every request.
        for _ in 0..3 {
            let seen = send(&provider, a, &base).await;
            assert_eq!(seen.conversation_id, Some(a));
            assert!(!seen.changed());
            assert!(!send(&provider, b, &other).await.changed());
        }
        // A genuine change within `a` is reported, against `a`, naming the
        // block it replaced.
        let changed = send(&provider, a, &grown).await;
        assert_eq!(changed.conversation_id, Some(a));
        assert_eq!(changed.changed_from, Some(tool_block::fingerprint(&base)));
        assert!(!send(&provider, b, &other).await.changed());
        // Outside a runner (the router, title generation) nothing is
        // attributed or compared.
        let loose = provider.note_tool_block(&base, 0);
        assert_eq!(loose.conversation_id, None);
        assert!(!loose.changed());
    }

    #[test]
    fn the_fingerprint_is_of_the_wire_array() {
        let tools = wire(&["tools_list", "get_weather"]);
        assert_eq!(
            tool_block::fingerprint(&tools),
            tool_block::fingerprint(&wire(&["tools_list", "get_weather"]))
        );
        let mut described = schemas(&["tools_list", "get_weather"]);
        described[1].description = "Get the current weather.".into();
        assert_ne!(
            tool_block::fingerprint(&OllamaProvider::build_tools(&described)),
            tool_block::fingerprint(&tools),
            "a description change moves the prefix too, so it moves the print"
        );
    }
}
