//! The real engine, on the `onde` crate. Built with the `on-device` feature.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use onde::inference::{
    ChatEngine, ChatMessage, ChatRole, GgufModelConfig, SamplingConfig, ToolDefinition,
};
use tokio::sync::Mutex;

use crate::backend::{
    BackendError, DEFAULT_CONTEXT_TOKEN_BUDGET, FinishReason, InferenceBackend, SUMMARIZE_PROMPT,
    SUMMARY_TRANSCRIPT_TOKEN_CAP, TRUNCATION_PLACEHOLDER, TokenChunk, TokenSink, ToolCall,
    ToolResult, ToolSpec, TurnResult, is_pinnable_user_content, message_text,
    truncate_transcript_middle,
};
use crate::models::ModelConfig;
use crate::on_device::{EngineInfo, EngineStatus};

// ── Engine ───────────────────────────────────────────────────────────────────

impl From<onde::inference::EngineStatus> for EngineStatus {
    fn from(status: onde::inference::EngineStatus) -> Self {
        use onde::inference::EngineStatus as Onde;
        match status {
            Onde::Unloaded => Self::Unloaded,
            Onde::Loading => Self::Loading,
            Onde::Ready => Self::Ready,
            Onde::Generating => Self::Generating,
            Onde::Error => Self::Error,
        }
    }
}

/// One message of the engine's conversation, carried across a model reload.
pub(crate) struct Turn(ChatMessage);

/// The model slot: at most one loaded model and its conversation.
pub(crate) struct OnDeviceEngine {
    chat: ChatEngine,
}

impl OnDeviceEngine {
    pub(crate) fn new() -> Self {
        Self {
            chat: ChatEngine::new(),
        }
    }

    /// Load `config`, downloading it first when it is not cached. Replaces
    /// the loaded model and resets the conversation.
    pub(crate) async fn load(
        &self,
        config: ModelConfig,
        system_prompt: String,
        max_tokens: u64,
    ) -> Result<(), String> {
        let sampling = SamplingConfig {
            max_tokens: Some(max_tokens),
            ..SamplingConfig::default()
        };
        self.chat
            .load_gguf_model(config.into(), Some(system_prompt), Some(sampling))
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn info(&self) -> EngineInfo {
        let info = self.chat.info().await;
        EngineInfo {
            status: info.status.into(),
            model_name: info.model_name,
            approx_memory: info.approx_memory,
            history_length: info.history_length,
        }
    }

    pub(crate) async fn status(&self) -> EngineStatus {
        self.chat.info().await.status.into()
    }

    /// The conversation without its system messages.
    pub(crate) async fn conversation(&self) -> Vec<Turn> {
        self.chat
            .history()
            .await
            .into_iter()
            .filter(|message| message.role != ChatRole::System)
            .map(Turn)
            .collect()
    }

    pub(crate) async fn push_turn(&self, turn: Turn) {
        self.chat.push_history(turn.0).await;
    }

    pub(crate) async fn push_system(&self, content: String) {
        self.chat.push_history(ChatMessage::system(content)).await;
    }

    /// Returns the number of messages removed.
    pub(crate) async fn clear_history(&self) -> usize {
        self.chat.clear_history().await
    }
}

// ── Model catalogue ──────────────────────────────────────────────────────────

impl From<GgufModelConfig> for ModelConfig {
    fn from(config: GgufModelConfig) -> Self {
        Self {
            model_id: config.model_id,
            files: config.files,
            tok_model_id: config.tok_model_id,
            display_name: config.display_name,
            approx_memory: config.approx_memory,
            chat_template: config.chat_template,
        }
    }
}

impl From<ModelConfig> for GgufModelConfig {
    fn from(config: ModelConfig) -> Self {
        Self {
            model_id: config.model_id,
            files: config.files,
            tok_model_id: config.tok_model_id,
            display_name: config.display_name,
            approx_memory: config.approx_memory,
            chat_template: config.chat_template,
        }
    }
}

/// map a HF model ID to its config, or `None` if we don't support it.
pub(crate) fn model_config(model_id: &str) -> Option<ModelConfig> {
    Some(match model_id {
        "bartowski/Qwen_Qwen3-4B-GGUF" => GgufModelConfig::qwen3_4b().into(),
        "bartowski/Qwen_Qwen3-8B-GGUF" => GgufModelConfig::qwen3_8b().into(),
        "bartowski/Qwen_Qwen3-14B-GGUF" => GgufModelConfig::qwen3_14b().into(),
        "bartowski/Qwen_Qwen3-1.7B-GGUF" => GgufModelConfig::qwen3_1_7b().into(),
        "bartowski/Qwen2.5-3B-Instruct-GGUF" => GgufModelConfig::qwen25_3b().into(),
        "bartowski/Qwen2.5-1.5B-Instruct-GGUF" => GgufModelConfig::qwen25_1_5b().into(),
        "bartowski/Qwen2.5-Coder-3B-Instruct-GGUF" => GgufModelConfig::qwen25_coder_3b().into(),
        "bartowski/Qwen2.5-Coder-1.5B-Instruct-GGUF" => GgufModelConfig::qwen25_coder_1_5b().into(),
        "bartowski/Qwen2.5-Coder-7B-Instruct-GGUF" => GgufModelConfig::qwen25_coder_7b().into(),
        "TheBloke/deepseek-coder-6.7B-instruct-GGUF" => {
            GgufModelConfig::deepseek_coder_6_7b().into()
        }
        _ => return None,
    })
}

/// The model used when the user has not picked one.
pub(crate) fn default_model_config() -> ModelConfig {
    GgufModelConfig::qwen25_3b().into()
}

/// The entry the picker falls back to when nothing else is listed.
pub(crate) fn platform_default_model_config() -> ModelConfig {
    GgufModelConfig::platform_default().into()
}

/// Every model the engine can download.
pub(crate) fn supported_model_ids() -> impl Iterator<Item = &'static str> {
    onde::inference::models::SUPPORTED_MODEL_INFO
        .iter()
        .map(|info| info.id)
}

