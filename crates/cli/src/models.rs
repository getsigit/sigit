//! Model picker types and item construction, shared across platforms.
//! The unix-only TUI in `chat.rs` pulls from here.

use crate::on_device;
use crate::setup::DiscoveredModel;

pub(crate) use crate::setup::ModelCacheHealth;

// ── Types ─────────────────────────────────────────────────────────────────────

/// A selectable model: an on-device GGUF model, or the placeholder that stands
/// for a cloud tier or endpoint (no files).
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "on-device"), allow(dead_code))]
pub(crate) struct ModelConfig {
    /// HuggingFace repository ID, or `sigit-cloud:<tier>`.
    pub(crate) model_id: String,
    /// GGUF filenames within the repository.
    pub(crate) files: Vec<String>,
    /// Tokenizer repository, where the GGUF's own cannot be used.
    pub(crate) tok_model_id: Option<String>,
    pub(crate) display_name: String,
    /// e.g. `"~941 MB (GGUF Q4_K_M)"`.
    pub(crate) approx_memory: String,
    /// Jinja chat template that overrides the embedded one.
    pub(crate) chat_template: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ModelSource {
    Onde,
    HuggingFace,
    /// not downloaded yet — selecting it triggers a download into the app-group cache.
    Available,
    Fallback,
    /// a siGit Code Cloud tier (runs over the network, not on-device).
    Cloud,
}

/// The broad nature of where inference runs. The picker groups by this and the
/// `local_inference` setting decides which group is the active (highlighted) one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InferenceKind {
    Local,
    Cloud,
}

impl ModelSource {
    /// On-device sources are `Local`; the cloud tiers are `Cloud`.
    pub(crate) fn kind(self) -> InferenceKind {
        match self {
            ModelSource::Cloud => InferenceKind::Cloud,
            _ => InferenceKind::Local,
        }
    }
}

/// The active inference mode, from the persisted `local_inference` setting.
pub(crate) fn active_inference_kind() -> InferenceKind {
    if crate::settings::local_inference_enabled() {
        InferenceKind::Local
    } else {
        InferenceKind::Cloud
    }
}

#[derive(Clone)]
pub(crate) struct ModelPickerItem {
    pub(crate) display_name: String,
    pub(crate) description: String,
    pub(crate) tool_calling: bool,
    pub(crate) max_tokens: u64,
    pub(crate) context_window_tokens: u64,
    pub(crate) config: ModelConfig,
    pub(crate) source_label: String,

    pub(crate) source: ModelSource,
    pub(crate) cache_health: ModelCacheHealth,
    /// `Some(tier)` for a siGit Code Cloud entry; `None` for an on-device model.
    pub(crate) cloud_tier: Option<String>,
}

// ── Model ID → GgufModelConfig mapping ────────────────────────────────────────

fn is_tool_calling(model_id: &str) -> bool {
    matches!(
        model_id,
        "bartowski/Qwen_Qwen3-4B-GGUF"
            | "bartowski/Qwen_Qwen3-8B-GGUF"
            | "bartowski/Qwen_Qwen3-14B-GGUF"
            | "bartowski/Qwen_Qwen3-1.7B-GGUF"
            | "bartowski/Qwen2.5-Coder-7B-Instruct-GGUF"
    )
}

/// tool-calling models get more tokens because `<think>` blocks eat into the budget.
fn max_tokens_for(model_id: &str) -> u64 {
    if is_tool_calling(model_id) { 4096 } else { 512 }
}

/// Usable context window shown in editor model pickers.
///
/// This is intentionally separate from `max_tokens`, which is the generation
/// cap. Qwen GGUFs are used at their default 32K window; Qwen2.5 can be stretched
/// further with YaRN in some deployments, but siGit Code does not configure that
/// here.
fn context_window_tokens_for(model_id: &str) -> u64 {
    if model_id == "TheBloke/deepseek-coder-6.7B-instruct-GGUF" {
        16_000
    } else {
        32_768
    }
}

/// Context window advertised for siGit Code Cloud tiers.
///
/// Deliberately a value of its own rather than the compaction budget: the
/// budget is when siGit Code summarizes history, not how much the model can
/// hold.
/// Deriving the label from it made a user-facing number move whenever that
/// tuning constant changed, and understated the window by an order of
/// magnitude.
pub(crate) const CLOUD_CONTEXT_WINDOW_TOKENS: u64 = 200_000;

/// Render a context window as a short badge, e.g. `24K ctx`.
///
/// Shared by the TUI `/models` picker and the ACP session-config labels so a
/// model reads the same in both editors.
pub(crate) fn format_context_window(tokens: u64) -> String {
    format!("{} ctx", format_context_window_short(tokens))
}

