use async_trait::async_trait;
use boom_core::provider::{Provider, ProviderProtocol};
use boom_core::types::*;
use boom_core::GatewayError;
use futures::stream::StreamExt;
use reqwest::Client;
use std::collections::BTreeMap;
use tokio_stream::wrappers::ReceiverStream;

/// Assemble a complete ChatCompletionResponse from an SSE body. Used when a
/// non-standard upstream answers a non-streaming request with
/// `text/event-stream` chunks anyway: `data:` payloads are ChatStreamChunks
/// whose deltas are concatenated per choice, and the final usage-only chunk
/// (if any) becomes the response usage.
fn assemble_sse_response(text: &str) -> Result<ChatCompletionResponse, String> {
    #[derive(Default)]
    struct AssembledToolCall {
        id: String,
        call_type: String,
        name: String,
        arguments: String,
    }
    #[derive(Default)]
    struct AssembledChoice {
        role: Option<MessageRole>,
        content: String,
        reasoning: String,
        finish_reason: Option<String>,
        tool_calls: BTreeMap<u32, AssembledToolCall>,
    }

    let mut id = String::new();
    let mut created = 0u64;
    let mut model = String::new();
    let mut choices: BTreeMap<u32, AssembledChoice> = BTreeMap::new();
    let mut usage: Option<Usage> = None;
    let mut saw_chunk = false;

    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        let chunk: ChatStreamChunk = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(e) => {
                tracing::warn!(
                    "Skipping unparseable SSE chunk in non-stream response: {}",
                    e
                );
                continue;
            }
        };
        saw_chunk = true;
        if id.is_empty() && !chunk.id.is_empty() {
            id = chunk.id;
        }
        if created == 0 {
            created = chunk.created;
        }
        if model.is_empty() && !chunk.model.is_empty() {
            model = chunk.model;
        }
        for choice in chunk.choices {
            let entry = choices.entry(choice.index).or_default();
            if let Some(role) = choice.delta.role {
                entry.role.get_or_insert(role);
            }
            if let Some(content) = choice.delta.content {
                entry.content.push_str(&content);
            }
            if let Some(reasoning) = choice.delta.reasoning_content {
                entry.reasoning.push_str(&reasoning);
            }
            if let Some(calls) = choice.delta.tool_calls {
                for call in calls {
                    let tc = entry.tool_calls.entry(call.index).or_default();
                    if let Some(v) = call.id {
                        if tc.id.is_empty() {
                            tc.id = v;
                        }
                    }
                    if let Some(v) = call.call_type {
                        if tc.call_type.is_empty() {
                            tc.call_type = v;
                        }
                    }
                    if let Some(func) = call.function {
                        if let Some(v) = func.name {
                            if tc.name.is_empty() {
                                tc.name = v;
                            }
                        }
                        if let Some(v) = func.arguments {
                            tc.arguments.push_str(&v);
                        }
                    }
                }
            }
            if choice.finish_reason.is_some() {
                entry.finish_reason = choice.finish_reason;
            }
        }
        if let Some(stream_usage) = chunk.usage {
            usage = Some(Usage {
                prompt_tokens: stream_usage.prompt_tokens.unwrap_or(0).max(0) as u32,
                completion_tokens: stream_usage.completion_tokens.unwrap_or(0).max(0) as u32,
                total_tokens: stream_usage.total_tokens.unwrap_or(0).max(0) as u32,
                prompt_tokens_details: stream_usage.prompt_tokens_details,
                completion_tokens_details: stream_usage.completion_tokens_details,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            });
        }
    }

    if !saw_chunk {
        return Err("SSE response contained no parseable data chunks".to_string());
    }

    let choices = choices
        .into_iter()
        .map(|(index, c)| Choice {
            index,
            message: Message {
                role: c.role.unwrap_or(MessageRole::Assistant),
                content: MessageContent::Text(c.content),
                name: None,
                tool_calls: if c.tool_calls.is_empty() {
                    None
                } else {
                    Some(
                        c.tool_calls
                            .into_values()
                            .map(|tc| ToolCall {
                                id: tc.id,
                                call_type: if tc.call_type.is_empty() {
                                    "function".to_string()
                                } else {
                                    tc.call_type
                                },
                                function: FunctionCall {
                                    name: tc.name,
                                    arguments: tc.arguments,
                                },
                            })
                            .collect(),
                    )
                },
                tool_call_id: None,
                reasoning_content: (!c.reasoning.is_empty()).then_some(c.reasoning),
            },
            finish_reason: c.finish_reason,
            logprobs: None,
        })
        .collect();

    Ok(ChatCompletionResponse {
        id,
        object: "chat.completion".to_string(),
        created,
        model,
        choices,
        usage,
        system_fingerprint: None,
        raw_response: None,
    })
}

/// OpenAI provider — also serves as the base for Azure (same API format).
/// Downgrade a serialized chat body's `response_format` (json_schema /
/// json_object) into prompt instructions, stripping the field. The schema
/// text is appended as a leading system message so the model still aims at
/// the shape; strictness is best-effort on upstreams without native support.
fn downgrade_response_format_to_prompt(body: &serde_json::Value) -> serde_json::Value {
    let mut out = body.clone();
    if let Some(o) = out.as_object_mut() {
        o.remove("response_format");
    }
    let describe = |rf: &serde_json::Value| -> String {
        let ty = rf.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if ty == "json_schema" {
            let js = rf.get("json_schema").cloned().unwrap_or_default();
            let name = js
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("response");
            let schema = js.get("schema").unwrap_or(&serde_json::Value::Null);
            format!(
                "Respond with a single JSON object matching this schema (field `{name}`):\n{schema}\n                 Output ONLY the JSON object, no prose, no code fences."
            )
        } else {
            "Respond with a single valid JSON object. Output ONLY the JSON, no prose.".to_string()
        }
    };
    if let Some(rf) = body.get("response_format") {
        let instruction = describe(rf);
        if let Some(obj) = out.as_object_mut() {
            if let Some(messages) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
                let sys = serde_json::json!({
                    "role": "system",
                    "content": instruction,
                });
                messages.insert(0, sys);
            }
        }
    }
    out
}