/// Download size of `model_id` in bytes, or 0 when unknown.
pub(crate) fn expected_model_size(model_id: &str) -> u64 {
    onde::inference::models::SUPPORTED_MODEL_INFO
        .iter()
        .find(|info| info.id == model_id)
        .map(|info| info.expected_size_bytes)
        .unwrap_or(0)
}

/// Where `model_id` is, or will be, cached.
pub(crate) fn model_cache_path(model_id: &str) -> Option<PathBuf> {
    onde::hf_cache::model_cache_path(model_id)
}

// ── Local backend ────────────────────────────────────────────────────────────

/// On-device inference. A thin adapter over `onde::ChatEngine`.
pub struct LocalBackend {
    engine: Arc<OnDeviceEngine>,
    /// History restored before an on-device model is loaded. Onde ignores
    /// `push_history` while unloaded, so keep the snapshot here until the
    /// engine can accept it instead of silently dropping a loaded session.
    pending_history: Mutex<Option<Vec<serde_json::Value>>>,
}

impl LocalBackend {
    pub fn new(engine: Arc<OnDeviceEngine>) -> Self {
        Self {
            engine,
            pending_history: Mutex::new(None),
        }
    }

    async fn apply_pending_history(&self) -> Result<(), BackendError> {
        if self.pending_history.lock().await.is_none() {
            return Ok(());
        }
        let status = self.engine.status().await;
        if status != EngineStatus::Ready {
            return Err(format!(
                "on-device model is not ready to restore session history (status: {status})"
            ));
        }
        let Some(history) = self.pending_history.lock().await.take() else {
            return Ok(());
        };

        self.engine.chat.clear_history().await;
        for entry in history {
            let role = entry["role"].as_str().unwrap_or("");
            // The on-device engine keeps text only, so an image attached
            // while a cloud model was active stays behind here.
            let content = message_text(&entry);
            // Tool-call-only assistant entries and empty tool results carry no
            // text a plain chat history can replay; drop them.
            if content.is_empty() && role != "user" && role != "system" {
                continue;
            }
            let message = match role {
                "system" => ChatMessage::system(content),
                "user" => ChatMessage::user(content),
                "assistant" => ChatMessage::assistant(content),
                // Tool results flatten to plain text (MVP; acceptable loss).
                "tool" => ChatMessage::user(format!("[tool result]\n{content}")),
                _ => continue,
            };
            self.engine.chat.push_history(message).await;
        }
        Ok(())
    }
}

