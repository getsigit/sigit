//! Stand-in for a build without the `on-device` feature: nothing can be loaded,
//! and the backend only holds the conversation until a remote one takes over.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::backend::{BackendError, InferenceBackend, TokenSink, ToolResult, ToolSpec, TurnResult};
use crate::models::ModelConfig;
use crate::on_device::{EngineInfo, EngineStatus, NOT_BUILT};
use crate::provider;

pub(crate) struct Turn;

pub(crate) struct OnDeviceEngine;

impl OnDeviceEngine {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) async fn load(
        &self,
        _config: ModelConfig,
        _system_prompt: String,
        _max_tokens: u64,
    ) -> Result<(), String> {
        Err(NOT_BUILT.to_string())
    }

    pub(crate) async fn info(&self) -> EngineInfo {
        EngineInfo {
            status: EngineStatus::Unloaded,
            model_name: None,
            approx_memory: None,
            history_length: 0,
        }
    }

    pub(crate) async fn status(&self) -> EngineStatus {
        EngineStatus::Unloaded
    }

    pub(crate) async fn conversation(&self) -> Vec<Turn> {
        Vec::new()
    }

    pub(crate) async fn push_turn(&self, _turn: Turn) {}

    pub(crate) async fn push_system(&self, _content: String) {}

    pub(crate) async fn clear_history(&self) -> usize {
        0
    }
}

/// The backend a cloud-only build has while nobody is signed in.
pub(crate) struct LocalBackend {
    history: Mutex<Vec<serde_json::Value>>,
}

impl LocalBackend {
    pub(crate) fn new(_engine: Arc<OnDeviceEngine>) -> Self {
        Self {
            history: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl InferenceBackend for LocalBackend {
    async fn send_message_with_tools(
        &self,
        _text: &str,
        _tools: &[ToolSpec],
        _sink: Option<&TokenSink>,
    ) -> Result<TurnResult, BackendError> {
        Err(NOT_BUILT.to_string())
    }

    async fn send_tool_results(
        &self,
        _results: Vec<ToolResult>,
        _tools: &[ToolSpec],
        _allow_tool_calls: bool,
        _sink: Option<&TokenSink>,
    ) -> Result<TurnResult, BackendError> {
        Err(NOT_BUILT.to_string())
    }

    async fn record_cancelled_tool_results(&self, _results: Vec<ToolResult>) {}

    fn is_remote(&self) -> bool {
        false
    }

    async fn history_snapshot(&self) -> Vec<serde_json::Value> {
        self.history.lock().await.clone()
    }

    async fn restore_history(&self, history: Vec<serde_json::Value>) {
        *self.history.lock().await = history;
    }

    async fn compact_history(&self, _keep_last: usize) -> Result<(), BackendError> {
        Err(NOT_BUILT.to_string())
    }
}

pub(crate) fn model_config(_model_id: &str) -> Option<ModelConfig> {
    None
}

/// With nothing to run here, the default model is the default cloud tier.
pub(crate) fn default_model_config() -> ModelConfig {
    let tier = provider::DEFAULT_CLOUD_TIER;
    ModelConfig {
        model_id: format!("sigit-cloud:{tier}"),
        files: Vec::new(),
        tok_model_id: None,
        display_name: provider::cloud_tier_label(tier),
        approx_memory: "Cloud".to_string(),
        chat_template: None,
    }
}

pub(crate) fn platform_default_model_config() -> ModelConfig {
    default_model_config()
}

pub(crate) fn supported_model_ids() -> impl Iterator<Item = &'static str> {
    std::iter::empty()
}

pub(crate) fn expected_model_size(_model_id: &str) -> u64 {
    0
}

pub(crate) fn model_cache_path(_model_id: &str) -> Option<PathBuf> {
    None
}