/// Parse a non-streaming success body through the full tolerance ladder:
/// BOM strip → SSE-assembly fallback (non-standard upstreams answering a
/// non-streaming request with `data:` chunks) → strict JSON with the
/// shapeless-body guard (no id/object/choices/usage at all = parse failure
/// carrying the raw bytes). Shared by the primary success path AND the
/// response_format downgrade retry — the upstreams that reject
/// response_format are exactly the non-standard ones most likely to need
/// the SSE/BOM fallbacks on the retried response too; a strict
/// `from_str` there would turn a 200 into UpstreamParseError.
fn parse_completion_body(raw_text: &str) -> Result<ChatCompletionResponse, GatewayError> {
    // Tolerate a UTF-8 BOM: some upstreams prepend one invisibly (curl
    // output looks fine) and serde_json fails with "expected value at
    // line 1 column 1". Stripped for parsing only — raw_response and the
    // prompt-log raw body keep the bytes as sent.
    let parse_input = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
    let parsed = if parse_input.trim_start().starts_with("data:") {
        // Non-standard upstream answered a non-streaming request with an
        // SSE stream — assemble the chunks into a complete response.
        match assemble_sse_response(parse_input) {
            Ok(assembled) => assembled,
            Err(e) => {
                tracing::error!(
                    "Failed to assemble SSE response for non-stream request: {}",
                    e
                );
                return Err(GatewayError::UpstreamParseError {
                    parse_error: e,
                    raw_body: raw_text.to_string(),
                });
            }
        }
    } else {
        match serde_json::from_str::<ChatCompletionResponse>(parse_input) {
            Ok(parsed) => {
                // Lenient defaults (choices-missing nemotron bodies) made
                // SHAPELESS bodies parse as all-default Ok — a body with
                // no recognizable completion field at all is still a
                // parse failure carrying the raw bytes.
                if parsed.id.is_empty()
                    && parsed.object.is_empty()
                    && parsed.choices.is_empty()
                    && parsed.usage.is_none()
                {
                    tracing::error!("OpenAI response has no recognizable completion fields");
                    return Err(GatewayError::UpstreamParseError {
                        parse_error: "no recognizable completion fields".to_string(),
                        raw_body: raw_text.to_string(),
                    });
                }
                parsed
            }
            Err(e) => {
                tracing::error!("Failed to parse OpenAI response: {}", e);
                return Err(GatewayError::UpstreamParseError {
                    parse_error: e.to_string(),
                    raw_body: raw_text.to_string(),
                });
            }
        }
    };
    Ok(parsed)
}

pub struct OpenAIProvider {
    client: Client,
    api_key: Option<String>,
    base_url: String,
    model: String,
    deployment_id: Option<String>,
    kv_worker_id: Option<String>,
    client_type_header: bool,
    custom_headers: Vec<(String, String)>,
    max_context_tokens: Option<u64>,
    request_defaults: serde_json::Map<String, serde_json::Value>,
    provider_type: Option<String>,
}

impl OpenAIProvider {
    pub fn new(
        client: Client,
        api_key: Option<String>,
        api_base: Option<String>,
        model: &str,
        deployment_id: Option<String>,
        client_type_header: bool,
    ) -> Self {
        Self::with_rollback(
            client,
            api_key,
            api_base,
            model,
            deployment_id,
            client_type_header,
            None,
        )
    }

    /// Full constructor carrying the rollback identity surface
    /// (`max_context_tokens` from the deployment row — the sole participation
    /// signal; `rollback_enabled` was removed with the pool toggle).
    pub fn with_rollback(
        client: Client,
        api_key: Option<String>,
        api_base: Option<String>,
        model: &str,
        deployment_id: Option<String>,
        client_type_header: bool,
        max_context_tokens: Option<u64>,
    ) -> Self {
        let kv_worker_id = crate::kv_worker_id_for(deployment_id.as_deref(), api_base.as_deref());
        Self {
            client,
            api_key,
            base_url: api_base.unwrap_or_else(|| "https://api.openai.com/v1".to_string()),
            model: model.to_string(),
            deployment_id,
            kv_worker_id,
            client_type_header,
            custom_headers: Vec::new(),
            max_context_tokens,
            request_defaults: serde_json::Map::new(),
            provider_type: None,
        }
    }