fn to_onde_tools(tools: &[ToolSpec]) -> Vec<ToolDefinition> {
    tools
        .iter()
        .map(|tool| ToolDefinition {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters_schema: tool.parameters_schema.clone(),
        })
        .collect()
}

#[async_trait]
impl InferenceBackend for LocalBackend {
    async fn send_message_with_tools(
        &self,
        text: &str,
        tools: &[ToolSpec],
        sink: Option<&TokenSink>,
    ) -> Result<TurnResult, BackendError> {
        self.apply_pending_history().await?;
        // onde's tool-aware path is non-streaming: it has to buffer the whole
        // reply to detect tool calls. We can only stream when no tools are on
        // offer (a plain answer), which is exactly the tools-disabled case.
        if let Some(sink) = sink
            && tools.is_empty()
        {
            let rx = self
                .engine
                .chat
                .stream_message(text)
                .await
                .map_err(reply_error)?;
            return drain_onde_stream(rx, sink).await;
        }

        let onde_tools = to_onde_tools(tools);
        let result = self
            .engine
            .chat
            .send_message_with_tools(text, &onde_tools)
            .await
            .map_err(reply_error)?;
        Ok(onde_result_to_turn(result))
    }

    async fn send_tool_results(
        &self,
        results: Vec<ToolResult>,
        tools: &[ToolSpec],
        allow_tool_calls: bool,
        sink: Option<&TokenSink>,
    ) -> Result<TurnResult, BackendError> {
        self.apply_pending_history().await?;
        let onde_results: Vec<onde::inference::ToolResult> = results
            .into_iter()
            .map(|result| onde::inference::ToolResult {
                tool_call_id: result.tool_call_id,
                content: result.content,
            })
            .collect();

        // A forced-text round is the only round onde can stream, since no
        // further tool calls are parsed.
        if let Some(sink) = sink
            && !allow_tool_calls
        {
            let rx = self
                .engine
                .chat
                .stream_tool_results(onde_results, None)
                .await
                .map_err(reply_error)?;
            return drain_onde_stream(rx, sink).await;
        }

        let onde_tools = allow_tool_calls.then(|| to_onde_tools(tools));
        let result = self
            .engine
            .chat
            .send_tool_results(onde_results, onde_tools.as_deref())
            .await
            .map_err(reply_error)?;
        Ok(onde_result_to_turn(result))
    }

    async fn record_cancelled_tool_results(&self, _results: Vec<ToolResult>) {
        // onde's public API cannot append tool-result history entries without
        // running another inference round, so the dangling tool call stays in
        // its history. The chat template replays it as-is, which local models
        // tolerate — worst case the model re-issues the call next turn.
    }

    fn is_remote(&self) -> bool {
        false
    }

    async fn history_snapshot(&self) -> Vec<serde_json::Value> {
        if let Some(history) = self.pending_history.lock().await.as_ref() {
            return history.clone();
        }
        // onde's `history()` already flattens tool entries: assistant tool
        // calls become plain assistant text and tool results are omitted, so
        // the snapshot is lossy for tool-heavy turns (acceptable in this MVP).
        self.engine
            .chat
            .history()
            .await
            .iter()
            .map(|message| {
                serde_json::json!({
                    "role": message.role.to_string(),
                    "content": message.content,
                })
            })
            .collect()
    }

