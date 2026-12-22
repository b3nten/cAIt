//! The `genai` adapter: the one file that knows what the provider library looks
//! like.
//!
//! Everything above this speaks the agent's own types. This module converts a
//! [`CompletionRequest`] into a `genai` chat request, and a `genai` stream back
//! into [`Delta`]s and a [`Message`]. When a provider does something this seam
//! does not model, the fix belongs here or in
//! [`CompletionRequest::extra`](crate::model::CompletionRequest::extra), never
//! in the types above.

use std::collections::HashSet;

use crate::{
    Delta, Image, Message, Part, Role, StopReason, ToolCall, ToolResult, ToolSpec, ToolStatus,
    Usage,
};
use ::genai::Client;
use ::genai::adapter::AdapterKind;
use ::genai::chat::ToolChoice as GenaiToolChoice;
use ::genai::chat::{
    ChatMessage, ChatOptions, ChatRequest, ChatRole, ChatStreamEvent, ContentPart, MessageContent,
    Tool, ToolName, ToolResponse,
};
use ::genai::resolver::{AuthData, Endpoint, ProviderConfig};
use async_trait::async_trait;
use base64::Engine;
use futures_util::StreamExt;

use super::{
    CompletionRequest, CompletionStream, Model, ModelError, ModelSpec, Reasoning, ResponseFormat,
    Result, Sampling, StreamItem, ToolChoice,
};

/// A provider: which wire format, where to reach it, and where the key lives.
///
/// The constructors cover the providers worth naming; `with_endpoint` and
/// `with_key` cover the rest, which is why this does not grow a variant per
/// vendor.
#[derive(Clone)]
pub struct Provider {
    adapter: AdapterKind,
    endpoint: Option<String>,
    key: Option<Key>,
    name: Option<String>,
    headers: Vec<(String, String)>,
    max_tokens: bool,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Provider")
            .field("adapter", &self.adapter)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
enum Key {
    FromEnv(String),
    Literal(String),
}

impl Provider {
    fn new(adapter: AdapterKind, key_env: &str) -> Self {
        Self {
            adapter,
            endpoint: None,
            key: Some(Key::FromEnv(key_env.to_string())),
            name: None,
            headers: Vec::new(),
            max_tokens: true,
        }
    }

    /// DeepSeek, keyed by `DEEPSEEK_API_KEY`.
    pub fn deepseek() -> Self {
        Self::new(AdapterKind::DeepSeek, "DEEPSEEK_API_KEY")
    }

    /// OpenAI, keyed by `OPENAI_API_KEY`.
    pub fn openai() -> Self {
        Self::new(AdapterKind::OpenAI, "OPENAI_API_KEY")
    }

    /// The Codex ChatGPT backend, reached with a subscription OAuth token.
    pub fn codex() -> Self {
        Self {
            adapter: AdapterKind::OpenAIResp,
            endpoint: Some("https://chatgpt.com/backend-api/codex/".into()),
            key: None,
            name: Some("codex".into()),
            headers: vec![("originator".into(), "cait".into())],
            max_tokens: false,
        }
    }

    /// OpenRouter, keyed by `OPENROUTER_API_KEY`.
    pub fn open_router() -> Self {
        Self::new(AdapterKind::OpenRouter, "OPENROUTER_API_KEY")
    }

    /// Anthropic, keyed by `ANTHROPIC_API_KEY`.
    pub fn anthropic() -> Self {
        Self::new(AdapterKind::Anthropic, "ANTHROPIC_API_KEY")
    }

    /// Any other provider by the name the library knows it by, keyed by
    /// `<NAME>_API_KEY`.
    pub fn named(adapter: &str) -> Option<Self> {
        let kind = AdapterKind::from_lower_str(adapter)?;
        let variable = format!("{}_API_KEY", kind.as_str().to_uppercase());
        Some(Self::new(kind, &variable))
    }

    /// Reach the provider somewhere other than its default address: a proxy, a
    /// gateway, a local server.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Use this key rather than reading one from the environment.
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(Key::Literal(key.into()));
        self
    }

    /// Read the key from this environment variable instead of the default one.
    pub fn with_key_from_env(mut self, variable: impl Into<String>) -> Self {
        self.key = Some(Key::FromEnv(variable.into()));
        self
    }

