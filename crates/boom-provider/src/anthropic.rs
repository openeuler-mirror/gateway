use crate::{generate_response_id, now_timestamp};
use async_trait::async_trait;
use boom_core::normalize;
use boom_core::provider::Provider;
use boom_core::types::*;
use boom_core::GatewayError;
use futures::stream::StreamExt;
use reqwest::Client;
use tokio_stream::wrappers::ReceiverStream;

/// Anthropic provider.
///
/// Anthropic's Messages API differs from OpenAI:
/// - System prompt is a top-level field, not a message.
/// - Content uses content blocks (array of {type: "text", text: "..."}).
/// - Streaming uses different SSE event types.
pub struct AnthropicProvider {
    client: Client,
    api_key: Option<String>,
    base_url: String,
    model: String,
    deployment_id: Option<String>,
    kv_worker_id: Option<String>,
    api_version: String,
    client_type_header: bool,
    custom_headers: Vec<(String, String)>,
}

impl AnthropicProvider {
    pub fn new(
        client: Client,
        api_key: Option<String>,
        api_base: Option<String>,
        model: &str,
        deployment_id: Option<String>,
        client_type_header: bool,
    ) -> Self {
        let kv_worker_id = crate::kv_worker_id_for(deployment_id.as_deref(), api_base.as_deref());
        Self {
            client,
            api_key,
            base_url: api_base.unwrap_or_else(|| "https://api.anthropic.com/v1".to_string()),
            model: model.to_string(),
            deployment_id,
            kv_worker_id,
            api_version: "2023-06-01".to_string(),
            client_type_header,
            custom_headers: Vec::new(),
        }
    }

    pub fn with_api_version(mut self, version: String) -> Self {
        self.api_version = version;
        self
    }