    async fn restore_history(&self, history: Vec<serde_json::Value>) {
        *self.pending_history.lock().await = Some(history);
        if self.engine.status().await == EngineStatus::Ready {
            // Ready was just observed, so failure here can only mean a status
            // transition; keep the pending copy for the next inference call.
            let _ = self.apply_pending_history().await;
        }
    }

    async fn compact_history(&self, keep_last: usize) -> Result<(), BackendError> {
        self.apply_pending_history().await?;
        let snapshot = self.engine.chat.history().await;

        // Leading system messages carry session context; keep them all.
        let system: Vec<ChatMessage> = snapshot
            .iter()
            .take_while(|message| message.role == ChatRole::System)
            .cloned()
            .collect();
        let mut non_system: Vec<ChatMessage> = snapshot
            .into_iter()
            .filter(|message| message.role != ChatRole::System)
            .collect();

        // One plain (tool-free) inference round produces the summary. Note the
        // cap only bounds this request's own payload: the engine still replays
        // its full (over-budget) history underneath it, so an already
        // over-budget local session usually fails here and lands in the
        // fallback below — the cap is about not making the doomed round worse.
        let transcript = truncate_transcript_middle(
            &chat_messages_transcript(&non_system),
            SUMMARY_TRANSCRIPT_TOKEN_CAP,
        );

        // Keep the opening request verbatim; the tail is taken from what is
        // left so the pin is neither duplicated nor counted against `keep_last`.
        let pin = take_pinned_first_chat_message(&mut non_system);
        let tail_start = non_system.len().saturating_sub(keep_last);
        let tail: Vec<ChatMessage> = non_system[tail_start..].to_vec();

        let result = self
            .engine
            .chat
            .send_message(format!("{transcript}\n\n{SUMMARIZE_PROMPT}"))
            .await
            .map_err(reply_error);

        let rebuild: Vec<ChatMessage> = match result {
            Ok(result) => {
                // Local models may reason in <think> blocks; keep only the visible part.
                let (_think, summary) = crate::chat::strip_think_blocks(&result.text);
                let summary_message =
                    ChatMessage::user(format!("[Conversation summary]\n{summary}"));
                let mut rebuilt = system.clone();
                rebuilt.extend(pin.clone());
                rebuilt.push(summary_message.clone());
                rebuilt.extend(tail.clone());

                // Drop the pin if it pushes the rebuild over budget, as the
                // fallback does; otherwise re-pinning it loops compaction every
                // round. `truncate_chat_messages_to_budget` uses the same
                // chars-vs-(budget * 4) convention.
                let budget_chars = DEFAULT_CONTEXT_TOKEN_BUDGET * 4;
                let rebuilt_chars: usize = rebuilt.iter().map(|m| m.content.len()).sum();
                if pin.is_some() && rebuilt_chars > budget_chars {
                    let mut without_pin = system;
                    without_pin.push(summary_message);
                    without_pin.extend(tail);
                    without_pin
                } else {
                    rebuilt
                }
            }
            Err(error) => {
                log::warn!(
                    "local summarization round failed ({error}); falling back to plain truncation"
                );
                // Same deterministic shrink as the remote path, on the plain
                // chat shapes the engine holds (its history has no tool-call
                // structure, so there are no orphaned tool results to guard).
                match truncate_chat_messages_keeping_pin(system, pin, tail) {
                    Some(rebuilt) => rebuilt,
                    // The system messages alone overflow the window: unrecoverable.
                    None => return Err(error),
                }
            }
        };

        self.engine.chat.clear_history().await;
        for message in rebuild {
            self.engine.chat.push_history(message).await;
        }
        Ok(())
    }
}