    /// Send an extra request header. Values are never shown in `Debug`.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// A model reached through `genai`.
pub struct GenaiModel {
    client: Client,
    model: String,
    spec: ModelSpec,
    headers: Vec<(String, String)>,
    max_tokens: bool,
}

impl GenaiModel {
    pub fn new(provider: Provider, model: impl Into<String>) -> Result<Self> {
        let model = model.into();
        let provider_name = provider
            .name
            .clone()
            .unwrap_or_else(|| provider.adapter.as_lower_str().to_string());
        let config = ProviderConfig {
            endpoint: provider.endpoint.map(Endpoint::from_owned),
            auth: provider.key.map(|key| match key {
                Key::FromEnv(variable) => AuthData::from_env(variable),
                Key::Literal(key) => AuthData::Key(key),
            }),
        };
        let client = Client::builder()
            .append_provider_config(provider.adapter, config)
            .with_adapter_kind(provider.adapter)
            .build()
            .map_err(|error| ModelError::provider(&provider_name, error.to_string()))?;
        Ok(Self {
            client,
            spec: ModelSpec::new(model.clone(), provider_name),
            model,
            headers: provider.headers,
            max_tokens: provider.max_tokens,
        })
    }

    /// The model name, as the provider knows it.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// How many tokens the model reads and writes together, when the caller
    /// knows. Nothing here guesses it: a budget built on an invented window is
    /// a budget that compacts at the wrong time.
    pub fn with_context_window(mut self, tokens: u32) -> Self {
        self.spec.context_window = Some(tokens);
        self
    }

    fn fail(&self, error: ::genai::Error) -> ModelError {
        ModelError::provider(&self.spec.provider, error.to_string())
    }

    fn chat_request(&self, request: &CompletionRequest) -> ChatRequest {
        let messages: Vec<ChatMessage> = request
            .messages
            .iter()
            .flat_map(|message| to_chat_messages(message))
            .collect();
        let mut chat = ChatRequest::new(messages);
        if let Some(system) = &request.system {
            chat = chat.with_system(system.clone());
        }
        if !request.tools.is_empty() {
            chat = chat.with_tools(request.tools.iter().map(to_tool));
        }
        chat
    }

    fn chat_options(&self, request: &CompletionRequest) -> ChatOptions {
        let sampling: &Sampling = &request.sampling;
        let mut options = ChatOptions {
            temperature: sampling.temperature,
            max_tokens: if self.max_tokens {
                sampling.max_tokens
            } else {
                None
            },
            top_p: sampling.top_p,
            stop_sequences: sampling.stop.clone(),
            ..ChatOptions::default()
        };
        options.tool_choice = request.tool_choice.as_ref().map(to_tool_choice);
        options.reasoning_effort = request.reasoning.map(to_reasoning_effort);
        options.response_format = request
            .response_format
            .as_ref()
            .and_then(to_response_format);
        // Everything the caller needs for the transcript is what the stream only
        // says at the end, so ask for it rather than rebuild it from deltas.
        options.capture_usage = Some(true);
        options.capture_content = Some(true);
        options.capture_reasoning_content = Some(true);
        options.capture_tool_calls = Some(true);
        if !self.headers.is_empty() {
            options.extra_headers = Some(self.headers.clone().into());
        }
        if !request.extra.is_empty() {
            let mut extra = request
                .extra
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<serde_json::Map<_, _>>();
            if !self.max_tokens {
                extra.remove("max_output_tokens");
            }
            options.extra_body = Some(serde_json::Value::Object(extra));
        }
        options
    }
}

#[async_trait]
impl Model for GenaiModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> Result<CompletionStream> {
        let chat = self.chat_request(request);
        let options = self.chat_options(request);
        let response = self
            .client
            .exec_chat_stream(&self.model, chat, Some(&options))
            .await
            .map_err(|error| self.fail(error))?;

        let provider = self.spec.provider.clone();
        let mut started: HashSet<String> = HashSet::new();
        let items = response.stream.filter_map(move |item| {
            let item: Result<Option<StreamItem>> = match item {
                Err(error) => Err(ModelError::provider(&provider, error.to_string())),
                Ok(event) => Ok(to_stream_item(event, &mut started)),
            };
            std::future::ready(item.transpose())
        });
        Ok(CompletionStream::new(items))
    }
}