    pub fn with_custom_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.custom_headers = headers;
        self
    }

    /// Whether the request includes extended thinking parameters.
    fn has_thinking(&self, req: &ChatCompletionRequest) -> bool {
        req.extra.contains_key("thinking")
    }

    /// Build the set of beta headers needed for the request.
    fn beta_headers(&self, req: &ChatCompletionRequest) -> Vec<&'static str> {
        let mut betas = Vec::new();
        if self.has_thinking(req) {
            betas.push("extended-thinking-2025-04-11");
        }
        // Prompt caching beta header — needed when cache_control is used.
        betas.push("prompt-caching-2024-07-31");
        betas
    }

    /// Convert our ChatCompletionRequest to Anthropic's format.
    fn to_anthropic_request(&self, req: &ChatCompletionRequest) -> serde_json::Value {
        let mut system_blocks: Vec<serde_json::Value> = Vec::new();
        let mut messages: Vec<serde_json::Value> = Vec::new();

        // Build a mutable copy of messages for role-alternation normalization.
        let mut req_messages = req.messages.clone();

        // Apply role alternation to ensure Anthropic-compatible alternating
        // user/assistant roles (after system messages are extracted).
        normalize::ensure_role_alternation(&mut req_messages);

        for msg in &req_messages {
            match msg.role {
                MessageRole::System => {
                    // Anthropic puts system as a top-level field — always use
                    // the array form to support cache_control.
                    match &msg.content {
                        MessageContent::Text(t) if !t.is_empty() => {
                            let mut block = serde_json::json!({
                                "type": "text",
                                "text": t,
                            });
                            // Forward cache_control if present in extra.
                            if let Some(cc) = req.extra.get("system_cache_control") {
                                block["cache_control"] = cc.clone();
                            }
                            system_blocks.push(block);
                        }
                        MessageContent::Parts(parts) => {
                            for p in parts {
                                if let ContentPart::Text { text } = p {
                                    let mut block = serde_json::json!({
                                        "type": "text",
                                        "text": text,
                                    });
                                    if let Some(cc) = req.extra.get("system_cache_control") {
                                        block["cache_control"] = cc.clone();
                                    }
                                    system_blocks.push(block);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                MessageRole::Assistant => {
                    let mut content_blocks: Vec<serde_json::Value> = Vec::new();

                    // Text and reasoning content.
                    match &msg.content {
                        MessageContent::Text(t) if !t.is_empty() => {
                            content_blocks.push(serde_json::json!({"type": "text", "text": t}));
                        }
                        MessageContent::Parts(parts) => {
                            for p in parts {
                                match p {
                                    ContentPart::Text { text } => {
                                        content_blocks.push(
                                            serde_json::json!({"type": "text", "text": text}),
                                        );
                                    }
                                    ContentPart::Reasoning { reasoning } => {
                                        content_blocks.push(serde_json::json!({
                                            "type": "thinking",
                                            "thinking": reasoning,
                                        }));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }

                    // Tool calls → tool_use content blocks.
                    if let Some(ref tool_calls) = msg.tool_calls {
                        for tc in tool_calls {
                            let input: serde_json::Value =
                                serde_json::from_str(&tc.function.arguments)
                                    .unwrap_or(serde_json::Value::Object(Default::default()));
                            content_blocks.push(serde_json::json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.function.name,
                                "input": input,
                            }));
                        }
                    }

                    // Ensure at least one content block (Anthropic requires non-empty content).
                    if content_blocks.is_empty() {
                        content_blocks.push(serde_json::json!({"type": "text", "text": ""}));
                    }

                    messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": content_blocks,
                    }));
                }
                MessageRole::Tool => {
                    // Tool result → user message with tool_result content block.
                    let text = match &msg.content {
                        MessageContent::Text(t) => t.clone(),
                        MessageContent::Parts(parts) => parts
                            .iter()
                            .filter_map(|p| match p {
                                ContentPart::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join(""),
                        MessageContent::Null => String::new(),
                    };
                    // Check if content starts with [ERROR] marker from our conversion.
                    let (content_text, is_error) = if text.starts_with("[ERROR] ") {
                        (text.trim_start_matches("[ERROR] ").to_string(), true)
                    } else {
                        (text, false)
                    };
                    let tool_call_id = msg.tool_call_id.clone().unwrap_or_default();
                    let mut result = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": content_text,
                    });
                    if is_error {
                        result["is_error"] = serde_json::json!(true);
                    }
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": [result],
                    }));
                }
                _ => {
                    let content = match &msg.content {
                        MessageContent::Text(t) => {
                            serde_json::json!([{"type": "text", "text": t}])
                        }
                        MessageContent::Parts(parts) => {
                            let blocks: Vec<serde_json::Value> = parts
                                .iter()
                                .filter_map(|p| match p {
                                    ContentPart::Text { text } => {
                                        Some(serde_json::json!({"type": "text", "text": text}))
                                    }
                                    ContentPart::ImageUrl { image_url } => {
                                        Some(serde_json::json!({"type": "text", "text": image_url.url}))
                                    }
                                    ContentPart::Reasoning { reasoning } => {
                                        Some(serde_json::json!({"type": "text", "text": reasoning}))
                                    }
                                    // The Anthropic protocol has no target shape for
                                    // part types it doesn't model — dropping the part
                                    // (warned) beats the previous hard parse failure.
                                    ContentPart::Unknown(raw) => {
                                        tracing::warn!(
                                            "dropping unsupported content part type {:?} for Anthropic upstream",
                                            raw.get("type").and_then(|t| t.as_str()).unwrap_or("?")
                                        );
                                        None
                                    }
                                })
                                .collect();
                            serde_json::json!(blocks)
                        }
                        MessageContent::Null => serde_json::json!([]),
                    };
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": content,
                    }));
                }
            }
        }

        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "max_tokens": req.max_completion_tokens.or(req.max_tokens).unwrap_or(4096),
        });

        // System prompt — always use array form.
        if !system_blocks.is_empty() {
            body["system"] = serde_json::json!(system_blocks);
        }
        if let Some(temp) = req.temperature {
            body["temperature"] = serde_json::json!(temp);
        }
        if let Some(top_p) = req.top_p {
            body["top_p"] = serde_json::json!(top_p);
        }

        // Stop sequences.
        if let Some(ref stop) = req.stop {
            let seqs: Vec<String> = match stop {
                StopSequence::Single(s) => vec![s.clone()],
                StopSequence::Multiple(v) => v.clone(),
            };
            body["stop_sequences"] = serde_json::json!(seqs);
        }

        // Tools: OpenAI format → Anthropic format.
        // Check parallel_tool_calls from extra fields.
        let parallel_tool_calls: Option<bool> = req
            .extra
            .get("parallel_tool_calls")
            .and_then(|v| v.as_bool());

        // Tool choice conversion.
        let (tc_value, strip_tools) =
            normalize::convert_tool_choice_for_anthropic(&req.tool_choice, parallel_tool_calls);

        if !strip_tools {
            let mut anthropic_tools: Vec<serde_json::Value> = Vec::new();

            // User-provided tools.
            if let Some(ref tools) = req.tools {
                for t in tools {
                    let mut tool = serde_json::json!({
                        "name": t.function.name,
                        "input_schema": t.function.parameters,
                    });
                    if let Some(ref desc) = t.function.description {
                        tool["description"] = serde_json::json!(desc);
                    }
                    anthropic_tools.push(tool);
                }
            }

            // response_format → synthetic tool (matches litellm behavior).
            // litellm creates a tool named "output_json" and forces tool_choice.
            if let Some(ref rf) = req.response_format {
                let rf_type = rf.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if rf_type != "text" {
                    // Build the JSON schema for the synthetic tool.
                    let schema = if rf_type == "json_schema" {
                        rf.get("json_schema")
                            .and_then(|js| js.get("schema"))
                            .cloned()
                            .unwrap_or(serde_json::json!({"type": "object"}))
                    } else {
                        // json_object — no specific schema.
                        serde_json::json!({"type": "object"})
                    };
                    anthropic_tools.push(serde_json::json!({
                        "name": "output_json",
                        "description": "Respond with a JSON object matching the provided schema.",
                        "input_schema": schema,
                    }));
                    // Force the model to use this tool.
                    body["tool_choice"] =
                        serde_json::json!({"type": "tool", "name": "output_json"});
                }
            }

            if !anthropic_tools.is_empty() {
                body["tools"] = serde_json::json!(anthropic_tools);
            }
            // Only set tool_choice if response_format didn't already set it.
            if body.get("tool_choice").is_none() {
                if let Some(tc) = tc_value {
                    body["tool_choice"] = tc;
                }
            }
        }
        // If strip_tools is true, we simply don't include tools or tool_choice.

        // Forward extra fields: thinking, metadata, etc.
        if let Some(thinking) = req.extra.get("thinking") {
            body["thinking"] = thinking.clone();
        }
        if let Some(metadata) = req.extra.get("metadata") {
            body["metadata"] = metadata.clone();
        }
        // Forward Anthropic-specific params from extra.
        if let Some(top_k) = req.extra.get("top_k") {
            body["top_k"] = top_k.clone();
        }
        // Forward user (litellm does this too).
        if let Some(ref user) = req.user {
            body["metadata"] = body
                .get("metadata")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            if let Some(meta) = body.get_mut("metadata").and_then(|m| m.as_object_mut()) {
                meta.insert("user_id".to_string(), serde_json::json!(user));
            }
        }

        body
    }

    /// Convert Anthropic's response to OpenAI format.
    fn convert_anthropic_response(
        &self,
        resp: serde_json::Value,
        requested_model: &str,
    ) -> ChatCompletionResponse {
        let mut content_parts: Vec<ContentPart> = Vec::new();
        let mut tool_calls = Vec::new();

        if let Some(blocks) = resp.get("content").and_then(|c| c.as_array()) {
            for block in blocks {
                let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match block_type {
                    "text" => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            content_parts.push(ContentPart::Text {
                                text: text.to_string(),
                            });
                        }
                    }
                    "thinking" => {
                        if let Some(thinking) = block.get("thinking").and_then(|t| t.as_str()) {
                            content_parts.push(ContentPart::Reasoning {
                                reasoning: thinking.to_string(),
                            });
                        }
                    }
                    "redacted_thinking" => {
                        // Intentionally opaque — skip.
                    }
                    "tool_use" => {
                        let name = block
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                            .to_string();
                        let input = block.get("input").cloned().unwrap_or(serde_json::json!({}));
                        // If this is the synthetic output_json tool from response_format,
                        // convert the input to text content instead of a tool_call.
                        if name == "output_json" {
                            let json_text = serde_json::to_string(&input).unwrap_or_default();
                            if !json_text.is_empty() {
                                content_parts.push(ContentPart::Text { text: json_text });
                            }
                        } else {
                            let id = block
                                .get("id")
                                .and_then(|i| i.as_str())
                                .unwrap_or("")
                                .to_string();
                            let arguments = serde_json::to_string(&input).unwrap_or_default();
                            tool_calls.push(ToolCall {
                                id,
                                call_type: "function".to_string(),
                                function: FunctionCall { name, arguments },
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        let stop_reason = resp
            .get("stop_reason")
            .and_then(|s| s.as_str())
            .map(String::from);

        let usage = resp.get("usage");
        let input_tokens = usage
            .and_then(|u| u.get("input_tokens"))
            .and_then(|t| t.as_u64())
            .unwrap_or(0) as u32;
        let output_tokens = usage
            .and_then(|u| u.get("output_tokens"))
            .and_then(|t| t.as_u64())
            .unwrap_or(0) as u32;
        let cache_creation = usage
            .and_then(|u| u.get("cache_creation_input_tokens"))
            .and_then(|t| t.as_u64())
            .map(|v| v as u32);
        let cache_read = usage
            .and_then(|u| u.get("cache_read_input_tokens"))
            .and_then(|t| t.as_u64())
            .map(|v| v as u32);

        // Anthropic's `input_tokens` counts only the uncached prefix: cache
        // reads and cache writes are reported separately. OpenAI's
        // `prompt_tokens` is the full input, so fold them back in — otherwise
        // billing and quotas see only the uncached slice, and the cache
        // discount (which reads `prompt_tokens_details.cached_tokens`) never
        // applies.
        let cache_read_tokens = cache_read.unwrap_or(0);
        let cache_creation_tokens = cache_creation.unwrap_or(0);
        let prompt_tokens = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_creation_tokens);

        let finish_reason = stop_reason
            .map(|r| match r.as_str() {
                "tool_use" => "tool_calls".to_string(),
                "end_turn" | "stop" => "stop".to_string(),
                "max_tokens" => "length".to_string(),
                other => other.to_string(),
            })
            .or_else(|| Some("stop".to_string()));

        // Use Parts-based content when we have reasoning blocks,
        // otherwise use simple Text for backward compatibility.
        let message_content = if content_parts
            .iter()
            .any(|p| matches!(p, ContentPart::Reasoning { .. }))
        {
            if content_parts.is_empty() {
                MessageContent::Text(String::new())
            } else {
                // Filter out empty text parts when reasoning is present
                let filtered: Vec<ContentPart> = content_parts
                    .into_iter()
                    .filter(|p| match p {
                        ContentPart::Text { text } => !text.is_empty(),
                        _ => true,
                    })
                    .collect();
                if filtered.is_empty() {
                    MessageContent::Text(String::new())
                } else {
                    MessageContent::Parts(filtered)
                }
            }
        } else {
            let text: String = content_parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            MessageContent::Text(text)
        };

        ChatCompletionResponse {
            id: resp
                .get("id")
                .and_then(|i| i.as_str())
                .map(String::from)
                .unwrap_or_else(generate_response_id),
            object: "chat.completion".to_string(),
            created: now_timestamp(),
            model: requested_model.to_string(),
            choices: vec![Choice {
                index: 0,
                message: Message {
                    role: MessageRole::Assistant,
                    content: message_content,
                    name: None,
                    tool_calls: if tool_calls.is_empty() {
                        None
                    } else {
                        Some(tool_calls)
                    },
                    tool_call_id: None,
                    reasoning_content: None,
                },
                finish_reason,
                logprobs: None,
            }],
            usage: Some(Usage {
                prompt_tokens,
                completion_tokens: output_tokens,
                total_tokens: prompt_tokens.saturating_add(output_tokens),
                cache_creation_input_tokens: cache_creation,
                cache_read_input_tokens: cache_read,
                prompt_tokens_details: cache_read.map(|cached| PromptTokensDetails {
                    cached_tokens: Some(cached),
                }),
                completion_tokens_details: None,
            }),
            system_fingerprint: None,
            raw_response: None,
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn chat(
        &self,
        req: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        let requested_model = req.model.clone();
        let gateway_headers = &req.gateway_headers;
        let body = self.to_anthropic_request(req);
        let url = format!("{}/messages", self.base_url.trim_end_matches('/'));
        let betas = self.beta_headers(req);

        let mut builder = self.client.post(&url);
        if let Some(ref key) = self.api_key {
            builder = builder.header("x-api-key", key);
        }
        builder = builder
            .header("anthropic-version", &self.api_version)
            .header("content-type", "application/json");
        if !betas.is_empty() {
            builder = builder.header("anthropic-beta", betas.join(","));
        }
        builder = crate::apply_gateway_headers(builder, gateway_headers);
        // Non-streaming: upstream sends no data until the entire response is ready.
        // Uses the reqwest Client timeout from deployment config (`create_provider`), not a separate 600s cap.

        let resp = builder.json(&body).send().await.map_err(|e| {
            tracing::error!("Anthropic request failed: {}", e);
            GatewayError::ProviderError("Upstream provider unavailable".to_string())
        })?;

        let status = resp.status();
        if !status.is_success() {
            let error_body = resp.text().await.unwrap_or_default();
            return Err(GatewayError::UpstreamError {
                status: status.as_u16(),
                message: error_body,
            });
        }

        let body: serde_json::Value = resp.json().await.map_err(|e| {
            tracing::error!("Failed to parse Anthropic response: {}", e);
            GatewayError::ProviderError("Failed to process upstream response".to_string())
        })?;

        Ok(self.convert_anthropic_response(body, &requested_model))
    }

    async fn chat_stream(&self, req: &ChatCompletionRequest) -> Result<ChatStream, GatewayError> {
        let requested_model = req.model.clone();
        let gateway_headers = &req.gateway_headers;
        let mut body = self.to_anthropic_request(req);
        body["stream"] = serde_json::json!(true);
        let betas = self.beta_headers(req);

        let url = format!("{}/messages", self.base_url.trim_end_matches('/'));

        let mut builder = self.client.post(&url);
        if let Some(ref key) = self.api_key {
            builder = builder.header("x-api-key", key);
        }
        builder = builder
            .header("anthropic-version", &self.api_version)
            .header("content-type", "application/json");
        if !betas.is_empty() {
            builder = builder.header("anthropic-beta", betas.join(","));
        }
        builder = crate::apply_gateway_headers(builder, gateway_headers);

        let resp = builder.json(&body).send().await.map_err(|e| {
            tracing::error!("Anthropic stream request failed: {}", e);
            GatewayError::ProviderError("Upstream provider unavailable".to_string())
        })?;

        let status = resp.status();
        if !status.is_success() {
            let error_body = resp.text().await.unwrap_or_default();
            return Err(GatewayError::UpstreamError {
                status: status.as_u16(),
                message: error_body,
            });
        }

        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let model = requested_model;

        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut parser = crate::sse::SseParser::new();
            let response_id = generate_response_id();
            let created = now_timestamp();

            // Track open content blocks by index for proper tool_use handling.
            // Maps Anthropic content_block index → OpenAI tool_call index (0-based).
            let mut tool_index_map: std::collections::HashMap<u32, u32> =
                std::collections::HashMap::new();
            let mut next_tool_index: u32 = 0;

            while let Some(chunk_result) = stream.next().await {
                match chunk_result {
                    Ok(bytes) => {
                        for event in parser.push(&bytes) {
                            let data_str = event.data.trim();
                            if data_str.is_empty() {
                                continue;
                            }

                            let data: serde_json::Value = match serde_json::from_str(data_str) {
                                Ok(d) => d,
                                Err(_) => continue,
                            };

                            match event.event_type.as_str() {
                                "content_block_start" => {
                                    let idx =
                                        data.get("index").and_then(|i| i.as_u64()).unwrap_or(0)
                                            as u32;
                                    let block = data
                                        .get("content_block")
                                        .unwrap_or(&serde_json::Value::Null);
                                    let btype = block
                                        .get("type")
                                        .and_then(|t| t.as_str())
                                        .unwrap_or("text")
                                        .to_string();

                                    match btype.as_str() {
                                        "tool_use" => {
                                            let id = block
                                                .get("id")
                                                .and_then(|i| i.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let name = block
                                                .get("name")
                                                .and_then(|n| n.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let openai_idx = next_tool_index;
                                            tool_index_map.insert(idx, openai_idx);
                                            next_tool_index += 1;

                                            let chunk = ChatStreamChunk {
                                                id: response_id.clone(),
                                                object: "chat.completion.chunk".to_string(),
                                                created,
                                                model: model.clone(),
                                                choices: vec![StreamChoice {
                                                    index: 0,
                                                    delta: StreamDelta {
                                                        role: None,
                                                        content: None,
                                                        tool_calls: Some(vec![ToolCallDelta {
                                                            index: openai_idx,
                                                            id: Some(id),
                                                            call_type: Some("function".to_string()),
                                                            function: Some(FunctionCallDelta {
                                                                name: Some(name),
                                                                arguments: Some(String::new()),
                                                            }),
                                                        }]),
                                                        reasoning_content: None,
                                                    },
                                                    finish_reason: None,
                                                }],
                                                usage: None,
                                                raw_data: None,
                                            };
                                            if tx.send(Ok(Some(chunk))).await.is_err() {
                                                return;
                                            }
                                        }
                                        "thinking" => {
                                            // Emit reasoning_content delta for thinking blocks.
                                            // No initial content — thinking deltas come via content_block_delta.
                                        }
                                        _ => {
                                            // Text blocks: nothing to emit on start.
                                        }
                                    }
                                }
                                "content_block_delta" => {
                                    let idx =
                                        data.get("index").and_then(|i| i.as_u64()).unwrap_or(0)
                                            as u32;
                                    let delta =
                                        data.get("delta").unwrap_or(&serde_json::Value::Null);
                                    let delta_type =
                                        delta.get("type").and_then(|t| t.as_str()).unwrap_or("");

                                    match delta_type {
                                        "text_delta" => {
                                            let text = delta
                                                .get("text")
                                                .and_then(|t| t.as_str())
                                                .unwrap_or("");
                                            if !text.is_empty() {
                                                let chunk = ChatStreamChunk {
                                                    id: response_id.clone(),
                                                    object: "chat.completion.chunk".to_string(),
                                                    created,
                                                    model: model.clone(),
                                                    choices: vec![StreamChoice {
                                                        index: 0,
                                                        delta: StreamDelta {
                                                            role: None,
                                                            content: Some(text.to_string()),
                                                            tool_calls: None,
                                                            reasoning_content: None,
                                                        },
                                                        finish_reason: None,
                                                    }],
                                                    usage: None,
                                                    raw_data: None,
                                                };
                                                if tx.send(Ok(Some(chunk))).await.is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        "input_json_delta" => {
                                            // Tool argument fragment.
                                            let partial = delta
                                                .get("partial_json")
                                                .and_then(|p| p.as_str())
                                                .unwrap_or("");
                                            let openai_idx =
                                                tool_index_map.get(&idx).copied().unwrap_or(idx);
                                            let chunk = ChatStreamChunk {
                                                id: response_id.clone(),
                                                object: "chat.completion.chunk".to_string(),
                                                created,
                                                model: model.clone(),
                                                choices: vec![StreamChoice {
                                                    index: 0,
                                                    delta: StreamDelta {
                                                        role: None,
                                                        content: None,
                                                        tool_calls: Some(vec![ToolCallDelta {
                                                            index: openai_idx,
                                                            id: None,
                                                            call_type: None,
                                                            function: Some(FunctionCallDelta {
                                                                name: None,
                                                                arguments: Some(
                                                                    partial.to_string(),
                                                                ),
                                                            }),
                                                        }]),
                                                        reasoning_content: None,
                                                    },
                                                    finish_reason: None,
                                                }],
                                                usage: None,
                                                raw_data: None,
                                            };
                                            if tx.send(Ok(Some(chunk))).await.is_err() {
                                                return;
                                            }
                                        }
                                        "thinking_delta" => {
                                            // Extended thinking content.
                                            let thinking = delta
                                                .get("thinking")
                                                .and_then(|t| t.as_str())
                                                .unwrap_or("");
                                            if !thinking.is_empty() {
                                                let chunk = ChatStreamChunk {
                                                    id: response_id.clone(),
                                                    object: "chat.completion.chunk".to_string(),
                                                    created,
                                                    model: model.clone(),
                                                    choices: vec![StreamChoice {
                                                        index: 0,
                                                        delta: StreamDelta {
                                                            role: None,
                                                            content: None,
                                                            tool_calls: None,
                                                            reasoning_content: Some(
                                                                thinking.to_string(),
                                                            ),
                                                        },
                                                        finish_reason: None,
                                                    }],
                                                    usage: None,
                                                    raw_data: None,
                                                };
                                                if tx.send(Ok(Some(chunk))).await.is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                "message_delta" => {
                                    // Final event: stop_reason + usage.
                                    let stop_reason = data
                                        .get("delta")
                                        .and_then(|d| d.get("stop_reason"))
                                        .and_then(|s| s.as_str());
                                    let finish_reason = stop_reason.map(|r| match r {
                                        "tool_use" => "tool_calls".to_string(),
                                        "end_turn" | "stop" => "stop".to_string(),
                                        "max_tokens" => "length".to_string(),
                                        other => other.to_string(),
                                    });

                                    let usage_data = data.get("usage");
                                    let output_tokens = usage_data
                                        .and_then(|u| u.get("output_tokens"))
                                        .and_then(|t| t.as_u64())
                                        .unwrap_or(0)
                                        as i32;
                                    // Anthropic message_delta usage is cumulative
                                    // and (newer API versions) re-reports the
                                    // prompt-cache split — carry it for the
                                    // trace channel's gen_ai.usage.cache_*.
                                    let as_i32 = |key: &str| {
                                        usage_data
                                            .and_then(|u| u.get(key))
                                            .and_then(|t| t.as_u64())
                                            .map(|t| t.min(i32::MAX as u64) as i32)
                                    };
                                    let cache_read = as_i32("cache_read_input_tokens");
                                    let cache_creation = as_i32("cache_creation_input_tokens");

                                    let chunk = ChatStreamChunk {
                                        id: response_id.clone(),
                                        object: "chat.completion.chunk".to_string(),
                                        created,
                                        model: model.clone(),
                                        choices: vec![StreamChoice {
                                            index: 0,
                                            delta: StreamDelta {
                                                role: None,
                                                content: None,
                                                tool_calls: None,
                                                reasoning_content: None,
                                            },
                                            finish_reason,
                                        }],
                                        usage: Some(StreamUsage {
                                            prompt_tokens: None,
                                            completion_tokens: Some(output_tokens),
                                            total_tokens: None,
                                            prompt_tokens_details: None,
                                            cache_read_input_tokens: cache_read,
                                            cache_creation_input_tokens: cache_creation,
                                            ..Default::default()
                                        }),
                                        raw_data: None,
                                    };
                                    if tx.send(Ok(Some(chunk))).await.is_err() {
                                        return;
                                    }
                                }
                                "message_start" => {
                                    // Extract input_tokens from message_start event.
                                    let usage = data.get("message").and_then(|m| m.get("usage"));
                                    let as_i32 = |key: &str| {
                                        usage
                                            .and_then(|u| u.get(key))
                                            .and_then(|t| t.as_u64())
                                            .map(|t| t.min(i32::MAX as u64) as i32)
                                    };
                                    let input_tokens = as_i32("input_tokens");
                                    // Prompt-cache split is only reported here
                                    // (older API versions) — carried on the
                                    // internal-only StreamUsage slots for the
                                    // trace channel's gen_ai.usage.cache_*.
                                    let cache_read = as_i32("cache_read_input_tokens");
                                    let cache_creation = as_i32("cache_creation_input_tokens");
                                    // Anthropic's `input_tokens` counts only the
                                    // uncached prefix; OpenAI's `prompt_tokens`
                                    // is the full input. Fold them together here
                                    // exactly like the non-streaming
                                    // `convert_anthropic_response`, otherwise the
                                    // streamed usage under-reports by orders of
                                    // magnitude and the discount path finds no
                                    // cached_tokens.
                                    let prompt_tokens = input_tokens.map(|it| {
                                        it.saturating_add(cache_read.unwrap_or(0))
                                            .saturating_add(cache_creation.unwrap_or(0))
                                    });

                                    // Emit a role chunk so OpenAI clients see `role: "assistant"`
                                    // in the first SSE chunk (matching litellm behavior).
                                    let role_chunk = ChatStreamChunk {
                                        id: response_id.clone(),
                                        object: "chat.completion.chunk".to_string(),
                                        created,
                                        model: model.clone(),
                                        choices: vec![StreamChoice {
                                            index: 0,
                                            delta: StreamDelta {
                                                role: Some(MessageRole::Assistant),
                                                content: None,
                                                tool_calls: None,
                                                reasoning_content: None,
                                            },
                                            finish_reason: None,
                                        }],
                                        usage: prompt_tokens.map(|it| StreamUsage {
                                            prompt_tokens: Some(it),
                                            completion_tokens: Some(0),
                                            prompt_tokens_details: cache_read.map(|cached| {
                                                PromptTokensDetails {
                                                    cached_tokens: Some(cached.max(0) as u32),
                                                }
                                            }),
                                            cache_read_input_tokens: cache_read,
                                            cache_creation_input_tokens: cache_creation,
                                            ..Default::default()
                                        }),
                                        raw_data: None,
                                    };
                                    if tx.send(Ok(Some(role_chunk))).await.is_err() {
                                        return;
                                    }
                                }
                                "message_stop" => {
                                    let _ = tx.send(Ok(None)).await;
                                    return;
                                }
                                "content_block_stop" | "ping" => {
                                    // No action needed.
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Anthropic stream read error: {}", e);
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
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            }
        });

        Ok(Box::pin(stream))
    }

    fn name(&self) -> &str {
        "anthropic"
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

    fn custom_headers(&self) -> &[(String, String)] {
        &self.custom_headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Build a minimal OpenAI-format request carrying gateway-internal headers.
    /// Anthropic provider's `chat`/`chat_stream` start from this format and
    /// internally convert to Anthropic Messages API via `to_anthropic_request`.
    fn request_with_gateway_headers(headers: &[(&str, &str)]) -> ChatCompletionRequest {
        let mut gateway_headers = HashMap::new();
        for (k, v) in headers {
            gateway_headers.insert(k.to_string(), v.to_string());
        }
        ChatCompletionRequest {
            model: "claude-test".to_string(),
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

    fn fake_anthropic_response() -> serde_json::Value {
        serde_json::json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "hi"}],
            "model": "claude-test",
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 5, "output_tokens": 1}
        })
    }

    fn provider_for(uri: String, api_key: Option<String>) -> AnthropicProvider {
        AnthropicProvider::new(
            Client::new(),
            api_key,
            Some(uri),
            "claude-test",
            None,
            false,
        )
    }

    /// Regression: before this fix, Anthropic provider's `chat` did NOT
    /// read `req.gateway_headers` — the whitelist pass would land in the
    /// `HashMap` but never reach the upstream reqwest request. This test
    /// pins the fix: an `X-Gateway-Priority` entry must arrive at upstream.
    #[tokio::test]
    async fn chat_injects_gateway_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .and(header("x-gateway-priority", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_anthropic_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_gateway_headers(&[("x-gateway-priority", "100")]);
        assert!(provider.chat(&req).await.is_ok());
    }

    #[tokio::test]
    async fn chat_stream_injects_gateway_header() {
        let sse_body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_test\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .and(header("x-gateway-priority", "100"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse_body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_gateway_headers(&[("x-gateway-priority", "100")]);
        let stream = provider.chat_stream(&req).await.expect("stream must start");
        // Drain the stream so the mock sees a complete request lifecycle.
        use futures::StreamExt;
        tokio::pin!(stream);
        while stream.next().await.is_some() {}
    }

    /// When `gateway_headers` is empty, no extra headers should be sent
    /// (auth + anthropic-version + content-type + anthropic-beta only).
    #[tokio::test]
    async fn chat_without_gateway_headers_sends_no_priority_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake_anthropic_response()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_gateway_headers(&[]);
        assert!(provider.chat(&req).await.is_ok());

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            !requests[0].headers.contains_key("x-gateway-priority"),
            "no x-gateway-priority header should be sent when gateway_headers is empty"
        );
    }

    /// Regression: the SSE spec allows `event:foo` / `data:foo` without a
    /// space after the colon. The parser used to require the spaced form and
    /// silently dropped every frame from such upstreams.
    #[tokio::test]
    async fn chat_stream_event_and_data_prefix_without_space_parses() {
        let sse_body = concat!(
            "event:message_start\ndata:{\"type\":\"message_start\",\"message\":{\"id\":\"msg_test\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
            "event:content_block_delta\ndata:{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event:message_delta\ndata:{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "event:message_stop\ndata:{\"type\":\"message_stop\"}\n\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse_body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_gateway_headers(&[]);
        let stream = provider.chat_stream(&req).await.expect("stream must start");
        use futures::StreamExt;
        tokio::pin!(stream);
        let mut saw_content = false;
        while let Some(item) = stream.next().await {
            if let Ok(chunk) = item {
                if chunk
                    .choices
                    .iter()
                    .any(|c| c.delta.content.as_deref() == Some("hi"))
                {
                    saw_content = true;
                }
            }
        }
        assert!(
            saw_content,
            "no-space event:/data: frames must not be dropped"
        );
    }

    /// Regression: the SSE spec allows CRLF framing, but the splitter only
    /// understood "\n\n" — a CRLF-framed upstream would hang the whole
    /// stream silently.
    #[tokio::test]
    async fn chat_stream_crlf_framing_parses() {
        let sse_body = concat!(
            "event: content_block_delta\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\r\n\r\n",
            "event: message_stop\r\n",
            "data: {\"type\":\"message_stop\"}\r\n\r\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(sse_body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_for(server.uri(), None);
        let req = request_with_gateway_headers(&[]);
        let stream = provider.chat_stream(&req).await.expect("stream must start");
        use futures::StreamExt;
        tokio::pin!(stream);
        let mut saw_content = false;
        while let Some(item) = stream.next().await {
            if let Ok(chunk) = item {
                if chunk
                    .choices
                    .iter()
                    .any(|c| c.delta.content.as_deref() == Some("hi"))
                {
                    saw_content = true;
                }
            }
        }
        assert!(saw_content, "CRLF-framed frames must not hang the stream");
    }

    /// Anthropic reports `input_tokens` as the uncached prefix only; cache
    /// reads and cache writes live in separate fields. `prompt_tokens` must
    /// fold all three back together (OpenAI semantics), otherwise billing sees
    /// only the uncached slice and the discount path finds no cached_tokens.
    #[test]
    fn cache_tokens_are_folded_into_prompt_tokens() {
        let provider = provider_for("http://localhost".to_string(), Some("k".to_string()));
        let mut resp = fake_anthropic_response();
        resp["usage"] = serde_json::json!({
            "input_tokens": 12,
            "output_tokens": 5,
            "cache_read_input_tokens": 50000,
            "cache_creation_input_tokens": 3000
        });

        let out = provider.convert_anthropic_response(resp, "claude-test");
        let usage = out.usage.expect("usage must be present");

        assert_eq!(
            usage.prompt_tokens, 53012,
            "prompt_tokens must include cache_read + cache_creation"
        );
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 53017);
        assert_eq!(usage.cache_read_input_tokens, Some(50000));
        assert_eq!(usage.cache_creation_input_tokens, Some(3000));
        assert_eq!(
            usage
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens),
            Some(50000),
            "cached_tokens must carry the cache-read count for the discount path"
        );
    }

    /// Without any cache fields the mapping must stay identical to before.
    #[test]
    fn usage_without_cache_fields_is_unchanged() {
        let provider = provider_for("http://localhost".to_string(), Some("k".to_string()));
        let out = provider.convert_anthropic_response(fake_anthropic_response(), "claude-test");
        let usage = out.usage.expect("usage must be present");

        assert_eq!(usage.prompt_tokens, 5);
        assert_eq!(usage.completion_tokens, 1);
        assert_eq!(usage.total_tokens, 6);
        assert!(usage.prompt_tokens_details.is_none());
    }
}