    pub fn with_custom_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.custom_headers = headers;
        self
    }

    pub fn with_request_defaults(
        mut self,
        defaults: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        self.request_defaults = defaults;
        self
    }

    /// Preserve the provider type parsed from the deployment model string.
    pub fn with_provider_type(mut self, provider_type: &str) -> Self {
        self.provider_type = Some(provider_type.to_string());
        self
    }

    fn build_request(&self, req: &ChatCompletionRequest) -> serde_json::Value {
        // Internal flags are read out of the borrowed request; every wire-shape
        // transform is applied to the serialized Value below. The struct is
        // never mutated — the caller keeps ownership (rollback retry borrows).
        let kv_cache_report_full = req.kv_cache_report_full;
        let from_anthropic_protocol = req.from_anthropic_protocol;

        // Serialize — `extra` is flattened into the body, so non-standard
        // fields (service_tier, store, reasoning_effort, ...) reach OpenAI-
        // compatible upstreams as-is.
        let mut body = serde_json::to_value(req).unwrap_or_default();

        // Replace model name with the actual provider model ID.
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "model".to_string(),
                serde_json::Value::String(self.model.clone()),
            );
        }

        // Convert internal ContentPart::Reasoning ("type":"reasoning") to a
        // Text part ("type":"text") at the Value level so that upstream
        // OpenAI-compatible APIs don't reject the unknown "reasoning" type.
        // (Formerly a struct-level walk — the borrow contract forbids that.)
        if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
            for msg in messages.iter_mut() {
                if let Some(parts) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
                    for part in parts.iter_mut() {
                        if part.get("type").and_then(|t| t.as_str()) == Some("reasoning") {
                            if let Some(text) = part.get("reasoning").cloned() {
                                if let Some(obj) = part.as_object_mut() {
                                    obj.insert(
                                        "type".to_string(),
                                        serde_json::Value::String("text".into()),
                                    );
                                    obj.remove("reasoning");
                                    obj.insert("text".to_string(), text);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Anthropic-origin requests carry the `thinking` param in `extra`
        // (flattened into the body's top level). The OpenAI protocol has no
        // `thinking` field — translate it to `reasoning_effort` so OpenAI-
        // compatible upstreams (vLLM et al.) honor the client's thinking
        // intent instead of silently ignoring it. An explicitly set
        // `reasoning_effort` always wins. `thinking` is removed either way:
        // Anthropic vocabulary never goes on the wire here.
        if from_anthropic_protocol {
            let needs_effort = body.get("reasoning_effort").is_none();
            if needs_effort {
                let effort = body.get("thinking").and_then(
                    boom_core::anthropic::translate_anthropic_thinking_to_reasoning_effort,
                );
                if let Some(effort) = effort {
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert(
                            "reasoning_effort".to_string(),
                            serde_json::Value::String(effort),
                        );
                    }
                }
            }
            if let Some(obj) = body.as_object_mut() {
                obj.remove("thinking");
            }
        }

        boom_core::request_defaults::apply(&mut body, &self.request_defaults);

        // Inject vllm_xargs for KV cache full reporting when requested by gateway.
        if kv_cache_report_full {
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "vllm_xargs".to_string(),
                    serde_json::json!({ "kv_cache_report_mode": "full" }),
                );
            }
        }

        body
    }
}

#[async_trait]
impl Provider for OpenAIProvider {
    async fn chat(
        &self,
        req: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        // Gateway-internal side channels are read out of the borrowed request
        // (skip-serialized, so they never reach the wire). raw_capture is an
        // Arc handle — cloning it is cheap; the request itself is never
        // mutated (the caller keeps ownership for the rollback retry).
        let gateway_headers = &req.gateway_headers;
        let raw_capture = req.raw_capture.clone();
        let body = self.build_request(req);
        // Record the exact serialized bytes — reqwest's .json() serializes
        // the same Value with the same serializer, so this is byte-identical
        // to what goes on the wire.
        if let Some(ref cap) = raw_capture {
            cap.record_request_body(self.name(), &body.to_string());
        }
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        let mut builder = self.client.post(&url);
        if let Some(ref key) = self.api_key {
            builder = builder.bearer_auth(key);
        }
        builder = crate::apply_gateway_headers(builder, gateway_headers);

        let resp = builder.json(&body).send().await.map_err(|e| {
            tracing::error!("OpenAI request failed: {}", e);
            GatewayError::ProviderError("Upstream provider unavailable".to_string())
        })?;

        let status = resp.status();
        if !status.is_success() {
            let error_body = resp.text().await.unwrap_or_default();
            // Structured-output fallback: many OpenAI-compatible upstreams
            // (free-tier aggregators, older vLLM) reject
            // `response_format.type = "json_schema"` with a 400 even though
            // they accept everything else. Downgrade once — move the schema
            // into a system instruction and strip the field — and retry;
            // clients like Codex send this on every title-generation turn.
            if status.as_u16() == 400
                && body.get("response_format").is_some()
                && !error_body.is_empty()
                && error_body.contains("response_format")
            {
                // The first 400 is part of the request's story — record it
                // before the retry replaces it, or prompt-log raw capture
                // misses the downgrade trigger entirely.
                if let Some(ref cap) = raw_capture {
                    cap.push_response_frame(error_body.clone());
                }
                tracing::warn!(
                    "upstream rejected response_format; retrying with prompt-injected schema"
                );
                let downgraded = downgrade_response_format_to_prompt(&body);
                let mut builder = self.client.post(&url);
                if let Some(ref key) = self.api_key {
                    builder = builder.bearer_auth(key);
                }
                builder = crate::apply_gateway_headers(builder, gateway_headers);
                let resp2 = builder.json(&downgraded).send().await.map_err(|e| {
                    tracing::error!("OpenAI retry failed: {}", e);
                    GatewayError::ProviderError("Upstream provider unavailable".to_string())
                })?;
                let status2 = resp2.status();
                if status2.is_success() {
                    let raw2 = resp2.text().await.unwrap_or_default();
                    if let Some(ref cap) = raw_capture {
                        cap.push_response_frame(raw2.clone());
                    }
                    // Same parser as the primary success path — the
                    // aggregators that reject response_format are exactly
                    // the ones that answer non-stream requests with SSE
                    // bodies / BOMs; strict from_str turned the retried
                    // 200 into UpstreamParseError.
                    let mut parsed = parse_completion_body(&raw2)?;
                    parsed.raw_response = Some(raw2);
                    return Ok(parsed);
                }
                let error_body2 = resp2.text().await.unwrap_or_default();
                if let Some(ref cap) = raw_capture {
                    cap.push_response_frame(error_body2.clone());
                }
                return Err(GatewayError::UpstreamError {
                    status: status2.as_u16(),
                    message: error_body2,
                });
            }
            if let Some(ref cap) = raw_capture {
                cap.push_response_frame(error_body.clone());
            }
            return Err(GatewayError::UpstreamError {
                status: status.as_u16(),
                message: error_body,
            });
        }

        let raw_text = resp.text().await.map_err(|e| {
            tracing::error!("Failed to read OpenAI response body: {}", e);
            GatewayError::ProviderError("Failed to read upstream response".to_string())
        })?;
        if let Some(ref cap) = raw_capture {
            cap.push_response_frame(raw_text.clone());
        }

        let mut parsed = parse_completion_body(&raw_text)?;
        parsed.raw_response = Some(raw_text);
        Ok(parsed)
    }