/// The local counterpart of `take_pinned_first_message`.
fn take_pinned_first_chat_message(non_system: &mut Vec<ChatMessage>) -> Option<ChatMessage> {
    let first = non_system.first()?;
    (first.role == ChatRole::User && is_pinnable_user_content(&first.content))
        .then(|| non_system.remove(0))
}

/// The local counterpart of `truncate_history_keeping_pin`.
fn truncate_chat_messages_keeping_pin(
    system: Vec<ChatMessage>,
    pin: Option<ChatMessage>,
    tail: Vec<ChatMessage>,
) -> Option<Vec<ChatMessage>> {
    if let Some(pin) = pin {
        let mut prefix = system.clone();
        prefix.push(pin);
        if let Some(rebuilt) = truncate_chat_messages_to_budget(prefix, tail.clone()) {
            return Some(rebuilt);
        }
    }
    truncate_chat_messages_to_budget(system, tail)
}

/// The local counterpart of `truncate_history_to_budget`: system messages, the
/// truncation placeholder, and the newest of `tail` that fit the budget.
///
/// The tail may drain to empty. A newest message that overflows the window on
/// its own (a giant tool result, the very thing that triggers compaction) is
/// dropped rather than failing the session, so `None` only means the system
/// messages alone don't fit.
fn truncate_chat_messages_to_budget(
    system: Vec<ChatMessage>,
    mut tail: Vec<ChatMessage>,
) -> Option<Vec<ChatMessage>> {
    let budget = DEFAULT_CONTEXT_TOKEN_BUDGET * 4; // estimate_tokens is chars / 4.
    let fixed_chars: usize = system
        .iter()
        .map(|message| message.content.len())
        .sum::<usize>()
        + TRUNCATION_PLACEHOLDER.len();
    if fixed_chars > budget {
        return None;
    }

    let mut tail_chars: usize = tail.iter().map(|message| message.content.len()).sum();
    let mut drop = 0;
    while fixed_chars + tail_chars > budget {
        tail_chars -= tail[drop].content.len();
        drop += 1;
    }
    tail.drain(..drop);

    let mut rebuilt = system;
    rebuilt.push(ChatMessage::user(TRUNCATION_PLACEHOLDER.to_string()));
    rebuilt.extend(tail);
    Some(rebuilt)
}