fn to_stream_item(event: ChatStreamEvent, started: &mut HashSet<String>) -> Option<StreamItem> {
    match event {
        ChatStreamEvent::Chunk(chunk) => Some(StreamItem::Delta(Delta::Text {
            text: chunk.content,
        })),
        ChatStreamEvent::ReasoningChunk(chunk) => Some(StreamItem::Delta(Delta::Reasoning {
            text: chunk.content,
        })),
        ChatStreamEvent::ToolCallChunk(chunk) => {
            let call = chunk.tool_call;
            // A provider streams one call as a growing value: the first time a
            // call is seen its name is worth showing, afterwards its arguments
            // are, as they stand.
            if started.insert(call.call_id.clone()) {
                Some(StreamItem::Delta(Delta::ToolCallStarted {
                    id: call.call_id,
                    name: call.fn_name,
                }))
            } else {
                Some(StreamItem::Delta(Delta::ToolCallArguments {
                    id: call.call_id,
                    arguments: parse_arguments(call.fn_arguments),
                }))
            }
        }
        ChatStreamEvent::End(end) => {
            let mut message = Message::new(Role::Assistant, Vec::new());
            if let Some(content) = end.captured_content {
                message.parts = content
                    .into_parts()
                    .into_iter()
                    .filter_map(to_part)
                    .collect();
            }
            if let Some(reasoning) = end.captured_reasoning_content
                && message.reasoning().is_none()
            {
                message.parts.insert(0, Part::reasoning(reasoning));
            }
            message.stop = Some(end.captured_stop_reason.map_or_else(
                || {
                    if message.is_tool_use() {
                        StopReason::ToolUse
                    } else {
                        StopReason::EndTurn
                    }
                },
                to_stop,
            ));
            message.usage = end.captured_usage.map(to_usage);
            Some(StreamItem::End(message))
        }
        // A heartbeat is the transport saying nothing, not the model saying
        // nothing: it must not become a delta.
        _ => None,
    }
}

fn to_chat_message(message: &Message) -> ChatMessage {
    let parts: Vec<ContentPart> = message.parts.iter().filter_map(to_content_part).collect();
    ChatMessage::new(to_role(message.role), MessageContent::from_parts(parts))
}

/// A tool message with pixels becomes a tool message followed by a user
/// message: the provider library only accepts binary content on the user side,
/// and Anthropic wants every tool_result before the image that came with it.
fn part_image(part: &Part) -> Option<&Image> {
    match part {
        Part::Image(image) => Some(image),
        Part::ToolResult(result) => result.output.image.as_ref(),
        _ => None,
    }
}

fn to_chat_messages(message: &Message) -> Vec<ChatMessage> {
    if message.role != Role::Tool || !message.parts.iter().any(|part| part_image(part).is_some()) {
        return vec![to_chat_message(message)];
    }
    let mut tool_parts = Vec::new();
    let mut image_parts = Vec::new();
    for part in &message.parts {
        if let Some(image) = part_image(part) {
            image_parts.push(ContentPart::Binary(to_binary(image)));
            if matches!(part, Part::Image(_)) {
                continue;
            }
        }
        if let Some(part) = to_content_part(part) {
            tool_parts.push(part);
        }
    }
    let mut messages = Vec::new();
    if !tool_parts.is_empty() {
        messages.push(ChatMessage::new(
            ChatRole::Tool,
            MessageContent::from_parts(tool_parts),
        ));
    }
    if !image_parts.is_empty() {
        messages.push(ChatMessage::new(
            ChatRole::User,
            MessageContent::from_parts(image_parts),
        ));
    }
    messages
}

fn to_role(role: Role) -> ::genai::chat::ChatRole {
    match role {
        Role::System => ::genai::chat::ChatRole::System,
        Role::User => ::genai::chat::ChatRole::User,
        Role::Assistant => ::genai::chat::ChatRole::Assistant,
        Role::Tool => ::genai::chat::ChatRole::Tool,
    }
}