    async fn chat_stream(&self, req: &ChatCompletionRequest) -> Result<ChatStream, GatewayError> {
        // Same borrowed-request contract as chat() — see the note there.
        let gateway_headers = &req.gateway_headers;
        let raw_capture = req.raw_capture.clone();
        let mut body = self.build_request(req);
        // Ensure stream is enabled and request usage in the final chunk.
        if let Some(obj) = body.as_object_mut() {
            obj.insert("stream".to_string(), serde_json::Value::Bool(true));
            obj.insert(
                "stream_options".to_string(),
                serde_json::json!({ "include_usage": true }),
            );
        }
        if let Some(ref cap) = raw_capture {
            cap.record_request_body(self.name(), &body.to_string());
        }

        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        let mut builder = self.client.post(&url);
        if let Some(ref key) = self.api_key {
            builder = builder.bearer_auth(key);
        }
        builder = crate::apply_gateway_headers(builder, gateway_headers);

        let resp = builder.json(&body).send().await.map_err(|e| {
            tracing::error!("OpenAI stream request failed: {}", e);
            GatewayError::ProviderError("Upstream provider unavailable".to_string())
        })?;

        // Same structured-output fallback as the non-stream path: retry once
        // with the schema prompt-injected (Codex title-gen turns stream and
        // hit the 400 without this). A successful retry replaces `resp` so
        // it flows into the shared SSE parser below.
        let resp = match resp.status() {
            s if s.is_success() => resp,
            s => {
                let error_body = resp.text().await.unwrap_or_default();
                if s.as_u16() == 400
                    && body.get("response_format").is_some()
                    && !error_body.is_empty()
                    && error_body.contains("response_format")
                {
                    // Record the first 400 before the retry — same
                    // prompt-log completeness rule as the non-stream path.
                    if let Some(ref cap) = raw_capture {
                        cap.push_response_frame(error_body.clone());
                    }
                    tracing::warn!(
                        "upstream rejected response_format (stream); retrying with prompt-injected schema"
                    );
                    let downgraded = downgrade_response_format_to_prompt(&body);
                    let mut builder = self.client.post(&url);
                    if let Some(ref key) = self.api_key {
                        builder = builder.bearer_auth(key);
                    }
                    builder = crate::apply_gateway_headers(builder, gateway_headers);
                    match builder.json(&downgraded).send().await {
                        Ok(resp2) if resp2.status().is_success() => resp2,
                        Ok(resp2) => {
                            let status2 = resp2.status().as_u16();
                            let error_body2 = resp2.text().await.unwrap_or_default();
                            if let Some(ref cap) = raw_capture {
                                cap.push_response_frame(error_body2.clone());
                            }
                            return Err(GatewayError::UpstreamError {
                                status: status2,
                                message: error_body2,
                            });
                        }
                        Err(e) => {
                            tracing::error!("OpenAI stream retry failed: {}", e);
                            return Err(GatewayError::ProviderError(
                                "Upstream provider unavailable".to_string(),
                            ));
                        }
                    }
                } else {
                    if let Some(ref cap) = raw_capture {
                        cap.push_response_frame(error_body.clone());
                    }
                    return Err(GatewayError::UpstreamError {
                        status: s.as_u16(),
                        message: error_body,
                    });
                }
            }
        };

        // Parse SSE byte stream into ChatStreamChunk items.
        let (tx, rx) = tokio::sync::mpsc::channel(32);

        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            // Raw-frame accumulation only pays off when wire capture is
            // configured — otherwise it copies every frame for nobody.
            let mut parser = crate::sse::SseParser::with_raw_capture(raw_capture.is_some());

            loop {
                let chunk_result = tokio::select! {
                    _ = tx.closed() => return,
                    chunk_result = stream.next() => chunk_result,
                };
                let Some(chunk_result) = chunk_result else {
                    // Upstream ended. Spec end-of-file handling: dispatch any
                    // pending event, and flush leftover raw bytes so capture
                    // shows exactly where truncation hit.
                    let (events, leftover) = parser.finish();
                    for mut event in events {
                        if let Some(ref cap) = raw_capture {
                            cap.push_response_frame(std::mem::take(&mut event.raw));
                        }
                        let data = event.data.trim();
                        if data.is_empty() || data == "[DONE]" {
                            continue;
                        }
                        // In-stream error event ({"error": {...}}, no choices):
                        // the lenient chunk parse would swallow it as an empty
                        // chunk and the failure would surface only as a
                        // marker-less stream end (prompt-log 499 mislabel).
                        // Surface it as a stream error instead — every path
                        // downstream already knows how to render Err.
                        if data.starts_with('{') {
                            // Single parse shared by the error check and the
                            // chunk derivation (see the live-loop comment).
                            match serde_json::from_str::<serde_json::Value>(data) {
                                Ok(v) => {
                                    let parsed_error = v
                                        .get("error")
                                        .filter(|e| e.is_object())
                                        .and_then(|e| e.get("message").and_then(|m| m.as_str()))
                                        .map(String::from);
                                    if let Some(msg) = parsed_error {
                                        // Upstream error frame: surface as stream error (see comment above).
                                        let _ = tx
                                            .send(Err(GatewayError::ProviderError(format!(
                                                "Upstream in-stream error: {msg}"
                                            ))))
                                            .await;
                                        return;
                                    }
                                    match serde_json::from_value::<ChatStreamChunk>(v) {
                                        Ok(chunk) => {
                                            if tx.send(Ok(Some(chunk))).await.is_err() {
                                                return;
                                            }
                                        }
                                        Err(e) => {
                                            tracing::warn!("Failed to parse SSE chunk: {}", e)
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Failed to parse SSE chunk: {}", e)
                                }
                            }
                        } else {
                            match serde_json::from_str::<ChatStreamChunk>(data) {
                                Ok(chunk) => {
                                    if tx.send(Ok(Some(chunk))).await.is_err() {
                                        return;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Failed to parse SSE chunk: {}", e)
                                }
                            }
                        }
                    }
                    if let Some(ref cap) = raw_capture {
                        if !leftover.is_empty() {
                            cap.push_response_frame(leftover);
                        }
                    }
                    return;
                };
                match chunk_result {
                    Ok(bytes) => {
                        for mut event in parser.push(&bytes) {
                            // Capture the raw frame before any parsing —
                            // keeps event:/data: prefixes and frames that
                            // fail JSON parse.
                            if let Some(ref cap) = raw_capture {
                                cap.push_response_frame(std::mem::take(&mut event.raw));
                            }
                            let data = event.data.trim();
                            if data.is_empty() {
                                continue;
                            }
                            if data == "[DONE]" {
                                let _ = tx.send(Ok(None)).await;
                                return;
                            }
                            // One parse serves both consumers: the Value tree
                            // feeds the in-stream error check, then (error-free)
                            // derives the ChatStreamChunk via from_value —
                            // previously this was two full from_str passes
                            // over every chunk.
                            if data.starts_with('{') {
                                match serde_json::from_str::<serde_json::Value>(data) {
                                    Ok(v) => {
                                        let parsed_error = v
                                            .get("error")
                                            .filter(|e| e.is_object())
                                            .and_then(|e| e.get("message").and_then(|m| m.as_str()))
                                            .map(String::from);
                                        if let Some(msg) = parsed_error {
                                            // Upstream error frame: surface as stream error (see comment above).
                                            let _ = tx
                                                .send(Err(GatewayError::ProviderError(format!(
                                                    "Upstream in-stream error: {msg}"
                                                ))))
                                                .await;
                                            return;
                                        }
                                        match serde_json::from_value::<ChatStreamChunk>(v) {
                                            Ok(chunk) => {
                                                if tx.send(Ok(Some(chunk))).await.is_err() {
                                                    return;
                                                }
                                            }
                                            Err(e) => {
                                                tracing::warn!("Failed to parse SSE chunk: {}", e);
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!("Failed to parse SSE chunk: {}", e);
                                    }
                                }
                            } else {
                                match serde_json::from_str::<ChatStreamChunk>(data) {
                                    Ok(chunk) => {
                                        if tx.send(Ok(Some(chunk))).await.is_err() {
                                            return;
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!("Failed to parse SSE chunk: {}", e);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("OpenAI stream read error: {}", e);
                        let _ = tx
                            .send(Err(GatewayError::ProviderError(
                                "Upstream stream error".to_string(),
                            )))
                            .await;
                        return;
                    }
                }
            }
        });

        let stream = ReceiverStream::new(rx).filter_map(|result| async move {
            match result {
                Ok(Some(chunk)) => Some(Ok(chunk)),
                Ok(None) => None, // [DONE]
                Err(e) => Some(Err(e)),
            }
        });

        Ok(Box::pin(stream))
    }

    fn name(&self) -> &str {
        "openai"
    }

    fn provider_type(&self) -> &str {
        self.provider_type.as_deref().unwrap_or("openai")
    }

    fn protocol(&self) -> ProviderProtocol {
        ProviderProtocol::OpenAiCompatible
    }

    fn models(&self) -> &[String] {
        std::slice::from_ref(&self.model)
    }

    fn deployment_id(&self) -> Option<&str> {
        self.deployment_id.as_deref()
    }

    fn kv_worker_id(&self) -> Option<&str> {
        self.kv_worker_id.as_deref()
    }

    fn client_type_header(&self) -> bool {
        self.client_type_header
    }

    fn max_context_tokens(&self) -> Option<u64> {
        self.max_context_tokens
    }

    fn custom_headers(&self) -> &[(String, String)] {
        &self.custom_headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Build a minimal request, optionally carrying gateway-internal headers.
    fn request_with_headers(headers: &[(&str, &str)]) -> ChatCompletionRequest {
        let mut gateway_headers = HashMap::new();
        for (k, v) in headers {
            gateway_headers.insert(k.to_string(), v.to_string());
        }
        ChatCompletionRequest {
            model: "test-model".to_string(),
            messages: vec![Message {
                role: MessageRole::User,
                content: MessageContent::Text("hello".to_string()),
                name: None,
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }],
            temperature: None,
            top_p: None,
            n: None,
            stream: None,
            stop: None,
            max_tokens: None,
            max_completion_tokens: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            seed: None,
            logprobs: None,
            top_logprobs: None,
            logit_bias: None,
            extra: Default::default(),
            gateway_headers,
            kv_cache_report_full: false,
            from_anthropic_protocol: false,
            raw_capture: None,
        }
    }

    fn fake_completion_response() -> serde_json::Value {
        serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 1700000000_u64,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "hi"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 5,
                "completion_tokens": 1,
                "total_tokens": 6
            }
        })
    }

    fn provider_for(uri: String, api_key: Option<String>) -> OpenAIProvider {
        OpenAIProvider::new(Client::new(), api_key, Some(uri), "test-model", None, false)
    }

    /// Extra fields clients send (`reasoning_effort`, `service_tier`, etc.)
    /// must reach the upstream OpenAI-compatible body as-is — the gateway does
    /// not whitelist the OpenAI protocol field set.
    #[tokio::test]
    async fn extra_fields_are_forwarded_to_upstream_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(serde_json::json!({
                "reasoning_effort": "high",
                "service_tier": "auto",
                "prompt_cache_key": "pc-1",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let mut req = request_with_headers(&[]);
        req.extra
            .insert("reasoning_effort".to_string(), serde_json::json!("high"));
        req.extra
            .insert("service_tier".to_string(), serde_json::json!("auto"));
        req.extra
            .insert("prompt_cache_key".to_string(), serde_json::json!("pc-1"));
        let _ = provider.chat(&req).await.unwrap();
    }

    /// Matches a chat-completions body whose JSON contains `expect` and does
    /// NOT contain `absent`. body_partial_json can only assert presence, but
    /// the thinking translation must also prove the Anthropic field is gone.
    struct BodyField {
        expect: Option<(&'static str, serde_json::Value)>,
        absent: Option<&'static str>,
    }

    impl wiremock::Match for BodyField {
        fn matches(&self, request: &wiremock::Request) -> bool {
            let body: serde_json::Value = match serde_json::from_slice(&request.body) {
                Ok(v) => v,
                Err(_) => return false,
            };
            if let Some((key, value)) = &self.expect {
                if body.get(key) != Some(value) {
                    return false;
                }
            }
            if let Some(key) = self.absent {
                if body.get(key).is_some() {
                    return false;
                }
            }
            true
        }
    }

    async fn assert_upstream_body(
        expect: Option<(&'static str, serde_json::Value)>,
        absent: Option<&'static str>,
        req: ChatCompletionRequest,
    ) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(BodyField { expect, absent })
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;
        let provider = provider_for(server.uri(), None);
        let _ = provider.chat(&req).await.unwrap();
    }

    /// Anthropic-origin request with thinking enabled: the `thinking` param
    /// must arrive at the OpenAI-compatible upstream as `reasoning_effort`,
    /// and the Anthropic field must not go on the wire.
    #[tokio::test]
    async fn anthropic_thinking_translated_to_reasoning_effort() {
        let mut req = request_with_headers(&[]);
        req.from_anthropic_protocol = true;
        req.extra.insert(
            "thinking".to_string(),
            serde_json::json!({"type": "enabled", "budget_tokens": 10000}),
        );
        assert_upstream_body(
            Some(("reasoning_effort", serde_json::json!("high"))),
            Some("thinking"),
            req,
        )
        .await;
    }

    #[test]
    fn anthropic_thinking_takes_precedence_over_deployment_defaults() {
        let mut req = request_with_headers(&[]);
        req.from_anthropic_protocol = true;
        req.extra.insert(
            "thinking".to_string(),
            serde_json::json!({"type": "disabled"}),
        );
        let defaults = serde_json::json!({
            "reasoning_effort": "high",
            "chat_template_kwargs": {"enable_thinking": true},
            "temperature": 0.2
        });
        let provider = provider_for("http://localhost".to_string(), None)
            .with_request_defaults(defaults.as_object().unwrap().clone());

        let body = provider.build_request(&req);
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["temperature"], serde_json::json!(0.2));
        assert!(body.get("thinking").is_none());
        assert!(body.get("chat_template_kwargs").is_none());
    }

    /// An explicit client-side reasoning_effort wins over the translation;
    /// `thinking` is still stripped.
    #[tokio::test]
    async fn explicit_reasoning_effort_wins_over_translation() {
        let mut req = request_with_headers(&[]);
        req.from_anthropic_protocol = true;
        req.extra
            .insert("reasoning_effort".to_string(), serde_json::json!("low"));
        req.extra.insert(
            "thinking".to_string(),
            serde_json::json!({"type": "enabled", "budget_tokens": 10000}),
        );
        assert_upstream_body(
            Some(("reasoning_effort", serde_json::json!("low"))),
            Some("thinking"),
            req,
        )
        .await;
    }

    /// thinking=disabled becomes reasoning_effort="none" — vLLM maps that to
    /// enable_thinking=false, so Anthropic clients can switch thinking off.
    #[tokio::test]
    async fn anthropic_thinking_disabled_becomes_effort_none() {
        let mut req = request_with_headers(&[]);
        req.from_anthropic_protocol = true;
        req.extra.insert(
            "thinking".to_string(),
            serde_json::json!({"type": "disabled"}),
        );
        assert_upstream_body(
            Some(("reasoning_effort", serde_json::json!("none"))),
            Some("thinking"),
            req,
        )
        .await;
    }

    /// OpenAI-protocol origin keeps pure passthrough: a `thinking` field sent
    /// by an OpenAI client still reaches the upstream body unchanged.
    #[tokio::test]
    async fn openai_origin_thinking_passthrough_unchanged() {
        let mut req = request_with_headers(&[]);
        req.extra.insert(
            "thinking".to_string(),
            serde_json::json!({"type": "enabled", "budget_tokens": 10000}),
        );
        assert_upstream_body(
            Some((
                "thinking",
                serde_json::json!({"type": "enabled", "budget_tokens": 10000}),
            )),
            None,
            req,
        )
        .await;
    }

    #[tokio::test]
    async fn chat_injects_gateway_header_vip() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("X-Gateway-Priority", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_headers(&[("X-Gateway-Priority", "100")]);
        assert!(provider.chat(&req).await.is_ok());
    }

    #[tokio::test]
    async fn chat_injects_gateway_header_normal() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("X-Gateway-Priority", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_headers(&[("X-Gateway-Priority", "0")]);
        assert!(provider.chat(&req).await.is_ok());
    }

    #[tokio::test]
    async fn chat_injects_custom_priority_value() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("X-Gateway-Priority", "42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_headers(&[("X-Gateway-Priority", "42")]);
        assert!(provider.chat(&req).await.is_ok());
    }

    #[tokio::test]
    async fn chat_stream_injects_gateway_header() {
        let sse_body = "data: {\"id\":\"chatcmpl-test\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("X-Gateway-Priority", "100"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse_body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_headers(&[("X-Gateway-Priority", "100")]);
        assert!(provider.chat_stream(&req).await.is_ok());
    }

    #[tokio::test]
    async fn chat_includes_bearer_auth_alongside_gateway_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("Authorization", "Bearer __YOUR_API_KEY__"))
            .and(header("X-Gateway-Priority", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), Some("__YOUR_API_KEY__".to_string()));
        let req = request_with_headers(&[("X-Gateway-Priority", "100")]);
        assert!(provider.chat(&req).await.is_ok());
    }

    /// When gateway_headers is empty (e.g. priority injection disabled), the
    /// upstream request must NOT carry any X-Gateway-Priority header.
    #[tokio::test]
    async fn chat_without_gateway_headers_sends_no_priority_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_completion_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_headers(&[]);
        assert!(provider.chat(&req).await.is_ok());

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            !requests[0].headers.contains_key("X-Gateway-Priority"),
            "no X-Gateway-Priority header should be sent when gateway_headers is empty"
        );
    }

    /// Regression: non-standard upstreams serving only /chat/completions may
    /// omit `usage`. The response must still parse (usage = None, token
    /// accounting skipped) instead of failing the whole request.
    #[tokio::test]
    async fn chat_response_without_usage_parses() {
        let server = MockServer::start().await;
        let mut body = fake_completion_response();
        body.as_object_mut().unwrap().remove("usage");
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("missing usage must not fail parsing");
        assert!(resp.usage.is_none());
    }

    /// Parse failures must carry the raw body and the serde detail up to the
    /// route layer so the prompt log records exactly what the upstream sent.
    #[tokio::test]
    async fn chat_unparseable_response_carries_raw_body() {
        let server = MockServer::start().await;
        let body = "{\"not\":\"a valid completion\"}";
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let err = provider.chat(&request_with_headers(&[])).await.unwrap_err();
        match err {
            GatewayError::UpstreamParseError {
                parse_error,
                raw_body,
            } => {
                assert!(
                    parse_error.contains("missing field")
                        || parse_error.contains("no recognizable completion fields"),
                    "unexpected parse error: {parse_error}"
                );
                assert_eq!(raw_body, body);
            }
            other => panic!("expected UpstreamParseError, got: {other:?}"),
        }
    }

    /// A UTF-8 BOM before the JSON (invisible in terminal curl output, but
    /// serde_json fails at line 1 column 1) must be tolerated.
    #[tokio::test]
    async fn chat_response_with_utf8_bom_parses() {
        let server = MockServer::start().await;
        let body = format!("\u{feff}{}", fake_completion_response());
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("BOM-prefixed JSON must parse");
        assert!(resp.usage.is_some());
    }

    /// Non-standard upstreams may answer a non-streaming request with an SSE
    /// stream — the chunks must be assembled into a complete response.
    #[tokio::test]
    async fn chat_sse_answer_to_non_stream_request_is_assembled() {
        let server = MockServer::start().await;
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"test-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
            "data: [DONE]\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("SSE answer must be assembled");
        assert_eq!(resp.id, "chatcmpl-1");
        assert_eq!(resp.object, "chat.completion");
        assert_eq!(resp.choices.len(), 1);
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));
        assert!(matches!(
            &resp.choices[0].message.content,
            MessageContent::Text(text) if text == "Hello"
        ));
        let usage = resp.usage.expect("usage from final chunk");
        assert_eq!(usage.prompt_tokens, 5);
        assert_eq!(usage.total_tokens, 7);
    }

    /// Passthrough identity fields (id/object/created) are not load-bearing;
    /// a backend returning bare choices must still parse.
    #[tokio::test]
    async fn chat_response_without_passthrough_fields_parses() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "hi" },
                "finish_reason": "stop"
            }]
        });
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("missing passthrough fields must not fail parsing");
        assert!(matches!(
            &resp.choices[0].message.content,
            MessageContent::Text(text) if text == "hi"
        ));
    }

    /// Stream chunks missing non-semantic fields (object) and the usage-only
    /// final chunk missing `choices` must not be silently dropped.
    #[tokio::test]
    async fn stream_chunks_with_missing_fields_are_not_dropped() {
        let server = MockServer::start().await;
        let sse = concat!(
            "data: {\"id\":\"1\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"created\":0,\"model\":\"m\",\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
            "data: [DONE]\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let stream = provider
            .chat_stream(&request_with_headers(&[]))
            .await
            .expect("stream must start");
        let chunks: Vec<_> = stream.filter_map(|c| async move { c.ok() }).collect().await;
        assert_eq!(chunks.len(), 2, "both chunks must survive parsing");
        assert_eq!(chunks[0].choices[0].delta.content.as_deref(), Some("hi"));
        assert_eq!(chunks[1].usage.as_ref().unwrap().prompt_tokens, Some(5));
    }

    /// Regression: the SSE spec allows `data:{...}` without a space after the
    /// colon, and a vLLM-fork upstream emits exactly that form (plus a
    /// non-standard `name` field inside delta). The streaming parser used to
    /// require `"data: "` and silently dropped every chunk — empty reply, no
    /// error. Payload mirrors the real upstream shape.
    #[test]
    fn response_format_downgrade_moves_schema_to_system() {
        let body = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "gen"}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "t", "schema": {"type": "object"}, "strict": true},
            },
        });
        let out = downgrade_response_format_to_prompt(&body);
        assert!(
            out.get("response_format").is_none(),
            "field must be stripped"
        );
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        let sys = messages[0]["content"].as_str().unwrap();
        assert!(sys.contains("`t`"), "carries schema name");
        assert_eq!(messages.len(), 2, "original user message preserved");
    }

    #[test]
    fn response_format_downgrade_json_object_keeps_user_messages() {
        let body = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "gen"}],
            "response_format": {"type": "json_object"},
        });
        let out = downgrade_response_format_to_prompt(&body);
        assert!(out.get("response_format").is_none());
        assert_eq!(out["messages"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn chat_stream_data_prefix_without_space_parses() {
        let sse = concat!(
            "data:{\"choices\":[{\"delta\":{\"content\":\"<think>\\n\\nHere\",\"name\":\"\",\"role\":\"assistant\"},\"index\":0}],\"created\":2143545432432,\"id\":\"653624532443\",\"model\":\"demo-model\",\"object\":\"chat.completion.chunk\",\"usage\":{\"completion_tokens\":0,\"prompt_tokens\":0,\"total_tokens\":0}}\n\n",
            "data:{\"choices\":[{\"delta\":{\"content\":\"lo\"},\"index\":0}],\"created\":2143545432432,\"id\":\"653624532443\",\"model\":\"demo-model\",\"object\":\"chat.completion.chunk\"}\n\n",
            "data:{\"choices\":[],\"created\":2143545432432,\"id\":\"653624532443\",\"model\":\"demo-model\",\"object\":\"chat.completion.chunk\",\"usage\":{\"completion_tokens\":7,\"prompt_tokens\":5,\"total_tokens\":12}}\n\n",
            "data:[DONE]\n\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let stream = provider
            .chat_stream(&request_with_headers(&[]))
            .await
            .expect("stream must start");
        let chunks: Vec<_> = stream.filter_map(|c| async move { c.ok() }).collect().await;
        assert_eq!(chunks.len(), 3, "no-space data: chunks must not be dropped");
        assert_eq!(
            chunks[0].choices[0].delta.content.as_deref(),
            Some("<think>\n\nHere")
        );
        assert!(
            matches!(
                chunks[0].choices[0].delta.role,
                Some(MessageRole::Assistant)
            ),
            "role must survive parsing"
        );
        assert_eq!(chunks[2].usage.as_ref().unwrap().total_tokens, Some(12));
    }

    /// Regression: the SSE spec allows CRLF framing, but the splitter only
    /// understood "\n\n" — a CRLF-framed upstream would hang the whole
    /// stream silently. CRLF frames must parse like LF ones.
    #[tokio::test]
    async fn chat_stream_crlf_framing_parses() {
        let sse = "data: {\"id\":\"1\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\r\n\r\ndata: [DONE]\r\n\r\n";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let stream = provider
            .chat_stream(&request_with_headers(&[]))
            .await
            .expect("stream must start");
        let chunks: Vec<_> = stream.filter_map(|c| async move { c.ok() }).collect().await;
        assert_eq!(
            chunks.len(),
            1,
            "CRLF-framed chunk must not hang the stream"
        );
        assert_eq!(chunks[0].choices[0].delta.content.as_deref(), Some("hi"));
    }

    /// Regression: a closed role enum used to fail the chunk parse (silent
    /// drop) on unknown roles like OpenAI's "developer". It must degrade to
    /// MessageRole::Unknown instead.
    #[tokio::test]
    async fn chat_stream_unknown_role_degrades_instead_of_drop() {
        let sse = concat!(
            "data: {\"id\":\"1\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"developer\",\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let stream = provider
            .chat_stream(&request_with_headers(&[]))
            .await
            .expect("stream must start");
        let chunks: Vec<_> = stream.filter_map(|c| async move { c.ok() }).collect().await;
        assert_eq!(chunks.len(), 1, "unknown-role chunk must not be dropped");
        assert!(
            matches!(chunks[0].choices[0].delta.role, Some(MessageRole::Unknown)),
            "unknown role must degrade to MessageRole::Unknown"
        );
    }

    /// Regression: tool_call deltas without `index` (single-call omission by
    /// some backends) used to fail the chunk parse and silently drop the
    /// tool call. Missing index must default to 0.
    #[tokio::test]
    async fn chat_stream_tool_call_delta_without_index_parses() {
        let sse = concat!(
            "data: {\"id\":\"1\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let stream = provider
            .chat_stream(&request_with_headers(&[]))
            .await
            .expect("stream must start");
        let chunks: Vec<_> = stream.filter_map(|c| async move { c.ok() }).collect().await;
        assert_eq!(
            chunks.len(),
            1,
            "index-less tool_call chunk must not be dropped"
        );
        let calls = chunks[0].choices[0].delta.tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].index, 0);
        assert_eq!(calls[0].id.as_deref(), Some("call_1"));
    }

    /// Regression: `usage` present but with a null/missing member used to
    /// fail the whole response parse. Must degrade to 0 instead.
    #[tokio::test]
    async fn chat_response_with_partial_or_null_usage_parses() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "id": "chatcmpl-test",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "hi" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": null }
        });
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("partial usage must not fail parsing");
        let usage = resp.usage.expect("usage must be captured");
        assert_eq!(usage.prompt_tokens, 5);
        assert_eq!(usage.completion_tokens, 0);
        assert_eq!(usage.total_tokens, 0);
    }

    /// Explicit nulls in identity fields must not fail the parse (serde
    /// `default` only covers missing fields, not null).
    #[tokio::test]
    async fn chat_response_with_null_identity_fields_parses() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "id": null,
            "object": null,
            "created": null,
            "model": null,
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "hi" },
                "finish_reason": "stop"
            }]
        });
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.to_string()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("null identity fields must not fail parsing");
        assert_eq!(resp.id, "");
        assert_eq!(resp.model, "");
    }

    /// An unknown role in a non-stream response must degrade to
    /// MessageRole::Unknown instead of failing the whole parse.
    #[tokio::test]
    async fn chat_response_with_unknown_role_parses() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "id": "1",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": { "role": "developer", "content": "hi" },
                "finish_reason": "stop"
            }]
        });
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("unknown role must not fail parsing");
        assert!(matches!(resp.choices[0].message.role, MessageRole::Unknown));
    }

    /// Content parts with types the gateway doesn't model (audio, file, ...)
    /// must be preserved verbatim instead of failing the whole response.
    #[tokio::test]
    async fn chat_response_with_unknown_content_part_is_preserved() {
        let server = MockServer::start().await;
        let audio_part = serde_json::json!({
            "type": "input_audio",
            "input_audio": { "data": "SGVsbG8=", "format": "wav" }
        });
        let body = serde_json::json!({
            "id": "1",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "hi" },
                        audio_part
                    ]
                },
                "finish_reason": "stop"
            }]
        });
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.to_string()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let resp = provider
            .chat(&request_with_headers(&[]))
            .await
            .expect("unknown content part must not fail parsing");
        let MessageContent::Parts(parts) = &resp.choices[0].message.content else {
            panic!("expected parts content");
        };
        assert_eq!(parts.len(), 2);
        let ContentPart::Unknown(raw) = &parts[1] else {
            panic!("second part must be Unknown, got {:?}", parts[1]);
        };
        assert_eq!(*raw, audio_part, "unknown part must round-trip verbatim");
    }
}