/// Flatten `onde` chat messages into the transcript shape summarization
/// expects (the local engine's history has no tool-call structure, so this is
/// a plain role/content rendering).
fn chat_messages_transcript(history: &[ChatMessage]) -> String {
    history
        .iter()
        .filter(|message| message.role != ChatRole::System && !message.content.trim().is_empty())
        .map(|message| format!("{}: {}", message.role, message.content))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Turn a failed reply into the message the user sees.
///
/// The sampler's own wording for a model whose logits are not numbers names an
/// index and a probability, which gives the user nothing to act on (#5).
fn reply_error(error: impl std::fmt::Display) -> BackendError {
    let error = error.to_string();
    // Metal names the failed command buffer, which means little to the user.
    if error.contains("ErrorOutOfMemory") {
        log::error!("on-device model ran out of GPU memory: {error}");
        return "The GPU ran out of memory, so there is no reply. Start a new thread or \
                pick a smaller model with /models."
            .to_string();
    }
    // The CPU sampler and the Metal top-k path each word it their own way.
    let invalid_logits =
        error.contains("NaN/Inf logits") || error.contains("top-k softmax normalizer");
    if !invalid_logits {
        return error;
    }
    log::error!("on-device model produced invalid output: {error}");
    "The on-device model produced invalid output, so there is no reply. This can \
     happen when the GPU runs out of memory. Pick a smaller model with /models."
        .to_string()
}

/// Drain an onde streaming receiver, forwarding each token to `sink` and
/// assembling the full text. onde reports stream failures as a final chunk whose
/// `finish_reason` is `"error: …"`; surface those as a backend error.
async fn drain_onde_stream(
    mut rx: tokio::sync::mpsc::Receiver<onde::inference::StreamChunk>,
    sink: &TokenSink,
) -> Result<TurnResult, BackendError> {
    let mut text = String::new();
    let mut finish = FinishReason::default();
    while let Some(chunk) = rx.recv().await {
        if !chunk.delta.is_empty() {
            text.push_str(&chunk.delta);
            // The receiver is the UI; if it's gone the turn is being cancelled,
            // so stop assembling rather than spinning the model to completion.
            // onde reports reasoning as inline `<think>` tags in `delta`, so it
            // is visible content that a downstream consumer splits out.
            if sink.send(TokenChunk::Visible(chunk.delta)).is_err() {
                break;
            }
        }
        if chunk.done {
            if let Some(reason) = chunk.finish_reason.as_deref()
                && let Some(message) = reason.strip_prefix("error: ")
            {
                return Err(reply_error(message));
            }
            finish = FinishReason::from_wire(chunk.finish_reason.as_deref());
            break;
        }
    }
    Ok(TurnResult {
        text,
        tool_calls: Vec::new(),
        finish,
        context_tokens: None,
    })
}

/// Convert an `onde` tool-aware result into the neutral [`TurnResult`].
fn onde_result_to_turn(result: onde::inference::ToolAwareResult) -> TurnResult {
    TurnResult {
        finish: FinishReason::from_wire(Some(&result.finish_reason)),
        context_tokens: None,
        text: result.text,
        tool_calls: result
            .tool_calls
            .into_iter()
            .map(|call| ToolCall {
                id: call.id,
                name: call.function_name,
                arguments: call.arguments,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::PINNED_MESSAGE_TOKEN_CAP;

    #[tokio::test]
    async fn local_restore_replaces_engine_history_and_system_context() {
        let engine = Arc::new(OnDeviceEngine::new());
        let backend = LocalBackend::new(Arc::clone(&engine));
        backend
            .restore_history(vec![
                serde_json::json!({ "role": "system", "content": "thread A context" }),
                serde_json::json!({ "role": "user", "content": "thread A question" }),
            ])
            .await;

        backend
            .restore_history(vec![
                serde_json::json!({ "role": "system", "content": "thread B context" }),
                serde_json::json!({ "role": "user", "content": "thread B question" }),
            ])
            .await;

        let restored = backend.history_snapshot().await;
        assert_eq!(restored.len(), 2, "{restored:#?}");
        assert_eq!(restored[0]["content"], "thread B context");
        assert_eq!(restored[1]["content"], "thread B question");
        assert!(
            restored.iter().all(|message| !message["content"]
                .as_str()
                .unwrap_or_default()
                .contains("thread A")),
            "restore_history must replace, not append to, the local engine: {restored:#?}"
        );

        let error = backend
            .send_message_with_tools("must not run", &[], None)
            .await
            .unwrap_err();
        assert!(error.contains("not ready"), "{error}");
        assert_eq!(backend.history_snapshot().await, restored);
    }

    #[test]
    fn reply_error_replaces_the_sampler_message_for_invalid_logits() {
        let message = reply_error(
            "inference error: Invalid sampling probability at index 0: NaN. \
             The model likely produced NaN/Inf logits.",
        );
        assert!(message.contains("/models"), "{message}");
        assert!(!message.contains("probability"), "{message}");
    }

    #[test]
    fn reply_error_replaces_the_metal_sampler_message() {
        let message = reply_error("inference error: invalid Metal top-k softmax normalizer");
        assert!(message.contains("/models"), "{message}");
        assert!(!message.contains("softmax"), "{message}");
    }

    #[test]
    fn reply_error_replaces_the_metal_out_of_memory_message() {
        let message = reply_error(
            "inference error: Metal error Command buffer had following error: \
             Insufficient Memory (00000008:kIOGPUCommandBufferCallbackErrorOutOfMemory)",
        );
        assert!(message.contains("GPU ran out of memory"), "{message}");
        assert!(!message.contains("kIOGPU"), "{message}");
    }

    #[test]
    fn reply_error_keeps_every_other_message() {
        assert_eq!(reply_error("no model loaded"), "no model loaded");
    }

    #[test]
    fn local_pin_helpers_follow_the_same_rules() {
        let mut messages = vec![ChatMessage::user("request"), ChatMessage::user("later")];
        let pin = take_pinned_first_chat_message(&mut messages);
        assert_eq!(pin.map(|m| m.content), Some("request".to_string()));
        assert_eq!(messages.len(), 1);

        let mut summary = vec![ChatMessage::user("[Conversation summary]\nold")];
        assert!(take_pinned_first_chat_message(&mut summary).is_none());
        assert_eq!(summary.len(), 1);

        let mut huge = vec![ChatMessage::user(
            "x".repeat(PINNED_MESSAGE_TOKEN_CAP * 4 + 400),
        )];
        assert!(take_pinned_first_chat_message(&mut huge).is_none());

        // The pin leads the rebuild; when it cannot fit beside the system
        // messages the rebuild drops it instead of failing.
        let rebuilt = truncate_chat_messages_keeping_pin(
            vec![ChatMessage::system("sys")],
            Some(ChatMessage::user("request")),
            vec![ChatMessage::user("newest")],
        )
        .unwrap();
        let texts: Vec<&str> = rebuilt.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(texts, ["sys", "request", TRUNCATION_PLACEHOLDER, "newest"]);

        let system_len = (DEFAULT_CONTEXT_TOKEN_BUDGET - 100) * 4;
        let rebuilt = truncate_chat_messages_keeping_pin(
            vec![ChatMessage::system("s".repeat(system_len))],
            Some(ChatMessage::user("p".repeat(1_000))),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(rebuilt.len(), 2, "pin dropped: {}", rebuilt.len());
        assert_eq!(rebuilt[1].content, TRUNCATION_PLACEHOLDER);
    }

    /// Review follow-up: the local fallback recovers from a newest message
    /// that overflows the window on its own, the same way the remote one does.
    #[test]
    fn local_truncation_fallback_drops_an_oversized_final_message() {
        let system = vec![ChatMessage::system("sys")];
        let tail = vec![
            ChatMessage::user("hi"),
            ChatMessage::user("y".repeat(DEFAULT_CONTEXT_TOKEN_BUDGET * 4 + 1000)),
        ];

        let rebuilt = truncate_chat_messages_to_budget(system, tail).unwrap();

        assert_eq!(rebuilt.len(), 2, "{rebuilt:?}");
        assert_eq!(rebuilt[0].content, "sys");
        assert_eq!(rebuilt[1].content, TRUNCATION_PLACEHOLDER);
    }

    #[test]
    fn local_truncation_fallback_keeps_the_newest_messages_that_fit() {
        let big = DEFAULT_CONTEXT_TOKEN_BUDGET * 4 / 2;
        let tail = vec![
            ChatMessage::user("a".repeat(big)),
            ChatMessage::user("b".repeat(big)),
            ChatMessage::user("newest"),
        ];

        let rebuilt = truncate_chat_messages_to_budget(Vec::new(), tail).unwrap();

        assert_eq!(rebuilt.len(), 3, "oldest dropped, rest kept");
        assert_eq!(rebuilt[0].content, TRUNCATION_PLACEHOLDER);
        assert!(rebuilt[1].content.starts_with('b'));
        assert_eq!(rebuilt[2].content, "newest");
    }

    #[test]
    fn local_truncation_fallback_reports_when_the_system_messages_overflow() {
        let system = vec![ChatMessage::system(
            "s".repeat(DEFAULT_CONTEXT_TOKEN_BUDGET * 4 + 1000),
        )];

        assert!(truncate_chat_messages_to_budget(system, Vec::new()).is_none());
    }
}