fn to_content_part(part: &Part) -> Option<ContentPart> {
    Some(match part {
        Part::Text { text } => ContentPart::from_text(text.clone()),
        Part::Reasoning { text } => ContentPart::ReasoningContent(text.clone()),
        Part::Image(image) => ContentPart::Binary(to_binary(image)),
        Part::Signature { data } => ContentPart::ThoughtSignature(data.clone()),
        Part::ToolCall(call) => ContentPart::ToolCall(::genai::chat::ToolCall {
            call_id: call.id.clone(),
            fn_name: call.name.clone(),
            fn_arguments: call.arguments.clone(),
            // A call's own signatures ride on the call as well as in the parts
            // before it; the provider library drops the duplicates.
            thought_signatures: call
                .echo
                .as_ref()
                .and_then(|echo| serde_json::from_value::<Vec<String>>(echo.clone()).ok()),
        }),
        Part::ToolResult(result) => ContentPart::ToolResponse(ToolResponse {
            call_id: result.id.clone(),
            fn_name: Some(result.tool.clone()),
            content: result.text().to_string(),
        }),
    })
}

fn to_binary(image: &Image) -> ::genai::chat::Binary {
    let encoded = base64::engine::general_purpose::STANDARD.encode(&image.data);
    ::genai::chat::Binary::from_base64(image.media_type.clone(), encoded, None)
}

fn to_part(part: ContentPart) -> Option<Part> {
    Some(match part {
        ContentPart::Text(text) => Part::text(text),
        ContentPart::ReasoningContent(text) => Part::reasoning(text),
        ContentPart::ToolCall(call) => Part::ToolCall(ToolCall {
            id: call.call_id,
            name: call.fn_name,
            arguments: parse_arguments(call.fn_arguments),
            echo: call
                .thought_signatures
                .map(|signatures| serde_json::json!(signatures)),
        }),
        ContentPart::ToolResponse(response) => Part::ToolResult(ToolResult {
            id: response.call_id,
            tool: response.fn_name.unwrap_or_default(),
            status: ToolStatus::Ok,
            output: crate::ToolOutput::text(response.content),
            failure: None,
        }),
        ContentPart::ThoughtSignature(data) => Part::signature(data),
        // A server-side tool this crate has no vocabulary for. Dropping it is
        // the only thing that can be done without inventing a type, and it is
        // why such a provider is not used for calls that make them.
        _ => return None,
    })
}

fn to_tool(spec: &ToolSpec) -> Tool {
    let mut tool = Tool::new(ToolName::Custom(spec.name.clone()));
    if !spec.description.is_empty() {
        tool = tool.with_description(spec.description.clone());
    }
    if spec.schema != serde_json::Value::Null {
        // Responses can otherwise normalize optional tool arguments into required ones.
        tool = tool.with_schema(spec.schema.clone()).with_strict(false);
    }
    tool
}

/// Every setting has a counterpart, including the two the levels do not cover:
/// asking for none at all, and asking for a number of tokens.
fn to_reasoning_effort(reasoning: Reasoning) -> ::genai::chat::ReasoningEffort {
    use ::genai::chat::ReasoningEffort;
    match reasoning {
        Reasoning::Off => ReasoningEffort::Zero,
        Reasoning::Low => ReasoningEffort::Low,
        Reasoning::Medium => ReasoningEffort::Medium,
        Reasoning::High => ReasoningEffort::High,
        Reasoning::Max => ReasoningEffort::Max,
        Reasoning::Budget(tokens) => ReasoningEffort::Budget(tokens),
    }
}

/// Prose is the provider's own default, so it is not requested: sending an
/// explicit "text" to a provider that never expected one is how a request gets
/// refused for saying what was already true.
fn to_response_format(format: &ResponseFormat) -> Option<::genai::chat::ChatResponseFormat> {
    use ::genai::chat::{ChatResponseFormat, JsonSpec};
    Some(match format {
        ResponseFormat::Text => return None,
        ResponseFormat::Json => ChatResponseFormat::JsonMode,
        ResponseFormat::Schema {
            name,
            description,
            schema,
        } => ChatResponseFormat::JsonSpec(JsonSpec {
            name: name.clone(),
            description: description.clone(),
            schema: schema.clone(),
        }),
    })
}

fn to_tool_choice(choice: &ToolChoice) -> GenaiToolChoice {
    match choice {
        ToolChoice::Auto => GenaiToolChoice::Auto,
        ToolChoice::None => GenaiToolChoice::None,
        ToolChoice::Required => GenaiToolChoice::Required,
        ToolChoice::Named(name) => GenaiToolChoice::tool(name.clone()),
    }
}