/// The same magnitude without the `ctx` suffix, for places that supply their
/// own wording (e.g. "200K context").
pub(crate) fn format_context_window_short(tokens: u64) -> String {
    if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

// ── Builder ───────────────────────────────────────────────────────────────────

/// collect every model the picker should show: local cache, remote available, fallback.
/// sorted by source (Onde > HF > Available > Fallback), then alphabetically.
pub(crate) fn build_model_picker_items() -> Vec<ModelPickerItem> {
    let mut items = Vec::new();

    // ── 1. Locally discovered models ─────────────────────────────────────
    for discovered in crate::setup::discover_local_models() {
        if let Some(item) = discovered_model_to_picker_item(discovered) {
            items.push(item);
        }
    }

    // ── 2. Supported models not yet downloaded ───────────────────────────
    for model_id in on_device::supported_model_ids() {
        let already_present = items.iter().any(|item| item.config.model_id == model_id);
        if already_present {
            continue;
        }

        let config = match on_device::model_config(model_id) {
            Some(config) => config,
            None => continue,
        };

        let tool_calling = is_tool_calling(model_id);
        let max_tokens = max_tokens_for(model_id);
        let context_window_tokens = context_window_tokens_for(model_id);

        items.push(ModelPickerItem {
            display_name: config.display_name.clone(),
            description: config.approx_memory.clone(),
            tool_calling,
            max_tokens,
            context_window_tokens,
            config,
            source_label: "Onde".to_string(),

            source: ModelSource::Available,
            cache_health: ModelCacheHealth::NotDownloaded,
            cloud_tier: None,
        });
    }

    // ── 3. Fallback (on-device default when nothing else is present) ─────
    if items.is_empty() && on_device::AVAILABLE {
        let config = on_device::platform_default_model_config();
        let tool_calling = is_tool_calling(&config.model_id);
        let max_tokens = max_tokens_for(&config.model_id);
        let context_window_tokens = context_window_tokens_for(&config.model_id);

        items.push(ModelPickerItem {
            display_name: config.display_name.clone(),
            description: config.approx_memory.clone(),
            tool_calling,
            max_tokens,
            context_window_tokens,
            config,
            source_label: "Platform default".to_string(),

            source: ModelSource::Fallback,
            cache_health: ModelCacheHealth::Complete,
            cloud_tier: None,
        });
    }

    // ── 4. siGit Code Cloud tiers (always offered; sign-in gated at select) ─
    for tier in crate::provider::CLOUD_TIERS {
        let label = crate::provider::cloud_tier_label(tier);
        // Synthetic config: a `sigit-cloud:<tier>` id never collides with a real
        // HuggingFace id (no `/`), so on-device matching code stays inert.
        let config = ModelConfig {
            model_id: format!("sigit-cloud:{tier}"),
            files: Vec::new(),
            tok_model_id: None,
            display_name: label.clone(),
            approx_memory: "Cloud".to_string(),
            chat_template: None,
        };
        items.push(ModelPickerItem {
            display_name: label,
            description: "siGit Code Cloud".to_string(),
            tool_calling: true,
            max_tokens: 4096,
            context_window_tokens: CLOUD_CONTEXT_WINDOW_TOKENS,
            config,
            source_label: "siGit Code Cloud".to_string(),
            source: ModelSource::Cloud,
            cache_health: ModelCacheHealth::Complete,
            cloud_tier: Some((*tier).to_string()),
        });
    }

    // Group by inference nature, active mode first (so the highlighted group
    // leads the picker), then by source, then alphabetically.
    let active = active_inference_kind();
    let group_rank =
        |item: &ModelPickerItem| -> u8 { if item.source.kind() == active { 0 } else { 1 } };
    items.sort_by(|left, right| {
        group_rank(left)
            .cmp(&group_rank(right))
            .then_with(|| left.source.cmp(&right.source))
            .then_with(|| left.display_name.cmp(&right.display_name))
    });

    items
}

/// Picker items restricted to on-device models (no cloud tiers). Used by the
/// model-loading and ACP session-config paths, which only handle local GGUF
/// models. The cloud tiers are an interactive TUI-picker feature.
pub(crate) fn local_picker_items() -> Vec<ModelPickerItem> {
    build_model_picker_items()
        .into_iter()
        .filter(|item| item.cloud_tier.is_none())
        .collect()
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn discovered_model_to_picker_item(model: DiscoveredModel) -> Option<ModelPickerItem> {
    let source_label = if model.from_app_group {
        "Onde".to_string()
    } else {
        "HuggingFace".to_string()
    };

    let config = on_device::model_config(&model.model_id)?;

    let tool_calling = is_tool_calling(&model.model_id);
    let max_tokens = max_tokens_for(&model.model_id);
    let context_window_tokens = context_window_tokens_for(&model.model_id);

    Some(ModelPickerItem {
        display_name: config.display_name.clone(),
        description: config.approx_memory.clone(),
        tool_calling,
        max_tokens,
        context_window_tokens,
        config,
        source_label,

        source: if model.from_app_group {
            ModelSource::Onde
        } else {
            ModelSource::HuggingFace
        },
        cache_health: model.cache_health,
        cloud_tier: None,
    })
}