fn to_stop(stop: ::genai::chat::StopReason) -> StopReason {
    match stop {
        ::genai::chat::StopReason::Completed(_) => StopReason::EndTurn,
        ::genai::chat::StopReason::MaxTokens(_) => StopReason::MaxTokens,
        ::genai::chat::StopReason::ToolCall(_) => StopReason::ToolUse,
        ::genai::chat::StopReason::ContentFilter(_) => StopReason::ContentFilter,
        ::genai::chat::StopReason::StopSequence(_) => StopReason::StopSequence,
        ::genai::chat::StopReason::Other(raw) => StopReason::Other { raw },
    }
}

fn to_usage(usage: ::genai::chat::Usage) -> Usage {
    let cached = usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|details| details.cached_tokens);
    let reasoning = usage
        .completion_tokens_details
        .as_ref()
        .and_then(|details| details.reasoning_tokens);
    Usage {
        input_tokens: count(usage.prompt_tokens.unwrap_or_default()),
        output_tokens: count(usage.completion_tokens.unwrap_or_default()),
        cached_input_tokens: cached.map(count),
        reasoning_tokens: reasoning.map(count),
    }
}

fn count(tokens: i32) -> u32 {
    tokens.max(0) as u32
}

/// A provider may hand arguments as text, and text may be cut short. Keeping it
/// as it arrived is better than failing: the toolbox already understands both.
fn parse_arguments(arguments: serde_json::Value) -> serde_json::Value {
    match arguments {
        serde_json::Value::String(text) => {
            serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_conversion_preserves_optional_arguments() {
        let spec = ToolSpec {
            name: "edit".into(),
            description: String::new(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "start": {"type": "integer"}},
                "required": ["path"],
            }),
        };
        let tool = to_tool(&spec);
        assert_eq!(tool.strict, Some(false));
        assert_eq!(tool.schema, Some(spec.schema));
    }

    #[test]
    fn provider_debug_omits_keys_headers_and_custom_endpoints() {
        let provider = Provider::openai()
            .with_key("private-key")
            .with_endpoint("private-endpoint")
            .with_header("chatgpt-account-id", "private-account");
        assert!(!format!("{provider:?}").contains("private"));
    }

    #[test]
    fn codex_uses_the_responses_adapter_headers_and_no_max_tokens() {
        let model = GenaiModel::new(
            Provider::codex()
                .with_key("secret-key")
                .with_header("chatgpt-account-id", "acct-1"),
            "gpt-5-codex",
        )
        .unwrap();
        assert_eq!(model.spec().provider, "codex");
        let request = CompletionRequest::user("hello").with_sampling(Sampling {
            max_tokens: Some(64),
            ..Sampling::default()
        });
        let options = model.chat_options(&request);
        assert!(options.max_tokens.is_none());
        let headers = options.extra_headers.unwrap();
        let headers: std::collections::HashMap<_, _> = headers.into_iter().collect();
        assert_eq!(headers.get("originator").map(String::as_str), Some("cait"));
        assert_eq!(
            headers.get("chatgpt-account-id").map(String::as_str),
            Some("acct-1")
        );
    }

    #[tokio::test]
    async fn codex_sends_headers_and_responses_payload_to_the_backend() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                data.extend_from_slice(&chunk[..read]);
                if let Some(position) = data.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break position;
                }
            };
            let head = String::from_utf8_lossy(&data[..header_end]).to_string();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while data.len() < header_end + 4 + length {
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                data.extend_from_slice(&chunk[..read]);
            }
            let body = String::from_utf8_lossy(&data[header_end + 4..]).to_string();
            let events = [
                serde_json::json!({
                    "type": "response.created",
                    "response": {"id": "resp_1", "status": "in_progress"}
                }),
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "content_index": 0,
                    "delta": "hi",
                    "output_index": 0
                }),
                serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_1",
                        "status": "completed",
                        "model": "gpt-5-codex",
                        "output": [{
                            "type": "message",
                            "id": "msg_1",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "hi"}]
                        }],
                        "usage": {"input_tokens": 2, "output_tokens": 1}
                    }
                }),
            ];
            let mut stream = String::new();
            for event in events {
                stream.push_str("data: ");
                stream.push_str(&event.to_string());
                stream.push_str("\n\n");
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            (head, body)
        });

        let model = GenaiModel::new(
            Provider::codex()
                .with_endpoint(format!("http://{addr}/backend-api/codex/"))
                .with_key("secret-key")
                .with_header("chatgpt-account-id", "acct-1"),
            "gpt-5-codex",
        )
        .unwrap();
        let answer = model
            .complete(&CompletionRequest::user("hello"))
            .await
            .unwrap();
        assert_eq!(answer.text(), "hi");
        let (head, body) = server.await.unwrap();
        let lower = head.to_ascii_lowercase();
        assert!(head.starts_with("POST /backend-api/codex/responses HTTP/1.1"));
        assert!(lower.contains("authorization: bearer secret-key"));
        assert!(lower.contains("originator: cait"));
        assert!(lower.contains("chatgpt-account-id: acct-1"));
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["model"], "gpt-5-codex");
        assert_eq!(json["stream"], true);
        assert_eq!(json["store"], false);
        assert!(json.get("max_output_tokens").is_none());
        assert_eq!(json["input"][0]["content"], "hello");
    }

    #[test]
    fn a_message_becomes_the_shape_the_provider_library_wants() {
        let message = Message::answers(vec![ToolResult::ok(
            "c1",
            "read",
            crate::ToolOutput::text("ok"),
        )]);
        let chat = to_chat_message(&message);
        let parts = chat.content.parts();
        assert_eq!(parts.len(), 1);
        match &parts[0] {
            ContentPart::ToolResponse(response) => {
                assert_eq!(response.call_id, "c1");
                assert_eq!(response.content, "ok");
                assert_eq!(response.fn_name.as_deref(), Some("read"));
            }
            other => panic!("unexpected part {other:?}"),
        }
    }

    #[test]
    fn a_tool_image_follows_the_tool_result_as_user_content() {
        let mut output = crate::ToolOutput::text("[image: pic.png 1KB 4x2]");
        output.image = Some(Image {
            media_type: "image/png".into(),
            data: vec![0, 1, 254, 255],
        });
        let message = Message::answers(vec![ToolResult::ok("c1", "view_image", output)]);
        let chat = to_chat_messages(&message);
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[0].role, ChatRole::Tool);
        let tool_parts = chat[0].content.parts();
        assert_eq!(tool_parts.len(), 1);
        assert!(matches!(
            &tool_parts[0],
            ContentPart::ToolResponse(response) if response.call_id == "c1"
        ));
        assert_eq!(chat[1].role, ChatRole::User);
        let image_parts = chat[1].content.parts();
        assert_eq!(image_parts.len(), 1);
        let ContentPart::Binary(binary) = &image_parts[0] else {
            panic!("expected image content, got {:?}", image_parts[0]);
        };
        assert_eq!(binary.content_type, "image/png");
        assert!(matches!(
            &binary.source,
            ::genai::chat::BinarySource::Base64(data) if &**data == "AAH+/w=="
        ));
    }

    #[test]
    fn every_reasoning_setting_reaches_the_provider_library() {
        use ::genai::chat::ReasoningEffort;
        // `ReasoningEffort` does not compare, so match on the variant.
        assert!(matches!(
            to_reasoning_effort(Reasoning::Off),
            ReasoningEffort::Zero
        ));
        assert!(matches!(
            to_reasoning_effort(Reasoning::Low),
            ReasoningEffort::Low
        ));
        assert!(matches!(
            to_reasoning_effort(Reasoning::Medium),
            ReasoningEffort::Medium
        ));
        assert!(matches!(
            to_reasoning_effort(Reasoning::High),
            ReasoningEffort::High
        ));
        assert!(matches!(
            to_reasoning_effort(Reasoning::Max),
            ReasoningEffort::Max
        ));
        assert!(matches!(
            to_reasoning_effort(Reasoning::Budget(4096)),
            ReasoningEffort::Budget(4096)
        ));
    }

    #[test]
    fn prose_asks_for_nothing_and_a_schema_asks_for_what_it_says() {
        assert!(to_response_format(&ResponseFormat::Text).is_none());
        assert!(matches!(
            to_response_format(&ResponseFormat::Json),
            Some(::genai::chat::ChatResponseFormat::JsonMode)
        ));
        let schema = ResponseFormat::schema("answer", serde_json::json!({"type": "object"}))
            .described("the answer");
        match to_response_format(&schema) {
            Some(::genai::chat::ChatResponseFormat::JsonSpec(spec)) => {
                assert_eq!(spec.name, "answer");
                assert_eq!(spec.description.as_deref(), Some("the answer"));
                assert_eq!(spec.schema, serde_json::json!({"type": "object"}));
            }
            other => panic!("unexpected format {other:?}"),
        }
    }

    #[test]
    fn a_thought_signature_survives_a_round_trip_in_place() {
        let arrived = vec![
            ContentPart::ReasoningContent("thinking".to_string()),
            ContentPart::ThoughtSignature("c2lnbmF0dXJl".to_string()),
            ContentPart::ToolCall(::genai::chat::ToolCall {
                call_id: "c1".to_string(),
                fn_name: "read".to_string(),
                fn_arguments: serde_json::json!({"path": "a.txt"}),
                thought_signatures: Some(vec!["c2lnbmF0dXJl".to_string()]),
            }),
        ];
        let parts: Vec<Part> = arrived.into_iter().filter_map(to_part).collect();
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert_eq!(
            parts[1],
            Part::Signature {
                data: "c2lnbmF0dXJl".to_string()
            }
        );

        // Going back, the signature is where it was, and the call still carries
        // its own copy so that a provider reading either finds it.
        let back: Vec<ContentPart> = parts.iter().filter_map(to_content_part).collect();
        assert_eq!(back.len(), 3);
        assert!(matches!(&back[1], ContentPart::ThoughtSignature(data) if data == "c2lnbmF0dXJl"));
        match &back[2] {
            ContentPart::ToolCall(call) => {
                assert_eq!(
                    call.thought_signatures.as_deref(),
                    Some(["c2lnbmF0dXJl".to_string()].as_slice())
                );
            }
            other => panic!("unexpected part {other:?}"),
        }
    }

    #[test]
    fn arguments_that_arrive_as_text_are_read_when_they_can_be() {
        assert_eq!(
            parse_arguments(serde_json::json!("{\"path\":\"a.txt\"}")),
            serde_json::json!({"path": "a.txt"})
        );
        // A call cut off mid-object stays as it came, for the toolbox to report.
        assert_eq!(
            parse_arguments(serde_json::json!("{\"path\":")),
            serde_json::json!("{\"path\":")
        );
    }

    #[test]
    fn a_provider_that_reports_nothing_still_names_its_end() {
        let end = ::genai::chat::StreamEnd {
            captured_content: Some(MessageContent::from_text("done")),
            ..Default::default()
        };
        let item = to_stream_item(ChatStreamEvent::End(end), &mut HashSet::new());
        match item {
            Some(StreamItem::End(message)) => {
                assert_eq!(message.text(), "done");
                assert_eq!(message.stop, Some(StopReason::EndTurn));
            }
            other => panic!("unexpected item {other:?}"),
        }
    }

    #[test]
    fn calls_are_announced_once_and_then_grow() {
        let mut started = HashSet::new();
        let chunk = |arguments: &str| {
            ChatStreamEvent::ToolCallChunk(::genai::chat::ToolChunk {
                tool_call: ::genai::chat::ToolCall {
                    call_id: "c1".to_string(),
                    fn_name: "read".to_string(),
                    fn_arguments: serde_json::json!(arguments),
                    thought_signatures: None,
                },
            })
        };
        match to_stream_item(chunk(""), &mut started) {
            Some(StreamItem::Delta(Delta::ToolCallStarted { id, name })) => {
                assert_eq!((id.as_str(), name.as_str()), ("c1", "read"));
            }
            other => panic!("unexpected first item {other:?}"),
        }
        match to_stream_item(chunk("{\"path\":\"a.txt\"}"), &mut started) {
            Some(StreamItem::Delta(Delta::ToolCallArguments { id, arguments })) => {
                assert_eq!(id, "c1");
                assert_eq!(arguments, serde_json::json!({"path": "a.txt"}));
            }
            other => panic!("unexpected second item {other:?}"),
        }
    }
}
