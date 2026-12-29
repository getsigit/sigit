//! siGit Code — local coding agent on Onde Inference.
//!
//! In TTY mode, all output (log crate, tracing, stray printlns) redirects to
//! `$TMPDIR/sigit.log`. Ratatui holds a separate fd to the real terminal so
//! the TUI stays clean.
//!
//! Two modes:
//! - ACP over stdio (editor integration, e.g. Zed)
//! - interactive terminal (direct TTY)
//!
//! Interactive mode is Unix-only — it needs fd redirection to keep logs out
//! of the TUI. Windows only gets ACP mode for now.
//!
//! On macOS the HF cache lives in the App Group container shared with the
//! siGit desktop app. See [`setup`].
//!
//! # Zed setup
//!
//! Add to `~/.config/zed/settings.json`:
//! ```json
//! {
//!   "agent_servers": {
//!     "siGit Code": {
//!       "type": "custom",
//!       "command": "/absolute/path/to/target/release/sigit"
//!     }
//!   }
//! }
//! ```

mod account;
mod backend;
mod chat;
mod client_fs;
mod client_terminal;
mod commands;
mod frontmatter;
mod harness_markup;
mod headless;
mod hooks;
mod inline_tool_calls;
mod instructions;
mod mcp;
mod models;
mod on_device;
mod permissions;
#[cfg(unix)]
mod program_status;
mod provider;
mod repetition;
mod session_store;
mod settings;
mod setup;
mod skills;
#[cfg(unix)]
mod splash;
#[cfg(unix)]
mod startup;
mod subagents;
mod tools;
mod workspace;

// Sign-in and the stored session live in `sigit-agent`, where an embedding host reaches them
// too; the rest of this crate keeps its `crate::` paths.
pub(crate) use sigit_agent::{browser_auth, credentials};

/// Serializes tests that mutate process-global state: env vars
/// (`SIGIT_CONFIG_DIR` etc.) and the current directory. `cargo test` runs
/// tests in parallel within a binary, so without this the credentials and
/// settings round-trip tests clobber each other's env, and the discovery
/// tests (skills/commands/subagents) yank the cwd out from under each other.
#[cfg(test)]
pub(crate) static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use std::io::IsTerminal;
#[cfg(unix)]
use std::io::{BufWriter, Write};
use std::sync::Arc;

// `ProtocolVersion` is a version-agnostic type at the schema root; the rest of the
// schema types moved under `schema::v1` in agent-client-protocol 1.0.
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    AgentAuthCapabilities, AgentCapabilities, AudioContent, AuthMethod, AuthMethodAgent,
    AuthenticateRequest, AuthenticateResponse, AvailableCommand, AvailableCommandInput,
    AvailableCommandsUpdate, CancelNotification, CloseSessionRequest, CloseSessionResponse,
    CompleteElicitationNotification, ConfigOptionUpdate, ContentBlock, ContentChunk,
    CreateElicitationRequest, CreateTerminalRequest, CurrentModeUpdate, DeleteSessionRequest,
    DeleteSessionResponse, Diff, ElicitationAction, ElicitationRequestScope, ElicitationUrlMode,
    EmbeddedResourceResource, ErrorCode, ForkSessionRequest, ForkSessionResponse, ImageContent,
    Implementation, InitializeRequest, InitializeResponse, KillTerminalRequest,
    ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse,
    LogoutCapabilities, LogoutRequest, LogoutResponse, McpCapabilities, McpServer, MessageId, Meta,
    NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind, Plan, PlanEntry,
    PlanEntryPriority, PlanEntryStatus, PromptCapabilities, PromptRequest, PromptResponse,
    ReadTextFileRequest, ReleaseTerminalRequest, RequestId, RequestPermissionOutcome,
    RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse,
    SessionAdditionalDirectoriesCapabilities, SessionCapabilities, SessionCloseCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectGroup,
    SessionConfigSelectOption, SessionConfigValueId, SessionDeleteCapabilities,
    SessionForkCapabilities, SessionId, SessionInfo, SessionInfoUpdate, SessionListCapabilities,
    SessionMode, SessionModeState, SessionNotification, SessionResumeCapabilities, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, StopReason, Terminal, TerminalOutputRequest, ToolCall, ToolCallContent,
    ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    UnstructuredCommandInput, UsageUpdate, WaitForTerminalExitRequest, WriteTextFileRequest,
};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectionTo, Responder};

use sigit_agent::prompt::{CO_AUTHOR_TRAILER_PLACEHOLDER, SYSTEM_PROMPT};

use crate::backend::{
    AudioInput, ImageInput, InferenceBackend, OpenAiBackend, TokenChunk,
    ToolResult as BackendToolResult, ToolSpec, TurnResult,
};
use crate::models::ModelConfig;
use crate::on_device::{EngineStatus, LocalBackend, OnDeviceEngine};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing_subscriber::{EnvFilter, fmt as tracing_fmt};

#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd};

/// shorter prompt for models without tool calling (e.g. DeepSeek Coder v1).
/// the full [`SYSTEM_PROMPT`] wastes context and confuses them.
const SIMPLE_SYSTEM_PROMPT: &str = "\
Your name is siGit Code — a coding assistant. \
You are helpful, concise, and write clean, idiomatic code. \
Answer any question the user asks — programming, general knowledge, or casual chat. \
When debugging, address the root cause, not the symptom. \
Be direct and brief.";

pub(crate) fn system_prompt_for_model(tool_calling: bool) -> String {
    if tool_calling {
        SYSTEM_PROMPT.replace(
            CO_AUTHOR_TRAILER_PLACEHOLDER,
            &tools::commit_co_author_trailer(),
        )
    } else {
        SIMPLE_SYSTEM_PROMPT.to_string()
    }
}

/// cap tool-call loops so a confused model can't spin forever; auto-compaction
/// (see [`backend::DEFAULT_CONTEXT_TOKEN_BUDGET`]) keeps long runs inside the
/// context window, so the cap can afford to be generous
const MAX_TOOL_ROUNDS: usize = 24;

/// The ACP stop reason for a turn that ran to its end (cancellation returns
/// earlier). The round cap comes first: once it is hit the last round is a
/// forced text reply, and whatever that round reports, the cap is why the
/// turn stopped where it did.
fn stop_reason_for(round_cap_reached: bool, finish: backend::FinishReason) -> StopReason {
    if round_cap_reached {
        return StopReason::MaxTurnRequests;
    }
    match finish {
        backend::FinishReason::Complete => StopReason::EndTurn,
        backend::FinishReason::Length => StopReason::MaxTokens,
        backend::FinishReason::ContentFilter => StopReason::Refusal,
        // Cut by the agent, not the token limit; no ACP reason fits better.
        backend::FinishReason::Repetition => StopReason::EndTurn,
    }
}

/// What the user sees when a turn stops at the tool-round cap. Always sent,
/// whatever the last round said: with no tools on offer that round tends to be
/// the model announcing its next step ("Now commit:"), which reads as a stall
/// when nothing follows it (issue #120).
fn round_cap_stop_message(max_tool_rounds: usize) -> String {
    format!(
        "I stopped here because this turn used all {max_tool_rounds} of its tool rounds, \
         so the task may not be finished. Reply \"continue\" to pick it back up."
    )
}

/// Appended to the last tool result of the round that reaches the cap. Without
/// it the model has no way to know the tools are gone, so it spends its final
/// reply saying what it is about to do instead of where things stand.
fn round_cap_note(max_tool_rounds: usize) -> String {
    format!(
        "\n\n[siGit Code] That was tool round {max_tool_rounds} of {max_tool_rounds} for \
         this turn, so no more tools can run until the user replies. Do not announce a next \
         action. Say briefly what is done and what is left."
    )
}

/// The headless counterpart of [`round_cap_note`]. Nobody replies to a headless
/// run, so it says what the final message is for instead of promising a
/// follow-up, and it names commits because that is all the run leaves behind.
fn headless_round_cap_note(max_tool_rounds: usize) -> String {
    format!(
        "\n\n[siGit Code] That was tool round {max_tool_rounds} of {max_tool_rounds} for \
         this run, so no more tools can run. Do not announce a next action. Say what is \
         done, what is committed, and what is left."
    )
}

/// What the user sees when a turn that ran tools ends with no closing text.
fn silent_stop_message(repeated_tool: Option<&str>, rounds: usize) -> String {
    match repeated_tool {
        Some(tool) => format!(
            "I stopped because I kept making the same `{tool}` call without getting \
             anywhere, and I had nothing to add without it. Reply \"continue\" to pick \
             it back up, or tell me what to try instead."
        ),
        None => format!(
            "I stopped after {rounds} tool round(s) without writing a final answer. \
             Reply \"continue\" to pick it back up, or tell me what to try instead."
        ),
    }
}

/// Separator between two stretches of assistant prose that a tool round split
/// apart. ACP clients concatenate consecutive agent-message chunks into a
/// single block, so a plain newline (or nothing at all) leaves the rounds
/// reading as one run-on paragraph.
const PARAGRAPH_BREAK: &str = "\n\n";

/// The assistant reply being streamed over the course of one prompt, tracked
/// across every tool round so `<think>` stripping stays correct and no text is
/// sent twice.
#[derive(Default)]
struct StreamedReply {
    /// Raw text as it arrives, reasoning tags included: think-block stripping
    /// needs the whole string, since a tag can span chunk boundaries.
    assembled: String,
    /// The visible text already on the wire.
    sent: String,
    /// The inline-`<think>` reasoning text already on the wire.
    sent_think: String,
    /// Whether any chunk has been sent, i.e. the client already has a reply.
    streamed_any: bool,
    /// Whether the next visible text should open a new paragraph.
    paragraph_pending: bool,
    /// The ACP `messageId` of the model message being streamed. Each
    /// inference round is its own message in history, so a tool round
    /// interrupting the prose starts a new one.
    message_id: Option<MessageId>,
}

/// What a streamed fragment newly revealed once `<think>` blocks were split:
/// visible reply text and/or inline reasoning text, either of which may be
/// absent for a given chunk.
#[derive(Default)]
struct RevealedText {
    visible: Option<String>,
    reasoning: Option<String>,
}

impl StreamedReply {
    /// Record that a tool round has interrupted the prose, so the next chunk
    /// starts a paragraph. A round that opened with tool calls and no text has
    /// no sentence to break away from, hence the `streamed_any` guard.
    fn interrupt(&mut self) {
        self.paragraph_pending = self.streamed_any;
        self.message_id = None;
    }

    /// The id every chunk of the current model message carries, its reply
    /// text and its reasoning alike.
    fn message_id(&mut self) -> MessageId {
        self.message_id.get_or_insert_with(new_message_id).clone()
    }

    /// Fold one streamed fragment into the reply and return the text it newly
    /// reveals: visible reply text (sent as an agent message) and/or inline
    /// `<think>` reasoning (sent as an agent thought). Either may be absent when
    /// the fragment reveals nothing of that kind.
    fn push(&mut self, piece: &str) -> RevealedText {
        if self.paragraph_pending {
            // A tool round interrupted the prose. Clients concatenate
            // consecutive agent-message chunks into one block, so the new round
            // has to open a paragraph or it runs onto the end of the previous
            // sentence ("…parsed with unwrap_or_else.Let me broaden the
            // search:"). Whatever whitespace the model puts at the seam gives
            // way to the break.
            let piece = piece.trim_start();
            if piece.is_empty() {
                return RevealedText::default();
            }
            self.assembled.push_str(PARAGRAPH_BREAK);
            self.assembled.push_str(piece);
            self.paragraph_pending = false;
        } else {
            self.assembled.push_str(piece);
        }

        let (think, visible) = chat::strip_think_blocks(&self.assembled);
        let mut revealed = RevealedText::default();

        match visible.strip_prefix(self.sent.as_str()) {
            Some(extra) if !extra.is_empty() => {
                revealed.visible = Some(extra.to_string());
                self.sent = visible;
                self.streamed_any = true;
            }
            // No new visible text, or the visible prefix changed retroactively
            // (rare, e.g. a late-closing think tag): just resync without
            // resending what's already on the wire.
            _ => {
                self.sent = visible;
            }
        }

        match think.strip_prefix(self.sent_think.as_str()) {
            Some(extra) if !extra.is_empty() => {
                revealed.reasoning = Some(extra.to_string());
                self.sent_think = think;
            }
            // No new reasoning, or it changed retroactively: resync quietly.
            _ => {
                self.sent_think = think;
            }
        }

        revealed
    }
}

/// A fresh ACP `messageId`. Ids are opaque and only have to be unique within
/// a session, so a random one serves both live chunks and replayed ones.
fn new_message_id() -> MessageId {
    MessageId::new(format!("msg_{}", uuid::Uuid::new_v4().simple()))
}

#[derive(Default)]
struct PromptCancellation {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl PromptCancellation {
    /// Resolves once the turn has been cancelled. `notify_one` leaves a permit
    /// behind when nobody is waiting, so a signal sent just before this is
    /// polled is not lost.
    async fn cancelled(&self) {
        while !self.cancelled.load(Ordering::Acquire) {
            self.notify.notified().await;
        }
    }
}

/// Removes a turn's cancellation from the agent's registry when the turn ends,
/// whichever way it returns.
struct PromptRegistration<'a> {
    agent: &'a SiGitAgent,
    session_id: SessionId,
    cancellation: Arc<PromptCancellation>,
}

impl Drop for PromptRegistration<'_> {
    fn drop(&mut self) {
        self.agent
            .finish_prompt(&self.session_id, &self.cancellation);
    }
}

enum DrainTurnError {
    Backend(backend::BackendError),
    Cancelled,
}

/// Outcome of asking the client for permission to run one tool call.
enum PermissionVerdict {
    /// Run the tool.
    Approved,
    /// Skip the tool; the string becomes its tool result so the model adapts.
    Denied(String),
    /// The client cancelled the turn while the request was pending; stop the
    /// whole prompt with `StopReason::Cancelled` instead of burning rounds.
    TurnCancelled,
}

/// Display kind for the permission dialog, so editors can show a fitting icon.
fn tool_kind_for(tool_name: &str) -> ToolKind {
    match tool_name {
        "edit_file" | "multi_edit" | "create_file" | "create_directory" | "remember" => {
            ToolKind::Edit
        }
        "delete_file" => ToolKind::Delete,
        "run_command" | "kill_command" | "monitor_command" => ToolKind::Execute,
        "read_file" | "list_directory" | "command_output" => ToolKind::Read,
        "search_files" | "glob" | "web_search" => ToolKind::Search,
        "read_website" => ToolKind::Fetch,
        "write_todos" => ToolKind::Think,
        _ => ToolKind::Other,
    }
}

/// The longest run of consecutive backticks in `text`, so a fence built around
/// it can't be broken out of by output that itself contains ```` ``` ````.
fn longest_backtick_run(text: &str) -> usize {
    let mut max = 0;
    let mut current = 0;
    for c in text.chars() {
        if c == '`' {
            current += 1;
            max = max.max(current);
        } else {
            current = 0;
        }
    }
    max
}

/// Fences `text` as a Markdown code block, sizing the fence from the longest
/// backtick run already in `text` so it can't break out of the block.
fn fenced_code_block(language: &str, text: &str) -> String {
    let fence = "`".repeat((longest_backtick_run(text) + 1).max(3));
    let language = if language
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '+'))
    {
        language
    } else {
        ""
    };
    format!("{fence}{language}\n{text}\n{fence}")
}

/// Displays tool arguments as JSON when they parse as JSON, otherwise as an
/// unlabelled code block so malformed arguments do not get misleading syntax
/// highlighting.
fn tool_arguments_content(arguments_json: &str) -> ToolCallContent {
    let language = if serde_json::from_str::<serde_json::Value>(arguments_json).is_ok() {
        "json"
    } else {
        ""
    };
    fenced_code_block(language, &chat::pretty_tool_arguments(arguments_json)).into()
}

/// A skill description cut to one line of about 100 characters, so a client's
/// command popup stays readable.
fn one_line_description(description: &str) -> String {
    const MAX: usize = 100;
    let line = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX {
        return line;
    }
    let cut: String = line.chars().take(MAX - 3).collect();
    format!("{}...", cut.trim_end())
}

/// Splits a notice into its title (the first non-empty line) and the body
/// (everything after it), if there is any.
fn split_notice(text: &str) -> (String, Option<String>) {
    let text = text.trim();
    match text.split_once('\n') {
        Some((title, rest)) if !rest.trim().is_empty() => {
            (title.trim().to_string(), Some(rest.trim().to_string()))
        }
        Some((title, _)) => (title.trim().to_string(), None),
        None => (text.to_string(), None),
    }
}

/// Wraps a tool's output as the display content of its ACP tool-call card
/// (issue #78). Capped via [`chat::cap_output_preview`] — display only, the
/// model still gets the full output — and fenced so plain-text output (or a
/// stray tag, per issue #73) renders literally instead of as markdown.
fn tool_output_content(output: &str) -> ToolCallContent {
    if output.is_empty() {
        return "(no output)".to_string().into();
    }
    fenced_code_block("", &chat::cap_output_preview(output)).into()
}

/// A file a tool wrote, as ACP `diff` content, which clients render as a real
/// diff (Zed builds its review UI from it) instead of a line of result text
/// (issue #145).
fn file_change_content(change: &tools::FileChange) -> ToolCallContent {
    Diff::new(change.path.clone(), change.new_text.clone())
        .old_text(change.old_text.clone())
        .into()
}

/// The content of a finished tool call's card: the diff of the file it wrote,
/// if it wrote one, then its result text. A command that ran in the client's
/// terminal gets no content at all in its final update: the terminal is
/// already embedded in the card and was released by then, so naming it again
/// would point at an id the client no longer has. The result text still
/// travels as `raw_output`.
fn tool_result_content(output: &str, change: Option<&tools::FileChange>) -> Vec<ToolCallContent> {
    change
        .map(file_change_content)
        .into_iter()
        .chain(std::iter::once(tool_output_content(output)))
        .collect()
}

/// A single-file location for the path-bearing tools, so ACP clients can
/// follow the agent through a file as it works (issue #78's "follow-along").
fn tool_call_locations(name: &str, arguments_json: &str) -> Vec<ToolCallLocation> {
    if !matches!(
        name,
        "read_file" | "create_file" | "edit_file" | "multi_edit" | "delete_file"
    ) {
        return Vec::new();
    }
    let Ok(args) = serde_json::from_str::<serde_json::Value>(arguments_json) else {
        return Vec::new();
    };
    let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let path_buf = PathBuf::from(path);
    let absolute = if path_buf.is_absolute() {
        path_buf
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path_buf)
    };
    vec![ToolCallLocation::new(absolute)]
}

/// The visible text of one saved history message. `content` is normally a
/// string, but an OpenAI-compatible endpoint may hand back the block form, and
/// tool-call-only assistant turns carry `null`.
fn history_message_text(message: &serde_json::Value) -> String {
    match &message["content"] {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// The images and audio clips a saved user message carries, as the ACP
/// content blocks the client sent them in. History keeps them as OpenAI
/// content parts (see `backend::user_message`): an image as a base64 `data:`
/// URL and a clip as `input_audio` with a bare format name. Anything that does
/// not turn back into a block (an image by remote URL, say) is left out.
fn history_message_attachments(message: &serde_json::Value) -> Vec<ContentBlock> {
    let Some(parts) = message["content"].as_array() else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|part| match part["type"].as_str()? {
            "image_url" => {
                let url = part["image_url"]["url"].as_str()?;
                let (mime_type, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
                Some(ContentBlock::Image(ImageContent::new(data, mime_type)))
            }
            "input_audio" => {
                let data = part["input_audio"]["data"].as_str()?;
                let mime_type = match part["input_audio"]["format"].as_str()? {
                    "mp3" => "audio/mpeg".to_string(),
                    format => format!("audio/{format}"),
                };
                Some(ContentBlock::Audio(AudioContent::new(data, mime_type)))
            }
            _ => None,
        })
        .collect()
}

/// How many sessions one `session/list` reply carries. A client asks for the
/// rest with the `nextCursor` of the page before.
const SESSION_LIST_PAGE_SIZE: usize = 100;

/// Where a `session/list` page ended: the last session on it, by the two
/// things the list is sorted on. Naming the entry instead of counting an
/// offset keeps the next page right when a thread is saved or deleted between
/// the two requests.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionListCursor {
    modified_nanos: u128,
    id: String,
}

impl SessionListCursor {
    fn after(entry: &session_store::SessionEntry) -> Self {
        Self {
            modified_nanos: modified_nanos(entry.modified),
            id: entry.id.clone(),
        }
    }

    /// The cursor as the client carries it. Clients must treat it as opaque.
    fn encode(&self) -> String {
        format!("{}:{}", self.modified_nanos, self.id)
    }

    fn decode(cursor: &str) -> Option<Self> {
        let (modified_nanos, id) = cursor.split_once(':')?;
        if id.is_empty() {
            return None;
        }
        Some(Self {
            modified_nanos: modified_nanos.parse().ok()?,
            id: id.to_string(),
        })
    }

    /// Does `entry` come after this cursor in `session_store::list` order
    /// (newest first, then by id)?
    fn precedes(&self, entry: &session_store::SessionEntry) -> bool {
        let modified = modified_nanos(entry.modified);
        modified < self.modified_nanos
            || (modified == self.modified_nanos && entry.id.as_str() > self.id.as_str())
    }
}

fn modified_nanos(time: std::time::SystemTime) -> u128 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default()
}

/// One page of `sessions` (already in list order) starting after `cursor`,
/// and the cursor for the page after it when there is one.
fn session_list_page(
    sessions: Vec<session_store::SessionEntry>,
    cursor: Option<&SessionListCursor>,
    page_size: usize,
) -> (Vec<session_store::SessionEntry>, Option<String>) {
    let mut rest = sessions
        .into_iter()
        .filter(|entry| cursor.is_none_or(|cursor| cursor.precedes(entry)));
    let page: Vec<_> = rest.by_ref().take(page_size).collect();
    let next_cursor = match (rest.next(), page.last()) {
        (Some(_), Some(last)) => Some(SessionListCursor::after(last).encode()),
        _ => None,
    };
    (page, next_cursor)
}

/// Do two paths name the same directory, for `session/list` filtering?
///
/// Canonicalizing resolves the symlinks and `..` segments that make a client's
/// `cwd` and a stored one differ while naming the same place (`/tmp` vs
/// `/private/tmp` on macOS). It only works on a directory that still exists,
/// though, so a plain equality check runs first and keeps a session listed
/// after its project directory has been moved or removed.
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Rebuild the `session/update` notifications that re-draw a saved conversation
/// in the client.
///
/// ACP's `session/load` is a replay: the client renders the reopened thread
/// purely from the updates the agent streams while the request is in flight.
/// Restoring history into the backend is what makes the *model* remember, but
/// it puts nothing on screen, so a reopened session came up blank and looked
/// like a brand-new one (issue #77).
fn history_replay_updates(history: &[serde_json::Value]) -> Vec<SessionUpdate> {
    // Match results to their calls up front so each call replays as one
    // finished tool call instead of a call followed by a loose result.
    let mut outputs: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for message in history {
        if message["role"] == "tool"
            && let (Some(id), Some(content)) = (
                message["tool_call_id"].as_str(),
                message["content"].as_str(),
            )
        {
            outputs.insert(id, content);
        }
    }

    let mut updates = Vec::new();
    for message in history {
        match message["role"].as_str().unwrap_or_default() {
            // Seeded context and project instructions were never on screen.
            "system" => {}
            "user" => {
                // The text and the attachments were one message when they
                // were sent, so they replay under one id.
                let message_id = new_message_id();
                let text = history_message_text(message);
                if !text.trim().is_empty() {
                    updates.push(SessionUpdate::UserMessageChunk(
                        ContentChunk::new(ContentBlock::from(text)).message_id(message_id.clone()),
                    ));
                }
                for attachment in history_message_attachments(message) {
                    updates.push(SessionUpdate::UserMessageChunk(
                        ContentChunk::new(attachment).message_id(message_id.clone()),
                    ));
                }
            }
            "assistant" => {
                // Reasoning went out as thought chunks under the reply's id
                // while the turn ran; it comes back the same way.
                let message_id = new_message_id();
                let (think, visible) = chat::strip_think_blocks(&history_message_text(message));
                if !think.trim().is_empty() {
                    updates.push(SessionUpdate::AgentThoughtChunk(
                        ContentChunk::new(ContentBlock::from(think)).message_id(message_id.clone()),
                    ));
                }
                if !visible.trim().is_empty() {
                    updates.push(SessionUpdate::AgentMessageChunk(
                        ContentChunk::new(ContentBlock::from(visible)).message_id(message_id),
                    ));
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let name = call["function"]["name"].as_str().unwrap_or("tool");
                    let arguments = call["function"]["arguments"].as_str().unwrap_or("");

                    // `write_todos` renders as a plan while it runs; replay it
                    // the same way, and let a later list replace an earlier one
                    // exactly as it did live.
                    if name == "write_todos"
                        && let Some(plan) = todos_arguments_to_plan(arguments)
                    {
                        updates.push(SessionUpdate::Plan(plan));
                        continue;
                    }

                    // A saved call is always finished — nothing is still
                    // running when the session file is written.
                    let id = call["id"].as_str().unwrap_or_default();
                    // A call saved without an id would otherwise collapse into
                    // one entry per replay; give each its own.
                    let replay_id = if id.is_empty() {
                        format!("replay-{}", uuid::Uuid::new_v4())
                    } else {
                        id.to_string()
                    };
                    let output = outputs.get(id).copied().unwrap_or_default();
                    let mut tool_call = ToolCall::new(replay_id, chat::tool_title(name, arguments))
                        .name(name)
                        .kind(tool_kind_for(name))
                        .status(ToolCallStatus::Completed)
                        .content(vec![tool_output_content(output)])
                        .locations(tool_call_locations(name, arguments))
                        .raw_input(serde_json::from_str::<serde_json::Value>(arguments).ok());
                    if let Some(output) = outputs.get(id) {
                        tool_call =
                            tool_call.raw_output(serde_json::Value::String((*output).to_string()));
                    }
                    updates.push(SessionUpdate::ToolCall(tool_call));
                }
            }
            // Folded into the tool call above.
            "tool" => {}
            other => log::debug!("session replay: skipping unknown history role '{other}'"),
        }
    }
    updates
}

fn todos_arguments_to_plan(arguments: &str) -> Option<Plan> {
    let args: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let todos = args.get("todos")?.as_array()?;

    // An empty list still yields a plan: ACP plan updates replace the whole
    // plan, so an update with no entries is what clears it in the client.
    let mut entries = Vec::with_capacity(todos.len());
    for todo in todos {
        let content = todo.get("content")?.as_str()?.trim();
        if content.is_empty() {
            return None;
        }
        // Unknown and absent statuses both fall back to pending, matching how
        // `exec_write_todos` renders them. The two have to agree: the executor
        // reports success for an off-enum status, so rejecting the plan here
        // would leave a stale list on screen while the model believes it
        // reported progress.
        let status = match todo.get("status").and_then(serde_json::Value::as_str) {
            Some("completed") => PlanEntryStatus::Completed,
            Some("in_progress") => PlanEntryStatus::InProgress,
            _ => PlanEntryStatus::Pending,
        };
        entries.push(PlanEntry::new(content, PlanEntryPriority::Medium, status));
    }

    Some(Plan::new(entries))
}

/// Rebuilds an ACP [`Plan`] from the session's persisted todo list in
/// `tools::get_todos()`. Used to re-emit the plan on error turns so the client
/// panel stays populated when the model never got to (or forgot to) call
/// `write_todos` this turn.
fn persisted_todos_to_plan(session: &SessionId) -> Option<Plan> {
    let todos = tools::get_todos(&session.to_string())?;
    let entries = todos
        .into_iter()
        .map(|todo| {
            let status = match todo.status {
                tools::TodoStatus::Completed => PlanEntryStatus::Completed,
                tools::TodoStatus::InProgress => PlanEntryStatus::InProgress,
                tools::TodoStatus::Pending => PlanEntryStatus::Pending,
            };
            PlanEntry::new(todo.content, PlanEntryPriority::Medium, status)
        })
        .collect();
    Some(Plan::new(entries))
}

/// What a cloud-only build answers a prompt with while nothing can serve it.
const SIGN_IN_TO_PROMPT: &str = "Sign in with `/login` (or the Authenticate button) to use \
    siGit Code Cloud. This build has no on-device inference.";

/// Shown when a siGit Code Cloud tier is selected without a signed-in account.
const CLOUD_LOGIN_PROMPT: &str = "siGit Code Cloud needs an account. Sign in with \
    `/login <email> <password>` (or the Authenticate button), then pick the tier again. \
    Create an account at https://sigit.si.";

/// The per-session context system message: root-directory guidance plus any
/// project instruction files (`AGENTS.md` / `CLAUDE.md`) found for those roots.
/// Used by every session entry point so on-device and cloud backends get the
/// same always-on project context.
///
/// `additional_roots` is empty for an ordinary project and non-empty for a
/// multi-root one, where the editor opened several directories at once (see
/// `workspace.rs`).
/// The single system message a remote backend gets: the full agent prompt
/// followed by the session context. One message rather than two, because
/// `compact_history` keeps only the first system message.
fn remote_system_prompt(session_context: &str) -> String {
    format!("{}\n\n{session_context}", system_prompt_for_model(true))
}

/// `base` followed by the session context for the directory sigit was launched
/// in. The terminal UI has no ACP session to carry a cwd, so it uses this for
/// every system prompt it builds. Without the working directory the model has no
/// idea where the project is, and a small on-device model will happily invent
/// one (`/path/to/repo/AGENTS.md` on `/init`).
#[cfg(unix)]
pub(crate) fn with_launch_context(base: &str) -> String {
    match std::env::current_dir() {
        Ok(cwd) => format!(
            "{base}\n\n{}",
            session_context_message(&cwd, &workspace::additional_roots())
        ),
        Err(_) => base.to_string(),
    }
}

fn session_context_message(cwd: &std::path::Path, additional_roots: &[PathBuf]) -> String {
    let mut message = if additional_roots.is_empty() {
        format!(
            "The user's project working directory is {}. \
             Always use absolute paths under this directory for all file \
             and directory operations. This is the root of the project \
             the user has open in their editor.",
            cwd.display()
        )
    } else {
        let mut roots = format!("- {} (primary)", cwd.display());
        for root in additional_roots {
            roots.push_str(&format!("\n- {}", root.display()));
        }
        format!(
            "The user has a multi-root project open in their editor, with these \
             root directories:\n{roots}\n\
             All of them are in scope: read, search and edit files in any of them. \
             Always use absolute paths for file and directory operations, since a \
             relative path resolves against the primary root only. When the user \
             names a file without saying which root it is in, look for it in each \
             root before asking."
        )
    };
    if let Some(project_instructions) =
        instructions::load_workspace_instructions(cwd, additional_roots)
    {
        message.push_str("\n\n");
        message.push_str(&project_instructions);
    }
    message
}

/// `on_device` shortens the skill list and leaves out large MCP servers.
fn agent_tools_as_specs(on_device: bool) -> Vec<ToolSpec> {
    let mut specs: Vec<ToolSpec> = tools::all_tools()
        .into_iter()
        .map(|t| ToolSpec {
            name: t.name.to_string(),
            description: t.description.to_string(),
            parameters_schema: t.parameters_schema.to_string(),
        })
        .collect();

    // Advertise the `skill` tool only when skills are present, so models without
    // any skills installed don't see a dangling capability (Agent Skills format,
    // https://agentskills.io). Discovery metadata lives in the tool description.
    let discovered = skills::discover_skills();
    if !discovered.is_empty() {
        specs.push(ToolSpec {
            name: skills::SKILL_TOOL_NAME.to_string(),
            description: skills::skill_tool_description(&discovered, on_device),
            parameters_schema: skills::skill_tool_schema().to_string(),
        });
    }

    // Delegated research (`task`) is offered only when a subagent backend can
    // actually be built — same conditional pattern as the `skill` tool above.
    if tools::subagent_available() {
        specs.push(tools::task_tool_spec());
    }

    // `web_search` is a native wrapper around the official MCP server's
    // `web_search` tool (see the module doc in tools.rs), offered only when
    // that MCP tool was actually discovered (i.e. the user is signed in to
    // siGit Code Cloud).
    let web_search_offered = tools::web_search_available();
    if web_search_offered {
        specs.push(tools::web_search_tool_spec());
    }

    // Tools discovered from configured MCP servers (incl. the official one).
    // Exclude the raw web_search delegate when the native wrapper above is
    // already offered, so the model sees one clean option, not two names for
    // the same tool.
    let mcp_specs = if on_device {
        mcp::on_device_tool_specs()
    } else {
        mcp::tool_specs()
    };
    specs.extend(
        mcp_specs
            .into_iter()
            .filter(|spec| !(web_search_offered && tools::is_web_search_delegate(&spec.name))),
    );

    specs
}

/// Register the `task` tool's subagent factory for an OpenAI-compatible
/// provider: each subagent run gets a FRESH `OpenAiBackend` against the same
/// endpoint (its own conversation history), seeded with whichever system
/// prompt the caller resolved (the default subagent prompt, or a configured
/// subagent type's prompt — see `tools::exec_task_with`). The provider config
/// is captured by clone. Called once at startup by whichever surface resolved
/// the provider; on-device paths register a factory that returns `None`
/// instead (onde has a single shared history, so a second concurrent context
/// is not possible yet).
fn register_subagent_factory_for(cfg: &provider::ProviderConfig) {
    let cfg = cfg.clone();
    tools::set_subagent_factory(Box::new(move |system_prompt: &str| {
        Some(Arc::new(
            OpenAiBackend::new(
                cfg.base_url.clone(),
                cfg.api_key.clone(),
                cfg.model.clone(),
                Some(system_prompt.to_string()),
            )
            .with_session_token(cfg.session_token),
        ) as Arc<dyn InferenceBackend>)
    }));
}

fn initialize_meta() -> Meta {
    let startup_selection = setup::startup_model_selection();

    let active_model_name = startup_selection
        .as_ref()
        .map(|selection| selection.display_name.clone())
        .unwrap_or_else(|| on_device::default_model_config().display_name);

    let active_model_id = startup_selection
        .as_ref()
        .and_then(|selection| selection.selected_model.as_ref())
        .map(|selected| selected.model_id.clone())
        .unwrap_or_else(|| on_device::default_model_config().model_id);

    let active_model_file = startup_selection
        .as_ref()
        .and_then(|selection| selection.selected_model.as_ref())
        .map(|selected| selected.gguf_file.clone())
        .unwrap_or_else(|| {
            on_device::default_model_config()
                .files
                .first()
                .cloned()
                .unwrap_or_default()
        });

    let mut model = serde_json::Map::new();
    model.insert(
        "display_name".to_string(),
        serde_json::Value::String(active_model_name),
    );
    model.insert(
        "model_id".to_string(),
        serde_json::Value::String(active_model_id),
    );
    model.insert(
        "gguf_file".to_string(),
        serde_json::Value::String(active_model_file),
    );

    let mut sigit = serde_json::Map::new();
    sigit.insert("active_model".to_string(), serde_json::Value::Object(model));

    let mut meta = Meta::new();
    meta.insert("sigit".to_string(), serde_json::Value::Object(sigit));
    meta
}

/// The editor's file system, reached over the ACP connection. Registered with
/// `client_fs` at `initialize` when the client advertises `fs` capabilities.
struct AcpClientFs {
    cx: ConnectionTo<Client>,
}

#[async_trait::async_trait]
impl client_fs::ClientFileSystem for AcpClientFs {
    async fn read_text_file(
        &self,
        session_id: &str,
        path: &std::path::Path,
    ) -> Result<String, String> {
        self.cx
            .send_request(ReadTextFileRequest::new(session_id.to_string(), path))
            .block_task()
            .await
            .map(|response| response.content)
            .map_err(|error| error.to_string())
    }

    async fn write_text_file(
        &self,
        session_id: &str,
        path: &std::path::Path,
        content: &str,
    ) -> Result<(), String> {
        self.cx
            .send_request(WriteTextFileRequest::new(
                session_id.to_string(),
                path,
                content,
            ))
            .block_task()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Live tool-card updates over the ACP connection (see `tools::ToolProgress`).
struct AcpToolProgress {
    cx: ConnectionTo<Client>,
}

impl tools::ToolProgress for AcpToolProgress {
    fn update(&self, session_id: &str, tool_call_id: &str, text: &str) {
        let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            tool_call_id.to_string(),
            ToolCallUpdateFields::new().content(vec![tool_output_content(text)]),
        ));
        if let Err(error) = self
            .cx
            .send_notification(SessionNotification::new(session_id.to_string(), update))
        {
            log::warn!("could not update tool call {tool_call_id}: {error}");
        }
    }
}

/// The editor's terminal, reached over the ACP connection. Registered with
/// `client_terminal` at `initialize` when the client advertises `terminal`.
struct AcpClientTerminal {
    cx: ConnectionTo<Client>,
}

#[async_trait::async_trait]
impl client_terminal::ClientTerminal for AcpClientTerminal {
    async fn create(
        &self,
        session_id: &str,
        command: &str,
        args: &[String],
        cwd: &std::path::Path,
        output_byte_limit: u64,
    ) -> Result<String, String> {
        self.cx
            .send_request(
                CreateTerminalRequest::new(session_id.to_string(), command)
                    .args(args.to_vec())
                    .cwd(cwd.to_path_buf())
                    .output_byte_limit(output_byte_limit),
            )
            .block_task()
            .await
            .map(|response| response.terminal_id.to_string())
            .map_err(|error| error.to_string())
    }

    async fn embed(&self, session_id: &str, tool_call_id: &str, terminal_id: &str) {
        let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            tool_call_id.to_string(),
            ToolCallUpdateFields::new().content(vec![ToolCallContent::Terminal(Terminal::new(
                terminal_id.to_string(),
            ))]),
        ));
        if let Err(error) = self
            .cx
            .send_notification(SessionNotification::new(session_id.to_string(), update))
        {
            log::warn!("could not show terminal {terminal_id} in {tool_call_id}: {error}");
        }
    }

    async fn wait_for_exit(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<client_terminal::ExitStatus, String> {
        self.cx
            .send_request(WaitForTerminalExitRequest::new(
                session_id.to_string(),
                terminal_id.to_string(),
            ))
            .block_task()
            .await
            .map(|response| client_terminal::ExitStatus {
                exit_code: response.exit_status.exit_code,
                signal: response.exit_status.signal,
            })
            .map_err(|error| error.to_string())
    }

    async fn output(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<client_terminal::Output, String> {
        self.cx
            .send_request(TerminalOutputRequest::new(
                session_id.to_string(),
                terminal_id.to_string(),
            ))
            .block_task()
            .await
            .map(|response| client_terminal::Output {
                output: response.output,
                truncated: response.truncated,
            })
            .map_err(|error| error.to_string())
    }

    async fn kill(&self, session_id: &str, terminal_id: &str) -> Result<(), String> {
        self.cx
            .send_request(KillTerminalRequest::new(
                session_id.to_string(),
                terminal_id.to_string(),
            ))
            .block_task()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn release(&self, session_id: &str, terminal_id: &str) -> Result<(), String> {
        self.cx
            .send_request(ReleaseTerminalRequest::new(
                session_id.to_string(),
                terminal_id.to_string(),
            ))
            .block_task()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Which request is bringing a saved session back (see `restore_session`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreKind {
    /// `session/load`: the client draws the thread from a replay.
    Load,
    /// `session/resume`: the client kept the thread, so nothing is replayed.
    Resume,
}

impl RestoreKind {
    fn method(self) -> &'static str {
        match self {
            RestoreKind::Load => "load_session",
            RestoreKind::Resume => "resume_session",
        }
    }
}

/// What one ACP session owns, kept per session id.
///
/// An editor runs a single sigit process for every thread it has open, but the
/// process has one working directory and one set of workspace roots. Only one
/// session can be installed at a time (see `workspace_lock`), so each session's
/// roots are parked here while another session holds the process, and swapped
/// back in by `activate_session` before its next request runs.
///
/// The conversation is parked the same way on-device, where the engine holds
/// it. A session on an HTTP backend keeps a backend of its own instead (see
/// `remote`), which is what lets its turn wait on the endpoint while another
/// session is installed.
#[derive(Clone, Debug)]
struct SessionState {
    cwd: PathBuf,
    additional_roots: Vec<PathBuf>,
    /// The model/backend selection that belongs to this session. ACP config
    /// options are session-scoped, so switching threads must restore it along
    /// with the conversation rather than leaving the last thread's model live.
    model_id: String,
    /// The conversation without its system messages (see
    /// `backend::carryover_history`). Those are rebuilt from the roots each
    /// time the session is installed, so they always name this session's
    /// project. Stale while the session is live: the backend holds the
    /// current copy then.
    conversation: Vec<serde_json::Value>,
    /// The MCP servers the client passed in `mcpServers` for this session,
    /// connected. Installed as the live set along with the roots.
    mcp_servers: mcp::SessionServers,
    /// This session's own HTTP backend, set while the session is parked and
    /// was last served by one. `None` for a session that has not run yet, was
    /// last on-device, or is the installed session (the agent's `backend`
    /// holds it then).
    remote: Option<RemoteBackend>,
}

/// An HTTP backend that belongs to one session, with the model selection that
/// was live when the session was parked.
#[derive(Clone)]
struct RemoteBackend {
    backend: Arc<dyn InferenceBackend>,
    model: ModelConfig,
}

impl std::fmt::Debug for RemoteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteBackend")
            .field("model", &self.model.model_id)
            .finish_non_exhaustive()
    }
}

/// Holds `workspace_lock` for a prompt turn, which gives it up while it waits
/// on an HTTP endpoint or on the user and takes it back before touching
/// anything process-wide.
struct WorkspaceHold {
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl WorkspaceHold {
    async fn acquire(lock: &Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            lock: Arc::clone(lock),
            guard: Some(Arc::clone(lock).lock_owned().await),
        }
    }

    fn release(&mut self) {
        self.guard = None;
    }

    /// Whether the lock was given up since it was last held.
    async fn reacquire(&mut self) -> bool {
        if self.guard.is_some() {
            return false;
        }
        self.guard = Some(Arc::clone(&self.lock).lock_owned().await);
        true
    }
}

/// One session's lock, held for a request on it.
///
/// Dropping it also drops the session's entry in `session_locks` when the
/// request leaves no such session behind, which is what `session/close` does
/// and what any request naming an id nobody opened does.
struct SessionGuard {
    guard: tokio::sync::OwnedMutexGuard<()>,
    agent: Arc<SiGitAgent>,
    key: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.agent.sessions.lock().unwrap().contains_key(&self.key) {
            return;
        }
        let held = tokio::sync::OwnedMutexGuard::mutex(&self.guard);
        let mut locks = self.agent.session_locks.lock().unwrap();
        // Two handles mean the map's and this guard's. A request still queued
        // on the lock holds a third, and then the entry stays: taking it out
        // would give the next request for this id a fresh lock, and the two
        // would no longer wait for each other. The queued request drops the
        // entry when its own guard goes. `lock_session` clones under this
        // mutex, so the count cannot grow before the entry is removed.
        if locks
            .get(&self.key)
            .is_some_and(|lock| Arc::ptr_eq(lock, held) && Arc::strong_count(lock) == 2)
        {
            locks.remove(&self.key);
        }
    }
}

struct SiGitAgent {
    engine: Arc<OnDeviceEngine>,
    /// The active inference backend. `LocalBackend` by default; swapped to an
    /// `OpenAiBackend` when the user selects a siGit Code Cloud tier in the panel.
    backend: tokio::sync::Mutex<Arc<dyn InferenceBackend>>,
    /// cwd from the editor — tool calls run here, not where the process started.
    /// Always the live session's `cwd`.
    session_cwd: std::sync::Mutex<Option<PathBuf>>,
    /// Every session this process has opened, by id.
    sessions: std::sync::Mutex<std::collections::HashMap<String, SessionState>>,
    /// The session whose roots and conversation are installed right now.
    active_session: std::sync::Mutex<Option<String>>,
    /// Cancellation signals for prompts currently waiting on inference. The
    /// notification handler takes no lock, so it can interrupt a turn whatever
    /// that turn is holding.
    prompt_cancellations:
        std::sync::Mutex<std::collections::HashMap<String, Arc<PromptCancellation>>>,
    /// Sessions a `session/close` is waiting to tear down. A prompt for one of
    /// these that reaches the front of its session lock first is cancelled.
    closing_sessions: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The title last sent to the client for each session in a
    /// `session_info_update`, so an unchanged title is not sent again.
    announced_titles: std::sync::Mutex<std::collections::HashMap<String, String>>,
    current_model: std::sync::Mutex<ModelConfig>,
    /// flipped once the startup model finishes (success or failure)
    model_ready: Arc<AtomicBool>,
    /// guards the one-time lazy startup load for ACP mode
    startup_model_load_started: Arc<AtomicBool>,
    /// set if the startup load failed
    model_load_error: Arc<std::sync::Mutex<Option<String>>>,
    /// true when the startup model isn't cached yet
    startup_needs_download: bool,
    /// Xcode launches custom agents with `--acp`; that mode should be ready to
    /// answer the first prompt without requiring an editor slash command.
    auto_load_local_model: bool,
    /// for progress UI
    startup_model_name: String,
    /// for download-progress polling
    startup_model_id: String,
    /// Guards everything one session installs process-wide: the working
    /// directory, workspace roots, session MCP servers, the live `backend`
    /// slot and the on-device engine's conversation. Session lifecycle and
    /// config handlers hold it throughout. A prompt turn holds it while it
    /// prepares and while its tools run, and gives it up while it waits on an
    /// HTTP endpoint or on a permission answer, so another session can be
    /// installed in the meantime. An on-device turn never gives it up: the
    /// engine serves one conversation at a time.
    workspace_lock: Arc<tokio::sync::Mutex<()>>,
    /// One lock per session id, held for a whole request on that session, so
    /// two requests on the same thread keep the order they arrived in. Always
    /// taken before `workspace_lock`, never while holding it. A closed
    /// session's entry is dropped by `SessionGuard`.
    session_locks: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SiGitAgent {
    fn new(
        engine: Arc<OnDeviceEngine>,
        initial_model: ModelConfig,
        model_ready: Arc<AtomicBool>,
        startup_model_load_started: Arc<AtomicBool>,
        model_load_error: Arc<std::sync::Mutex<Option<String>>>,
        startup_needs_download: bool,
        auto_load_local_model: bool,
    ) -> Self {
        let startup_model_name = initial_model.display_name.clone();
        let startup_model_id = initial_model.model_id.clone();
        let backend: Arc<dyn InferenceBackend> = Arc::new(LocalBackend::new(Arc::clone(&engine)));
        Self {
            engine,
            backend: tokio::sync::Mutex::new(backend),
            session_cwd: std::sync::Mutex::new(None),
            sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
            active_session: std::sync::Mutex::new(None),
            prompt_cancellations: std::sync::Mutex::new(std::collections::HashMap::new()),
            closing_sessions: std::sync::Mutex::new(std::collections::HashSet::new()),
            announced_titles: std::sync::Mutex::new(std::collections::HashMap::new()),
            current_model: std::sync::Mutex::new(initial_model),
            model_ready,
            startup_model_load_started,
            model_load_error,
            startup_needs_download,
            auto_load_local_model,
            startup_model_name,
            startup_model_id,
            workspace_lock: Arc::new(tokio::sync::Mutex::new(())),
            session_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn start_startup_model_load_if_needed(&self) {
        if self
            .startup_model_load_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        self.model_ready.store(false, Ordering::Release);
        if let Ok(mut guard) = self.model_load_error.lock() {
            *guard = None;
        }

        let startup_config = self.current_model.lock().unwrap().clone();
        let (max_tokens, tool_calling) = models::local_picker_items()
            .into_iter()
            .find(|item| {
                item.config.model_id == startup_config.model_id
                    && item
                        .config
                        .files
                        .first()
                        .zip(startup_config.files.first())
                        .map(|(left, right)| left == right)
                        .unwrap_or(false)
            })
            .map(|item| (item.max_tokens, item.tool_calling))
            .unwrap_or((4096, false));

        let loader_engine = Arc::clone(&self.engine);
        let loader_system_prompt = system_prompt_for_model(tool_calling);
        let model_ready = Arc::clone(&self.model_ready);
        let model_load_error = Arc::clone(&self.model_load_error);

        std::thread::spawn(move || {
            let result = tokio::runtime::Runtime::new()
                .map_err(|error| error.to_string())
                .and_then(|rt| {
                    rt.block_on(loader_engine.load(
                        startup_config,
                        loader_system_prompt,
                        max_tokens,
                    ))
                });

            if let Ok(mut guard) = model_load_error.lock() {
                *guard = result.err();
            }
            model_ready.store(true, Ordering::Release);
        });
    }

    /// block until the startup model is ready, showing progress in the session.
    async fn await_model_ready(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
    ) -> agent_client_protocol::Result<()> {
        if self.model_ready.load(Ordering::Acquire) {
            // already done — might be a stored error from earlier
            if let Some(err) = self.model_load_error.lock().unwrap().as_ref() {
                return Err(agent_client_protocol::Error::new(
                    ErrorCode::InternalError.into(),
                    format!("model load failed: {err}"),
                ));
            }
            return Ok(());
        }

        const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

        let tool_call_id = format!("startup-load-{}", uuid::Uuid::new_v4());
        let title = if self.startup_needs_download {
            format!("Downloading {}", self.startup_model_name)
        } else {
            format!("Loading {}", self.startup_model_name)
        };

        self.send_tool_call_update(
            cx,
            session_id.clone(),
            SessionUpdate::ToolCall(
                ToolCall::new(tool_call_id.clone(), &title)
                    .kind(ToolKind::Think)
                    .status(ToolCallStatus::InProgress)
                    .content(vec![format!("{}…", title).into()]),
            ),
        )
        .ok();

        let expected_bytes = if self.startup_needs_download {
            on_device::expected_model_size(&self.startup_model_id)
        } else {
            0
        };

        let load_start = std::time::Instant::now();
        let mut tick: usize = 0;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.tick().await;

        loop {
            interval.tick().await;
            tick += 1;

            if self.model_ready.load(Ordering::Acquire) {
                break;
            }

            let frame = SPINNER[tick % SPINNER.len()];
            let elapsed = load_start.elapsed();
            let elapsed_str = if elapsed.as_secs() >= 60 {
                format!("{}m {:02}s", elapsed.as_secs() / 60, elapsed.as_secs() % 60)
            } else {
                format!("{}s", elapsed.as_secs())
            };

            let (update_title, update_content) =
                if self.startup_needs_download && expected_bytes > 0 {
                    let cache_path = on_device::model_cache_path(&self.startup_model_id);
                    let downloaded = cache_path
                        .as_ref()
                        .filter(|p| p.exists())
                        .map(|p| dir_size_recursive(p))
                        .unwrap_or(0);
                    let pct = ((downloaded as f64 / expected_bytes as f64) * 100.0).min(99.0) as u8;
                    let bar = progress_bar(pct, 20);
                    let size_hint = format!(" (~{})", format_size_human(expected_bytes));
                    (
                        format!(
                            "{frame} Downloading {}{size_hint} ({pct}%)",
                            self.startup_model_name
                        ),
                        format!(
                            "{} — {bar} {pct}%  ({} / {})",
                            self.startup_model_name,
                            format_size_human(downloaded),
                            format_size_human(expected_bytes),
                        ),
                    )
                } else if self.startup_needs_download {
                    let cache_path = on_device::model_cache_path(&self.startup_model_id);
                    let downloaded = cache_path
                        .as_ref()
                        .filter(|p| p.exists())
                        .map(|p| dir_size_recursive(p))
                        .unwrap_or(0);
                    (
                        format!("{frame} Downloading {}", self.startup_model_name),
                        format!(
                            "{} — {} downloaded… ({elapsed_str})",
                            self.startup_model_name,
                            format_size_human(downloaded),
                        ),
                    )
                } else {
                    (
                        format!("{frame} Loading {}", self.startup_model_name),
                        format!(
                            "{frame} Loading {}… ({elapsed_str})",
                            self.startup_model_name
                        ),
                    )
                };

            self.send_tool_call_update(
                cx,
                session_id.clone(),
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    tool_call_id.clone(),
                    ToolCallUpdateFields::new()
                        .title(update_title)
                        .status(ToolCallStatus::InProgress)
                        .content(vec![update_content.into()]),
                )),
            )
            .ok();
        }

        // done — check if it blew up
        let load_error = self.model_load_error.lock().unwrap().clone();
        if let Some(err) = load_error {
            self.send_tool_call_update(
                cx,
                session_id.clone(),
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    tool_call_id,
                    ToolCallUpdateFields::new()
                        .title("Model load failed".to_string())
                        .status(ToolCallStatus::Failed)
                        .content(vec![format!("error: {err}").into()]),
                )),
            )
            .ok();

            return Err(agent_client_protocol::Error::new(
                ErrorCode::InternalError.into(),
                format!("model load failed: {err}"),
            ));
        }

        let done_title = if self.startup_needs_download {
            format!("✓ {} downloaded and loaded", self.startup_model_name)
        } else {
            format!("✓ {} loaded", self.startup_model_name)
        };

        self.send_tool_call_update(
            cx,
            session_id.clone(),
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                tool_call_id,
                ToolCallUpdateFields::new()
                    .title(done_title)
                    .status(ToolCallStatus::Completed),
            )),
        )
        .ok();

        Ok(())
    }

    /// Send a message of its own: a notice, a slash command's answer. It gets
    /// a fresh `messageId`, so a client never folds it into the reply around
    /// it. Text that belongs to the model's reply goes through
    /// [`Self::send_reply_chunk`] instead.
    fn send_assistant_message(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        text: impl Into<String>,
    ) -> agent_client_protocol::Result<()> {
        self.send_reply_chunk(cx, session_id, new_message_id(), text)
    }

    /// Send one chunk of the model message `message_id`.
    fn send_reply_chunk(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        message_id: MessageId,
        text: impl Into<String>,
    ) -> agent_client_protocol::Result<()> {
        cx.send_notification(SessionNotification::new(
            session_id,
            SessionUpdate::AgentMessageChunk(
                ContentChunk::new(ContentBlock::from(text.into())).message_id(message_id),
            ),
        ))
    }

    /// Stream a fragment of the model's reasoning as a thought chunk. Clients
    /// render these in a collapsed "thinking" section, separate from the reply.
    /// It carries the id of the model message it came with.
    fn send_agent_thought(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        message_id: MessageId,
        text: impl Into<String>,
    ) -> agent_client_protocol::Result<()> {
        cx.send_notification(SessionNotification::new(
            session_id,
            SessionUpdate::AgentThoughtChunk(
                ContentChunk::new(ContentBlock::from(text.into())).message_id(message_id),
            ),
        ))
    }

    fn send_system_status(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        title: impl Into<String>,
    ) -> agent_client_protocol::Result<()> {
        cx.send_notification(SessionNotification::new(
            session_id,
            SessionUpdate::ToolCall(
                ToolCall::new(
                    format!("system-status-{}", uuid::Uuid::new_v4()),
                    title.into(),
                )
                .kind(ToolKind::Think)
                .status(ToolCallStatus::Completed),
            ),
        ))
    }

    /// A system notice that may run to several lines: the first line is the
    /// card's title and the rest is its body, so a sign-in URL stays visible
    /// and clickable. A single line is the same as `send_system_status`.
    fn send_system_notice(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        text: impl AsRef<str>,
    ) -> agent_client_protocol::Result<()> {
        let (title, body) = split_notice(text.as_ref());
        let mut call = ToolCall::new(format!("system-status-{}", uuid::Uuid::new_v4()), title)
            .kind(ToolKind::Think)
            .status(ToolCallStatus::Completed);
        if let Some(body) = body {
            call = call.content(vec![body.into()]);
        }
        cx.send_notification(SessionNotification::new(
            session_id,
            SessionUpdate::ToolCall(call),
        ))
    }

    /// Run one inference turn (`fut`) while concurrently forwarding any streamed
    /// tokens to the editor. The sink receiver is drained as the future runs, so
    /// chunks reach the client live rather than all at once when it resolves.
    ///
    /// `reply` persists across the turns of a single prompt so reasoning is
    /// stripped consistently and we never re-send text.
    async fn drain_turn<F>(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        fut: F,
        sink_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TokenChunk>,
        reply: &mut StreamedReply,
        cancellation: &PromptCancellation,
    ) -> Result<TurnResult, DrainTurnError>
    where
        F: std::future::Future<Output = Result<TurnResult, backend::BackendError>>,
    {
        if cancellation.cancelled.load(Ordering::Acquire) {
            return Err(DrainTurnError::Cancelled);
        }

        tokio::pin!(fut);
        let result = loop {
            tokio::select! {
                done = &mut fut => break done.map_err(DrainTurnError::Backend),
                _ = cancellation.notify.notified() => {
                    if cancellation.cancelled.load(Ordering::Acquire) {
                        break Err(DrainTurnError::Cancelled);
                    }
                }
                Some(chunk) = sink_rx.recv() => {
                    self.emit_token_chunk(cx, session_id, chunk, reply);
                }
            }
        };
        // Flush tokens that landed between the last poll and the future resolving.
        while let Ok(chunk) = sink_rx.try_recv() {
            self.emit_token_chunk(cx, session_id, chunk, reply);
        }
        result
    }

    /// Route one streamed token chunk. A `Reasoning` chunk comes from a
    /// dedicated reasoning field and is unambiguous, so it goes straight to the
    /// client as a thought. A `Visible` chunk is folded into `reply`, which may
    /// reveal visible reply text (sent as an agent message) and/or inline
    /// `<think>` reasoning (sent as a thought).
    fn emit_token_chunk(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        chunk: TokenChunk,
        reply: &mut StreamedReply,
    ) {
        match chunk {
            TokenChunk::Reasoning(text) => {
                let message_id = reply.message_id();
                self.send_agent_thought(cx, session_id.clone(), message_id, text)
                    .ok();
            }
            TokenChunk::Visible(piece) => {
                let revealed = reply.push(&piece);
                if let Some(reasoning) = revealed.reasoning {
                    let message_id = reply.message_id();
                    self.send_agent_thought(cx, session_id.clone(), message_id, reasoning)
                        .ok();
                }
                if let Some(visible) = revealed.visible {
                    let message_id = reply.message_id();
                    self.send_reply_chunk(cx, session_id.clone(), message_id, visible)
                        .ok();
                }
            }
        }
    }

    fn send_tool_call_update(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        update: SessionUpdate,
    ) -> agent_client_protocol::Result<()> {
        cx.send_notification(SessionNotification::new(session_id, update))
    }

    /// Tell a client that renders the legacy mode selector which mode is live.
    /// Sent wherever the Permissions config option is refreshed for a reason
    /// other than that client's own `session/set_mode`, so the two views of the
    /// same state never disagree.
    fn send_current_mode(&self, cx: &ConnectionTo<Client>, session_id: SessionId) {
        let mode = current_permission_mode(&session_id.to_string());
        self.send_tool_call_update(
            cx,
            session_id,
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(mode)),
        )
        .ok();
    }

    fn send_plan_update(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        plan: Plan,
    ) -> agent_client_protocol::Result<()> {
        cx.send_notification(SessionNotification::new(
            session_id,
            SessionUpdate::Plan(plan),
        ))
    }

    /// Advertise siGit's slash commands to the client. Editors like Zed parse
    /// `/`-prefixed input and only forward commands they've been told about, so
    /// without this `/login`, `/models`, etc. are rejected client-side.
    fn advertise_commands(&self, cx: &ConnectionTo<Client>, session_id: SessionId) {
        let with_hint = |name: &str, desc: &str, hint: &str| {
            AvailableCommand::new(name, desc).input(AvailableCommandInput::Unstructured(
                UnstructuredCommandInput::new(hint),
            ))
        };
        let mut commands = vec![
            AvailableCommand::new("help", "Show available commands"),
            AvailableCommand::new("models", "List available models").input(
                AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
                    "model number to switch to (optional)",
                )),
            ),
            with_hint(
                "local",
                "Toggle on-device inference mode",
                "on|off (optional)",
            ),
            AvailableCommand::new("skills", "List available Agent Skills"),
            AvailableCommand::new(
                "agents",
                "List configured subagent types (.sigit/agents/*.md) for task",
            ),
            AvailableCommand::new(
                "commands",
                "List user-defined commands (.sigit/commands/*.md)",
            ),
            AvailableCommand::new("mcp", "List MCP servers and their tools"),
            AvailableCommand::new("load", "Load the selected on-device model"),
            with_hint(
                "login",
                "Sign in to siGit Code Cloud (opens your browser)",
                "[email] [password]",
            ),
            AvailableCommand::new("logout", "Sign out of siGit Code Cloud"),
            AvailableCommand::new("whoami", "Show the signed-in account"),
            AvailableCommand::new("reload", "Re-sync sign-in and model state"),
            with_hint(
                "plan",
                "Plan mode: research only, no edits or commands",
                "on|off (optional)",
            ),
            AvailableCommand::new("permissions", "Show the tool permission policy"),
            AvailableCommand::new("compact", "Summarize and shrink the conversation history"),
            AvailableCommand::new("init", "Generate or improve the repo's AGENTS.md"),
            AvailableCommand::new("clear", "Wipe the conversation history"),
            AvailableCommand::new("status", "Show engine status"),
        ];

        // User-defined commands (.sigit/commands/*.md etc.) are appended so
        // clients that only forward advertised commands (Zed) can actually
        // send them. A custom command sharing a name with a built-in is
        // unreachable — parse_slash always matches built-ins first — so skip
        // advertising the shadowed duplicate rather than confuse the client.
        let built_in_names: Vec<String> = commands.iter().map(|c| c.name.to_string()).collect();
        commands.retain(|command| !on_device::hides_command(&command.name));
        for command in commands::discover_commands() {
            if built_in_names.contains(&command.name) {
                log::warn!(
                    "custom command \"{}\" at {} is shadowed by a built-in command of the same name",
                    command.name,
                    command.path.display()
                );
                continue;
            }
            let description = command
                .description
                .clone()
                .unwrap_or_else(|| "User-defined command".to_string());
            commands.push(match &command.argument_hint {
                Some(hint) => with_hint(&command.name, &description, hint),
                None => AvailableCommand::new(&command.name, &description),
            });
        }

        // Skills come last, so `/` in the client lists them next to the
        // commands. A skill sharing a name with a built-in or custom command
        // is unreachable as `/name` (those win), so it is not advertised.
        // Hidden built-ins still win over a skill of the same name.
        let taken: Vec<String> = commands
            .iter()
            .map(|c| c.name.to_string())
            .chain(built_in_names)
            .collect();
        for skill in skills::discover_skills() {
            if taken.contains(&skill.name) {
                log::warn!(
                    "skill \"{}\" at {} is shadowed by a command of the same name",
                    skill.name,
                    skill.dir.display()
                );
                continue;
            }
            commands.push(with_hint(
                &skill.name,
                &one_line_description(&skill.description),
                "task (optional)",
            ));
        }

        self.send_tool_call_update(
            cx,
            session_id,
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands)),
        )
        .ok();
    }

    async fn switch_model_by_id(
        &self,
        model_id: &str,
    ) -> agent_client_protocol::Result<ModelConfig> {
        let (new_config, max_tokens, new_tool_calling) = resolve_model_config(model_id)
            .ok_or_else(|| {
                agent_client_protocol::Error::new(
                    ErrorCode::InvalidParams.into(),
                    format!("unknown or unavailable model: {model_id}"),
                )
            })?;

        log::info!(
            "switching model to {} (max_tokens={max_tokens})",
            new_config.display_name
        );

        // Loading weights resets the engine's history, which would restart the
        // conversation under the new model. Keep the turns so far and replay
        // them below, once the new prompt and session context are seeded.
        let carried = self.engine.conversation().await;

        // block_in_place inside spawn_local panics, so run the load on a
        // dedicated thread with its own runtime (same trick as startup)
        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let loader_engine = Arc::clone(&self.engine);
        let loader_config = new_config.clone();
        let loader_system_prompt = system_prompt_for_model(new_tool_calling);

        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("failed to create loader runtime");
            let result = rt.block_on(async move {
                // load_gguf_model already unloads the old model internally;
                // calling unload first would leave a gap where prompts fail
                loader_engine
                    .load(loader_config, loader_system_prompt, max_tokens)
                    .await
            });
            let _ = result_tx.send(result);
        });

        result_rx
            .await
            .map_err(|_| {
                agent_client_protocol::Error::new(
                    ErrorCode::InternalError.into(),
                    "model loader thread crashed",
                )
            })?
            .map_err(|error| {
                log::error!("model switch failed: {error}");
                agent_client_protocol::Error::new(
                    ErrorCode::InternalError.into(),
                    format!("model switch failed: {error}"),
                )
            })?;

        self.startup_model_load_started
            .store(true, Ordering::Release);
        self.model_ready.store(true, Ordering::Release);
        if let Ok(mut guard) = self.model_load_error.lock() {
            *guard = None;
        }

        if let Some(item) = models::local_picker_items()
            .iter()
            .find(|item| item.config.model_id == new_config.model_id)
            && let Err(err) = setup::save_selected_model(&setup::SelectedModel {
                model_id: item.config.model_id.clone(),
                gguf_file: item.config.files.first().cloned().unwrap_or_default(),
            })
        {
            log::warn!("failed to persist model selection: {err}");
        }

        {
            let mut guard = self.current_model.lock().unwrap();
            *guard = new_config.clone();
        }
        self.record_active_model();

        if let Some(cwd) = self.session_cwd.lock().ok().and_then(|g| g.clone()) {
            self.engine
                .push_system(session_context_message(
                    &cwd,
                    &workspace::additional_roots(),
                ))
                .await;
        }

        for turn in carried {
            self.engine.push_turn(turn).await;
        }

        Ok(new_config)
    }
}

/// Session and model pairs already told that earlier images are hidden, so
/// the note about a model switch is shown once and not on every prompt.
static IMAGE_GAP_NOTED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// The same for earlier audio clips.
static AUDIO_GAP_NOTED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// The wording [`attachments_for_turn`] uses for one kind of attachment.
struct AttachmentKind {
    /// "image"
    noun: &'static str,
    /// "images"
    nouns: &'static str,
    /// "Image", for the notice headings.
    heading: &'static str,
    /// "Images", for the notice headings.
    headings: &'static str,
    /// "read images"
    ability: &'static str,
    /// Where the user can find a model that can.
    hint: &'static str,
    /// Session and model pairs already told about earlier attachments.
    noted: &'static std::sync::Mutex<Vec<(String, String)>>,
}

const IMAGES: AttachmentKind = AttachmentKind {
    noun: "image",
    nouns: "images",
    heading: "Image",
    headings: "images",
    ability: "read images",
    hint: "Models marked \"reads images\" in the model picker can.",
    noted: &IMAGE_GAP_NOTED,
};

const AUDIO: AttachmentKind = AttachmentKind {
    noun: "audio clip",
    nouns: "audio clips",
    heading: "Audio",
    headings: "audio clips",
    ability: "take audio",
    hint: "No siGit Code Cloud or on-device model can; a model on an endpoint you \
           configure yourself can, if it accepts audio input.",
    noted: &AUDIO_GAP_NOTED,
};

/// Decide what happens to a prompt's attachments of one `kind` for the model
/// about to answer.
///
/// The editor can attach images and audio whatever model is selected, because
/// ACP fixes `promptCapabilities` for the whole connection. Returns the text
/// and attachments to send, plus a note for the user when something is being
/// left out:
///
/// - the model cannot take them and the prompt has some: they are dropped,
///   the user is told, and the model is told too, so it does not answer as if
///   it had seen them;
/// - the model cannot take them and the thread has some from before a model
///   switch (`earlier`): the user is told once per session and model.
fn attachments_for_turn<T>(
    mut user_text: String,
    attachments: Vec<T>,
    accepts: bool,
    model_name: &str,
    earlier: usize,
    session_id: &str,
    kind: &AttachmentKind,
) -> (String, Vec<T>, Option<String>) {
    if accepts {
        return (user_text, attachments, None);
    }

    let nouns = |count: usize| if count == 1 { kind.noun } else { kind.nouns };
    let ability = kind.ability;
    let hint = kind.hint;

    if !attachments.is_empty() {
        let count = attachments.len();
        if !user_text.is_empty() {
            user_text.push_str("\n\n");
        }
        user_text.push_str(&format!(
            "[The user attached {count} {}. This model cannot {ability}, so it was not \
             included. Say so if the request depends on it.]",
            nouns(count)
        ));
        let notice = format!(
            "> **{} not sent.** {model_name} cannot {ability}, so the {count} attached {} {} \
             left out of this message. {hint}",
            kind.heading,
            nouns(count),
            if count == 1 { "was" } else { "were" }
        );
        return (user_text, Vec::new(), Some(notice));
    }

    if earlier > 0 {
        let key = (session_id.to_string(), model_name.to_string());
        let mut noted = kind.noted.lock().unwrap_or_else(|e| e.into_inner());
        if !noted.contains(&key) {
            noted.push(key);
            let notice = format!(
                "> **Earlier {} are hidden.** {model_name} cannot {ability}, so the \
                 {earlier} {} attached earlier in this thread {} not sent to it. {hint}",
                kind.headings,
                nouns(earlier),
                if earlier == 1 { "is" } else { "are" }
            );
            return (user_text, attachments, Some(notice));
        }
    }
    (user_text, attachments, None)
}

/// [`attachments_for_turn`] for a prompt's images.
fn images_for_turn(
    user_text: String,
    images: Vec<ImageInput>,
    accepts_images: bool,
    model_name: &str,
    earlier_images: usize,
    session_id: &str,
) -> (String, Vec<ImageInput>, Option<String>) {
    attachments_for_turn(
        user_text,
        images,
        accepts_images,
        model_name,
        earlier_images,
        session_id,
        &IMAGES,
    )
}

/// [`attachments_for_turn`] for a prompt's audio clips.
fn audio_for_turn(
    user_text: String,
    audio: Vec<AudioInput>,
    accepts_audio: bool,
    model_name: &str,
    earlier_audio: usize,
    session_id: &str,
) -> (String, Vec<AudioInput>, Option<String>) {
    attachments_for_turn(
        user_text,
        audio,
        accepts_audio,
        model_name,
        earlier_audio,
        session_id,
        &AUDIO,
    )
}

/// The servers out of a session request's `mcpServers` that siGit Code can
/// connect to.
///
/// ACP requires every agent to connect to the stdio ones. Streamable HTTP is
/// optional and advertised through `mcpCapabilities.http` in
/// `handle_initialize`. SSE is not advertised (the MCP spec deprecated it), so
/// a client that sends one anyway is told in the log and the entry is skipped.
fn client_mcp_servers(servers: &[McpServer]) -> Vec<mcp::ClientServer> {
    servers
        .iter()
        .filter_map(|server| match server {
            McpServer::Stdio(stdio) => Some(mcp::ClientServer {
                name: stdio.name.clone(),
                transport: mcp::ClientTransport::Stdio {
                    command: stdio.command.to_string_lossy().into_owned(),
                    args: stdio.args.clone(),
                    env: stdio
                        .env
                        .iter()
                        .map(|var| (var.name.clone(), var.value.clone()))
                        .collect(),
                },
            }),
            McpServer::Http(http) => Some(mcp::ClientServer {
                name: http.name.clone(),
                transport: mcp::ClientTransport::Http {
                    url: http.url.clone(),
                    headers: http
                        .headers
                        .iter()
                        .map(|header| (header.name.clone(), header.value.clone()))
                        .collect(),
                },
            }),
            other => {
                log::warn!(
                    "ignoring an MCP server from the client with an unsupported transport: \
                     {other:?}"
                );
                None
            }
        })
        .collect()
}

/// Reject session roots that are not absolute paths.
///
/// ACP requires `cwd` and every `additionalDirectories` entry to be absolute.
/// A relative one would otherwise be resolved against wherever the editor
/// happened to spawn this process, which is not the project the user opened.
fn validate_session_roots(
    cwd: &std::path::Path,
    additional: &[PathBuf],
) -> agent_client_protocol::Result<()> {
    if !cwd.is_absolute() {
        return Err(agent_client_protocol::Error::new(
            ErrorCode::InvalidParams.into(),
            format!("cwd must be an absolute path, got {}", cwd.display()),
        ));
    }
    if let Some(relative) = additional.iter().find(|dir| !dir.is_absolute()) {
        return Err(agent_client_protocol::Error::new(
            ErrorCode::InvalidParams.into(),
            format!(
                "additionalDirectories entries must be absolute paths, got {}",
                relative.display()
            ),
        ));
    }
    Ok(())
}

/// The id of the one auth method `initialize` advertises.
const AUTH_METHOD_ID: &str = "sigit";

// ── ACP handler implementations ───────────────────────────────────────────────

impl SiGitAgent {
    async fn handle_initialize(
        &self,
        cx: &ConnectionTo<Client>,
        req: InitializeRequest,
    ) -> agent_client_protocol::Result<InitializeResponse> {
        log::info!("initialize");

        // A client that serves files from its buffers gets the file tools'
        // reads and writes (see `client_fs`). Only the connection is kept
        // here: asking the client for anything from this handler would
        // deadlock, and the tools ask from inside a spawned prompt turn.
        let fs = &req.client_capabilities.fs;
        if client_fs::disabled_by_env() {
            log::info!("client file system: off (SIGIT_CLIENT_FS)");
        } else {
            log::info!(
                "client file system: read={}, write={}",
                fs.read_text_file,
                fs.write_text_file
            );
            client_fs::register(
                Arc::new(AcpClientFs { cx: cx.clone() }),
                fs.read_text_file,
                fs.write_text_file,
            );
        }

        // Likewise a client with a terminal runs foreground commands in it,
        // so the user sees them live (see `client_terminal`).
        let terminal = req.client_capabilities.terminal;
        if client_terminal::disabled_by_env() {
            log::info!("client terminal: off (SIGIT_CLIENT_TERMINAL)");
        } else {
            log::info!("client terminal: {terminal}");
            client_terminal::register(Arc::new(AcpClientTerminal { cx: cx.clone() }), terminal);
        }

        tools::register_tool_progress(Arc::new(AcpToolProgress { cx: cx.clone() }));

        // URL-mode elicitation is where `authenticate` sends the user to sign
        // in. Form mode is never used: the spec forbids collecting
        // credentials in a form, and nothing else here asks the user for
        // structured input.
        let elicit_url = req
            .client_capabilities
            .elicitation
            .as_ref()
            .is_some_and(|caps| caps.url.is_some());
        log::info!("elicitation: url={elicit_url}");
        CLIENT_ELICITATION_URL.store(elicit_url, Ordering::Relaxed);

        // A client that renders boolean config options gets the Inference
        // switch as a toggle; the rest keep the two-value select.
        let boolean_options = req
            .client_capabilities
            .session
            .as_ref()
            .and_then(|session| session.config_options.as_ref())
            .and_then(|config_options| config_options.boolean.as_ref())
            .is_some();
        log::info!("boolean config options: {boolean_options}");
        CLIENT_BOOLEAN_CONFIG_OPTIONS.store(boolean_options, Ordering::Relaxed);

        // Agent-handled auth method. We don't use `AuthMethod::Terminal`: editors
        // like Zed advertise terminal-auth capability but don't actually spawn the
        // login terminal for *custom* ACP agents, so the button is a silent no-op.
        // With an Agent method, clicking calls `authenticate`, which opens the
        // browser and finishes the sign-in itself.
        let auth_methods = vec![AuthMethod::Agent(
            AuthMethodAgent::new(AUTH_METHOD_ID, "Sign in to siGit Code")
                .description("Opens sigit.si in your browser to authorize this device."),
        )];

        Ok(InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(
                Implementation::new("sigit", env!("CARGO_PKG_VERSION"))
                    .title("siGit Code - AI Coding Agent"),
            )
            .auth_methods(auth_methods)
            .agent_capabilities(
                AgentCapabilities::default()
                    .load_session(true)
                    // Gates the editor's sign out button. Without it the
                    // only way out of an account is typing `/logout`.
                    .auth(AgentAuthCapabilities::new().logout(LogoutCapabilities::new()))
                    // Lets the editor attach images to a prompt. The capability is fixed
                    // for the connection while the model is not, so a prompt that
                    // brings an image to a model that cannot read one is answered with
                    // a note instead (see `images_for_turn`).
                    //
                    // Embedded context lets the client inline a resource's
                    // contents, e.g. an `@file` mention with unsaved edits.
                    // Without it a client sends only a `resource_link`, and
                    // sigit reads the file from disk.
                    //
                    // Audio works the way images do. No cloud tier or on-device
                    // model takes it today, so in practice only a model on the
                    // user's own endpoint receives it (see `audio_for_turn`).
                    .prompt_capabilities(
                        PromptCapabilities::new()
                            .image(true)
                            .audio(true)
                            .embedded_context(true),
                    )
                    // Clients only pass HTTP MCP servers in `mcpServers` to an
                    // agent that says it can reach them. SSE stays off: the
                    // MCP spec deprecated that transport.
                    .mcp_capabilities(McpCapabilities::new().http(true))
                    .session_capabilities(
                        SessionCapabilities::new()
                            .fork(SessionForkCapabilities::new())
                            // Durable sessions (`session_store`) are what makes
                            // listing meaningful: without this the editor's
                            // "Import Threads" picker reports that the agent
                            // doesn't support ACP's session/list capability.
                            .list(SessionListCapabilities::new())
                            // Without this, a client that has several directories
                            // open never sends the extra ones: Zed drops every root
                            // but the first and tells the user the agent has no
                            // multi-root support. See `workspace.rs`.
                            .additional_directories(SessionAdditionalDirectoriesCapabilities::new())
                            // Reconnect to a thread the client still has on
                            // screen, without the replay `session/load` sends.
                            .resume(SessionResumeCapabilities::new())
                            // Lets the client say a thread is gone, so its
                            // state does not sit here until the process exits.
                            .close(SessionCloseCapabilities::new())
                            // Without this, a thread the user removes in the
                            // editor stays on disk and comes back in "Import
                            // Threads".
                            .delete(SessionDeleteCapabilities::new()),
                    ),
            )
            .meta(initialize_meta()))
    }

    /// ACP `authenticate`. Runs in a spawned task: with URL-mode elicitation
    /// it waits on the client's answer, which the dispatch loop has to be free
    /// to deliver. `request_id` is the request's own id, which scopes that
    /// elicitation, since no session exists yet.
    async fn handle_authenticate(
        &self,
        cx: &ConnectionTo<Client>,
        request_id: RequestId,
        req: AuthenticateRequest,
    ) -> agent_client_protocol::Result<AuthenticateResponse> {
        log::info!("authenticate: method={}", req.method_id.0);

        if req.method_id.0.as_ref() != AUTH_METHOD_ID {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::InvalidParams.into(),
                format!(
                    "unknown auth method {}; the only one offered is {AUTH_METHOD_ID}",
                    req.method_id.0
                ),
            ));
        }

        // `authenticate` is the user asking to sign in, so it always runs the
        // browser flow, even with a valid session stored: that is how they
        // switch accounts. There is no way to collect a password here (the
        // spec forbids asking for credentials in a form) and no way to take a
        // pasted code back, so this is the loopback variant or nothing: the
        // editor gets an error naming the terminal command that
        // does work without a listener.
        let flow = browser_auth::begin();
        if !flow.is_loopback() {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::InternalError.into(),
                "Could not open a local port to receive the sign-in. \
                 Run `sigit login` in a terminal instead."
                    .to_string(),
            ));
        }

        let outcome = if CLIENT_ELICITATION_URL.load(Ordering::Relaxed) {
            sign_in_via_client(cx, request_id, flow).await
        } else {
            log::info!("authenticate: opening browser at {}", flow.authorize_url());
            if !browser_auth::open_browser(flow.authorize_url()) {
                log::warn!("authenticate: no browser could be launched");
            }
            browser_auth::complete_loopback(flow).await
        };

        match outcome {
            Ok(email) => {
                log::info!("authenticate: signed in as {email}");
                mcp::refresh_session_auth().await;
                Ok(AuthenticateResponse::default())
            }
            Err(reason) => Err(agent_client_protocol::Error::new(
                ErrorCode::InternalError.into(),
                format!(
                    "Sign-in did not complete ({reason}). \
                     Try again, or create an account at https://sigit.si."
                ),
            )),
        }
    }

    /// ACP `logout`, the editor's sign out button. It names no session: the
    /// account belongs to the process, so every open thread is signed out.
    async fn handle_logout(
        &self,
        cx: &ConnectionTo<Client>,
        _req: LogoutRequest,
    ) -> agent_client_protocol::Result<LogoutResponse> {
        let message = self.sign_out(cx).await;
        log::info!("logout: {message}");
        Ok(LogoutResponse::new())
    }

    /// Clear the account session, move every thread off the cloud tiers, and
    /// push a fresh picker to each thread whose model changed. Returns the
    /// message to show. Shared by ACP `logout` and the `/logout` command.
    async fn sign_out(&self, cx: &ConnectionTo<Client>) -> String {
        let message = account::end_session().await;
        mcp::refresh_session_auth().await;
        let local = default_local_model_config();
        for key in self.leave_cloud(&local).await {
            let config_options = build_config_options(&local, &key);
            self.send_tool_call_update(
                cx,
                SessionId::new(key),
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
            )
            .ok();
        }
        message
    }

    /// Put every session that was on a siGit Code Cloud tier on `local`
    /// instead, and return their ids. The token is gone, so the tiers cannot
    /// serve them.
    ///
    /// Parked sessions are moved along with the live one. Left on a tier, a
    /// parked thread would fail to restore it on its next prompt and run on
    /// whatever model the previous thread left live.
    async fn leave_cloud(&self, local: &ModelConfig) -> Vec<String> {
        let on_cloud = |model_id: &str| model_id.starts_with("sigit-cloud:");

        // Collected before the live backend moves: `reset_to_local_backend`
        // records the live session's new model, which would hide it here.
        let mut moved = Vec::new();
        for (key, state) in self.sessions.lock().unwrap().iter_mut() {
            if on_cloud(&state.model_id) {
                state.model_id = local.model_id.clone();
                moved.push(key.clone());
            }
        }

        let live_on_cloud = on_cloud(&self.current_model.lock().unwrap().model_id);
        if live_on_cloud {
            *self.current_model.lock().unwrap() = local.clone();
            self.reset_to_local_backend().await;
        }

        // A new thread opened in cloud mode would ask for the default tier.
        if live_on_cloud || !moved.is_empty() || !settings::local_inference_enabled() {
            let _ = settings::set_local_inference(true);
        }
        moved
    }

    /// Build the state for a session request: its primary `cwd` plus the extra
    /// roots worth keeping (see `workspace::set_additional_roots`).
    fn session_state(&self, cwd: &std::path::Path, additional: &[PathBuf]) -> SessionState {
        let current_model = self.current_model.lock().unwrap().model_id.clone();
        let model_id =
            if !settings::local_inference_enabled() && provider::active_provider().is_none() {
                format!("sigit-cloud:{}", provider::DEFAULT_CLOUD_TIER)
            } else {
                current_model
            };
        SessionState {
            cwd: cwd.to_path_buf(),
            additional_roots: workspace::filter_additional_roots(cwd, additional),
            model_id,
            conversation: Vec::new(),
            mcp_servers: mcp::SessionServers::default(),
            remote: None,
        }
    }

    /// Take the lock that orders requests on one session (see `session_locks`).
    async fn lock_session(self: &Arc<Self>, session_id: &SessionId) -> SessionGuard {
        let key = session_id.to_string();
        let lock = Arc::clone(
            self.session_locks
                .lock()
                .unwrap()
                .entry(key.clone())
                .or_default(),
        );
        SessionGuard {
            guard: lock.lock_owned().await,
            agent: Arc::clone(self),
            key,
        }
    }

    /// Keep the active session's parked metadata in step with a successful
    /// model/backend switch. Its conversation remains stale while active.
    fn record_active_model(&self) {
        let Some(active) = self.active_session.lock().unwrap().clone() else {
            return;
        };
        let model_id = self.current_model.lock().unwrap().model_id.clone();
        if let Some(state) = self.sessions.lock().unwrap().get_mut(&active) {
            state.model_id = model_id;
        }
    }

    /// Move the live conversation into the state of the session that owns it,
    /// so installing another session can't lose or leak it. An HTTP backend
    /// goes with it: the session may be waiting on that backend right now, and
    /// its next request has to find the same one.
    async fn park_active_session(&self) {
        let Some(active) = self.active_session.lock().unwrap().clone() else {
            return;
        };
        let live = self.backend.lock().await.clone();
        let snapshot = live.history_snapshot().await;
        let remote = live.is_remote().then(|| RemoteBackend {
            backend: live,
            model: self.current_model.lock().unwrap().clone(),
        });
        if let Some(state) = self.sessions.lock().unwrap().get_mut(&active) {
            state.conversation = backend::carryover_history(snapshot);
            state.remote = remote;
        }
    }

    /// Register `state` under `session_id` and make it the live session.
    ///
    /// Used by the session entry points (new/load/fork). The outgoing session
    /// is parked first, and the Local Inference routing runs last, so a cloud
    /// backend installed here starts from this session's conversation and
    /// system prompt and nobody else's. Reopening an existing id deliberately
    /// replaces its parked state (notably `session/load`); every caller holds
    /// `workspace_lock`, so parking and replacement cannot race another
    /// session being installed.
    async fn open_session(&self, session_id: &SessionId, state: SessionState) {
        self.park_active_session().await;
        self.open_parked_session(session_id, state).await;
    }

    /// Install a new session after the caller has already parked the live one.
    /// Fork needs this split so it can read an up-to-date source state without
    /// making `open_session` snapshot the same live backend a second time.
    async fn open_parked_session(&self, session_id: &SessionId, state: SessionState) {
        let key = session_id.to_string();
        self.sessions
            .lock()
            .unwrap()
            .insert(key.clone(), state.clone());
        self.install_session(&key, state).await;

        // Honor the persisted Local Inference toggle (off + signed in → cloud).
        self.restore_session_model(&key).await;
    }

    /// Make `session_id` the live session before one of its requests runs.
    ///
    /// A no-op when it already is. Otherwise the live session is parked and
    /// this one's roots and conversation are installed in its place. An id this
    /// process has never seen (the editor kept a thread open across a sigit
    /// restart) is rebuilt from the session store when it can be.
    async fn activate_session(&self, session_id: &SessionId) -> agent_client_protocol::Result<()> {
        let key = session_id.to_string();
        if self.active_session.lock().unwrap().as_deref() == Some(key.as_str()) {
            return Ok(());
        }

        let Some(state) = self.sessions.lock().unwrap().get(&key).cloned() else {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::ResourceNotFound.into(),
                format!(
                    "unknown session {key}; create it with session/new or restore it with session/load"
                ),
            ));
        };

        log::info!(
            "session({key}): activating (cwd={}, {} extra root(s), {} message(s))",
            state.cwd.display(),
            state.additional_roots.len(),
            state.conversation.len()
        );
        self.park_active_session().await;
        self.install_session(&key, state).await;
        self.restore_session_model(&key).await;
        Ok(())
    }

    /// Take `workspace_lock` back after a turn gave it up, and make the turn's
    /// session the installed one again if another was installed meanwhile.
    ///
    /// A turn whose session cannot be reinstalled is cancelled: whatever it ran
    /// next would run in another session's directory and roots. The turn holds
    /// its session's lock, which `session/close` waits for, so nothing takes
    /// the session away today. The turn does not rely on that.
    async fn resume_workspace(
        &self,
        workspace: &mut WorkspaceHold,
        session_id: &SessionId,
        cancellation: &PromptCancellation,
    ) {
        if workspace.reacquire().await
            && let Err(error) = self.reinstall_for_tools(session_id).await
        {
            log::warn!(
                "session({session_id}): could not reinstall mid-turn, cancelling the turn: {}",
                error.message
            );
            cancellation.cancelled.store(true, Ordering::Release);
            cancellation.notify.notify_one();
        }
    }

    /// Make `session_id` the live session and check that its directory is still
    /// there. Tools resolve relative paths against the process directory, and
    /// `install_session` leaves that alone when the session's `cwd` is gone, so
    /// a prompt or a tool run on such a session would act in the previous
    /// session's directory. Load, resume and fork do not call this: they
    /// succeed for a deleted project so a client can still show its history.
    async fn reinstall_for_tools(
        &self,
        session_id: &SessionId,
    ) -> agent_client_protocol::Result<()> {
        self.activate_session(session_id).await?;
        let cwd = self.session_cwd.lock().unwrap().clone();
        match cwd {
            Some(cwd) if !cwd.is_dir() => Err(agent_client_protocol::Error::new(
                ErrorCode::ResourceNotFound.into(),
                format!(
                    "the working directory of session {session_id} no longer exists: {}",
                    cwd.display()
                ),
            )),
            _ => Ok(()),
        }
    }

    /// Point the process at `state`'s roots and load its conversation.
    ///
    /// The process follows `cwd` because tool calls may use relative paths; the
    /// extra roots go to `workspace`, where project-local discovery reads them.
    /// Background tasks are scoped to the live session too (see
    /// `tools::set_active_session`).
    async fn install_session(&self, key: &str, state: SessionState) {
        let SessionState {
            cwd,
            additional_roots,
            model_id,
            conversation,
            mcp_servers,
            remote,
        } = state;

        if let Ok(mut guard) = self.session_cwd.lock() {
            *guard = Some(cwd.clone());
        }
        workspace::replace_additional_roots(additional_roots.clone());
        mcp::set_session_servers(mcp_servers);
        if !cwd.is_dir() {
            log::warn!(
                "session({key}): cwd {} no longer exists, prompts and tools on it will fail",
                cwd.display()
            );
        } else if let Err(err) = std::env::set_current_dir(&cwd) {
            log::warn!("could not set cwd to {}: {err}", cwd.display());
        }
        *self.active_session.lock().unwrap() = Some(key.to_string());
        tools::set_active_session(Some(key));
        if let Some(parked) = self.sessions.lock().unwrap().get_mut(key) {
            parked.remote = None;
        }

        // A session that already has its own HTTP backend goes back onto it
        // untouched. Its conversation lives there and may be mid-turn, so it
        // is not reseeded from the parked copy. The engine still gets this
        // session's context, for a later switch to an on-device model.
        if let Some(RemoteBackend { backend, model }) = remote
            && model.model_id == model_id
        {
            self.seed_engine_context(&session_context_message(&cwd, &additional_roots))
                .await;
            *self.backend.lock().await = backend;
            *self.current_model.lock().unwrap() = model;
            return;
        }

        // Otherwise the session starts from its parked conversation. The live
        // HTTP backend belongs to whichever session was installed before, and
        // that session may still be waiting on it, so this one gets a backend
        // of its own for the same endpoint.
        let fresh = self.backend.lock().await.fresh();
        if let Some(fresh) = fresh {
            *self.backend.lock().await = fresh;
        }
        self.seed_conversation(&cwd, &additional_roots, conversation)
            .await;
    }

    /// Reset the on-device engine's conversation to just `context`.
    async fn seed_engine_context(&self, context: &str) {
        self.engine.clear_history().await;
        self.engine.push_system(context.to_string()).await;
    }

    /// Restore the active session's model/backend after its conversation has
    /// been installed on the currently live backend. Model switches carry that
    /// freshly installed conversation across to the target backend.
    async fn restore_session_model(&self, key: &str) {
        // Explicit OpenAI-compatible provider overrides are process-wide and
        // intentionally take precedence over the editor's model picker.
        if provider::active_provider().is_some() {
            return;
        }

        let Some(target) = self
            .sessions
            .lock()
            .unwrap()
            .get(key)
            .map(|state| state.model_id.clone())
        else {
            return;
        };
        let current = self.current_model.lock().unwrap().model_id.clone();
        if current == target {
            return;
        }

        if let Some(tier) = target.strip_prefix("sigit-cloud:") {
            if self.switch_to_cloud_tier(tier).await.is_none() {
                log::warn!(
                    "session({key}): cannot restore cloud model without a signed-in account"
                );
            }
            return;
        }

        match self.switch_model_by_id(&target).await {
            Ok(_) => {
                self.reset_to_local_backend().await;
                let _ = settings::set_local_inference(true);
            }
            Err(error) => {
                log::warn!("session({key}): could not restore model {target}: {error}");
            }
        }
    }

    /// Replace the conversation on the engine and the active backend with
    /// `conversation`, under system context naming `cwd` and `additional_roots`.
    ///
    /// Both are seeded even when only one serves inference: switching between
    /// on-device and cloud carries the conversation across and keeps the target's
    /// own system messages, so each has to name the live session's project.
    async fn seed_conversation(
        &self,
        cwd: &std::path::Path,
        additional_roots: &[PathBuf],
        conversation: Vec<serde_json::Value>,
    ) {
        let context = session_context_message(cwd, additional_roots);
        let backend = self.backend.lock().await.clone();

        if backend.is_remote() {
            self.seed_engine_context(&context).await;
        }

        let system_prompt = if backend.is_remote() {
            remote_system_prompt(&context)
        } else {
            context
        };
        let mut history = vec![serde_json::json!({ "role": "system", "content": system_prompt })];
        history.extend(conversation);
        backend.restore_history(history).await;
    }

    /// Save a session's history plus the sidecar that says where it ran.
    ///
    /// The sidecar is written here rather than at session start so a thread the
    /// user never spoke in doesn't leave one behind, and so a listed session
    /// always has history to import. Only the directory the client named on the
    /// session request is recorded — never the process cwd, which a later
    /// session in the same process may have moved: a thread listed under the
    /// wrong project is worse than one that isn't listed at all.
    ///
    /// Each save is also reported to the client in a `session_info_update`, so
    /// the thread's title and `updatedAt` reach the editor's sidebar without
    /// waiting for the next `session/list`.
    async fn persist_session(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        snapshot: &[serde_json::Value],
    ) {
        let key = session_id.to_string();
        if let Err(error) = session_store::save(&key, snapshot) {
            log::warn!("session({session_id}) save failed: {error}");
            return;
        }
        self.send_session_info(cx, session_id, snapshot);
        let state = self.sessions.lock().unwrap().get(&key).cloned();
        match state {
            Some(state) => session_store::save_meta(
                &key,
                &state.cwd,
                &state.additional_roots,
                Some(&state.model_id),
            ),
            None => log::warn!(
                "session({session_id}) has no recorded cwd — saved, but it won't be listed"
            ),
        }
    }

    /// Tell the client a session was just saved: always a fresh `updatedAt`,
    /// and the title only when it differs from the one last sent. The update
    /// names no `sessionId`, `cwd` or `additionalDirectories`; the spec keeps
    /// those out of it.
    fn send_session_info(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        snapshot: &[serde_json::Value],
    ) {
        let key = session_id.to_string();
        let mut update = SessionInfoUpdate::new();
        if let Some(modified) = session_store::modified(&key) {
            update = update.updated_at(session_store::iso8601(modified));
        }
        if let Some(title) = session_store::history_title(snapshot) {
            let mut announced = self.announced_titles.lock().unwrap();
            if announced.get(&key) != Some(&title) {
                announced.insert(key, title.clone());
                update = update.title(title);
            }
        }
        cx.send_notification(SessionNotification::new(
            session_id.clone(),
            SessionUpdate::SessionInfoUpdate(update),
        ))
        .ok();
    }

    /// ACP `session/list`: the saved threads an editor can reopen.
    ///
    /// Only sessions with a recorded working directory qualify — `SessionInfo`
    /// must carry an absolute `cwd`, and the request may filter on it. Threads
    /// saved before sidecars existed have none and are skipped; they still load
    /// by id. Everything is returned in one page, so there is no cursor.
    async fn handle_list_sessions(
        &self,
        args: ListSessionsRequest,
    ) -> agent_client_protocol::Result<ListSessionsResponse> {
        if let Some(cwd) = args.cwd.as_ref()
            && !cwd.is_absolute()
        {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::InvalidParams.into(),
                format!("cwd must be an absolute path, got {}", cwd.display()),
            ));
        }
        // A cursor is one this agent handed out. Anything else is a client
        // error, not a reason to start again from the first page.
        let cursor = match args.cursor.as_deref() {
            Some(cursor) => Some(SessionListCursor::decode(cursor).ok_or_else(|| {
                agent_client_protocol::Error::new(
                    ErrorCode::InvalidParams.into(),
                    "cursor is not one this agent returned from session/list",
                )
            })?),
            None => None,
        };
        let filter = args.cwd.clone();
        let entries: Vec<session_store::SessionEntry> = session_store::list()
            .into_iter()
            .filter(|entry| entry.message_count > 0)
            .filter(|entry| match (&entry.cwd, &filter) {
                (None, _) => false,
                (Some(cwd), Some(filter)) => same_dir(cwd, filter),
                (Some(_), None) => true,
            })
            .collect();
        let (page, next_cursor) =
            session_list_page(entries, cursor.as_ref(), SESSION_LIST_PAGE_SIZE);
        let sessions: Vec<SessionInfo> = page
            .into_iter()
            .filter_map(|entry| {
                Some(
                    SessionInfo::new(SessionId::new(entry.id), entry.cwd?)
                        .additional_directories(entry.additional_directories)
                        .title(entry.title)
                        .updated_at(session_store::iso8601(entry.modified)),
                )
            })
            .collect();

        log::info!(
            "list_sessions: {} session(s){}{}",
            sessions.len(),
            args.cwd
                .as_ref()
                .map(|cwd| format!(" for cwd={}", cwd.display()))
                .unwrap_or_default(),
            if next_cursor.is_some() {
                ", more to come"
            } else {
                ""
            }
        );

        Ok(ListSessionsResponse::new(sessions).next_cursor(next_cursor))
    }

    async fn handle_load_session(
        &self,
        cx: &ConnectionTo<Client>,
        args: LoadSessionRequest,
    ) -> agent_client_protocol::Result<LoadSessionResponse> {
        let config_options = self
            .restore_session(
                cx,
                RestoreKind::Load,
                &args.session_id,
                &args.cwd,
                &args.additional_directories,
                &args.mcp_servers,
            )
            .await?;
        Ok(LoadSessionResponse::new()
            .config_options(config_options)
            .modes(build_session_modes(&args.session_id.to_string())))
    }

    /// ACP `session/resume`: `session/load` without the replay.
    ///
    /// The client still has the thread on screen (the agent restarted under
    /// it, say) and only needs the model to remember it. The spec forbids
    /// sending the history back as `session/update` here.
    async fn handle_resume_session(
        &self,
        cx: &ConnectionTo<Client>,
        args: ResumeSessionRequest,
    ) -> agent_client_protocol::Result<ResumeSessionResponse> {
        let config_options = self
            .restore_session(
                cx,
                RestoreKind::Resume,
                &args.session_id,
                &args.cwd,
                &args.additional_directories,
                &args.mcp_servers,
            )
            .await?;
        Ok(ResumeSessionResponse::new()
            .config_options(config_options)
            .modes(build_session_modes(&args.session_id.to_string())))
    }

    /// Bring a saved session back as the live one, for `session/load` and
    /// `session/resume`. The two differ only in whether the conversation is
    /// replayed to the client.
    async fn restore_session(
        &self,
        cx: &ConnectionTo<Client>,
        kind: RestoreKind,
        session_id: &SessionId,
        cwd: &std::path::Path,
        additional_directories: &[PathBuf],
        mcp_servers: &[McpServer],
    ) -> agent_client_protocol::Result<Vec<SessionConfigOption>> {
        validate_session_roots(cwd, additional_directories)?;

        let method = kind.method();
        log::info!(
            "{method}: id={session_id}, cwd={}, additional_directories={:?}",
            cwd.display(),
            additional_directories
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
        );

        let session_key = session_id.to_string();

        // The saved copy is the thread; failing that, this process may still
        // hold one nobody has spoken in yet (nothing is written until a turn
        // completes). An id found in neither place names no session, and
        // answering with an empty one would hand the client a blank thread it
        // cannot tell from a restored one. Parking first makes the in-memory
        // copy current when the id being restored is the live session.
        self.park_active_session().await;
        let in_memory = self
            .sessions
            .lock()
            .unwrap()
            .get(&session_key)
            .map(|state| state.conversation.clone());
        let Some(history) = session_store::load(&session_key).or(in_memory) else {
            log::warn!("{method}: no session {session_key}");
            return Err(agent_client_protocol::Error::new(
                ErrorCode::ResourceNotFound.into(),
                format!("session {session_key} not found"),
            ));
        };

        let mut state = self.session_state(cwd, additional_directories);
        if let Some(model_id) = session_store::list()
            .into_iter()
            .find(|entry| entry.id == session_key)
            .and_then(|entry| entry.model_id)
        {
            state.model_id = model_id;
        }

        // A session boundary: grants and plan mode from the previous life of
        // this session id must not carry over. Other sessions keep theirs; the
        // editor may still have them open.
        permissions::reset_session(&session_key);

        // Restore the conversation. The saved system messages are dropped;
        // they are rebuilt from the roots the editor sent now, which may differ
        // from last time.
        let restored = history.len();

        // On a load the client draws the reopened thread from these
        // notifications alone. On a resume it already has the thread.
        let mut replayed = 0;
        if kind == RestoreKind::Load {
            let updates = history_replay_updates(&history);
            replayed = updates.len();
            for update in updates {
                cx.send_notification(SessionNotification::new(session_id.clone(), update))
                    .ok();
            }
        }

        state.conversation = backend::carryover_history(history);
        state.mcp_servers = mcp::connect_session_servers(client_mcp_servers(mcp_servers)).await;
        log::info!(
            "{method}: restored {restored} message(s), replayed {replayed} update(s) for {session_id}"
        );

        self.open_parked_session(session_id, state).await;

        let config_options = {
            let guard = self.current_model.lock().unwrap();
            build_config_options(&guard, &session_key)
        };

        self.advertise_commands(cx, session_id.clone());

        // Run SessionStart hooks
        let hook_settings = settings::load().hooks;
        if hook_settings.has_hooks() {
            hooks::run_session_start_hooks(&hook_settings, cwd, &session_key);
        }

        Ok(config_options)
    }

    /// ACP `session/close`: the client is done with a thread.
    ///
    /// Drops everything this process holds for it: the parked state (and with
    /// it the MCP servers the client named), its permission grants and plan
    /// mode, its todo list, and the background commands it started. The saved
    /// history stays, so the thread still lists and reopens. The caller has
    /// already signalled the session's running turn (see `begin_close`) and
    /// holds the session's lock and `workspace_lock`, so that turn has ended by
    /// the time this runs.
    ///
    /// An id this process does not hold is answered with success. The spec
    /// allows an error there, but the client wants the session gone and it is.
    async fn handle_close_session(
        &self,
        args: CloseSessionRequest,
    ) -> agent_client_protocol::Result<CloseSessionResponse> {
        let key = args.session_id.to_string();
        let known = self.sessions.lock().unwrap().remove(&key).is_some();

        let was_live = {
            let mut active = self.active_session.lock().unwrap();
            let was_live = active.as_deref() == Some(key.as_str());
            if was_live {
                *active = None;
            }
            was_live
        };
        if was_live {
            // Nothing owns the live conversation or roots any more. Clearing
            // them here means the next session to open cannot inherit them,
            // and lets go of the last handle on this session's MCP servers.
            *self.session_cwd.lock().unwrap() = None;
            tools::set_active_session(None);
            workspace::replace_additional_roots(Vec::new());
            mcp::set_session_servers(mcp::SessionServers::default());
            self.engine.clear_history().await;
            let backend = self.backend.lock().await.clone();
            backend.restore_history(Vec::new()).await;
        }

        permissions::reset_session(&key);
        self.announced_titles.lock().unwrap().remove(&key);
        let killed = tools::kill_session_tasks(&key);
        tools::forget_abort(&key);
        // The plan is the conversation's, so it goes with the conversation:
        // an id that comes back later starts with an empty panel rather than
        // the previous life's list.
        tools::clear_todos(&key);
        self.closing_sessions.lock().unwrap().remove(&key);

        log::info!(
            "close_session: id={key} (known={known}, live={was_live}, {killed} background task(s) stopped)"
        );
        Ok(CloseSessionResponse::new())
    }

    /// ACP `session/delete`: the user removed a thread in the editor.
    ///
    /// A live thread is closed first, exactly as `session/close` would (the
    /// caller has run `begin_close` and holds the same locks), so its turn,
    /// permission grants and background commands go with it. Then the saved
    /// history and its sidecar are removed, which is what takes the thread out
    /// of `session/list`. Deleting an id that was never saved, or is already
    /// gone, succeeds quietly.
    async fn handle_delete_session(
        &self,
        args: DeleteSessionRequest,
    ) -> agent_client_protocol::Result<DeleteSessionResponse> {
        let key = args.session_id.to_string();
        self.handle_close_session(CloseSessionRequest::new(args.session_id))
            .await?;
        session_store::delete(&key);
        log::info!("delete_session: id={key}");
        Ok(DeleteSessionResponse::new())
    }

    /// First half of `session/close`, run before waiting for any lock.
    ///
    /// The turn to cancel is the one holding the session's lock, so the signal has to
    /// go out first. Marking the session as closing covers the other case: a
    /// prompt for it that is still queued behind another thread's turn has
    /// registered nothing to cancel yet, and `handle_prompt` turns it away
    /// when it reaches the front.
    fn begin_close(&self, session_id: &SessionId) {
        let key = session_id.to_string();
        self.closing_sessions.lock().unwrap().insert(key.clone());
        if let Some(cancellation) = self.prompt_cancellations.lock().unwrap().get(&key).cloned() {
            cancellation.cancelled.store(true, Ordering::Release);
            cancellation.notify.notify_one();
        }
        tools::abort_session_tools(&key);
    }

    async fn handle_fork_session(
        &self,
        cx: &ConnectionTo<Client>,
        args: ForkSessionRequest,
    ) -> agent_client_protocol::Result<ForkSessionResponse> {
        validate_session_roots(&args.cwd, &args.additional_directories)?;

        let new_id = SessionId::new(uuid::Uuid::new_v4().to_string());
        log::info!(
            "fork_session: from={} new={new_id}, cwd={}, additional_directories={:?}",
            args.session_id,
            args.cwd.display(),
            args.additional_directories
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
        );

        // The fork continues the source thread's conversation under the roots
        // it was forked into. Permission grants and plan mode stay behind: the
        // new id has none. The source's conversation is current only after
        // parking when the source is the live session.
        self.park_active_session().await;
        let source_key = args.session_id.to_string();
        let source_state = self.sessions.lock().unwrap().get(&source_key).cloned();
        let mut state = self.session_state(&args.cwd, &args.additional_directories);
        if let Some(source) = source_state {
            state.conversation = source.conversation;
            state.model_id = source.model_id;
        } else {
            state.conversation = session_store::load(&source_key)
                .map(backend::carryover_history)
                .unwrap_or_default();
            if let Some(model_id) = session_store::list()
                .into_iter()
                .find(|entry| entry.id == source_key)
                .and_then(|entry| entry.model_id)
            {
                state.model_id = model_id;
            }
        }
        // A fork gets the servers named on its own request, not the source's.
        state.mcp_servers =
            mcp::connect_session_servers(client_mcp_servers(&args.mcp_servers)).await;
        let copied = state.conversation.len();
        let updates = history_replay_updates(&state.conversation);
        let replayed = updates.len();
        for update in updates {
            cx.send_notification(SessionNotification::new(new_id.clone(), update))
                .ok();
        }
        self.open_parked_session(&new_id, state).await;
        log::info!(
            "fork_session: copied {copied} message(s), replayed {replayed} update(s) for {new_id}"
        );

        let config_options = {
            let guard = self.current_model.lock().unwrap();
            build_config_options(&guard, &new_id.to_string())
        };

        // The command list is advertised by the dispatcher, after this
        // response is written. See the `ForkSessionRequest` handler.

        // Run SessionStart hooks
        let hook_settings = settings::load().hooks;
        if hook_settings.has_hooks() {
            hooks::run_session_start_hooks(&hook_settings, &args.cwd, &new_id.to_string());
        }

        let modes = build_session_modes(&new_id.to_string());
        Ok(ForkSessionResponse::new(new_id)
            .config_options(config_options)
            .modes(modes))
    }

    async fn handle_new_session(
        &self,
        args: NewSessionRequest,
    ) -> agent_client_protocol::Result<NewSessionResponse> {
        validate_session_roots(&args.cwd, &args.additional_directories)?;

        let session_id = SessionId::new(uuid::Uuid::new_v4().to_string());
        log::info!(
            "new_session: id={session_id}, cwd={}, additional_directories={:?}",
            args.cwd.display(),
            args.additional_directories
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
        );

        let mut state = self.session_state(&args.cwd, &args.additional_directories);
        state.mcp_servers =
            mcp::connect_session_servers(client_mcp_servers(&args.mcp_servers)).await;
        self.open_session(&session_id, state).await;

        let config_options = {
            let guard = self.current_model.lock().unwrap();
            build_config_options(&guard, &session_id.to_string())
        };

        // The command list is advertised by the dispatcher, after this
        // response is written. See the `NewSessionRequest` handler.

        // Run SessionStart hooks
        let hook_settings = settings::load().hooks;
        if hook_settings.has_hooks() {
            hooks::run_session_start_hooks(&hook_settings, &args.cwd, &session_id.to_string());
        }

        let modes = build_session_modes(&session_id.to_string());
        Ok(NewSessionResponse::new(session_id)
            .config_options(config_options)
            .modes(modes))
    }

    async fn handle_prompt(
        &self,
        cx: &ConnectionTo<Client>,
        args: PromptRequest,
    ) -> agent_client_protocol::Result<PromptResponse> {
        let session_id = args.session_id.clone();

        // `session/close` arrived while this prompt was waiting its turn.
        // Closing cancels the session's work, and this is part of it.
        if self
            .closing_sessions
            .lock()
            .unwrap()
            .contains(&session_id.to_string())
        {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }

        // Registered before anything that can wait, so a `session/cancel` that
        // lands while this turn is still queued on the workspace, switching
        // sessions or loading a model is seen. The session lock is held, so the
        // slot can only be this turn's. The guard clears it on every return.
        let cancellation = Arc::new(PromptCancellation::default());
        tools::reset_abort(&session_id.to_string());
        self.prompt_cancellations
            .lock()
            .unwrap()
            .insert(session_id.to_string(), Arc::clone(&cancellation));
        let _registration = PromptRegistration {
            agent: self,
            session_id: session_id.clone(),
            cancellation: Arc::clone(&cancellation),
        };

        // Everything below (slash commands included) acts on the live session,
        // so it has to be this one. Resource links are read relative to its cwd.
        let mut workspace = WorkspaceHold::acquire(&self.workspace_lock).await;
        if cancellation.cancelled.load(Ordering::Acquire) {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }
        self.reinstall_for_tools(&session_id).await?;
        self.connect_remote_if_cloud_only().await;
        if cancellation.cancelled.load(Ordering::Acquire) {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }

        // log every block so we can debug @ references and file context
        for (i, block) in args.prompt.iter().enumerate() {
            match block {
                ContentBlock::Text(t) => {
                    log::info!(
                        "prompt({}) block[{}]: Text({} chars) = \"{}\"",
                        session_id,
                        i,
                        t.text.len(),
                        t.text.chars().take(200).collect::<String>()
                    );
                }
                ContentBlock::Resource(embedded) => {
                    log::info!(
                        "prompt({}) block[{}]: EmbeddedResource = {:?}",
                        session_id,
                        i,
                        match &embedded.resource {
                            EmbeddedResourceResource::TextResourceContents(t) =>
                                format!("TextResource(uri={}, {} chars)", t.uri, t.text.len()),
                            EmbeddedResourceResource::BlobResourceContents(b) =>
                                format!("BlobResource(uri={})", b.uri),
                            _ => "Unknown".to_string(),
                        }
                    );
                }
                ContentBlock::ResourceLink(link) => {
                    log::info!(
                        "prompt({}) block[{}]: ResourceLink(name={}, uri={}, title={:?}, desc={:?})",
                        session_id,
                        i,
                        link.name,
                        link.uri,
                        link.title,
                        link.description
                    );
                }
                other => {
                    log::info!(
                        "prompt({}) block[{}]: Other({:?})",
                        session_id,
                        i,
                        std::mem::discriminant(other)
                    );
                }
            }
        }

        let mut parts: Vec<String> = Vec::new();
        let mut images: Vec<ImageInput> = Vec::new();
        let mut audio: Vec<AudioInput> = Vec::new();

        for block in &args.prompt {
            match block {
                ContentBlock::Text(t) => {
                    parts.push(t.text.clone());
                }
                ContentBlock::Image(image) => {
                    images.push(ImageInput {
                        mime_type: image.mime_type.clone(),
                        data: image.data.clone(),
                    });
                }
                ContentBlock::Audio(clip) => {
                    audio.push(AudioInput {
                        mime_type: clip.mime_type.clone(),
                        data: clip.data.clone(),
                    });
                }
                ContentBlock::Resource(embedded) => {
                    // editor inlined the file content already
                    match &embedded.resource {
                        EmbeddedResourceResource::TextResourceContents(text_resource) => {
                            parts.push(format!(
                                "\n--- {} ---\n{}\n--- end {} ---",
                                text_resource.uri, text_resource.text, text_resource.uri
                            ));
                        }
                        EmbeddedResourceResource::BlobResourceContents(blob) => {
                            let mime = blob.mime_type.clone().unwrap_or_default();
                            if mime.starts_with("image/") {
                                images.push(ImageInput {
                                    mime_type: mime,
                                    data: blob.blob.clone(),
                                });
                            } else if mime.starts_with("audio/") {
                                audio.push(AudioInput {
                                    mime_type: mime,
                                    data: blob.blob.clone(),
                                });
                            } else if mime.is_empty() {
                                parts.push(format!("[binary resource: {}]", blob.uri));
                            } else {
                                parts.push(format!("[binary resource: {} ({mime})]", blob.uri));
                            }
                        }
                        _ => {
                            log::debug!("ignoring unsupported embedded resource variant");
                        }
                    }
                }
                ContentBlock::ResourceLink(link) => {
                    // reference without content; read the file ourselves
                    let label = link.name.clone();

                    if let Some((file_path, line_range)) = parse_file_link(&link.uri) {
                        match std::fs::read_to_string(&file_path) {
                            Ok(contents) => {
                                let extracted = if let Some((start, end)) = line_range {
                                    let selected: Vec<&str> = contents
                                        .lines()
                                        .enumerate()
                                        .filter(|(i, _)| {
                                            let line_num = i + 1;
                                            line_num >= start && line_num <= end
                                        })
                                        .map(|(_, line)| line)
                                        .collect();
                                    format!(
                                        "\n--- {label} ({} lines {start}-{end}) ---\n{}\n--- end {label} ---",
                                        file_path.display(),
                                        selected.join("\n")
                                    )
                                } else {
                                    format!(
                                        "\n--- {label} ({}) ---\n{contents}\n--- end {label} ---",
                                        file_path.display()
                                    )
                                };
                                parts.push(extracted);
                            }
                            Err(err) => {
                                log::warn!("could not read ResourceLink {}: {err}", link.uri);
                                parts.push(format!(
                                    "[referenced file: {label} ({})]",
                                    file_path.display()
                                ));
                            }
                        }
                    } else {
                        parts.push(format!("[resource link: {label} ({})]", link.uri));
                    }
                }
                _ => {
                    log::debug!("ignoring unsupported content block type in prompt");
                }
            }
        }

        let user_text = parts.join("\n");

        if user_text.trim().is_empty() && images.is_empty() && audio.is_empty() {
            return Ok(PromptResponse::new(StopReason::EndTurn));
        }

        let slash_command = parse_slash_from_prompt_texts(args.prompt.iter().filter_map(|block| {
            if let ContentBlock::Text(text) = block {
                Some(text.text.as_str())
            } else {
                None
            }
        }));

        let user_text = match slash_command {
            // `/init` is not a status command: it substitutes the canned
            // AGENTS.md-generation prompt and runs a normal agent turn, so the
            // exploration and file write go through the ordinary tools and
            // permission checks.
            Some(SlashCommand::Init) => instructions::INIT_PROMPT.to_string(),
            // A word `parse_slash` didn't recognize might be a user-defined
            // command (`.sigit/commands/*.md`) or a skill — same substitute-
            // and-run-a-real-turn treatment as `/init`. Only fall back to
            // "unknown command" once both lookups miss.
            Some(SlashCommand::Unknown(command, argument)) => {
                match commands::resolve_command(&command) {
                    Some(custom) => commands::render(&custom.body, argument.as_deref()),
                    // Then a skill: `/<skill-name> [task]` activates it.
                    None => match skills::slash_prompt(&command, argument.as_deref()) {
                        Some(prompt) => prompt,
                        None => {
                            return self
                                .run_slash(
                                    cx,
                                    session_id,
                                    SlashCommand::Unknown(command, argument),
                                    &cancellation,
                                )
                                .await;
                        }
                    },
                }
            }
            Some(command) => return self.run_slash(cx, session_id, command, &cancellation).await,
            None => user_text,
        };

        log::info!(
            "prompt({}): \"{}\"",
            session_id,
            user_text.chars().take(80).collect::<String>()
        );

        if !on_device::AVAILABLE && !self.backend.lock().await.is_remote() {
            self.send_assistant_message(cx, session_id, SIGN_IN_TO_PROMPT)
                .ok();
            return Ok(PromptResponse::new(StopReason::EndTurn));
        }

        // The active backend drives the turn. Snapshot it once so a mid-turn
        // model switch doesn't split the conversation across backends.
        let backend = self.backend.lock().await.clone();
        // Waiting on an HTTP endpoint uses nothing process-wide, so another
        // session may be installed meanwhile. The on-device engine holds one
        // conversation, so an on-device turn keeps the workspace throughout.
        let release_while_waiting = backend.is_remote();

        // Only on-device inference needs a local model in memory. Cloud tiers run
        // over the network, so they never need a local model. Xcode's explicit
        // `--acp` mode loads lazily on the first prompt because its custom-agent
        // UI has no reliable equivalent of siGit's `/load` command.
        if !backend.is_remote() && self.engine.status().await == EngineStatus::Unloaded {
            if self.auto_load_local_model {
                self.start_startup_model_load_if_needed();
                tokio::select! {
                    ready = self.await_model_ready(cx, &session_id) => ready?,
                    () = cancellation.cancelled() => {
                        return Ok(PromptResponse::new(StopReason::Cancelled));
                    }
                }
            } else {
                self.send_assistant_message(
                    cx,
                    session_id,
                    "No on-device model is loaded. Run `/load` to load the selected model, \
                     or `/models` to choose one.",
                )
                .ok();
                return Ok(PromptResponse::new(StopReason::EndTurn));
            }
        }

        if cancellation.cancelled.load(Ordering::Acquire) {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }

        // ── tool-calling loop ────────────────────────────────────────────
        // send message → execute any tool calls → feed results back
        // repeat up to the tool-round cap, then force a text reply

        let tools = agent_tools_as_specs(!backend.is_remote());
        let max_tool_rounds = headless::max_tool_rounds_from_env();

        let model_name = self.current_model.lock().unwrap().display_name.clone();
        let context_window = self.context_window_tokens();
        let earlier_images = if backend.accepts_images() {
            0
        } else {
            backend
                .history_snapshot()
                .await
                .iter()
                .map(backend::message_image_count)
                .sum()
        };
        let (user_text, images, image_notice) = images_for_turn(
            user_text,
            images,
            backend.accepts_images(),
            &model_name,
            earlier_images,
            &session_id.to_string(),
        );
        let earlier_audio = if backend.accepts_audio() {
            0
        } else {
            backend
                .history_snapshot()
                .await
                .iter()
                .map(backend::message_audio_count)
                .sum()
        };
        let (user_text, audio, audio_notice) = audio_for_turn(
            user_text,
            audio,
            backend.accepts_audio(),
            &model_name,
            earlier_audio,
            &session_id.to_string(),
        );
        for notice in [image_notice, audio_notice].into_iter().flatten() {
            self.send_assistant_message(
                cx,
                session_id.clone(),
                format!("{notice}{PARAGRAPH_BREAK}"),
            )
            .ok();
        }

        // Token sink: backends stream assistant text through this while a turn
        // runs. We forward the visible portion to the editor as agent-message
        // chunks live, and the reasoning portion as thought chunks (see
        // `drain_turn` / `emit_token_chunk`). The sink stays alive for the whole
        // prompt so `recv()` only ends when a turn future resolves, never
        // because every sender was dropped.
        let (sink, mut sink_rx) = tokio::sync::mpsc::unbounded_channel::<TokenChunk>();
        let mut reply = StreamedReply::default();
        let mut repeated_tool_calls = std::collections::HashMap::<String, usize>::new();

        // Kept so a refused turn can be taken back out of history (see the end
        // of this function). Only a remote endpoint reports a refusal, and an
        // on-device snapshot would not survive the round trip intact anyway.
        let history_before_turn = if backend.is_remote() {
            Some(backend.history_snapshot().await)
        } else {
            None
        };

        if release_while_waiting {
            workspace.release();
        }
        let outcome = self
            .drain_turn(
                cx,
                &session_id,
                backend.send_message_with_attachments(
                    &user_text,
                    &images,
                    &audio,
                    &tools,
                    Some(&sink),
                ),
                &mut sink_rx,
                &mut reply,
                &cancellation,
            )
            .await;
        self.resume_workspace(&mut workspace, &session_id, &cancellation)
            .await;
        let mut result = match outcome {
            Ok(result) => result,
            Err(DrainTurnError::Cancelled) => {
                backend::forget_trailing_user_message(backend.as_ref()).await;
                self.finish_prompt(&session_id, &cancellation);
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
            Err(DrainTurnError::Backend(error)) => {
                log::error!("send_message_with_tools failed: {error}");
                // Re-emit the persisted plan so the client panel doesn't go
                // empty when the initial inference call fails before the model
                // can call `write_todos`.
                if let Some(plan) = persisted_todos_to_plan(&session_id) {
                    let _ = self.send_plan_update(cx, session_id.clone(), plan);
                }
                // Verbatim, no prefix: the backend has already turned this into
                // something worth reading (see `describe_api_error`), and it is
                // what the editor puts in its error banner. The context a
                // prefix would add is in the log line above.
                // The client keeps this prompt in its thread after the error,
                // so keep it in the saved conversation too.
                let snapshot = backend.history_snapshot().await;
                self.persist_session(cx, &session_id, &snapshot).await;
                self.finish_prompt(&session_id, &cancellation);
                return Err(agent_client_protocol::Error::new(
                    ErrorCode::InternalError.into(),
                    error,
                ));
            }
        };

        self.send_usage(cx, &session_id, backend.as_ref(), &result, context_window)
            .await;

        let mut round = 0;
        // Set when the repetition guard blocked a call; names the tool.
        let mut stopped_repeating: Option<String> = None;
        // Visible text already sent before the latest inference round, so the
        // end of the turn can tell whether that round said anything at all.
        let mut sent_before_last_round = 0;

        while !result.tool_calls.is_empty() && round < max_tool_rounds {
            if cancellation.cancelled.load(Ordering::Acquire) {
                self.finish_prompt(&session_id, &cancellation);
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
            round += 1;
            log::info!(
                "prompt({}) tool round {} — {} call(s)",
                session_id,
                round,
                result.tool_calls.len()
            );

            // Auto-compaction: long tool runs grow history fast; fold it into
            // a summary before the next round rather than blowing the window.
            let estimate = backend::estimate_tokens(&backend.history_snapshot().await);
            if estimate > backend::DEFAULT_CONTEXT_TOKEN_BUDGET {
                log::info!(
                    "prompt({}) history ≈{} tokens exceeds budget {} — compacting",
                    session_id,
                    estimate,
                    backend::DEFAULT_CONTEXT_TOKEN_BUDGET
                );
                match backend.compact_history(backend::COMPACT_KEEP_LAST).await {
                    Ok(()) => {
                        let after = backend::estimate_tokens(&backend.history_snapshot().await);
                        log::info!("prompt({}) compacted to ≈{} tokens", session_id, after);
                    }
                    Err(error) => {
                        // Even the deterministic fallback could not fit the
                        // history in the budget — the session is genuinely
                        // stuck, so say what is actually recoverable.
                        log::warn!("prompt({}) compaction failed: {error}", session_id);
                        self.send_assistant_message(
                            cx,
                            session_id.clone(),
                            format!(
                                "This session is too large for the context window, and \
                                 siGit Code could not shrink it ({error}). Run `/clear` \
                                 or start a new thread to continue."
                            ),
                        )
                        .ok();
                        self.finish_prompt(&session_id, &cancellation);
                        return Ok(PromptResponse::new(StopReason::EndTurn));
                    }
                }
            }

            let mut tool_results = Vec::new();
            let mut force_text = false;

            for (call_index, tc) in result.tool_calls.iter().enumerate() {
                log::info!(
                    "  → {}({})",
                    tc.name,
                    tc.arguments.chars().take(120).collect::<String>()
                );

                let signature = format!("{}\n{}", tc.name, tc.arguments);
                let repeat_count = repeated_tool_calls
                    .entry(signature)
                    .and_modify(|count| *count += 1)
                    .or_insert(1);
                // Repeated status checks are expected for a live background
                // command. command_output and monitor_command wait, and the overall round cap
                // still bounds a confused model without cutting off a real
                // build or release while it is in progress.
                let repeated = *repeat_count >= 3
                    && tc.name != "command_output"
                    && tc.name != "monitor_command";
                if repeated {
                    force_text = true;
                    stopped_repeating = Some(tc.name.clone());
                    log::warn!(
                        "prompt({}) stopping repeated tool call `{}` after {} attempts",
                        session_id,
                        tc.name,
                        repeat_count
                    );
                }

                // Decided before the call is announced, because the answer sets
                // the status it is announced with: a call that has to wait for
                // the user starts out `pending`, everything else is already
                // running. A repeated call is never run, so never asked about.
                let decision = (!repeated).then(|| {
                    permissions::decision_for(&session_id.to_string(), &tc.name, &tc.arguments)
                });
                let announced_status = match decision {
                    Some(permissions::Decision::Ask) => ToolCallStatus::Pending,
                    _ => ToolCallStatus::InProgress,
                };

                // Only treat the call as a plan once its arguments have actually
                // produced one. Keying off the tool name alone means a
                // `write_todos` the converter rejects sends no plan *and* skips
                // the tool-call card below, so the call disappears from the
                // client while the model is told the list was updated.
                let plan = (tc.name == "write_todos")
                    .then(|| todos_arguments_to_plan(&tc.arguments))
                    .flatten();
                let render_as_plan = plan.is_some();
                if let Some(plan) = plan {
                    self.send_plan_update(cx, session_id.clone(), plan).ok();
                } else {
                    // Model tool calls are agent actions in ACP too, not merely an
                    // implementation detail of the completion loop. Announce each
                    // one before it runs and close it afterwards so clients such as
                    // Zed can render activity while the next inference round is in
                    // flight. Previously only model loading emitted ToolCall events,
                    // leaving an otherwise working tool round visually indistinct
                    // from a stalled response.
                    let raw_input: serde_json::Value = serde_json::from_str(&tc.arguments)
                        .unwrap_or_else(|e| {
                            log::warn!("malformed JSON in tool arguments for '{}': {e}", tc.name);
                            serde_json::Value::String(tc.arguments.clone())
                        });
                    let invocation_content = tool_arguments_content(&tc.arguments);
                    self.send_tool_call_update(
                        cx,
                        session_id.clone(),
                        SessionUpdate::ToolCall(
                            ToolCall::new(tc.id.clone(), chat::tool_title(&tc.name, &tc.arguments))
                                .name(tc.name.clone())
                                .kind(tool_kind_for(&tc.name))
                                .status(announced_status)
                                .content(vec![invocation_content])
                                .locations(tool_call_locations(&tc.name, &tc.arguments))
                                .raw_input(raw_input),
                        ),
                    )
                    .ok();
                }

                // Permission gate: read-only tools pass straight through; a
                // mutating tool consults policy and may ask the client. The
                // flag says whether the tool actually ran: a call that was
                // denied or skipped ends `failed`, not `completed` (#139).
                let mut change = None;
                let mut terminal = None;
                let (output, executed) = match decision {
                    None => (
                        format!(
                            "The tool `{}` was not executed again because the model repeated \
                             the same call three times. Continue without this tool.",
                            tc.name
                        ),
                        false,
                    ),
                    Some(decision) => match decision {
                        permissions::Decision::Allow => {
                            let outcome = tools::execute_tool_with_change(
                                &tc.name,
                                &tc.arguments,
                                Some(&tc.id),
                            )
                            .await;
                            change = outcome.change;
                            terminal = outcome.terminal;
                            (outcome.output, true)
                        }
                        permissions::Decision::Deny(reason) => {
                            log::info!("  ✗ {} denied by policy", tc.name);
                            (reason, false)
                        }
                        permissions::Decision::Ask => {
                            // Worked out while the session still holds the
                            // workspace: a relative path resolves against
                            // its cwd.
                            let preview = tools::preview_file_change(&tc.name, &tc.arguments).await;
                            // The answer can take as long as the user likes.
                            if release_while_waiting {
                                workspace.release();
                            }
                            // A client that cancels the turn answers the
                            // request itself. One that closes the session
                            // need not, so the wait ends on either.
                            let verdict = tokio::select! {
                                verdict = self.request_tool_permission(
                                    cx,
                                    &session_id,
                                    &tc.id,
                                    &tc.name,
                                    &tc.arguments,
                                    preview.as_ref(),
                                ) => verdict,
                                _ = cancellation.cancelled() => PermissionVerdict::TurnCancelled,
                            };
                            self.resume_workspace(&mut workspace, &session_id, &cancellation)
                                .await;
                            // An approval can cross a cancellation on the wire,
                            // or arrive while this turn waited for the lock.
                            let verdict = if cancellation.cancelled.load(Ordering::Acquire) {
                                PermissionVerdict::TurnCancelled
                            } else {
                                verdict
                            };
                            match verdict {
                                PermissionVerdict::Approved => {
                                    // The call the user just approved leaves
                                    // `pending` here. The title goes back to
                                    // the card's own: the permission request
                                    // replaced it with the full arguments.
                                    if !render_as_plan {
                                        self.send_tool_call_update(
                                            cx,
                                            session_id.clone(),
                                            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                                tc.id.clone(),
                                                ToolCallUpdateFields::new()
                                                    .status(ToolCallStatus::InProgress)
                                                    .title(chat::tool_title(
                                                        &tc.name,
                                                        &tc.arguments,
                                                    )),
                                            )),
                                        )
                                        .ok();
                                    }
                                    let outcome = tools::execute_tool_with_change(
                                        &tc.name,
                                        &tc.arguments,
                                        Some(&tc.id),
                                    )
                                    .await;
                                    change = outcome.change;
                                    terminal = outcome.terminal;
                                    (outcome.output, true)
                                }
                                PermissionVerdict::Denied(reason) => {
                                    log::info!("  ✗ {} denied by user", tc.name);
                                    (reason, false)
                                }
                                PermissionVerdict::TurnCancelled => {
                                    log::info!(
                                        "prompt({}) cancelled at permission gate",
                                        session_id
                                    );
                                    // The assistant message carrying these tool
                                    // calls is already in the backend history;
                                    // leaving any of them unanswered makes strict
                                    // OpenAI-compatible endpoints reject every
                                    // later request in the session. Close out this
                                    // call and the ones this round never reached.
                                    for pending in &result.tool_calls[call_index..] {
                                        tool_results.push(BackendToolResult {
                                            tool_call_id: pending.id.clone(),
                                            content: format!(
                                                "`{}` was not executed: the user cancelled the turn \
                                                 at the permission prompt.",
                                                pending.name
                                            ),
                                        });
                                    }
                                    let cancelled_reason = "Not executed: the user cancelled the turn at the permission prompt.";
                                    self.send_tool_call_update(
                                        cx,
                                        session_id.clone(),
                                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                            tc.id.clone(),
                                            ToolCallUpdateFields::new()
                                                .status(ToolCallStatus::Failed)
                                                .content(vec![tool_output_content(
                                                    cancelled_reason,
                                                )])
                                                .raw_output(serde_json::Value::String(
                                                    cancelled_reason.to_string(),
                                                )),
                                        )),
                                    )
                                    .ok();
                                    backend.record_cancelled_tool_results(tool_results).await;
                                    self.finish_prompt(&session_id, &cancellation);
                                    return Ok(PromptResponse::new(StopReason::Cancelled));
                                }
                            }
                        }
                    },
                };

                log::info!("  ← {} chars", output.len());

                if !render_as_plan {
                    let mut fields = ToolCallUpdateFields::new()
                        .status(if executed {
                            ToolCallStatus::Completed
                        } else {
                            ToolCallStatus::Failed
                        })
                        .raw_output(serde_json::Value::String(output.clone()));
                    if terminal.is_none() {
                        fields = fields.content(tool_result_content(&output, change.as_ref()));
                    }
                    // A denial at the prompt leaves the card titled with the
                    // permission request's full arguments; put its own back.
                    if !executed && announced_status == ToolCallStatus::Pending {
                        fields = fields.title(chat::tool_title(&tc.name, &tc.arguments));
                    }
                    self.send_tool_call_update(
                        cx,
                        session_id.clone(),
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tc.id.clone(), fields)),
                    )
                    .ok();
                }

                tool_results.push(BackendToolResult {
                    tool_call_id: tc.id.clone(),
                    content: output,
                });
                // A cancel aborts a running foreground command (see
                // `tools::abort_session_tools`), so it exits and is observed
                // here. Background commands are stopped with `kill_command`.
                if cancellation.cancelled.load(Ordering::Acquire) {
                    for pending in &result.tool_calls[call_index + 1..] {
                        tool_results.push(BackendToolResult {
                            tool_call_id: pending.id.clone(),
                            content: format!(
                                "`{}` was not executed: the user cancelled the turn.",
                                pending.name
                            ),
                        });
                    }
                    backend.record_cancelled_tool_results(tool_results).await;
                    self.finish_prompt(&session_id, &cancellation);
                    return Ok(PromptResponse::new(StopReason::Cancelled));
                }
            }

            let round_cap_reached = round >= max_tool_rounds;
            let allow_tool_calls = !round_cap_reached && !force_text;
            if round_cap_reached && let Some(last) = tool_results.last_mut() {
                last.content.push_str(&round_cap_note(max_tool_rounds));
            }

            // Whatever this round says starts a new paragraph rather than
            // continuing the sentence the tool calls interrupted.
            reply.interrupt();
            sent_before_last_round = reply.sent.len();

            let cancelled_results = tool_results.clone();
            if release_while_waiting {
                workspace.release();
            }
            let outcome = self
                .drain_turn(
                    cx,
                    &session_id,
                    backend.send_tool_results(tool_results, &tools, allow_tool_calls, Some(&sink)),
                    &mut sink_rx,
                    &mut reply,
                    &cancellation,
                )
                .await;
            self.resume_workspace(&mut workspace, &session_id, &cancellation)
                .await;
            result = match outcome {
                Ok(result) => result,
                Err(DrainTurnError::Cancelled) => {
                    backend
                        .record_cancelled_tool_results(cancelled_results)
                        .await;
                    self.finish_prompt(&session_id, &cancellation);
                    return Ok(PromptResponse::new(StopReason::Cancelled));
                }
                Err(DrainTurnError::Backend(error)) => {
                    log::error!("send_tool_results failed: {error}");
                    // Re-emit the persisted plan so the client panel doesn't go
                    // empty when a tool round fails mid-turn.
                    if let Some(plan) = persisted_todos_to_plan(&session_id) {
                        let _ = self.send_plan_update(cx, session_id.clone(), plan);
                    }
                    self.finish_prompt(&session_id, &cancellation);
                    return Err(agent_client_protocol::Error::new(
                        ErrorCode::InternalError.into(),
                        error,
                    ));
                }
            };
            self.send_usage(cx, &session_id, backend.as_ref(), &result, context_window)
                .await;
        }

        // ── Final text response ───────────────────────────────────────────
        // If anything streamed, the visible reply is already on the wire; only
        // send a trailing block for the non-streamed path (e.g. on-device direct
        // answers, which onde can't stream while tools are on offer).
        let round_cap_reached = round >= max_tool_rounds;
        if !reply.streamed_any {
            let reply_text = result.text.trim().to_string();
            let final_text = if reply_text.is_empty() {
                if round_cap_reached {
                    // The cap notice below covers it.
                    String::new()
                } else if round > 0 {
                    log::warn!(
                        "prompt({}) — model returned empty reply after {} tool round(s)",
                        session_id,
                        round
                    );
                    silent_stop_message(stopped_repeating.as_deref(), round)
                } else {
                    log::warn!(
                        "prompt({}) — model returned empty reply (no tool rounds)",
                        session_id
                    );
                    String::new()
                }
            } else {
                // strip <think> blocks so reasoning tokens stay hidden
                let (_think, visible) = chat::strip_think_blocks(&reply_text);
                visible
            };

            if !final_text.is_empty() {
                let message_id = reply.message_id();
                self.send_reply_chunk(cx, session_id.clone(), message_id, final_text)
                    .ok();
            }
        } else if round > 0 && !round_cap_reached && reply.sent.len() == sent_before_last_round {
            // Earlier rounds streamed text, but the last one (typically the
            // forced no-tools round) said nothing. Without a closing message
            // the turn just stops, and the user can't tell whether it ended,
            // stalled, or is waiting on them.
            log::warn!(
                "prompt({}) — final round after {} tool round(s) produced no text",
                session_id,
                round
            );
            let message_id = reply.message_id();
            self.send_reply_chunk(
                cx,
                session_id.clone(),
                message_id,
                format!(
                    "{PARAGRAPH_BREAK}{}",
                    silent_stop_message(stopped_repeating.as_deref(), round)
                ),
            )
            .ok();
        }

        if round_cap_reached {
            log::warn!(
                "prompt({}) stopped at the cap of {} tool round(s)",
                session_id,
                max_tool_rounds
            );
            let message_id = reply.message_id();
            self.send_reply_chunk(
                cx,
                session_id.clone(),
                message_id,
                format!(
                    "{PARAGRAPH_BREAK}{}",
                    round_cap_stop_message(max_tool_rounds)
                ),
            )
            .ok();
        }

        let stop_reason = stop_reason_for(round_cap_reached, result.finish);

        // ACP defines a refusal as a turn the next prompt will not include:
        // the client drops the user message and everything after it from its
        // own view. Take the turn out of history too, or the model keeps
        // answering a conversation the user can no longer see.
        if stop_reason == StopReason::Refusal
            && let Some(history) = history_before_turn
        {
            log::warn!(
                "prompt({}) refused by the endpoint — dropping the turn from history",
                session_id
            );
            backend.restore_history(history).await;
        }

        // Persist the completed turn so a restart (or session/load) can pick
        // the conversation back up.
        let snapshot = backend.history_snapshot().await;
        self.persist_session(cx, &session_id, &snapshot).await;
        self.finish_prompt(&session_id, &cancellation);

        log::info!(
            "prompt({}) complete — {} tool round(s), stop reason {:?}",
            session_id,
            round,
            stop_reason
        );
        Ok(PromptResponse::new(stop_reason))
    }

    /// The context window of the session's model, for `usage_update`. A model
    /// the picker does not list (a provider-supplied name, say) falls back to
    /// the compaction budget, the same as the TUI's gauge.
    fn context_window_tokens(&self) -> u64 {
        let current = self.current_model.lock().unwrap().clone();
        models::build_model_picker_items()
            .into_iter()
            .find(|item| {
                item.config.model_id == current.model_id
                    || item.display_name == current.display_name
            })
            .map(|item| item.context_window_tokens)
            .unwrap_or(backend::DEFAULT_CONTEXT_TOKEN_BUDGET as u64)
    }

    /// Report how much of the context window the session uses after one
    /// model response. The endpoint's own count is used when it gave one;
    /// otherwise (always on-device) the history is estimated, the way
    /// compaction does it.
    async fn send_usage(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        backend: &dyn InferenceBackend,
        result: &TurnResult,
        size: u64,
    ) {
        let used = match result.context_tokens {
            Some(tokens) => tokens,
            None => backend::estimate_tokens(&backend.history_snapshot().await) as u64,
        };
        cx.send_notification(SessionNotification::new(
            session_id.clone(),
            SessionUpdate::UsageUpdate(UsageUpdate::new(used, size)),
        ))
        .ok();
    }

    /// Ask the ACP client for permission to run one tool call. The request
    /// names the call by `tool_call_id`, the id it was announced under, so the
    /// client updates that one card instead of drawing a second. Presents
    /// allow-once / allow-for-session / deny / deny-for-session; an "always"
    /// choice is recorded via [`permissions::grant_for_session`] or
    /// [`permissions::deny_for_session`]. Only safe to call from
    /// a spawned task (see the handler registration in `run_acp_server`): the
    /// dispatch loop must be free to route the client's answer back to us.
    ///
    /// `preview` is the file change the call would make, from
    /// [`tools::preview_file_change`]; when there is one the card shows it as
    /// a diff, so the user approves an edit by looking at the change.
    async fn request_tool_permission(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &str,
        preview: Option<&tools::FileChange>,
    ) -> PermissionVerdict {
        // The user decides from this dialog, so show the arguments with any
        // truncation flagged (a silently clipped command could hide its tail
        // from the person approving it). The full arguments also travel as
        // `raw_input` for clients that render it.
        let args_preview = permissions::approval_preview(arguments);
        let title = if args_preview.is_empty() {
            tool_name.to_string()
        } else {
            format!("{tool_name}({args_preview})")
        };
        let raw_input: serde_json::Value = serde_json::from_str(arguments).unwrap_or_else(|e| {
            log::warn!("malformed JSON in tool arguments for '{}': {e}", tool_name);
            serde_json::Value::String(arguments.to_string())
        });

        let request = RequestPermissionRequest::new(
            session_id.clone(),
            ToolCallUpdate::new(
                tool_call_id.to_string(),
                ToolCallUpdateFields::new()
                    .title(title)
                    .kind(tool_kind_for(tool_name))
                    .status(ToolCallStatus::Pending)
                    .content(preview.map(|change| vec![file_change_content(change)]))
                    .raw_input(raw_input),
            ),
            vec![
                PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new(
                    "allow_session",
                    "Allow for this session",
                    PermissionOptionKind::AllowAlways,
                ),
                PermissionOption::new("reject_once", "Deny", PermissionOptionKind::RejectOnce),
                PermissionOption::new(
                    "reject_session",
                    "Deny for this session",
                    PermissionOptionKind::RejectAlways,
                ),
            ],
        );

        match cx.send_request(request).block_task().await {
            Ok(response) => match response.outcome {
                RequestPermissionOutcome::Selected(selected) => {
                    match selected.option_id.0.as_ref() {
                        "allow_once" => PermissionVerdict::Approved,
                        "allow_session" => {
                            permissions::grant_for_session(
                                &session_id.to_string(),
                                tool_name,
                                arguments,
                            );
                            PermissionVerdict::Approved
                        }
                        "reject_session" => {
                            permissions::deny_for_session(
                                &session_id.to_string(),
                                tool_name,
                                arguments,
                            );
                            PermissionVerdict::Denied(permissions::user_denial(tool_name))
                        }
                        _ => PermissionVerdict::Denied(permissions::user_denial(tool_name)),
                    }
                }
                RequestPermissionOutcome::Cancelled => PermissionVerdict::TurnCancelled,
                // The outcome enum is non_exhaustive; treat anything unknown as
                // a denial rather than running a mutating tool unapproved.
                _ => PermissionVerdict::Denied(permissions::user_denial(tool_name)),
            },
            Err(error) => {
                log::warn!("permission request for `{tool_name}` failed: {error}");
                PermissionVerdict::Denied(format!(
                    "`{tool_name}` was not executed: this client could not answer the \
                     permission request ({error}). The user can pre-approve tools in \
                     settings.toml under [permissions], or set SIGIT_PERMISSIONS=allow \
                     for clients without permission support."
                ))
            }
        }
    }

    /// Run a built-in slash command as a turn. A `session/cancel` ends it with
    /// `Cancelled`; only `/compact` and `/load` take long enough to notice.
    async fn run_slash(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: SessionId,
        command: SlashCommand,
        cancellation: &PromptCancellation,
    ) -> agent_client_protocol::Result<PromptResponse> {
        if cancellation.cancelled.load(Ordering::Acquire) {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }
        tokio::select! {
            response = exec_slash_acp(self, cx, session_id, command) => response,
            () = cancellation.cancelled() => Ok(PromptResponse::new(StopReason::Cancelled)),
        }
    }

    fn finish_prompt(&self, session_id: &SessionId, cancellation: &Arc<PromptCancellation>) {
        let key = session_id.to_string();
        let mut active = self.prompt_cancellations.lock().unwrap();
        if active
            .get(&key)
            .is_some_and(|registered| Arc::ptr_eq(registered, cancellation))
        {
            active.remove(&key);
        }
    }

    async fn handle_cancel(&self, args: CancelNotification) -> agent_client_protocol::Result<()> {
        log::info!("cancel requested for session {}", args.session_id);
        self.cancel_turn(&args.session_id);
        Ok(())
    }

    /// Stop the turn running on `session_id`, if there is one, and whatever
    /// command it is running. Reached from `session/cancel` and from a
    /// `$/cancel_request` naming the prompt.
    fn cancel_turn(&self, session_id: &SessionId) {
        if let Some(cancellation) = self
            .prompt_cancellations
            .lock()
            .unwrap()
            .get(&session_id.to_string())
            .cloned()
        {
            cancellation.cancelled.store(true, Ordering::Release);
            cancellation.notify.notify_one();
        }
        tools::abort_session_tools(&session_id.to_string());
    }

    /// In a cloud-only build, put the live session on a remote backend if it
    /// has none and one is available now: the provider override, else its
    /// cloud tier once somebody has signed in.
    async fn connect_remote_if_cloud_only(&self) {
        if on_device::AVAILABLE || self.backend.lock().await.is_remote() {
            return;
        }
        let model_id = self.current_model.lock().unwrap().model_id.clone();
        if let Some(cfg) = provider::active_provider() {
            register_subagent_factory_for(&cfg);
            self.install_remote_backend(cfg, model_id).await;
            return;
        }
        let tier = model_id
            .strip_prefix("sigit-cloud:")
            .unwrap_or(provider::DEFAULT_CLOUD_TIER);
        self.switch_to_cloud_tier(tier).await;
    }

    /// Swap the active backend to a siGit Code Cloud tier and reflect it as the
    /// current model so the picker shows it selected. Returns the tier's display
    /// name on success, or `None` when no account is signed in (caller prompts
    /// for login). Shared by the panel picker and the `/models` slash command.
    async fn switch_to_cloud_tier(&self, tier: &str) -> Option<String> {
        let cfg = crate::provider::cloud_tier_provider(tier)?;
        let display_name = cfg.display_name.clone();
        self.install_remote_backend(cfg, format!("sigit-cloud:{tier}"))
            .await;

        // Explicitly choosing a cloud tier puts us in cloud mode.
        let _ = settings::set_local_inference(false);

        log::info!("switched to cloud tier {tier}");
        Some(display_name)
    }

    /// Install a remote provider under `selection_id`, carrying only the live
    /// session's non-system conversation. Kept separate from cloud credential
    /// lookup so the session-boundary regression can be tested without an
    /// account or network request.
    async fn install_remote_backend(&self, cfg: provider::ProviderConfig, selection_id: String) {
        // Mirror the cwd guidance and project instruction files the local engine
        // gets at session load, so the cloud model shares the same project context.
        let system_prompt = match self.session_cwd.lock().ok().and_then(|g| g.clone()) {
            Some(cwd) => remote_system_prompt(&session_context_message(
                &cwd,
                &workspace::additional_roots(),
            )),
            None => system_prompt_for_model(true),
        };
        let cloud_backend: Arc<dyn InferenceBackend> = Arc::new(
            OpenAiBackend::new(cfg.base_url, cfg.api_key, cfg.model, Some(system_prompt))
                .with_session_token(cfg.session_token),
        );
        // Continue the thread on the new backend instead of starting over.
        let carried =
            backend::carryover_history(self.backend.lock().await.history_snapshot().await);
        backend::adopt_carryover(cloud_backend.as_ref(), carried).await;
        *self.backend.lock().await = cloud_backend;

        let remote_config = ModelConfig {
            model_id: selection_id,
            files: Vec::new(),
            tok_model_id: None,
            display_name: cfg.display_name.clone(),
            approx_memory: "Cloud".to_string(),
            chat_template: None,
        };
        {
            let mut guard = self.current_model.lock().unwrap();
            *guard = remote_config;
        }
        self.record_active_model();
    }

    /// Route inference back on-device. Used after leaving a cloud tier for a
    /// local model. The `LocalBackend` reads the live `engine`, so this repoints
    /// the active backend and moves the conversation onto the engine with it.
    async fn reset_to_local_backend(&self) {
        // Coming back from a cloud tier, the turns since the switch live in the
        // cloud backend's history, not the engine's — carry them over so the
        // on-device model picks the thread up where the cloud one left it. A
        // local-to-local switch needs nothing: `switch_model_by_id` has already
        // replayed the engine's own history past the reload.
        let carried = {
            let current = self.backend.lock().await;
            if current.is_remote() {
                backend::carryover_history(current.history_snapshot().await)
            } else {
                Vec::new()
            }
        };

        let local_backend: Arc<dyn InferenceBackend> =
            Arc::new(LocalBackend::new(Arc::clone(&self.engine)));
        backend::adopt_carryover(local_backend.as_ref(), carried).await;
        *self.backend.lock().await = local_backend;
        self.record_active_model();
    }

    /// Re-attempt the lazy startup model load if the previous attempt failed.
    /// Clears the one-shot guard so the next load runs; a healthy load is left
    /// untouched so `/reload` doesn't needlessly reload a working model.
    fn retry_startup_model_load_if_failed(&self) {
        let had_error = self
            .model_load_error
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false);
        if had_error {
            self.startup_model_load_started
                .store(false, Ordering::Release);
            self.start_startup_model_load_if_needed();
        }
    }

    /// Re-sync session state in place — no new session needed. Re-applies the
    /// active backend from current credentials (so a fresh `/login` token is
    /// picked up), retries a failed model load, and pushes refreshed commands +
    /// picker so the editor's UI reflects the current state.
    async fn handle_reload(&self, cx: &ConnectionTo<Client>, session_id: SessionId) {
        // A `sigit login` from another terminal may have changed the account.
        mcp::refresh_session_auth().await;
        let signed_in = account::status_line().await;

        let on_cloud_tier = {
            let guard = self.current_model.lock().unwrap();
            guard
                .model_id
                .strip_prefix("sigit-cloud:")
                .map(str::to_string)
        };

        let backend_note = match on_cloud_tier {
            Some(tier) => match self.switch_to_cloud_tier(&tier).await {
                Some(name) => format!("Active: {name}."),
                None => {
                    *self.current_model.lock().unwrap() = default_local_model_config();
                    self.reset_to_local_backend().await;
                    let _ = settings::set_local_inference(true);
                    if on_device::AVAILABLE {
                        "Signed out — back to on-device. Pick a model with /models.".to_string()
                    } else {
                        "Signed out. Use /login to sign back in.".to_string()
                    }
                }
            },
            None => {
                self.reset_to_local_backend().await;
                self.retry_startup_model_load_if_failed();
                let guard = self.current_model.lock().unwrap();
                format!("Active: {}.", guard.display_name)
            }
        };

        // Push refreshed picker + commands so the editor reflects current state.
        let config_options = {
            let guard = self.current_model.lock().unwrap();
            build_config_options(&guard, &session_id.to_string())
        };
        self.send_tool_call_update(
            cx,
            session_id.clone(),
            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
        )
        .ok();
        // A reload rereads settings.toml, which can move the default mode.
        self.send_current_mode(cx, session_id.clone());
        self.advertise_commands(cx, session_id.clone());

        self.send_assistant_message(
            cx,
            session_id,
            format!("Reloaded. {signed_in} {backend_note}"),
        )
        .ok();
    }

    /// `session/set_mode`, the selector ACP had before config options. The
    /// modes are the Permissions dropdown under another name, so this changes
    /// the same state and then refreshes the dropdown for a client that shows
    /// both.
    /// `-32002` unless `session_id` is a session this process knows.
    fn require_known_session(&self, session_id: &SessionId) -> agent_client_protocol::Result<()> {
        let key = session_id.to_string();
        if self.sessions.lock().unwrap().contains_key(&key) {
            return Ok(());
        }
        Err(agent_client_protocol::Error::new(
            ErrorCode::ResourceNotFound.into(),
            format!(
                "unknown session {key}; create it with session/new or restore it with session/load"
            ),
        ))
    }

    /// The config options for `key`, built from that session's own model and
    /// not from whichever session is live, so it can be read without the
    /// workspace lock.
    fn config_options_for_session(&self, key: &str) -> Vec<SessionConfigOption> {
        let live = self.active_session.lock().unwrap().as_deref() == Some(key);
        let model_id = if live {
            self.current_model.lock().unwrap().model_id.clone()
        } else {
            self.sessions
                .lock()
                .unwrap()
                .get(key)
                .map(|state| {
                    state
                        .remote
                        .as_ref()
                        .map_or_else(|| state.model_id.clone(), |r| r.model.model_id.clone())
                })
                .unwrap_or_default()
        };
        build_config_options_for(&model_id, key)
    }

    /// Apply a Permissions change for `session_id`, which can be mid-turn.
    ///
    /// Takes neither the session lock nor the workspace lock: the turn holds
    /// the first for its whole length, and a user flipping to Auto while a
    /// permission prompt is open has to be heard at once. It touches only
    /// state keyed by session (`permissions`), so the live session is left
    /// alone. Returns the new config options and the status line to show.
    fn change_permission_mode(
        &self,
        cx: &ConnectionTo<Client>,
        session_id: &SessionId,
        mode_id: Option<&str>,
    ) -> agent_client_protocol::Result<Vec<SessionConfigOption>> {
        self.require_known_session(session_id)?;
        let key = session_id.to_string();
        let Some(message) = mode_id.and_then(|id| apply_permission_mode(&key, id)) else {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::InvalidParams.into(),
                format!("unknown permission mode: {mode_id:?}"),
            ));
        };
        self.send_system_status(cx, session_id.clone(), message)
            .ok();
        Ok(self.config_options_for_session(&key))
    }

    async fn handle_set_session_mode(
        &self,
        cx: &ConnectionTo<Client>,
        args: SetSessionModeRequest,
    ) -> agent_client_protocol::Result<SetSessionModeResponse> {
        log::info!(
            "set_session_mode: session={}, mode_id={}",
            args.session_id,
            args.mode_id
        );

        let config_options =
            self.change_permission_mode(cx, &args.session_id, Some(args.mode_id.0.as_ref()))?;
        self.send_tool_call_update(
            cx,
            args.session_id,
            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
        )
        .ok();
        Ok(SetSessionModeResponse::new())
    }

    async fn handle_set_session_config_option(
        &self,
        cx: &ConnectionTo<Client>,
        args: SetSessionConfigOptionRequest,
    ) -> agent_client_protocol::Result<SetSessionConfigOptionResponse> {
        log::info!(
            "set_session_config_option: config_id={}, value={:?}",
            args.config_id,
            args.value
        );

        // ── Permissions dropdown (issue #76) ────────────────────────────────
        // Handled before the session is activated: the dispatch loop runs this
        // one without the session or workspace lock, so it can land mid-turn.
        if args.config_id.0.as_ref() == PERMISSION_MODE_CONFIG_ID {
            let picked = args.value.as_value_id().map(|v| v.0.as_ref());
            let config_options = self.change_permission_mode(cx, &args.session_id, picked)?;
            self.send_current_mode(cx, args.session_id);
            return Ok(SetSessionConfigOptionResponse::new(config_options));
        }

        // A model switch carries the live conversation onto the new backend, so
        // the live conversation has to be the one whose picker changed.
        self.activate_session(&args.session_id).await?;

        // ── Local Inference toggle ──────────────────────────────────────────
        if on_device::AVAILABLE && args.config_id.0.as_ref() == LOCAL_INFERENCE_CONFIG_ID {
            // A toggle sends a boolean, the select fallback one of its ids.
            let enabled = match (
                args.value.as_bool(),
                args.value.as_value_id().map(|v| v.0.as_ref()),
            ) {
                (Some(enabled), _) => enabled,
                (_, Some(LOCAL_INFERENCE_ON)) => true,
                (_, Some(LOCAL_INFERENCE_OFF)) => false,
                (_, other) => {
                    return Err(agent_client_protocol::Error::new(
                        ErrorCode::InvalidParams.into(),
                        format!("unknown Local Inference value: {other:?}"),
                    ));
                }
            };
            if let Err(error) = settings::set_local_inference(enabled) {
                return Err(agent_client_protocol::Error::new(
                    ErrorCode::InternalError.into(),
                    format!("could not save Local Inference setting: {error}"),
                ));
            }
            let message = if enabled {
                "Local inference is on. On-device models are selectable in Model."
            } else {
                "Local inference is off. siGit Code Cloud tiers are selectable in Model."
            };
            self.send_system_status(cx, args.session_id.clone(), message)
                .ok();
            // Rebuild so the Model picker reflects the new emphasis/order.
            let current = self.current_model.lock().unwrap().clone();
            let config_options = build_config_options(&current, &args.session_id.to_string());
            return Ok(SetSessionConfigOptionResponse::new(config_options));
        }

        if args.config_id.0.as_ref() != MODEL_CONFIG_ID {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::InvalidParams.into(),
                format!("unknown config option: {}", args.config_id.0),
            ));
        }

        let Some(model_id) = args.value.as_value_id().map(|v| v.0.as_ref()) else {
            return Err(agent_client_protocol::Error::new(
                ErrorCode::InvalidParams.into(),
                format!(
                    "expected a value-id for {MODEL_CONFIG_ID}, got {:?}",
                    args.value
                ),
            ));
        };

        // can't switch while the startup model is still loading — the old
        // weights are in GPU memory and the new load gets "does not fit"
        if self.startup_model_load_started.load(Ordering::Acquire)
            && !self.model_ready.load(Ordering::Acquire)
        {
            log::info!("set_session_config_option: waiting for startup model to finish loading");
            while !self.model_ready.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }

        // Zed re-fires the last selection when a thread opens. That re-fire must
        // not load anything: on-device models are loaded only on an explicit
        // request (`/load`, or actively picking a *different* model below), so a
        // re-fire of the already-current selection is a no-op. Otherwise opening a
        // new thread would silently load the local model — exactly what we avoid.
        {
            let current = self.current_model.lock().unwrap();
            if current.model_id == model_id {
                log::info!(
                    "set_session_config_option: {} is already the active selection, skipping",
                    current.display_name
                );
                // A restored preferred model may have fallen back temporarily.
                // Explicitly picking the live model adopts that fallback as the
                // session's new preference even though no backend switch runs.
                drop(current);
                self.record_active_model();
                let current = self.current_model.lock().unwrap();
                let config_options = build_config_options(&current, &args.session_id.to_string());
                return Ok(SetSessionConfigOptionResponse::new(config_options));
            }
        }

        // Both groups are listed, but only the one matching Local inference can
        // be picked. ACP has no disabled option, so refuse and answer with the
        // unchanged options so the picker snaps back.
        if model_kind_of(model_id) != models::active_inference_kind() {
            let message = match model_id.strip_prefix("sigit-cloud:") {
                Some(tier) => format!(
                    "{} runs on siGit Code Cloud. Turn off Local inference to use it.",
                    provider::tier_title(tier)
                ),
                None => {
                    let name = models::local_picker_items()
                        .into_iter()
                        .find(|item| item.config.model_id == model_id)
                        .map(|item| item.display_name)
                        .unwrap_or_else(|| model_id.to_string());
                    format!("{name} runs on-device. Turn on Local inference to use it.")
                }
            };
            self.send_system_status(cx, args.session_id.clone(), message)
                .ok();
            let current = self.current_model.lock().unwrap().clone();
            let config_options = build_config_options(&current, &args.session_id.to_string());
            return Ok(SetSessionConfigOptionResponse::new(config_options));
        }

        // ── siGit Code Cloud tier: no local load; sign-in gated ─────────────
        if let Some(tier) = model_id.strip_prefix("sigit-cloud:") {
            match self.switch_to_cloud_tier(tier).await {
                Some(display_name) => {
                    self.send_system_status(
                        cx,
                        args.session_id.clone(),
                        format!("Switched to {display_name}."),
                    )
                    .ok();
                }
                None => {
                    // The picker response updates successful selections. When the
                    // selection cannot apply because auth is missing, surface that
                    // actionable state in the thread.
                    self.send_assistant_message(
                        cx,
                        args.session_id.clone(),
                        format!("\n\n{CLOUD_LOGIN_PROMPT}"),
                    )
                    .ok();
                }
            }

            let current = self.current_model.lock().unwrap().clone();
            let config_options = build_config_options(&current, &args.session_id.to_string());
            return Ok(SetSessionConfigOptionResponse::new(config_options));
        }

        let needs_download = models::local_picker_items()
            .into_iter()
            .find(|item| item.config.model_id == model_id)
            .map(|item| item.cache_health == setup::ModelCacheHealth::NotDownloaded)
            .unwrap_or(false);

        // tells the progress poller to stop
        let stop_flag = Arc::new(AtomicBool::new(false));

        let tool_call_id = format!("model-switch-{}", uuid::Uuid::new_v4());

        if needs_download {
            let model_id_owned = model_id.to_string();
            let expected_bytes = on_device::expected_model_size(&model_id_owned);

            let display_name = models::local_picker_items()
                .into_iter()
                .find(|item| item.config.model_id == model_id_owned)
                .map(|item| item.display_name.clone())
                .unwrap_or_else(|| model_id_owned.clone());

            let size_hint = if expected_bytes > 0 {
                format!(" (~{})", format_size_human(expected_bytes))
            } else {
                String::new()
            };

            self.send_tool_call_update(
                cx,
                args.session_id.clone(),
                SessionUpdate::ToolCall(
                    ToolCall::new(
                        tool_call_id.clone(),
                        format!("⏬ Downloading {display_name}{size_hint}"),
                    )
                    .kind(ToolKind::Think)
                    .status(ToolCallStatus::InProgress)
                    .content(vec![
                        format!(
                            "Preparing download for {display_name}. This may take a few minutes."
                        )
                        .into(),
                    ]),
                ),
            )
            .ok();

            // poll download progress and update the spinner in Zed
            let cx_for_poller = cx.clone();
            let poller_session = args.session_id.clone();
            let poller_model_id = model_id_owned.clone();
            let poller_stop = Arc::clone(&stop_flag);
            let poller_tool_call_id = tool_call_id.clone();

            cx.spawn(async move {
                const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
                let cache_path = on_device::model_cache_path(&poller_model_id);
                let mut tick: usize = 0;
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                interval.tick().await; // consume the immediate first tick

                while !poller_stop.load(Ordering::Relaxed) {
                    interval.tick().await;

                    if poller_stop.load(Ordering::Relaxed) {
                        break;
                    }

                    let downloaded = cache_path
                        .as_ref()
                        .filter(|p| p.exists())
                        .map(|p| dir_size_recursive(p))
                        .unwrap_or(0);

                    let frame = SPINNER[tick % SPINNER.len()];
                    tick += 1;

                    let title = if expected_bytes > 0 {
                        let pct =
                            ((downloaded as f64 / expected_bytes as f64) * 100.0).min(99.0) as u8;
                        format!("{frame} Downloading {display_name}{size_hint} ({pct}%)")
                    } else {
                        format!("{frame} Downloading {display_name}{size_hint}")
                    };

                    let msg = if expected_bytes > 0 {
                        let pct =
                            ((downloaded as f64 / expected_bytes as f64) * 100.0).min(99.0) as u8;
                        let bar = progress_bar(pct, 20);
                        format!(
                            "{display_name} — {bar} {pct}%  ({} / {})",
                            format_size_human(downloaded),
                            format_size_human(expected_bytes),
                        )
                    } else {
                        format!(
                            "{display_name} — {} downloaded…",
                            format_size_human(downloaded)
                        )
                    };

                    let notification = SessionNotification::new(
                        poller_session.clone(),
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                            poller_tool_call_id.clone(),
                            ToolCallUpdateFields::new()
                                .title(title)
                                .status(ToolCallStatus::InProgress)
                                .content(vec![msg.into()]),
                        )),
                    );
                    if cx_for_poller.send_notification(notification).is_err() {
                        break;
                    }
                }
                Ok(())
            })
            .ok();
        }

        // cached models still take 10-30s to load weights; show a spinner
        if !needs_download {
            let cached_display_name = models::local_picker_items()
                .into_iter()
                .find(|item| item.config.model_id == model_id)
                .map(|item| item.display_name.clone())
                .unwrap_or_else(|| model_id.to_string());

            self.send_tool_call_update(
                cx,
                args.session_id.clone(),
                SessionUpdate::ToolCall(
                    ToolCall::new(
                        tool_call_id.clone(),
                        format!("Loading {cached_display_name}"),
                    )
                    .kind(ToolKind::Think)
                    .status(ToolCallStatus::InProgress)
                    .content(vec![format!("Loading {cached_display_name}…").into()]),
                ),
            )
            .ok();

            // tick every 5s so the user knows we haven't frozen
            let cx_for_spinner = cx.clone();
            let spinner_session = args.session_id.clone();
            let spinner_name = cached_display_name.clone();
            let spinner_stop = Arc::clone(&stop_flag);
            let spinner_tool_call_id = tool_call_id.clone();
            let load_start = std::time::Instant::now();

            cx.spawn(async move {
                const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
                let mut tick: usize = 0;
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
                interval.tick().await; // consume the immediate first tick

                while !spinner_stop.load(Ordering::Relaxed) {
                    interval.tick().await;

                    if spinner_stop.load(Ordering::Relaxed) {
                        break;
                    }

                    let elapsed = load_start.elapsed();
                    let elapsed_str = if elapsed.as_secs() >= 60 {
                        format!("{}m {:02}s", elapsed.as_secs() / 60, elapsed.as_secs() % 60)
                    } else {
                        format!("{}s", elapsed.as_secs())
                    };
                    let frame = SPINNER[tick % SPINNER.len()];
                    tick += 1;

                    let msg = format!("{frame} Loading {spinner_name}… ({elapsed_str})");
                    let notification = SessionNotification::new(
                        spinner_session.clone(),
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                            spinner_tool_call_id.clone(),
                            ToolCallUpdateFields::new()
                                .status(ToolCallStatus::InProgress)
                                .content(vec![msg.into()]),
                        )),
                    );
                    if cx_for_spinner.send_notification(notification).is_err() {
                        break;
                    }
                }
                Ok(())
            })
            .ok();
        }

        let switch_result = self.switch_model_by_id(model_id).await;

        stop_flag.store(true, Ordering::Relaxed);

        match switch_result {
            Ok(new_config) => {
                // Route inference back on-device (in case we were on a cloud tier).
                self.reset_to_local_backend().await;
                // Selecting an on-device model puts us in local mode.
                let _ = settings::set_local_inference(true);

                let completion_title = if needs_download {
                    format!("✓ {} downloaded and loaded", new_config.display_name)
                } else {
                    format!("✓ Switched to {}", new_config.display_name)
                };
                let completion_body = if needs_download {
                    format!("✓ {} downloaded and loaded.", new_config.display_name)
                } else {
                    format!("✓ Switched to {}.", new_config.display_name)
                };

                self.send_tool_call_update(
                    cx,
                    args.session_id.clone(),
                    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                        tool_call_id,
                        ToolCallUpdateFields::new()
                            .title(completion_title)
                            .status(ToolCallStatus::Completed)
                            .content(vec![completion_body.into()]),
                    )),
                )
                .ok();

                let config_options = {
                    let guard = self.current_model.lock().unwrap();
                    build_config_options(&guard, &args.session_id.to_string())
                };

                log::info!("model switch complete");
                Ok(SetSessionConfigOptionResponse::new(config_options))
            }
            Err(err) => {
                self.send_tool_call_update(
                    cx,
                    args.session_id.clone(),
                    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                        tool_call_id,
                        ToolCallUpdateFields::new()
                            .title("Model switch failed".to_string())
                            .status(ToolCallStatus::Failed)
                            .content(vec![format!("error loading model: {}", err.message).into()]),
                    )),
                )
                .ok();

                Err(err)
            }
        }
    }
}

// ── Config option helpers ─────────────────────────────────────────────────────

/// config option ID for the model picker in Zed's agent panel
const MODEL_CONFIG_ID: &str = "sigit-model";

/// config option ID for the Local Inference on/off toggle, so ACP clients
/// without slash-command support (e.g. Xcode) can still flip the mode from the
/// agent panel. A `boolean` option for clients that advertise
/// `session.configOptions.boolean`, a two-option `select` for the rest.
const LOCAL_INFERENCE_CONFIG_ID: &str = "sigit-local-inference";

/// Whether the connected client advertised boolean config options. One
/// process serves one ACP connection, so this is set once in `initialize`.
static CLIENT_BOOLEAN_CONFIG_OPTIONS: AtomicBool = AtomicBool::new(false);

/// Whether the connected client advertised URL-mode elicitation, which
/// `authenticate` uses to hand the sign-in page to the editor.
static CLIENT_ELICITATION_URL: AtomicBool = AtomicBool::new(false);

/// `select` value ids for the Local Inference toggle.
const LOCAL_INFERENCE_ON: &str = "local-inference-on";
const LOCAL_INFERENCE_OFF: &str = "local-inference-off";

/// config option ID for the Permissions dropdown (issue #76): flips the
/// session between asking for approval, running tools unattended, and plan
/// mode, without touching `settings.toml`.
const PERMISSION_MODE_CONFIG_ID: &str = "sigit-permission-mode";

/// `select` value ids for the Permissions dropdown.
const PERMISSION_MODE_MANUAL: &str = "permission-mode-manual";
const PERMISSION_MODE_AUTO: &str = "permission-mode-auto";
const PERMISSION_MODE_PLAN: &str = "permission-mode-plan";

/// The Permissions modes as `(id, name, description)`, in display order. Both
/// the config option and the legacy `modes` selector are built from this, so
/// a client sees the same three entries whichever one it renders.
const PERMISSION_MODES: [(&str, &str, &str); 3] = [
    (
        PERMISSION_MODE_MANUAL,
        "Manual",
        "Ask before running mutating tools",
    ),
    (
        PERMISSION_MODE_AUTO,
        "Auto",
        "Run tools without asking, subject to settings.toml rules",
    ),
    (
        PERMISSION_MODE_PLAN,
        "Plan",
        "Research only; no edits or commands",
    ),
];

/// The Permissions mode governing a session right now. Derived, never
/// stored — see `permissions.rs`.
fn current_permission_mode(session_key: &str) -> &'static str {
    if permissions::plan_mode(session_key) {
        return PERMISSION_MODE_PLAN;
    }
    match permissions::effective_mode(session_key) {
        settings::PermissionMode::Allow => PERMISSION_MODE_AUTO,
        settings::PermissionMode::Ask | settings::PermissionMode::Deny => PERMISSION_MODE_MANUAL,
    }
}

/// Switch a session to one of [`PERMISSION_MODES`]. Returns the status line
/// to show the user, or `None` for an id that is not a mode.
fn apply_permission_mode(session_key: &str, mode_id: &str) -> Option<&'static str> {
    match mode_id {
        PERMISSION_MODE_MANUAL => {
            permissions::set_plan_mode(session_key, false);
            permissions::set_session_mode(session_key, Some(settings::PermissionMode::Ask));
            Some("Permissions: Manual — the agent asks before running mutating tools.")
        }
        PERMISSION_MODE_AUTO => {
            permissions::set_plan_mode(session_key, false);
            permissions::set_session_mode(session_key, Some(settings::PermissionMode::Allow));
            Some("Permissions: Auto — tools run without asking, subject to settings.toml rules.")
        }
        PERMISSION_MODE_PLAN => {
            permissions::set_plan_mode(session_key, true);
            Some(
                "Permissions: Plan — the agent researches with read-only tools and presents \
                 a plan; edits and commands are blocked.",
            )
        }
        _ => None,
    }
}

/// The same three modes as the Permissions config option, in the shape ACP
/// had before config options existed. The spec is retiring it, and a client
/// that reads config options is told to ignore it, so this is here for
/// clients that only render the mode selector (issue #148).
fn build_session_modes(session_key: &str) -> SessionModeState {
    let modes = PERMISSION_MODES
        .iter()
        .map(|&(id, name, description)| {
            SessionMode::new(id, name).description(description.to_string())
        })
        .collect();
    SessionModeState::new(current_permission_mode(session_key), modes)
}

/// Replace non-ASCII chars so a downstream byte-index truncation can't split a
/// multi-byte char. Zed slices the model-picker label at a fixed byte offset
/// (`agent_ui/src/config_options.rs`) and panics — crashing the whole editor —
/// when the cut lands mid-glyph (e.g. inside `☁` or `·`). Mapping to `-` keeps
/// separators readable; ASCII bytes are always char boundaries.
fn ascii_safe(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii() { c } else { '-' })
        .collect()
}

fn build_config_options(
    current_model: &ModelConfig,
    session_key: &str,
) -> Vec<SessionConfigOption> {
    build_config_options_for(&current_model.model_id, session_key)
}

/// The config options for a session whose selected model is `current_model_id`.
/// Only the id matters, which is what lets a session that is not the live one
/// have its options built without installing it.
fn build_config_options_for(current_model_id: &str, session_key: &str) -> Vec<SessionConfigOption> {
    // The full list, including the siGit Code Cloud tiers, so the panel picker
    // mirrors the TUI `/models`. Cloud entries are sign-in gated at selection.
    let items = models::build_model_picker_items();
    let active_kind = models::active_inference_kind();

    let tagged: Vec<(models::InferenceKind, SessionConfigSelectOption)> = items
        .iter()
        .filter(|item| item.cache_health != setup::ModelCacheHealth::Incomplete)
        .map(|item| {
            let mut desc_parts = Vec::new();
            // Options in the inactive group stay visible but cannot be picked;
            // `handle_set_session_config_option` refuses them.
            if item.source.kind() != active_kind {
                desc_parts.push(
                    match active_kind {
                        models::InferenceKind::Local => "Unavailable while Local inference is on",
                        models::InferenceKind::Cloud => "Unavailable while Local inference is off",
                    }
                    .to_string(),
                );
            }
            if item.tool_calling {
                desc_parts.push("tool calling".to_string());
            }
            // The editor offers image attachments for every model, because
            // the capability is per connection. This is where the user can see
            // which models will actually look at one.
            if item
                .cloud_tier
                .as_deref()
                .is_some_and(provider::tier_accepts_images)
            {
                desc_parts.push("reads images".to_string());
            }
            desc_parts.push(format!(
                "{} context",
                models::format_context_window_short(item.context_window_tokens)
            ));
            desc_parts.push(item.description.clone());
            if item.cache_health == setup::ModelCacheHealth::NotDownloaded {
                desc_parts.push("download on select".to_string());
            }
            // ASCII-only for the same reason as the name (see `ascii_safe`).
            let description = ascii_safe(&desc_parts.join(" - "));
            // Keep labels short for the Zed bottom bar. Source/routing detail
            // belongs in descriptions; the selected value is rendered without
            // the config-option title, so repeated badges become visual noise.
            let source_badge = if item.cloud_tier.is_some() {
                ""
            } else if item.cache_health == setup::ModelCacheHealth::NotDownloaded {
                " [Onde]"
            } else {
                match item.source_label.as_str() {
                    "Onde" => " [Onde]",
                    "HuggingFace" => " [HuggingFace]",
                    _ => "",
                }
            };
            // For cloud tiers use just the tier title (e.g. "Balanced"). The
            // display name can carry non-ASCII (the cloud tier label is
            // "siGit Code Cloud · Balanced"), so sanitize the whole label.
            let base_name = match &item.cloud_tier {
                Some(tier) => crate::provider::tier_title(tier),
                None => item.display_name.clone(),
            };
            let name = ascii_safe(&format!(
                "{base_name} - {}{source_badge}",
                models::format_context_window(item.context_window_tokens)
            ));
            let option = SessionConfigSelectOption::new(
                SessionConfigValueId::new(item.config.model_id.as_str()),
                name,
            )
            .description(description);
            (item.source.kind(), option)
        })
        .collect();

    // Two groups, the active one first. ACP has no disabled flag on an option,
    // so the inactive group is labelled and the agent refuses a pick from it.
    let mut groups: Vec<SessionConfigSelectGroup> = Vec::new();
    for kind in [active_kind, other_inference_kind(active_kind)] {
        let options: Vec<SessionConfigSelectOption> = tagged
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, option)| option.clone())
            .collect();
        if options.is_empty() {
            continue;
        }
        let (id, base, hint) = match kind {
            models::InferenceKind::Local => (
                "sigit-on-device",
                "siGit Code on-device",
                "turn on Local inference to use",
            ),
            models::InferenceKind::Cloud => (
                "sigit-cloud",
                "siGit Code Cloud",
                "turn off Local inference to use",
            ),
        };
        let name = if kind == active_kind {
            format!("{base} (active)")
        } else {
            ascii_safe(&format!("{base} - {hint}"))
        };
        groups.push(SessionConfigSelectGroup::new(id, name, options));
    }

    // Local Inference on/off toggle, modeled as a two-option select so panel-only
    // ACP clients (no slash commands) can flip the mode.
    let local_on = settings::local_inference_enabled();
    let local_current = SessionConfigValueId::new(if local_on {
        LOCAL_INFERENCE_ON
    } else {
        LOCAL_INFERENCE_OFF
    });
    let local_options = vec![
        SessionConfigSelectOption::new(
            SessionConfigValueId::new(LOCAL_INFERENCE_ON),
            "Local".to_string(),
        )
        .description("Run inference on-device; on-device models are selectable".to_string()),
        SessionConfigSelectOption::new(
            SessionConfigValueId::new(LOCAL_INFERENCE_OFF),
            "Cloud".to_string(),
        )
        .description("Use siGit Code Cloud; cloud tiers are selectable".to_string()),
    ];
    let local_option = if CLIENT_BOOLEAN_CONFIG_OPTIONS.load(Ordering::Relaxed) {
        SessionConfigOption::boolean(LOCAL_INFERENCE_CONFIG_ID, "Local inference", local_on)
    } else {
        SessionConfigOption::select(
            LOCAL_INFERENCE_CONFIG_ID,
            "Inference",
            local_current,
            local_options,
        )
    }
    .description("Toggle on-device inference; changes which models are selectable");

    // Permissions dropdown (issue #76): Manual (ask), Auto (run unattended),
    // Plan (research only).
    let permission_current = SessionConfigValueId::new(current_permission_mode(session_key));
    let permission_options: Vec<_> = PERMISSION_MODES
        .iter()
        .map(|&(id, name, description)| {
            SessionConfigSelectOption::new(SessionConfigValueId::new(id), name.to_string())
                .description(description.to_string())
        })
        .collect();
    let permission_option = SessionConfigOption::select(
        PERMISSION_MODE_CONFIG_ID,
        "Permissions",
        permission_current,
        permission_options,
    )
    .category(SessionConfigOptionCategory::Mode)
    .description("How tool calls are approved for this session");

    // There is nothing to toggle without an engine.
    let local_option = on_device::AVAILABLE.then_some(local_option);

    if groups.is_empty() {
        return local_option
            .into_iter()
            .chain([permission_option])
            .collect();
    }

    let current_value = SessionConfigValueId::new(current_model_id);

    let model_description = if on_device::AVAILABLE {
        "On-device models or siGit Code Cloud tiers, depending on Local inference"
    } else {
        "siGit Code Cloud tiers"
    };
    let model_option = SessionConfigOption::select(MODEL_CONFIG_ID, "Model", current_value, groups)
        .category(SessionConfigOptionCategory::Model)
        .description(model_description);

    [Some(model_option), local_option, Some(permission_option)]
        .into_iter()
        .flatten()
        .collect()
}

fn other_inference_kind(kind: models::InferenceKind) -> models::InferenceKind {
    match kind {
        models::InferenceKind::Local => models::InferenceKind::Cloud,
        models::InferenceKind::Cloud => models::InferenceKind::Local,
    }
}

/// Which inference group a picker model id belongs to.
fn model_kind_of(model_id: &str) -> models::InferenceKind {
    if model_id.starts_with("sigit-cloud:") {
        models::InferenceKind::Cloud
    } else {
        models::InferenceKind::Local
    }
}

/// returns `(config, max_tokens, tool_calling)` for a picker model_id, or None
fn resolve_model_config(model_id: &str) -> Option<(ModelConfig, u64, bool)> {
    let items = models::local_picker_items();
    items
        .into_iter()
        .find(|item| {
            item.config.model_id == model_id
                && item.cache_health != setup::ModelCacheHealth::Incomplete
        })
        .map(|item| (item.config, item.max_tokens, item.tool_calling))
}

// ── Slash commands ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum SlashCommand {
    Help,
    Clear,
    Status,
    Models(Option<usize>),
    /// toggle on-device inference mode. `Some(true/false)` sets it, `None` flips it.
    Local(Option<bool>),
    /// List discovered Agent Skills.
    Skills,
    /// List configured subagent types (`.sigit/agents/*.md`) for `task`.
    Agents,
    /// List discovered user-defined commands (`.sigit/commands/*.md`).
    Commands,
    /// List configured MCP servers and their tools.
    Mcp,
    /// Explicitly load the selected (or default) on-device model.
    Load,
    /// `/login <email> <password>` — the raw argument, parsed when executed.
    Login(Option<String>),
    Logout,
    Whoami,
    /// Re-sync session state (auth, backend, picker) without a new session.
    Reload,
    /// Toggle plan mode (read-only research; mutating tools denied with a
    /// prompt to present a plan). `Some(true/false)` sets it, `None` flips it.
    Plan(Option<bool>),
    /// Show the effective permission policy for this session.
    Permissions,
    /// Summarize-and-shrink the conversation history on demand.
    Compact,
    /// Generate (or improve) the repo's AGENTS.md by running an agent turn
    /// with [`instructions::INIT_PROMPT`] as the user text.
    Init,
    Exit,
    /// An unrecognized command word, plus whatever followed it on the line
    /// (untouched — a caller may still resolve it as a user-defined command
    /// before falling back to "unknown command").
    Unknown(String, Option<String>),
}

fn parse_slash(input: &str) -> Option<SlashCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or("");
    let argument = parts.next().map(str::trim);
    Some(match command {
        "/help" => SlashCommand::Help,
        "/clear" => SlashCommand::Clear,
        "/status" => SlashCommand::Status,
        "/models" => SlashCommand::Models(argument.and_then(|v| v.parse::<usize>().ok())),
        "/local" => SlashCommand::Local(parse_on_off(argument)),
        "/skills" => SlashCommand::Skills,
        "/agents" => SlashCommand::Agents,
        "/commands" => SlashCommand::Commands,
        "/mcp" => SlashCommand::Mcp,
        "/load" => SlashCommand::Load,
        "/login" => SlashCommand::Login(argument.map(str::to_string)),
        "/logout" => SlashCommand::Logout,
        "/whoami" => SlashCommand::Whoami,
        "/reload" => SlashCommand::Reload,
        "/plan" => SlashCommand::Plan(parse_on_off(argument)),
        "/permissions" => SlashCommand::Permissions,
        "/compact" => SlashCommand::Compact,
        "/init" => SlashCommand::Init,
        "/exit" | "/quit" | "/q" => SlashCommand::Exit,
        other => SlashCommand::Unknown(other.to_string(), argument.map(str::to_string)),
    })
}

/// Resolves an ACP `resource_link` URI to a local path and an optional line
/// range. Parsing with `url` decodes percent escapes (`%20`, non-ASCII names),
/// maps Windows drive URIs, and reads `#` only as the fragment separator, so a
/// `#` inside a file name stays part of the path. `None` for anything that is
/// not a local `file:` URI.
fn parse_file_link(uri: &str) -> Option<(PathBuf, Option<(usize, usize)>)> {
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    let path = url.to_file_path().ok()?;
    let range = url.fragment().and_then(parse_line_range);
    Some((path, range))
}

/// Parses a line fragment into a 1-based inclusive `(start, end)`: `L207:219`
/// (what Zed sends), `L207-219`, `L207-L219` (GitHub style), or a single line
/// `L207`. These are the forms Zed's own mention parser accepts. A range that
/// starts at 0 or runs backwards is no range, so the whole file is read.
fn parse_line_range(fragment: &str) -> Option<(usize, usize)> {
    let rest = fragment.strip_prefix('L')?;
    let (start, end) = rest
        .split_once(':')
        .or_else(|| rest.split_once('-'))
        .unwrap_or((rest, rest));
    let end = end.strip_prefix('L').unwrap_or(end);
    let start = start.parse::<usize>().ok()?;
    let end = end.parse::<usize>().ok()?;
    (start >= 1 && end >= start).then_some((start, end))
}

/// ACP clients may prepend context as separate text blocks before the user's
/// input. Search from the end so a standalone slash command in the final user
/// block is still dispatched locally instead of being buried in joined context.
fn parse_slash_from_prompt_texts<'a>(
    texts: impl DoubleEndedIterator<Item = &'a str>,
) -> Option<SlashCommand> {
    texts.rev().find_map(parse_slash)
}

/// `on`/`off` (and synonyms) → `Some(bool)`; missing or unrecognized → `None`
/// (meaning "toggle the current value").
fn parse_on_off(arg: Option<&str>) -> Option<bool> {
    match arg.map(|s| s.trim().to_ascii_lowercase())?.as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// One inference mode of the `/models` list: a card title, the mode shown as
/// its raw input, and its rows.
struct ModelGroup {
    title: String,
    description: &'static str,
    rows: String,
}

/// Send `/models` as one collapsible tool-call card per inference mode
/// (clients fold those behind a chevron), then a usage hint as system status.
fn send_models_list(
    agent: &SiGitAgent,
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    current_model: &ModelConfig,
) {
    let items = models::build_model_picker_items();
    if items.is_empty() {
        agent
            .send_assistant_message(
                cx,
                session_id.clone(),
                "No local models found. siGit Code will use the platform default model.",
            )
            .ok();
        return;
    }
    for group in render_models_list(
        &items,
        models::active_inference_kind(),
        &current_model.model_id,
    ) {
        agent
            .send_tool_call_update(
                cx,
                session_id.clone(),
                SessionUpdate::ToolCall(
                    ToolCall::new(format!("models-{}", uuid::Uuid::new_v4()), group.title)
                        .kind(ToolKind::Other)
                        .status(ToolCallStatus::Completed)
                        .raw_input(serde_json::Value::String(group.description.to_string()))
                        .content(vec![group.rows.into()]),
                ),
            )
            .ok();
    }
    agent
        .send_system_status(cx, session_id.clone(), "Use /models N to switch models.")
        .ok();
}

/// Group the picker items by inference mode. Numbers are the global picker
/// index, since `/models N` indexes the same (kind-sorted) list.
fn render_models_list(
    items: &[models::ModelPickerItem],
    active: models::InferenceKind,
    current_id: &str,
) -> Vec<ModelGroup> {
    let mut groups = Vec::new();
    let mut start = 0;
    while start < items.len() {
        let kind = items[start].source.kind();
        let end = items[start..]
            .iter()
            .position(|item| item.source.kind() != kind)
            .map_or(items.len(), |offset| start + offset);
        let group = &items[start..end];

        let mut title = match kind {
            models::InferenceKind::Cloud => "siGit Code Cloud".to_string(),
            models::InferenceKind::Local => "siGit Code on-device".to_string(),
        };
        if kind == active {
            title.push_str(" (active)");
        }
        if let Some(selected) = group.iter().find(|item| item.config.model_id == current_id) {
            let selected_name = match &selected.cloud_tier {
                Some(tier) => provider::tier_title(tier),
                None => selected.display_name.clone(),
            };
            title.push_str(&format!(" · {selected_name}"));
        }

        let mut rows = Vec::new();
        for (offset, item) in group.iter().enumerate() {
            let number = start + offset + 1;
            let current_badge = if item.config.model_id == current_id {
                "  ← current"
            } else {
                ""
            };
            let tool_badge = if item.tool_calling {
                "  tool calling"
            } else {
                ""
            };
            if let Some(tier) = &item.cloud_tier {
                rows.push(format!(
                    "{number}. {}{tool_badge}{current_badge}",
                    provider::tier_title(tier)
                ));
                continue;
            }
            let health_badge = match item.cache_health {
                setup::ModelCacheHealth::Complete => "",
                setup::ModelCacheHealth::Incomplete => "  ! incomplete cache",
                setup::ModelCacheHealth::NotDownloaded => "  ↓ download on select",
            };
            let source = match item.source_label.as_str() {
                "Onde" => "  [Onde]",
                "HuggingFace" => "  [HuggingFace]",
                _ => "  [default]",
            };
            rows.push(format!(
                "{number}. {}  {}{tool_badge}{health_badge}{current_badge}{source}",
                item.display_name, item.description,
            ));
        }
        groups.push(ModelGroup {
            title,
            description: match kind {
                models::InferenceKind::Cloud => "Onde Cloud inference",
                models::InferenceKind::Local => "On-device inference",
            },
            rows: rows.join("\n"),
        });
        start = end;
    }
    groups
}

async fn exec_slash_acp(
    agent: &SiGitAgent,
    cx: &ConnectionTo<Client>,
    session_id: SessionId,
    command: SlashCommand,
) -> agent_client_protocol::Result<PromptResponse> {
    match command {
        SlashCommand::Local(_) | SlashCommand::Load if !on_device::AVAILABLE => {
            agent
                .send_assistant_message(cx, session_id, on_device::NOT_BUILT)
                .ok();
        }
        SlashCommand::Help => {
            agent
                .send_assistant_message(
                    cx,
                    session_id,
                    on_device::help_text(
                        "/help          - show this message\n\
                     /models        - list available models\n\
                     /models N      - switch to model N\n\
                     /local [on|off]- toggle on-device inference mode\n\
                     /skills        - list available Agent Skills\n\
                     /agents        - list configured subagent types (.sigit/agents/*.md)\n\
                     /commands      - list user-defined commands (.sigit/commands/*.md)\n\
                     /<skill-name> [task] - run an Agent Skill, optionally on a task\n\
                     /mcp           - list MCP servers and their tools\n\
                     /load          - load the selected on-device model\n\
                     /login E P     - sign in to siGit Code Cloud\n\
                     /logout        - sign out\n\
                     /whoami        - show the signed-in account\n\
                     /reload        - re-sync sign-in and model state\n\
                     /plan [on|off] - plan mode: research only, no edits or commands\n\
                     /permissions   - show the tool permission policy\n\
                     /compact       - summarize and shrink conversation history\n\
                     /init          - generate or improve the repo's AGENTS.md\n\
                     /clear         - wipe conversation history\n\
                     /status        - show engine status\n\
                     /exit          - end this turn",
                    ),
                )
                .ok();
        }
        SlashCommand::Clear => {
            // Wipe the conversation on whichever backend holds it, keeping the
            // session context. Clearing only the engine left a cloud thread intact.
            let snapshot = agent.backend.lock().await.history_snapshot().await;
            let cleared = snapshot
                .iter()
                .filter(|message| message["role"] == "user")
                .count();
            let session_key = session_id.to_string();
            debug_assert_eq!(
                agent.active_session.lock().unwrap().as_deref(),
                Some(session_key.as_str()),
                "slash commands run only after handle_prompt activates their session"
            );
            let (cwd, roots) = {
                let mut sessions = agent.sessions.lock().unwrap();
                let state = sessions.get_mut(&session_key).ok_or_else(|| {
                    agent_client_protocol::Error::new(
                        ErrorCode::InvalidParams.into(),
                        format!("cannot clear unknown session {session_key}"),
                    )
                })?;
                state.conversation.clear();
                (state.cwd.clone(), state.additional_roots.clone())
            };
            agent.seed_conversation(&cwd, &roots, Vec::new()).await;
            permissions::reset_session(&session_key);
            // The saved session must not resurrect what the user just wiped.
            session_store::delete(&session_key);
            // The plan belongs to the conversation, so the wipe drops it too.
            // The empty plan is what clears the client's panel: without it the
            // editor keeps showing the list of the thread that no longer exists.
            tools::clear_todos(&session_key);
            agent
                .send_plan_update(cx, session_id.clone(), Plan::new(Vec::new()))
                .ok();
            // The wipe drops the session's Permissions override too; push the
            // refreshed chip so it doesn't keep showing a stale pick.
            let config_options = {
                let current = agent.current_model.lock().unwrap();
                build_config_options(&current, &session_key)
            };
            agent
                .send_tool_call_update(
                    cx,
                    session_id.clone(),
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
                )
                .ok();
            agent.send_current_mode(cx, session_id.clone());
            agent
                .send_assistant_message(
                    cx,
                    session_id,
                    format!("Cleared {cleared} turn(s). History is empty."),
                )
                .ok();
        }
        SlashCommand::Plan(value) => {
            let session_key = session_id.to_string();
            let enabled = value.unwrap_or_else(|| !permissions::plan_mode(&session_key));
            permissions::set_plan_mode(&session_key, enabled);
            let message = if enabled {
                "Plan mode ON — the agent researches with read-only tools and presents a \
                 plan; edits and commands are blocked until /plan off."
            } else {
                "Plan mode OFF — the agent may execute tools again (subject to the \
                 permission policy)."
            };
            // Keep the panel Permissions chip in step: /plan on moves it to
            // Plan, /plan off drops it back to whatever the session mode is.
            let config_options = {
                let current = agent.current_model.lock().unwrap();
                build_config_options(&current, &session_key)
            };
            agent
                .send_tool_call_update(
                    cx,
                    session_id.clone(),
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
                )
                .ok();
            agent.send_current_mode(cx, session_id.clone());
            agent.send_assistant_message(cx, session_id, message).ok();
        }
        SlashCommand::Permissions => {
            let summary = permissions::describe(&session_id.to_string());
            agent.send_assistant_message(cx, session_id, summary).ok();
        }
        SlashCommand::Compact => {
            let backend = agent.backend.lock().await.clone();
            let before = backend::estimate_tokens(&backend.history_snapshot().await);
            let message = match backend.compact_history(backend::COMPACT_KEEP_LAST).await {
                Ok(()) => {
                    let snapshot = backend.history_snapshot().await;
                    let after = backend::estimate_tokens(&snapshot);
                    // Keep the saved session in step with the compacted state.
                    agent.persist_session(cx, &session_id, &snapshot).await;
                    format!("Compacted history: ~{before} → ~{after} tokens (estimated).")
                }
                Err(error) => format!("Compaction failed: {error}"),
            };
            agent.send_assistant_message(cx, session_id, message).ok();
        }
        SlashCommand::Status if !on_device::AVAILABLE => {
            let model = agent.current_model.lock().unwrap().display_name.clone();
            let inference = if agent.backend.lock().await.is_remote() {
                "remote"
            } else {
                "not signed in"
            };
            let report = format!("model: {model}  inference: {inference}");
            agent.send_assistant_message(cx, session_id, report).ok();
        }
        SlashCommand::Status => {
            let info = agent.engine.info().await;
            let model = info.model_name.as_deref().unwrap_or("(none)");
            let memory = info.approx_memory.as_deref().unwrap_or("unknown");
            let mut report = format!(
                "status: {:?}  model: {}  memory: {}  history: {} turns",
                info.status, model, memory, info.history_length,
            );
            // Only worth a line when the project has more than one root —
            // otherwise it just repeats what the editor already shows.
            let extra_roots = workspace::additional_roots();
            if !extra_roots.is_empty() {
                let cwd = agent
                    .session_cwd
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
                    .unwrap_or_else(|| PathBuf::from("."));
                report.push_str(&format!("\nproject roots: {} (primary)", cwd.display()));
                for root in &extra_roots {
                    report.push_str(&format!(", {}", root.display()));
                }
            }
            agent.send_assistant_message(cx, session_id, report).ok();
        }
        SlashCommand::Models(None) => {
            let current_model = agent.current_model.lock().unwrap().clone();
            send_models_list(agent, cx, &session_id, &current_model);
        }
        SlashCommand::Skills => {
            agent
                .send_assistant_message(cx, session_id, skills::format_skills_list())
                .ok();
        }
        SlashCommand::Agents => {
            agent
                .send_assistant_message(cx, session_id, subagents::format_agent_types_list())
                .ok();
        }
        SlashCommand::Commands => {
            agent
                .send_assistant_message(cx, session_id, commands::format_commands_list())
                .ok();
        }
        SlashCommand::Mcp => {
            agent
                .send_assistant_message(cx, session_id, mcp::status_summary())
                .ok();
        }
        SlashCommand::Models(Some(number)) => {
            let items = models::build_model_picker_items();
            let index = number.saturating_sub(1);
            match items.get(index).cloned() {
                None => {
                    agent
                        .send_assistant_message(
                            cx,
                            session_id,
                            format!("error: no model #{number} - type /models to see the list."),
                        )
                        .ok();
                }
                Some(model) if model.cloud_tier.is_some() => {
                    // siGit Code Cloud tier: swap backend, sign-in gated.
                    let tier = model.cloud_tier.clone().unwrap_or_default();
                    let message = match agent.switch_to_cloud_tier(&tier).await {
                        Some(display_name) => format!("Switched to {display_name}."),
                        None => CLOUD_LOGIN_PROMPT.to_string(),
                    };
                    agent.send_assistant_message(cx, session_id, message).ok();
                }
                Some(model) => {
                    if model.cache_health == setup::ModelCacheHealth::Incomplete {
                        agent
                            .send_assistant_message(
                                cx,
                                session_id,
                                format!(
                                    "error: {} has an incomplete local cache and cannot be selected yet.",
                                    model.display_name
                                ),
                            )
                            .ok();
                    } else if model.cache_health == setup::ModelCacheHealth::NotDownloaded {
                        agent
                            .send_assistant_message(
                                cx,
                                session_id.clone(),
                                format!(
                                    "Downloading and loading {} ({})… this may take a few minutes.",
                                    model.display_name, model.description
                                ),
                            )
                            .ok();

                        match agent.switch_model_by_id(&model.config.model_id).await {
                            Ok(new_config) => {
                                agent.reset_to_local_backend().await;
                                let _ = settings::set_local_inference(true);
                                agent
                                    .send_assistant_message(
                                        cx,
                                        session_id,
                                        format!(
                                            "✓ Downloaded and switched to {}",
                                            new_config.display_name
                                        ),
                                    )
                                    .ok();
                            }
                            Err(err) => {
                                agent
                                    .send_assistant_message(
                                        cx,
                                        session_id,
                                        format!("error downloading model: {}", err.message),
                                    )
                                    .ok();
                            }
                        }
                    } else {
                        agent
                            .send_assistant_message(
                                cx,
                                session_id.clone(),
                                format!("Loading {}...", model.display_name),
                            )
                            .ok();

                        let switched = agent.switch_model_by_id(&model.config.model_id).await?;
                        agent.reset_to_local_backend().await;
                        let _ = settings::set_local_inference(true);

                        agent
                            .send_assistant_message(
                                cx,
                                session_id,
                                format!("Switched to {}.", switched.display_name),
                            )
                            .ok();
                    }
                }
            }
        }
        SlashCommand::Local(value) => {
            let enabled = value.unwrap_or(!settings::local_inference_enabled());
            let message = match settings::set_local_inference(enabled) {
                Ok(()) if enabled => "Local inference is on. On-device models are selectable; \
                     pick one with /models."
                    .to_string(),
                Ok(()) => "Local inference is off. siGit Code Cloud tiers are selectable; \
                     pick one with /models."
                    .to_string(),
                Err(error) => format!("error: could not save local inference setting: {error}"),
            };
            agent
                .send_assistant_message(cx, session_id.clone(), message)
                .ok();
            // Refresh the panel so the Model picker reflects the new emphasis.
            let config_options = {
                let current = agent.current_model.lock().unwrap();
                build_config_options(&current, &session_id.to_string())
            };
            agent
                .send_tool_call_update(
                    cx,
                    session_id,
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
                )
                .ok();
        }
        SlashCommand::Load => {
            // Explicitly load the on-device model. This is the only path that
            // brings a local model into memory; prompts never do it implicitly.
            // If a cloud tier is active, fall back to a local default so we don't
            // try to load the (file-less) cloud config as GGUF.
            let on_cloud = {
                let guard = agent.current_model.lock().unwrap();
                guard.model_id.starts_with("sigit-cloud:")
            };
            if on_cloud {
                let default_config = default_local_model_config();
                *agent.current_model.lock().unwrap() = default_config;
                agent.reset_to_local_backend().await;
            }
            // Loading an on-device model puts us in local inference mode.
            let _ = settings::set_local_inference(true);
            // `await_model_ready` drives the download/load progress UI and reports
            // success or failure to the editor.
            agent.start_startup_model_load_if_needed();
            agent.await_model_ready(cx, &session_id).await?;
        }
        SlashCommand::Login(argument) => {
            let message = match argument.as_deref().and_then(account::parse_login_args) {
                Some((email, password)) => match account::authenticate(&email, &password).await {
                    Ok(email) => format!(
                        "Signed in as {email}. Pick a siGit Code Cloud tier in /models to use it."
                    ),
                    Err(error) => format!("Login failed: {error}"),
                },
                // A bare `/login` takes the browser route, same as the editor's
                // sign-in button.
                None => browser_login_message()
                    .await
                    .unwrap_or_else(|message| message),
            };
            mcp::refresh_session_auth().await;
            agent.send_system_notice(cx, session_id, message).ok();
        }
        SlashCommand::Logout => {
            let message = agent.sign_out(cx).await;
            agent.send_system_notice(cx, session_id, message).ok();
        }
        SlashCommand::Whoami => {
            let message = account::status_line().await;
            agent.send_system_notice(cx, session_id, message).ok();
        }
        SlashCommand::Reload => {
            agent.handle_reload(cx, session_id).await;
        }
        SlashCommand::Exit => {
            agent
                .send_assistant_message(
                    cx,
                    session_id,
                    "Use the panel controls to close or switch threads.",
                )
                .ok();
        }
        SlashCommand::Init => {
            // Handled in the prompt path (it runs a real turn); reaching this
            // arm means a caller forgot that special case.
            agent
                .send_assistant_message(cx, session_id, "Send /init as a prompt to run it.")
                .ok();
        }
        SlashCommand::Unknown(command, _) => {
            agent
                .send_assistant_message(
                    cx,
                    session_id,
                    format!(
                        "unknown command: {command}. Type /commands to list user-defined commands."
                    ),
                )
                .ok();
        }
    }

    Ok(PromptResponse::new(StopReason::EndTurn))
}

// ── Request dispatch helper ───────────────────────────────────────────────────

fn handle_response<T: agent_client_protocol::JsonRpcResponse>(
    responder: Responder<T>,
    result: agent_client_protocol::Result<T>,
) -> agent_client_protocol::Result<()> {
    match result {
        Ok(resp) => responder.respond(resp),
        Err(err) => responder.respond_with_error(err),
    }
}

// ── Download progress helpers ─────────────────────────────────────────────────

/// total bytes on disk under `path`. needed because hf-hub uses staging
/// names during download, so we can't just stat the final blobs.
fn dir_size_recursive(path: &std::path::Path) -> u64 {
    let mut total: u64 = 0;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if entry_path.is_dir() {
            total += dir_size_recursive(&entry_path);
        } else if let Ok(meta) = entry_path.metadata() {
            total += meta.len();
        }
    }
    total
}

fn format_size_human(bytes: u64) -> String {
    const GB: u64 = 1_073_741_824;
    const MB: u64 = 1_048_576;
    const KB: u64 = 1_024;
    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.0} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn progress_bar(pct: u8, width: usize) -> String {
    let filled = ((pct as usize) * width) / 100;
    let empty = width.saturating_sub(filled);
    format!("[{}{}]", "█".repeat(filled), "░".repeat(empty))
}

// ── Output capture ────────────────────────────────────────────────────────────

/// redirect stdout+stderr to `$TMPDIR/sigit.log` at the fd level so
/// mistralrs/tracing noise never hits the terminal. returns two dup'd
/// fds to the real tty: one for ratatui, one for cleanup (ratatui 0.29
/// doesn't expose `writer_mut()`).
#[cfg(unix)]
fn redirect_output_to_log() -> anyhow::Result<(std::fs::File, std::fs::File)> {
    let log_path = std::env::temp_dir().join("sigit.log");
    let log_file = std::fs::File::create(&log_path)?;
    let log_fd = log_file.as_raw_fd();

    // two copies: ratatui needs one, cleanup needs another
    let saved_tui = unsafe { libc::dup(libc::STDOUT_FILENO) };
    anyhow::ensure!(
        saved_tui >= 0,
        "dup(stdout) for tui failed: {}",
        std::io::Error::last_os_error()
    );
    let saved_cleanup = unsafe { libc::dup(libc::STDOUT_FILENO) };
    anyhow::ensure!(
        saved_cleanup >= 0,
        "dup(stdout) for cleanup failed: {}",
        std::io::Error::last_os_error()
    );

    unsafe {
        libc::dup2(log_fd, libc::STDOUT_FILENO);
        libc::dup2(log_fd, libc::STDERR_FILENO);
    }

    // safe to drop log_file; dup2 keeps the fd alive via stdout/stderr

    Ok((unsafe { std::fs::File::from_raw_fd(saved_tui) }, unsafe {
        std::fs::File::from_raw_fd(saved_cleanup)
    }))
}

// ── Logging ───────────────────────────────────────────────────────────────────

/// in TUI mode stderr is the log file (redirected earlier);
/// in ACP mode it's real stderr. either way, write there.
fn init_logging(is_tty: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_fmt::Subscriber::builder()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(!is_tty)
        .try_init();
}

// ── Interactive TUI mode ──────────────────────────────────────────────────────

/// boot the TUI and load the model on a background thread.
/// `tty` goes to ratatui; `cleanup_tty` is a separate fd for
/// LeaveAlternateScreen (ratatui 0.29 hides `writer_mut()`).
#[cfg(unix)]
async fn run_interactive(tty: std::fs::File, mut cleanup_tty: std::fs::File) -> anyhow::Result<()> {
    // The TUI is one long-lived conversation and shares the key the permission
    // and session stores already use, so its tool calls are scoped to it —
    // background task ownership and the todo list — instead of the session-less
    // `""` key, which no teardown path can name.
    tools::set_active_session(Some(permissions::TUI_SESSION));

    let engine = Arc::new(OnDeviceEngine::new());

    let startup_selection = setup::startup_model_selection();
    let startup_model_name = startup_selection
        .as_ref()
        .map(|selection| selection.display_name.clone())
        .unwrap_or_else(|| on_device::default_model_config().display_name);

    // Signals the loading phase to finish. On-device models are no longer loaded
    // at startup, so this resolves immediately for both backends; it stays a
    // channel so the loading-phase plumbing in `chat::run_with` is unchanged.
    let (load_tx, load_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    // The launch directory and its project instruction files, injected into the
    // system prompt so the TUI shares the same always-on project context the
    // ACP sessions get.
    let with_instructions = |base: String| with_launch_context(&base);

    // Pick the inference backend: a configured provider if present, else on-device.
    let (inference_backend, startup_model_name): (Arc<dyn InferenceBackend>, String) =
        match provider::active_provider() {
            Some(provider) => {
                log::info!(
                    "inference: using {} (model {}) at {}",
                    provider.display_name,
                    provider.model,
                    provider.base_url
                );
                // No local model to load; the endpoint is ready immediately.
                let _ = load_tx.send(Ok(()));
                let label = provider.display_name.clone();
                register_subagent_factory_for(&provider);
                let backend = Arc::new(
                    OpenAiBackend::new(
                        provider.base_url,
                        provider.api_key,
                        provider.model,
                        Some(with_instructions(system_prompt_for_model(true))),
                    )
                    .with_session_token(provider.session_token),
                ) as Arc<dyn InferenceBackend>;
                (backend, label)
            }
            None => {
                // Honor the Local Inference toggle: when off and signed in, start
                // on a cloud tier. Otherwise bring up on-device WITHOUT loading a
                // model — the user loads it explicitly with /load (or /models), so
                // the UI comes up immediately. Project instructions are injected at
                // load time in `chat.rs`.
                let cloud_when_off = if settings::local_inference_enabled() {
                    None
                } else {
                    provider::cloud_tier_provider(provider::DEFAULT_CLOUD_TIER)
                };

                match cloud_when_off {
                    Some(provider) => {
                        log::info!(
                            "inference: local inference off; using {} (model {})",
                            provider.display_name,
                            provider.model
                        );
                        let _ = load_tx.send(Ok(()));
                        let label = provider.display_name.clone();
                        register_subagent_factory_for(&provider);
                        let backend = Arc::new(
                            OpenAiBackend::new(
                                provider.base_url,
                                provider.api_key,
                                provider.model,
                                Some(with_instructions(system_prompt_for_model(true))),
                            )
                            .with_session_token(provider.session_token),
                        ) as Arc<dyn InferenceBackend>;
                        (backend, label)
                    }
                    None => {
                        if on_device::AVAILABLE && !settings::local_inference_enabled() {
                            log::warn!(
                                "local inference is off but no account is signed in; \
                                 bringing up on-device. Run /login or /local on."
                            );
                        }
                        let _ = load_tx.send(Ok(()));
                        // On-device inference has a single shared history; no
                        // subagent context is possible yet.
                        tools::set_subagent_factory(Box::new(|_system_prompt: &str| None));
                        let backend = Arc::new(LocalBackend::new(Arc::clone(&engine)))
                            as Arc<dyn InferenceBackend>;
                        (backend, startup_model_name)
                    }
                }
            }
        };

    // The saved output fd may be redirected even when stdin is a TTY.
    let program_status = if std::io::IsTerminal::is_terminal(&tty) {
        program_status::Reporter::new(tty.try_clone()?)
    } else {
        program_status::Reporter::new(std::io::sink())
    };
    crossterm::terminal::enable_raw_mode()?;
    let mut tty = BufWriter::new(tty);
    crossterm::execute!(tty, crossterm::terminal::EnterAlternateScreen)?;
    let term_backend = ratatui::backend::CrosstermBackend::new(tty);
    let mut terminal = ratatui::Terminal::new(term_backend)?;

    // polls load_rx with try_recv() each tick, no blocking
    let chat_result = chat::run_with(
        &mut terminal,
        engine,
        inference_backend,
        load_rx,
        startup_model_name,
        program_status,
    )
    .await;

    // cleanup fd because backend's writer is private
    crossterm::execute!(cleanup_tty, crossterm::terminal::LeaveAlternateScreen)?;
    cleanup_tty.flush()?;
    crossterm::terminal::disable_raw_mode()?;

    // restore real stdout/stderr for post-TUI error output
    #[cfg(unix)]
    {
        let cleanup_fd = cleanup_tty.as_raw_fd();
        unsafe {
            libc::dup2(cleanup_fd, libc::STDOUT_FILENO);
            libc::dup2(cleanup_fd, libc::STDERR_FILENO);
        }
    }

    // The conversation is over, however it ended (`/exit`, Ctrl+C, a panic in
    // the event loop). Drop what it owned — background tasks, the plan, the
    // permission grants and the abort slot — and detach the active session, so
    // nothing outlives the conversation. The saved history deliberately stays:
    // it is what `/resume` brings back on the next launch.
    let killed = tools::kill_session_tasks(permissions::TUI_SESSION);
    tools::clear_todos(permissions::TUI_SESSION);
    tools::forget_abort(permissions::TUI_SESSION);
    permissions::reset_session(permissions::TUI_SESSION);
    tools::set_active_session(None);
    log::info!("tui exit: {killed} background task(s) stopped");

    chat_result
}

// ── ACP server mode ───────────────────────────────────────────────────────────

/// The on-device model `/load` should bring up by default: the persisted
/// selection if it still resolves to a known local model, otherwise the built-in
/// default (`qwen25_3b`).
fn default_local_model_config() -> ModelConfig {
    setup::startup_model_selection()
        .as_ref()
        .and_then(|selection| {
            selection.selected_model.as_ref().and_then(|selected| {
                models::local_picker_items()
                    .into_iter()
                    .find(|item| {
                        item.config.model_id == selected.model_id
                            && item
                                .config
                                .files
                                .iter()
                                .any(|file| file == &selected.gguf_file)
                    })
                    .map(|item| item.config)
            })
        })
        .unwrap_or_else(on_device::default_model_config)
}

fn parse_explicit_acp(args: &[String]) -> Result<bool, String> {
    if !args.iter().any(|arg| arg == "--acp") {
        return Ok(false);
    }
    if args.iter().any(|arg| arg != "--acp") {
        return Err("--acp does not accept additional arguments".to_string());
    }
    Ok(true)
}

async fn run_acp_server(auto_load_local_model: bool) -> anyhow::Result<()> {
    log::info!("ACP mode — starting agent server");

    let config = default_local_model_config();

    let needs_download = models::local_picker_items()
        .iter()
        .find(|item| item.config.model_id == config.model_id)
        .map(|item| item.cache_health != setup::ModelCacheHealth::Complete)
        .unwrap_or(true);

    log::info!(
        "ACP startup model selected: {} ({})",
        config.display_name,
        if needs_download {
            "needs download"
        } else {
            "cached"
        }
    );

    let engine = Arc::new(OnDeviceEngine::new());

    // The on-device model is never loaded implicitly; the user loads it with
    // `/load` (or by picking one in `/models`). So initialize/session/new stay
    // lightweight and `model_ready` starts true (nothing is loading).
    let model_ready = Arc::new(AtomicBool::new(true));
    let startup_model_load_started = Arc::new(AtomicBool::new(false));
    let model_load_error: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));

    let state = Arc::new(SiGitAgent::new(
        engine,
        config,
        model_ready,
        startup_model_load_started,
        model_load_error,
        needs_download,
        auto_load_local_model,
    ));

    // Honor the explicit provider override (OPENAI_BASE_URL/OPENAI_API_KEY or
    // an active providers.toml profile) in ACP mode too — the interactive
    // client already does. Without this the override was silently ignored here
    // and prompts insisted on a local model. It is also what lets the ACP
    // integration test drive the agent against a scripted endpoint
    // (tests/acp_permissions.rs). The model picker still shows the local
    // selection; overrides are a power-user escape hatch, not a tier.
    if let Some(cfg) = provider::active_provider() {
        log::info!(
            "inference: using {} (model {}) at {}",
            cfg.display_name,
            cfg.model,
            cfg.base_url
        );
        register_subagent_factory_for(&cfg);
        let override_backend: Arc<dyn InferenceBackend> = Arc::new(
            OpenAiBackend::new(
                cfg.base_url,
                cfg.api_key,
                cfg.model,
                Some(system_prompt_for_model(true)),
            )
            .with_session_token(cfg.session_token),
        );
        *state.backend.lock().await = override_backend;
    } else {
        // On-device inference has a single shared conversation history, so a
        // second concurrent subagent context is not possible yet.
        tools::set_subagent_factory(Box::new(|_system_prompt: &str| None));
    }

    let stdin = tokio::io::stdin().compat();
    let stdout = tokio::io::stdout().compat_write();
    let transport = ByteStreams::new(stdout, stdin);

    Agent
        .builder()
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: InitializeRequest, responder, cx: ConnectionTo<Client>| {
                    handle_response(responder, state.handle_initialize(&cx, req).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: AuthenticateRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    let request_id = responder.id().clone();
                    // A sign-in waits on the browser for minutes. Dropping it
                    // on `$/cancel_request` closes the loopback listener, and
                    // the request is answered `-32800`.
                    let cancellation = responder.cancellation();
                    cx.spawn(async move {
                        let result = cancellation
                            .run_until_cancelled(state.handle_authenticate(
                                &task_cx, request_id, req,
                            ))
                            .await;
                        handle_response(responder, result)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: ListSessionsRequest, responder, _cx: ConnectionTo<Client>| {
                    handle_response(responder, state.handle_list_sessions(req).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // Turn-affecting handlers below run in spawned tasks, so the dispatch
        // loop stays free to route client responses (permission answers) while
        // a turn is in flight. Awaiting a client request from *inside* a
        // handler would deadlock: the dispatch loop can't read the response
        // while the handler blocks it. Requests on one session keep their
        // order through that session's lock; whatever touches process-wide
        // state takes `workspace_lock` (a prompt does so itself, in pieces).
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: LogoutRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    cx.spawn(async move {
                        let _workspace = state.workspace_lock.lock().await;
                        handle_response(responder, state.handle_logout(&task_cx, req).await)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    cx.spawn(async move {
                        let _session = state.lock_session(&req.session_id).await;
                        let _workspace = state.workspace_lock.lock().await;
                        handle_response(responder, state.handle_load_session(&task_cx, req).await)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    cx.spawn(async move {
                        let _session = state.lock_session(&req.session_id).await;
                        let _workspace = state.workspace_lock.lock().await;
                        handle_response(responder, state.handle_resume_session(&task_cx, req).await)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: CloseSessionRequest, responder, cx: ConnectionTo<Client>| {
                    // Signalled here, before taking any lock: the turn to
                    // cancel is the one holding the session's.
                    state.begin_close(&req.session_id);
                    let state = Arc::clone(&state);
                    cx.spawn(async move {
                        let _session = state.lock_session(&req.session_id).await;
                        let _workspace = state.workspace_lock.lock().await;
                        handle_response(responder, state.handle_close_session(req).await)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: DeleteSessionRequest, responder, cx: ConnectionTo<Client>| {
                    // A delete closes the thread first, so it is signalled the
                    // same way a close is.
                    state.begin_close(&req.session_id);
                    let state = Arc::clone(&state);
                    cx.spawn(async move {
                        let _session = state.lock_session(&req.session_id).await;
                        let _workspace = state.workspace_lock.lock().await;
                        handle_response(responder, state.handle_delete_session(req).await)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: ForkSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    cx.spawn(async move {
                        // The source's lock: a fork copies its conversation,
                        // which has to be between turns.
                        let _session = state.lock_session(&req.session_id).await;
                        let _workspace = state.workspace_lock.lock().await;
                        let result = state.handle_fork_session(&task_cx, req).await;
                        let new_id = result.as_ref().ok().map(|r| r.session_id.clone());
                        handle_response(responder, result)?;
                        // Zed creates the thread only once it has this
                        // response and drops updates for a session it does
                        // not know yet, so the command list has to follow the
                        // response, not precede it. Notifications and
                        // responses share one ordered writer.
                        if let Some(id) = new_id {
                            state.advertise_commands(&task_cx, id);
                        }
                        Ok(())
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    cx.spawn(async move {
                        let _workspace = state.workspace_lock.lock().await;
                        let result = state.handle_new_session(req).await;
                        let session_id = result.as_ref().ok().map(|r| r.session_id.clone());
                        handle_response(responder, result)?;
                        // Zed creates the thread only once it has this
                        // response and drops updates for a session it does
                        // not know yet, so the command list has to follow the
                        // response, not precede it. Notifications and
                        // responses share one ordered writer.
                        if let Some(id) = session_id {
                            state.advertise_commands(&task_cx, id);
                        }
                        Ok(())
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    let cancellation = responder.cancellation();
                    cx.spawn(async move {
                        let _session = state.lock_session(&req.session_id).await;
                        let session_id = req.session_id.clone();
                        let turn = state.handle_prompt(&task_cx, req);
                        tokio::pin!(turn);
                        // `$/cancel_request` for the prompt's own id stops the
                        // turn the way `session/cancel` does, and the request
                        // is still answered with a `cancelled` stop reason so
                        // the client keeps what was streamed. The turn is
                        // polled first: it registers for cancellation on its
                        // first poll, which a cancel that arrived while the
                        // prompt was queued would otherwise beat.
                        let result = tokio::select! {
                            biased;
                            result = &mut turn => result,
                            () = cancellation.cancelled() => {
                                log::info!("$/cancel_request for the prompt on session {session_id}");
                                state.cancel_turn(&session_id);
                                turn.await
                            }
                        };
                        handle_response(responder, result)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: SetSessionConfigOptionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    cx.spawn(async move {
                        // A Permissions change can arrive while a turn is
                        // running, so it takes neither lock. Model and
                        // Inference swap the live backend and wait for the turn.
                        if req.config_id.0.as_ref() == PERMISSION_MODE_CONFIG_ID {
                            return handle_response(
                                responder,
                                state.handle_set_session_config_option(&task_cx, req).await,
                            );
                        }
                        let _session = state.lock_session(&req.session_id).await;
                        let _workspace = state.workspace_lock.lock().await;
                        handle_response(
                            responder,
                            state.handle_set_session_config_option(&task_cx, req).await,
                        )
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |req: SetSessionModeRequest, responder, cx: ConnectionTo<Client>| {
                    let state = Arc::clone(&state);
                    let task_cx = cx.clone();
                    // No locks: the mode can change while a turn is running,
                    // and the change touches only state keyed by session.
                    cx.spawn(async move {
                        handle_response(
                            responder,
                            state.handle_set_session_mode(&task_cx, req).await,
                        )
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = Arc::clone(&state);
                async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                    state.handle_cancel(notif).await
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await
        .map_err(|e| anyhow::anyhow!("ACP connection error: {e}"))?;

    log::info!("siGit shutting down");
    Ok(())
}

/// The loopback sign-in with the editor showing the page: the authorize URL
/// goes to the client as a URL-mode elicitation, so the user sees where they
/// are being sent and the editor opens it, which also works when this process
/// cannot launch a browser itself. A user who declines ends the sign-in; a
/// client that fails the request gets the old behaviour, a browser opened
/// from here. Once the code is redeemed the client is told the elicitation
/// is complete.
async fn sign_in_via_client(
    cx: &ConnectionTo<Client>,
    request_id: RequestId,
    flow: browser_auth::Flow,
) -> Result<String, String> {
    let url = flow.authorize_url().to_string();
    let elicitation_id = uuid::Uuid::new_v4().to_string();
    log::info!("authenticate: asking the client to open {url}");
    let ask = cx
        .send_request(CreateElicitationRequest::new(
            ElicitationUrlMode::new(
                ElicitationRequestScope::new(request_id),
                elicitation_id.clone(),
                url.clone(),
            ),
            "Sign in to siGit Code in your browser to use siGit Code Cloud.",
        ))
        .block_task();
    let sign_in = browser_auth::complete_loopback(flow);
    tokio::pin!(sign_in);

    // The page can be finished before the client gets round to answering.
    enum First {
        Answer(
            agent_client_protocol::Result<
                agent_client_protocol::schema::v1::CreateElicitationResponse,
            >,
        ),
        SignedIn(Result<String, String>),
    }
    let first = tokio::select! {
        answer = ask => First::Answer(answer),
        result = &mut sign_in => First::SignedIn(result),
    };
    let result = match first {
        First::SignedIn(result) => result,
        First::Answer(Ok(response)) => match response.action {
            ElicitationAction::Accept(_) => sign_in.await,
            _ => Err("the sign-in page was not opened".to_string()),
        },
        First::Answer(Err(error)) => {
            log::warn!("authenticate: the client could not show the sign-in page ({error})");
            if !browser_auth::open_browser(&url) {
                log::warn!("authenticate: no browser could be launched");
            }
            sign_in.await
        }
    };
    if result.is_ok() {
        cx.send_notification(CompleteElicitationNotification::new(elicitation_id))
            .ok();
    }
    result
}

/// Run the browser sign-in from a chat surface and describe how it went.
///
/// Both the TUI and an ACP session reach this from a bare `/login`. Neither can
/// prompt for a pasted code mid-command, so a box with no bindable port is told
/// to use `sigit login`, which can.
pub(crate) async fn browser_login_message() -> Result<String, String> {
    let flow = browser_auth::begin();
    if !flow.is_loopback() {
        return Err("Could not open a local port to receive the sign-in. \
                Run `sigit login` in a terminal instead."
            .to_string());
    }

    browser_auth::open_browser(flow.authorize_url());
    let url = flow.authorize_url().to_string();

    match browser_auth::complete_loopback(flow).await {
        Ok(email) => Ok(format!(
            "Signed in as {email}. Pick a siGit Code Cloud tier in /models."
        )),
        Err(error) => Err(format!(
            "Login failed: {error}\nYou can also open {url} by hand."
        )),
    }
}

/// `sigit login` from a shell: open the browser and wait for the code.
///
/// Unlike the ACP button this has a terminal to fall back on, so when no local
/// port can be bound the flow switches to the paste variant and reads the code
/// from stdin. That is the path an ssh session takes.
async fn terminal_browser_login() -> Result<String, String> {
    use std::io::{Write, stdin, stdout};

    // `--paste` forces the code-in-hand variant. Binding a port succeeds on a
    // remote box, but nothing there can reach it if the browser is running on
    // the laptop in front of you, so the choice can't be made by probing.
    let paste = std::env::args().any(|arg| arg == "--paste");
    let flow = if paste {
        browser_auth::begin_paste()
    } else {
        browser_auth::begin()
    };
    let opened = browser_auth::open_browser(flow.authorize_url());

    if flow.is_loopback() {
        if opened {
            println!("Opened your browser to finish signing in.");
        } else {
            println!("Open this URL to finish signing in:");
        }
        println!("  {}", flow.authorize_url());
        println!("Waiting...");
        return browser_auth::complete_loopback(flow).await;
    }

    println!("Open this URL to finish signing in:");
    println!("  {}", flow.authorize_url());
    print!("Then paste the code shown there: ");
    stdout().flush().ok();
    let mut code = String::new();
    stdin()
        .read_line(&mut code)
        .map_err(|error| format!("could not read the code: {error}"))?;

    browser_auth::complete_paste(&flow, &code).await
}

// ── Entry point ──────────────────────────────────────────────────────────────

/// What `sigit --help` prints.
const USAGE: &str = "\
siGit Code: a local-first AI coding agent

Usage:
  sigit                      Start the chat UI in a terminal; speak ACP over
                             stdio when stdin is not a terminal
  sigit --acp                Speak ACP over stdio (for editors)
  sigit run \"<prompt>\"       Run one prompt and exit (also: sigit -p \"<prompt>\")
  sigit login                Sign in to siGit Code Cloud
  sigit logout               Sign out
  sigit whoami               Show the signed-in account

Options for `run`:
  -p, --prompt <text>        The prompt
  --cwd <dir>                Working directory
  --add-dir <dir>            Extra project root (repeatable)
  --model <tier>             Cloud model tier
  --resume <session-id>      Continue a saved session
  --output <format>          text or jsonl
  --allow-tool <name>        Pre-approve a tool (repeatable)
  --deny-tool <name>         Deny a tool (repeatable)
  --mcp-tools-only           Offer only MCP tools
  --max-tool-rounds <n>      Cap on tool rounds (1 to 500)
  --quiet                    Print only the final answer

Options for `login`:
  --paste                    Paste the code back instead of using a browser
  --password                 Sign in with email and password

Other:
  -V, --version              Print the version
  -h, --help                 Print this help
";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Account subcommands. The editor launches `sigit login` in an embedded
    // terminal for ACP terminal-based authentication; the same verbs are handy
    // directly from a shell. These must be handled before the TTY/ACP split.
    if let Some(verb) = std::env::args().nth(1) {
        match verb.as_str() {
            // Printed before logging or any model setup, so a script can ask
            // which release it has without starting a session.
            "--version" | "-V" => {
                println!("sigit {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            // Same rule as `--version`: usage never starts a session (#299).
            "--help" | "-h" => {
                print!("{USAGE}");
                return Ok(());
            }
            "login" => {
                init_logging(true);
                // `--password` keeps the old email/password prompt for anyone
                // who wants it (scripts, a box with no browser at all).
                let by_password = std::env::args().any(|arg| arg == "--password");
                let result = if by_password {
                    account::interactive_login().await
                } else {
                    terminal_browser_login().await
                };
                match result {
                    Ok(email) => {
                        println!("Signed in to siGit Code Cloud as {email}.");
                        return Ok(());
                    }
                    Err(error) => {
                        eprintln!("Login failed: {error}");
                        std::process::exit(1);
                    }
                }
            }
            "logout" => {
                init_logging(true);
                println!("{}", account::end_session().await);
                return Ok(());
            }
            "whoami" => {
                init_logging(true);
                println!("{}", account::status_line().await);
                return Ok(());
            }
            _ => {}
        }
    }

    // Headless programmatic mode: `sigit run "<prompt>"` (or the legacy
    // `sigit -p "<prompt>"`) runs one prompt and exits. Plain stdio and
    // cross-platform (unlike the Unix-only TUI), so it is dispatched here,
    // before the TTY/ACP split, like the account subcommands above.
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    // Xcode's custom-agent UI launches ACP agents with an explicit `--acp`
    // argument. Honor it even when Xcode gives the child a terminal-like stdin.
    match parse_explicit_acp(&cli_args) {
        Err(error) => {
            eprintln!("sigit: {error}");
            std::process::exit(2);
        }
        Ok(true) => {
            tools::set_surface(tools::Surface::Acp);
            init_logging(false);
            setup::setup_shared_model_cache();
            mcp::init().await;
            log::info!(
                "siGit v{} starting (explicit ACP mode)",
                env!("CARGO_PKG_VERSION")
            );
            return run_acp_server(true).await;
        }
        Ok(false) => {}
    }
    match headless::parse_args(&cli_args) {
        Ok(None) => {}
        Ok(Some(config)) => {
            tools::set_surface(tools::Surface::Headless);
            // Logs to stderr; stdout stays clean for the assistant's answer.
            init_logging(false);
            // Enter --cwd before anything loads, so instruction files and
            // project-local MCP config resolve from it (the headless
            // counterpart of the ACP session cwd handling).
            if let Some(dir) = &config.cwd
                && let Err(error) = std::env::set_current_dir(dir)
            {
                eprintln!("sigit: cannot use --cwd {}: {error}", dir.display());
                std::process::exit(2);
            }
            // --add-dir is the headless form of a multi-root project: extra
            // roots that project-local discovery scans alongside the cwd.
            if !config.add_dirs.is_empty() {
                for dir in &config.add_dirs {
                    if !dir.is_dir() {
                        eprintln!(
                            "sigit: cannot use --add-dir {}: not a directory",
                            dir.display()
                        );
                        std::process::exit(2);
                    }
                }
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                workspace::set_additional_roots(&cwd, &config.add_dirs);
            }
            setup::setup_shared_model_cache();
            // Best-effort MCP discovery (incl. the official server), like the
            // other entry points, so MCP tools are offered to the model.
            mcp::init().await;
            log::info!(
                "siGit v{} starting (headless mode)",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(headless::run(config).await);
        }
        Err(error) => {
            eprintln!("sigit: {error}\n{}", headless::USAGE);
            std::process::exit(2);
        }
    }

    let is_tty = std::io::stdin().is_terminal();

    if is_tty {
        // must redirect before any library code touches stdout
        #[cfg(unix)]
        {
            tools::set_surface(tools::Surface::Tui);
            let (tty, cleanup_tty) = redirect_output_to_log()?;
            init_logging(true);
            setup::setup_shared_model_cache();
            // MCP discovery (incl. the official server) runs behind the launch
            // splash (`startup.rs`), so a slow server never leaves the terminal
            // blank before the first frame.
            run_interactive(tty, cleanup_tty).await
        }
        #[cfg(not(unix))]
        {
            // No TUI on non-Unix: the interactive full-screen client relies on
            // fd redirection that only exists on Unix. A bare launch in a
            // terminal (the common case, and exactly what the winget installer
            // validator does — run `sigit.exe` with no arguments) therefore has
            // nothing to do, so print how to use the binary and exit cleanly.
            // Bailing here instead would return a non-zero exit code, which the
            // validator reads as a failure (Validation-Executable-Error).
            println!(
                "siGit Code v{}\n\n\
                 Interactive terminal mode is Unix-only (macOS / Linux). On this \
                 platform sigit runs as an ACP agent for editor integration, or \
                 non-interactively from a script:\n\n\
                 \x20 sigit run \"<prompt>\"   run one prompt and exit\n\
                 \x20 sigit --version        print the version\n\
                 \x20 sigit login            sign in to siGit Code Cloud\n\n\
                 Point your editor's ACP client at this binary to use it \
                 interactively.",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
    } else {
        // ACP mode: keep stdout untouched for protocol JSON only.
        // Logs already go to stderr via `init_logging(false)`.
        tools::set_surface(tools::Surface::Acp);
        init_logging(false);
        setup::setup_shared_model_cache();
        // Best-effort MCP discovery (incl. the official server) before serving.
        mcp::init().await;
        log::info!("siGit v{} starting (ACP mode)", env!("CARGO_PKG_VERSION"));
        run_acp_server(false).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn notices_split_into_title_and_body() {
        assert_eq!(super::split_notice("Signed in"), ("Signed in".into(), None));
        assert_eq!(
            super::split_notice("Signed in\n"),
            ("Signed in".into(), None)
        );
        assert_eq!(
            super::split_notice("Open this page:\nhttps://x.test/a\nthen return"),
            (
                "Open this page:".into(),
                Some("https://x.test/a\nthen return".into())
            )
        );
    }

    use super::*;

    /// Compares path components so the tests pass on both Unix (forward slashes)
    /// and Windows (`to_file_path` yields backslashes). On Windows the expected
    /// string uses forward slashes too; `Path::components` normalizes both.
    fn assert_path_components(actual: &std::path::Path, expected: &str) {
        let expected: Vec<_> = std::path::Path::new(expected).components().collect();
        let actual: Vec<_> = actual.components().collect();
        assert_eq!(actual, expected);
    }

    #[cfg(feature = "on-device")]
    fn catalogue_config(model_id: &str) -> ModelConfig {
        on_device::model_config(model_id).expect("supported model")
    }

    #[cfg(feature = "on-device")]
    fn picker_item(
        config: ModelConfig,
        source: models::ModelSource,
        cloud_tier: Option<&str>,
    ) -> models::ModelPickerItem {
        let cloud = cloud_tier.is_some();
        models::ModelPickerItem {
            display_name: match cloud_tier {
                Some(tier) => format!("siGit Code Cloud · {}", provider::tier_title(tier)),
                None => config.display_name.clone(),
            },
            description: if cloud { "siGit Code Cloud" } else { "~2 GB" }.to_string(),
            tool_calling: true,
            max_tokens: 4096,
            context_window_tokens: 32_768,
            config,
            source_label: match source {
                models::ModelSource::Onde => "Onde",
                models::ModelSource::Cloud => "siGit Code Cloud",
                _ => "Available",
            }
            .to_string(),
            source,
            cache_health: setup::ModelCacheHealth::Complete,
            cloud_tier: cloud_tier.map(str::to_string),
        }
    }

    #[cfg(feature = "on-device")]
    fn sample_picker(active_first: models::InferenceKind) -> Vec<models::ModelPickerItem> {
        let cloud = [
            picker_item(
                catalogue_config("bartowski/Qwen_Qwen3-14B-GGUF"),
                models::ModelSource::Cloud,
                Some("air"),
            ),
            picker_item(
                catalogue_config("bartowski/Qwen_Qwen3-8B-GGUF"),
                models::ModelSource::Cloud,
                Some("prism"),
            ),
        ];
        let local = [
            picker_item(
                catalogue_config("bartowski/Qwen_Qwen3-4B-GGUF"),
                models::ModelSource::Onde,
                None,
            ),
            picker_item(
                on_device::default_model_config(),
                models::ModelSource::Available,
                None,
            ),
        ];
        match active_first {
            models::InferenceKind::Cloud => cloud.into_iter().chain(local).collect(),
            models::InferenceKind::Local => local.into_iter().chain(cloud).collect(),
        }
    }

    #[cfg(feature = "on-device")]
    #[test]
    fn models_list_groups_by_mode_with_cloud_active() {
        let items = sample_picker(models::InferenceKind::Cloud);
        let groups = render_models_list(
            &items,
            models::InferenceKind::Cloud,
            &catalogue_config("bartowski/Qwen_Qwen3-8B-GGUF").model_id,
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title, "siGit Code Cloud (active) · Prism");
        assert_eq!(groups[1].title, "siGit Code on-device");
        let rows = format!("{}\n{}", groups[0].rows, groups[1].rows);
        for n in 1..=4 {
            assert!(rows.contains(&format!("{n}. ")), "missing row {n}");
        }
        assert!(groups[0].rows.contains("2. Prism  tool calling  ← current"));
        assert!(!rows.contains("siGit Code Cloud ·"));
        assert!(!rows.contains("[☁ Cloud]"));
        assert!(groups[1].rows.starts_with("3. "));
    }

    #[cfg(feature = "on-device")]
    #[test]
    fn models_list_marks_local_active() {
        let items = sample_picker(models::InferenceKind::Local);
        let groups = render_models_list(
            &items,
            models::InferenceKind::Local,
            &catalogue_config("bartowski/Qwen_Qwen3-4B-GGUF").model_id,
        );
        assert_eq!(groups.len(), 2);
        assert!(
            groups[0]
                .title
                .starts_with("siGit Code on-device (active) · ")
        );
        assert_eq!(groups[1].title, "siGit Code Cloud");
        assert!(groups[0].rows.contains("[Onde]"));
    }

    /// On Windows `to_file_path` requires a drive letter, so the test URIs use
    /// `C:` and the expected paths mirror that. On Unix the URIs use plain
    /// `/tmp`/`/Users` roots.
    #[cfg(unix)]
    #[test]
    fn file_links_decode_percent_escapes_and_non_ascii_names() {
        let (path, range) = parse_file_link("file:///Users/me/My%20Project/a.rs").unwrap();
        assert_path_components(&path, "/Users/me/My Project/a.rs");
        assert_eq!(range, None);

        let (path, _) = parse_file_link("file:///Users/me/%C3%A9t%C3%A9/notes.md").unwrap();
        assert_path_components(&path, "/Users/me/été/notes.md");
    }

    #[cfg(windows)]
    #[test]
    fn file_links_decode_percent_escapes_and_non_ascii_names() {
        let (path, range) = parse_file_link("file:///C:/Users/me/My%20Project/a.rs").unwrap();
        assert_path_components(&path, "C:/Users/me/My Project/a.rs");
        assert_eq!(range, None);

        let (path, _) = parse_file_link("file:///C:/Users/me/%C3%A9t%C3%A9/notes.md").unwrap();
        assert_path_components(&path, "C:/Users/me/été/notes.md");
    }

    #[cfg(unix)]
    #[test]
    fn file_links_keep_a_hash_in_the_file_name_and_read_the_line_fragment() {
        let (path, range) = parse_file_link("file:///tmp/c%23/a%23b.rs#L207:219").unwrap();
        assert_path_components(&path, "/tmp/c#/a#b.rs");
        assert_eq!(range, Some((207, 219)));

        let (path, range) = parse_file_link("file:///tmp/a.rs#L3-5").unwrap();
        assert_path_components(&path, "/tmp/a.rs");
        assert_eq!(range, Some((3, 5)));
    }

    #[cfg(windows)]
    #[test]
    fn file_links_keep_a_hash_in_the_file_name_and_read_the_line_fragment() {
        let (path, range) = parse_file_link("file:///C:/tmp/c%23/a%23b.rs#L207:219").unwrap();
        assert_path_components(&path, "C:/tmp/c#/a#b.rs");
        assert_eq!(range, Some((207, 219)));

        let (path, range) = parse_file_link("file:///C:/tmp/a.rs#L3-5").unwrap();
        assert_path_components(&path, "C:/tmp/a.rs");
        assert_eq!(range, Some((3, 5)));
    }

    #[test]
    fn line_fragments_accept_the_forms_editors_send() {
        assert_eq!(parse_line_range("L207:219"), Some((207, 219)));
        assert_eq!(parse_line_range("L207-219"), Some((207, 219)));
        assert_eq!(parse_line_range("L207-L219"), Some((207, 219)));
        assert_eq!(parse_line_range("L7"), Some((7, 7)));
        for no_range in ["L0:3", "L5:2", "207:219", "Lx", "L", ""] {
            assert_eq!(parse_line_range(no_range), None, "{no_range}");
        }
    }

    /// Zed adds `?column=` to a selection and `?symbol=` to a symbol; the query
    /// must not end up in the path.
    #[cfg(unix)]
    #[test]
    fn file_links_ignore_the_query_zed_adds() {
        let (path, range) = parse_file_link("file:///tmp/a.rs?column=5#L10:20").unwrap();
        assert_path_components(&path, "/tmp/a.rs");
        assert_eq!(range, Some((10, 20)));
        let (path, range) = parse_file_link("file:///tmp/a.rs?symbol=main#L3:9").unwrap();
        assert_path_components(&path, "/tmp/a.rs");
        assert_eq!(range, Some((3, 9)));
    }

    #[cfg(windows)]
    #[test]
    fn file_links_ignore_the_query_zed_adds() {
        let (path, range) = parse_file_link("file:///C:/tmp/a.rs?column=5#L10:20").unwrap();
        assert_path_components(&path, "C:/tmp/a.rs");
        assert_eq!(range, Some((10, 20)));
        let (path, range) = parse_file_link("file:///C:/tmp/a.rs?symbol=main#L3:9").unwrap();
        assert_path_components(&path, "C:/tmp/a.rs");
        assert_eq!(range, Some((3, 9)));
    }

    #[test]
    fn file_links_reject_non_file_uris() {
        assert!(parse_file_link("https://example.com/a.rs").is_none());
        assert!(parse_file_link("not a uri").is_none());
    }

    #[test]
    fn stop_reasons_follow_the_round_cap_then_the_finish_reason() {
        use backend::FinishReason;

        assert_eq!(
            stop_reason_for(false, FinishReason::Complete),
            StopReason::EndTurn
        );
        assert_eq!(
            stop_reason_for(false, FinishReason::Length),
            StopReason::MaxTokens
        );
        assert_eq!(
            stop_reason_for(false, FinishReason::ContentFilter),
            StopReason::Refusal
        );
        assert_eq!(
            stop_reason_for(false, FinishReason::Repetition),
            StopReason::EndTurn
        );
        // The cap wins: the last round was a forced reply either way.
        for finish in [
            FinishReason::Complete,
            FinishReason::Length,
            FinishReason::ContentFilter,
            FinishReason::Repetition,
        ] {
            assert_eq!(stop_reason_for(true, finish), StopReason::MaxTurnRequests);
        }
    }

    #[test]
    fn same_dir_matches_through_symlinks_and_survives_a_missing_directory() {
        let root = std::env::temp_dir().join(format!("sigit_same_dir_{}", std::process::id()));
        let real = root.join("real");
        let link = root.join("link");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&real).unwrap();

        assert!(same_dir(&real, &real));
        assert!(!same_dir(&real, &root.join("elsewhere")));

        // A stored path that reaches the same directory by another route still
        // matches the client's.
        assert!(same_dir(&root.join("real/../real"), &real));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(same_dir(&link, &real));
        }

        // A project that has since been deleted can't be canonicalized; an
        // exact path still matches, so its threads stay listable.
        std::fs::remove_dir_all(&root).unwrap();
        assert!(same_dir(&real, &real));
        assert!(!same_dir(&link, &real));
    }

    /// Text of every message in `history`, for containment checks.
    fn history_text(history: &[serde_json::Value]) -> String {
        history
            .iter()
            .filter_map(|message| message["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Append one completed exchange to the live conversation.
    async fn say(agent: &SiGitAgent, text: &str) {
        let backend = agent.backend.lock().await.clone();
        let mut history = backend.history_snapshot().await;
        history.push(serde_json::json!({ "role": "user", "content": text }));
        history.push(serde_json::json!({ "role": "assistant", "content": "acknowledged" }));
        backend.restore_history(history).await;
    }

    async fn live(agent: &SiGitAgent) -> Vec<serde_json::Value> {
        agent.backend.lock().await.history_snapshot().await
    }

    #[tokio::test]
    async fn unknown_session_is_rejected_instead_of_borrowing_live_cwd() {
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );

        let error = agent
            .activate_session(&SessionId::new("not-opened"))
            .await
            .unwrap_err();
        assert_eq!(i32::from(error.code), -32002);
        assert!(error.message.contains("session/new"));
        assert!(agent.active_session.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_turn_leaves_no_cancellation_behind_however_it_returns() {
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        let session_id = SessionId::new("early");
        let turn = Arc::new(PromptCancellation::default());
        agent
            .prompt_cancellations
            .lock()
            .unwrap()
            .insert("early".into(), Arc::clone(&turn));
        let registration = PromptRegistration {
            agent: &agent,
            session_id: session_id.clone(),
            cancellation: Arc::clone(&turn),
        };

        // A cancel that arrives before the turn reaches inference is recorded
        // and stays visible to every check the turn makes afterwards.
        agent
            .handle_cancel(CancelNotification::new(session_id.clone()))
            .await
            .unwrap();
        assert!(turn.cancelled.load(Ordering::Acquire));
        tokio::time::timeout(std::time::Duration::from_millis(50), turn.cancelled())
            .await
            .expect("a pre-cancelled turn must resolve at once");

        drop(registration);
        assert!(agent.prompt_cancellations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_finished_turn_does_not_remove_its_successors_cancellation() {
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        let old = Arc::new(PromptCancellation::default());
        let new = Arc::new(PromptCancellation::default());
        agent
            .prompt_cancellations
            .lock()
            .unwrap()
            .insert("s".into(), Arc::clone(&new));
        drop(PromptRegistration {
            agent: &agent,
            session_id: SessionId::new("s"),
            cancellation: old,
        });
        assert!(agent.prompt_cancellations.lock().unwrap().contains_key("s"));
    }

    #[tokio::test]
    async fn cancel_signals_only_the_matching_active_prompt() {
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        let first = Arc::new(PromptCancellation::default());
        let second = Arc::new(PromptCancellation::default());
        {
            let mut prompts = agent.prompt_cancellations.lock().unwrap();
            prompts.insert("first".into(), Arc::clone(&first));
            prompts.insert("second".into(), Arc::clone(&second));
        }

        agent
            .handle_cancel(CancelNotification::new(SessionId::new("first")))
            .await
            .unwrap();

        assert!(first.cancelled.load(Ordering::Acquire));
        assert!(!second.cancelled.load(Ordering::Acquire));
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            first.notify.notified(),
        )
        .await
        .expect("cancel notification should remain available to the prompt task");
    }

    #[cfg(feature = "on-device")]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global cwd/env for the whole test
    async fn signing_out_moves_every_cloud_session_on_device() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let temp = std::env::temp_dir().join(format!("sigit-logout-{}", uuid::Uuid::new_v4()));
        let (repo_a, repo_b, repo_c) = (
            temp.join("repo-a"),
            temp.join("repo-b"),
            temp.join("repo-c"),
        );
        for dir in [&repo_a, &repo_b, &repo_c] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let prev_cwd = std::env::current_dir().unwrap();
        // SAFETY: serialized by ENV_TEST_LOCK and restored below.
        unsafe {
            std::env::set_var("SIGIT_CONFIG_DIR", temp.join("config"));
            std::env::set_var("SIGIT_LOCAL_INFERENCE", "on");
        }

        let local = on_device::default_model_config();
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            local.clone(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        let cloud = || provider::ProviderConfig {
            display_name: "test cloud".into(),
            base_url: "http://127.0.0.1:9".into(),
            api_key: String::new(),
            model: "test".into(),
            session_token: false,
        };

        // Thread A is parked on a cloud tier, thread B stays on-device, and
        // thread C is live on a cloud tier with a turn in its history.
        for (id, repo) in [
            ("thread-a", &repo_a),
            ("thread-b", &repo_b),
            ("thread-c", &repo_c),
        ] {
            agent
                .open_session(&SessionId::new(id), agent.session_state(repo, &[]))
                .await;
        }
        agent
            .sessions
            .lock()
            .unwrap()
            .get_mut("thread-a")
            .unwrap()
            .model_id = "sigit-cloud:a".into();
        agent
            .install_remote_backend(cloud(), "sigit-cloud:c".into())
            .await;
        say(&agent, "working on repo c").await;
        // The cloud tiers are in use, so the stored toggle reads "cloud".
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            std::env::remove_var("SIGIT_LOCAL_INFERENCE");
        }
        settings::set_local_inference(false).unwrap();

        let mut moved = agent.leave_cloud(&local).await;
        moved.sort();
        assert_eq!(moved, ["thread-a", "thread-c"]);

        assert!(!agent.backend.lock().await.is_remote());
        assert_eq!(agent.current_model.lock().unwrap().model_id, local.model_id);
        for state in agent.sessions.lock().unwrap().values() {
            assert_eq!(state.model_id, local.model_id);
        }
        assert!(settings::local_inference_enabled());
        // The thread carries on where the cloud tier left it.
        let history = history_text(&live(&agent).await);
        assert!(history.contains("working on repo c"), "{history}");

        // Nothing is left to move the second time.
        assert!(agent.leave_cloud(&local).await.is_empty());

        std::env::set_current_dir(prev_cwd).unwrap();
        tools::set_active_session(None);
        workspace::replace_additional_roots(Vec::new());
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            std::env::remove_var("SIGIT_CONFIG_DIR");
        }
        std::fs::remove_dir_all(&temp).ok();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global cwd/env for the whole test
    async fn each_session_keeps_its_own_roots_and_conversation() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let temp = std::env::temp_dir().join(format!("sigit-sessions-{}", uuid::Uuid::new_v4()));
        let (repo_a, repo_b, extra_b) = (
            temp.join("repo-a"),
            temp.join("repo-b"),
            temp.join("extra-b"),
        );
        for dir in [&repo_a, &repo_b, &extra_b] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let prev_cwd = std::env::current_dir().unwrap();
        // SAFETY: serialized by ENV_TEST_LOCK and restored below.
        unsafe {
            std::env::set_var("SIGIT_CONFIG_DIR", temp.join("config"));
            std::env::set_var("SIGIT_LOCAL_INFERENCE", "on");
        }

        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        // A remote backend keeps its own history, which is where threads used
        // to bleed into each other. No request is ever sent.
        *agent.backend.lock().await = Arc::new(OpenAiBackend::new(
            "http://127.0.0.1:9",
            "",
            "m",
            Some("base prompt".into()),
        ));
        say(&agent, "[Conversation summary]\nold thread").await;
        let thread_a = SessionId::new("thread-a");
        let thread_b = SessionId::new("thread-b");
        agent
            .open_session(&thread_a, agent.session_state(&repo_a, &[]))
            .await;
        let history = history_text(&live(&agent).await);
        assert!(!history.contains("old thread"), "{history}");

        // Startup cloud routing creates another remote backend after the new
        // session was seeded. It must carry the new session (empty here), not
        // resurrect the summary that was live before session/new.
        agent
            .install_remote_backend(
                provider::ProviderConfig {
                    display_name: "test cloud".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: String::new(),
                    model: "test".into(),
                    session_token: false,
                },
                "sigit-cloud:test".into(),
            )
            .await;
        let history = history_text(&live(&agent).await);
        assert!(!history.contains("old thread"), "{history}");
        say(&agent, "working on repo a").await;

        agent
            .open_session(
                &thread_b,
                agent.session_state(&repo_b, std::slice::from_ref(&extra_b)),
            )
            .await;
        let history = history_text(&live(&agent).await);
        assert!(!history.contains("working on repo a"), "{history}");
        assert!(history.contains(&repo_b.display().to_string()), "{history}");
        assert!(
            history.contains(&extra_b.display().to_string()),
            "{history}"
        );
        assert_eq!(workspace::additional_roots(), vec![extra_b.clone()]);
        say(&agent, "working on repo b").await;

        // Prompting thread A again puts its roots and conversation back.
        agent.activate_session(&thread_a).await.unwrap();
        let history = history_text(&live(&agent).await);
        assert!(history.contains("working on repo a"), "{history}");
        assert!(!history.contains("working on repo b"), "{history}");
        assert!(
            !history.contains(&repo_b.display().to_string()),
            "{history}"
        );
        assert!(workspace::additional_roots().is_empty());
        assert_eq!(
            workspace::canonical_key(&std::env::current_dir().unwrap()),
            workspace::canonical_key(&repo_a)
        );

        agent.activate_session(&thread_b).await.unwrap();
        let history = history_text(&live(&agent).await);
        assert!(history.contains("working on repo b"), "{history}");
        assert!(!history.contains("working on repo a"), "{history}");

        // The system prompt is rebuilt, not stacked, on every switch.
        let systems = live(&agent)
            .await
            .iter()
            .filter(|message| message["role"] == "system")
            .count();
        assert_eq!(systems, 1);

        // Model changes update only the live session's parked state. Editors
        // such as Zed and JetBrains can keep several threads open in one agent
        // process, so a picker change in B must not rewrite A's selection.
        agent
            .install_remote_backend(
                provider::ProviderConfig {
                    display_name: "second test cloud".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: String::new(),
                    model: "test-b".into(),
                    session_token: false,
                },
                "sigit-cloud:test-b".into(),
            )
            .await;
        let sessions = agent.sessions.lock().unwrap();
        assert_eq!(sessions["thread-a"].model_id, "sigit-cloud:test");
        assert_eq!(sessions["thread-b"].model_id, "sigit-cloud:test-b");
        drop(sessions);

        // A transient restore failure may leave another model live, but parking
        // must not erase the session's desired selection; its next activation
        // should retry that preference.
        agent
            .sessions
            .lock()
            .unwrap()
            .get_mut("thread-b")
            .unwrap()
            .model_id = "sigit-cloud:preferred".into();
        agent.park_active_session().await;
        assert_eq!(
            agent.sessions.lock().unwrap()["thread-b"].model_id,
            "sigit-cloud:preferred"
        );

        std::env::set_current_dir(prev_cwd).unwrap();
        tools::set_active_session(None);
        workspace::replace_additional_roots(Vec::new());
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            std::env::remove_var("SIGIT_CONFIG_DIR");
            std::env::remove_var("SIGIT_LOCAL_INFERENCE");
        }
        std::fs::remove_dir_all(&temp).ok();
    }

    /// A turn that is waiting on its endpoint holds on to its backend while
    /// another session is installed. Coming back, the session has to find that
    /// same backend, with whatever the turn added to it, and the other session
    /// must never have been given it.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global cwd/env for the whole test
    async fn a_session_on_an_http_backend_keeps_that_backend_across_other_sessions() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let temp = std::env::temp_dir().join(format!("sigit-own-backend-{}", uuid::Uuid::new_v4()));
        let (repo_a, repo_b) = (temp.join("repo-a"), temp.join("repo-b"));
        for dir in [&repo_a, &repo_b] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let prev_cwd = std::env::current_dir().unwrap();
        // SAFETY: serialized by ENV_TEST_LOCK and restored below.
        unsafe {
            std::env::set_var("SIGIT_CONFIG_DIR", temp.join("config"));
            std::env::set_var("SIGIT_LOCAL_INFERENCE", "on");
        }

        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        // No request is ever sent.
        *agent.backend.lock().await = Arc::new(OpenAiBackend::new(
            "http://127.0.0.1:9",
            "",
            "m",
            Some("base prompt".into()),
        ));
        let thread_a = SessionId::new("thread-a");
        let thread_b = SessionId::new("thread-b");

        agent
            .open_session(&thread_a, agent.session_state(&repo_a, &[]))
            .await;
        say(&agent, "first turn in a").await;
        let backend_a = agent.backend.lock().await.clone();

        agent
            .open_session(&thread_b, agent.session_state(&repo_b, &[]))
            .await;
        let backend_b = agent.backend.lock().await.clone();
        assert!(
            !Arc::ptr_eq(&backend_a, &backend_b),
            "thread B was handed thread A's backend"
        );
        let history = history_text(&live(&agent).await);
        assert!(!history.contains("first turn in a"), "{history}");
        say(&agent, "first turn in b").await;

        // Thread A's turn, still in flight, adds to its own backend while
        // thread B is the installed session.
        let mut in_flight = backend_a.history_snapshot().await;
        in_flight.push(serde_json::json!({ "role": "assistant", "content": "mid-turn in a" }));
        backend_a.restore_history(in_flight).await;
        let history = history_text(&live(&agent).await);
        assert!(!history.contains("mid-turn in a"), "{history}");

        agent.activate_session(&thread_a).await.unwrap();
        assert!(Arc::ptr_eq(&*agent.backend.lock().await, &backend_a));
        let history = history_text(&live(&agent).await);
        assert!(history.contains("first turn in a"), "{history}");
        assert!(history.contains("mid-turn in a"), "{history}");
        assert!(!history.contains("first turn in b"), "{history}");
        assert_eq!(
            workspace::canonical_key(&std::env::current_dir().unwrap()),
            workspace::canonical_key(&repo_a)
        );

        agent.activate_session(&thread_b).await.unwrap();
        assert!(Arc::ptr_eq(&*agent.backend.lock().await, &backend_b));
        let history = history_text(&live(&agent).await);
        assert!(history.contains("first turn in b"), "{history}");
        assert!(!history.contains("mid-turn in a"), "{history}");

        std::env::set_current_dir(prev_cwd).unwrap();
        tools::set_active_session(None);
        workspace::replace_additional_roots(Vec::new());
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            std::env::remove_var("SIGIT_CONFIG_DIR");
            std::env::remove_var("SIGIT_LOCAL_INFERENCE");
        }
        std::fs::remove_dir_all(&temp).ok();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global cwd/env for the whole test
    async fn closing_a_session_drops_its_state_and_leaves_the_others() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let temp = std::env::temp_dir().join(format!("sigit-close-{}", uuid::Uuid::new_v4()));
        let (repo_a, repo_b) = (temp.join("repo-a"), temp.join("repo-b"));
        for dir in [&repo_a, &repo_b] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let prev_cwd = std::env::current_dir().unwrap();
        // SAFETY: serialized by ENV_TEST_LOCK and restored below.
        unsafe {
            std::env::set_var("SIGIT_CONFIG_DIR", temp.join("config"));
            std::env::set_var("SIGIT_LOCAL_INFERENCE", "on");
        }

        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        *agent.backend.lock().await = Arc::new(OpenAiBackend::new(
            "http://127.0.0.1:9",
            "",
            "m",
            Some("base prompt".into()),
        ));
        let thread_a = SessionId::new("close-thread-a");
        let thread_b = SessionId::new("close-thread-b");
        agent
            .open_session(&thread_a, agent.session_state(&repo_a, &[]))
            .await;
        say(&agent, "said in thread a").await;
        permissions::set_plan_mode("close-thread-a", true);
        agent
            .open_session(&thread_b, agent.session_state(&repo_b, &[]))
            .await;
        say(&agent, "said in thread b").await;

        // Thread A is parked with a turn in flight when the close arrives.
        let turn = Arc::new(PromptCancellation::default());
        agent
            .prompt_cancellations
            .lock()
            .unwrap()
            .insert("close-thread-a".into(), Arc::clone(&turn));
        agent.begin_close(&thread_a);
        assert!(turn.cancelled.load(Ordering::Acquire));
        assert!(
            agent
                .closing_sessions
                .lock()
                .unwrap()
                .contains("close-thread-a")
        );

        agent
            .handle_close_session(CloseSessionRequest::new(thread_a.clone()))
            .await
            .unwrap();
        assert!(
            !agent
                .sessions
                .lock()
                .unwrap()
                .contains_key("close-thread-a")
        );
        assert!(!permissions::plan_mode("close-thread-a"));
        assert!(agent.closing_sessions.lock().unwrap().is_empty());
        assert!(agent.activate_session(&thread_a).await.is_err());

        // The live thread is untouched.
        assert_eq!(
            agent.active_session.lock().unwrap().as_deref(),
            Some("close-thread-b")
        );
        assert!(history_text(&live(&agent).await).contains("said in thread b"));

        // Closing the live one leaves no session installed and no conversation
        // for the next one to inherit.
        agent
            .handle_close_session(CloseSessionRequest::new(thread_b.clone()))
            .await
            .unwrap();
        assert!(agent.active_session.lock().unwrap().is_none());
        assert!(live(&agent).await.is_empty());
        assert!(agent.sessions.lock().unwrap().is_empty());

        // A second close, or one for an id nobody opened, is not an error.
        agent
            .handle_close_session(CloseSessionRequest::new(thread_b))
            .await
            .unwrap();

        std::env::set_current_dir(prev_cwd).unwrap();
        tools::set_active_session(None);
        workspace::replace_additional_roots(Vec::new());
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            std::env::remove_var("SIGIT_CONFIG_DIR");
            std::env::remove_var("SIGIT_LOCAL_INFERENCE");
        }
        std::fs::remove_dir_all(&temp).ok();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global env for the whole test
    async fn a_session_lock_entry_goes_once_its_session_and_its_waiters_are_gone() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let agent = Arc::new(SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        ));
        let held = |key: &str| agent.session_locks.lock().unwrap().contains_key(key);
        let thread = SessionId::new("lock-thread");
        agent.sessions.lock().unwrap().insert(
            "lock-thread".into(),
            agent.session_state(&std::env::temp_dir(), &[]),
        );

        // An open session keeps its entry between requests.
        drop(agent.lock_session(&thread).await);
        assert!(held("lock-thread"));

        // A request naming an id nobody opened leaves nothing behind.
        drop(agent.lock_session(&SessionId::new("lock-stranger")).await);
        assert!(!held("lock-stranger"));

        // The session closes with another request queued behind the close.
        // That request still has to find the same lock, so the entry stays
        // until it has had its turn.
        let closing = agent.lock_session(&thread).await;
        let queued = agent.lock_session(&thread);
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("the queued request ran beside the one holding the lock"),
            _ = std::future::ready(()) => {}
        }
        agent.sessions.lock().unwrap().remove("lock-thread");
        drop(closing);
        assert!(held("lock-thread"));
        drop(queued.await);
        assert!(!held("lock-thread"));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global env for the whole test
    async fn a_turn_whose_session_cannot_be_reinstalled_is_cancelled() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        let gone = SessionId::new("resume-thread-gone");
        let cancellation = PromptCancellation::default();
        let mut workspace = WorkspaceHold::acquire(&agent.workspace_lock).await;

        // The lock was never given up, so there is nothing to reinstall.
        agent
            .resume_workspace(&mut workspace, &gone, &cancellation)
            .await;
        assert!(!cancellation.cancelled.load(Ordering::Acquire));

        workspace.release();
        agent
            .resume_workspace(&mut workspace, &gone, &cancellation)
            .await;
        assert!(cancellation.cancelled.load(Ordering::Acquire));
        // The signal is there for whatever waits on it next.
        cancellation.cancelled().await;
        assert!(agent.active_session.lock().unwrap().is_none());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the lock guards process-global env for the whole test
    async fn a_session_whose_directory_is_gone_loads_but_refuses_tools() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let agent = SiGitAgent::new(
            Arc::new(OnDeviceEngine::new()),
            on_device::default_model_config(),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            false,
        );
        let dir = std::env::temp_dir().join(format!("sigit_gone_cwd_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let thread = SessionId::new("gone-cwd-thread");
        agent
            .sessions
            .lock()
            .unwrap()
            .insert("gone-cwd-thread".into(), agent.session_state(&dir, &[]));
        std::fs::remove_dir_all(&dir).unwrap();

        // Load, resume and fork only activate, so they still succeed.
        agent.activate_session(&thread).await.unwrap();

        // A prompt or a tool run does not.
        *agent.active_session.lock().unwrap() = None;
        let error = agent.reinstall_for_tools(&thread).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceNotFound);
        assert!(error.message.contains("no longer exists"));

        let cancellation = PromptCancellation::default();
        let mut workspace = WorkspaceHold::acquire(&agent.workspace_lock).await;
        workspace.release();
        *agent.active_session.lock().unwrap() = None;
        agent
            .resume_workspace(&mut workspace, &thread, &cancellation)
            .await;
        assert!(cancellation.cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn session_context_message_lists_every_root_of_a_multi_root_project() {
        let primary = PathBuf::from("/tmp/primary");
        let secondary = PathBuf::from("/tmp/secondary");

        let single = session_context_message(&primary, &[]);
        assert!(single.contains("/tmp/primary"));
        assert!(!single.contains("multi-root"));

        let multi = session_context_message(&primary, &[secondary]);
        assert!(multi.contains("multi-root"));
        assert!(multi.contains("/tmp/primary (primary)"));
        assert!(multi.contains("/tmp/secondary"));
        // Relative paths only resolve against the primary root, so the model is
        // told to address the others absolutely.
        assert!(multi.contains("absolute paths"));
    }

    #[cfg(unix)]
    #[test]
    fn launch_context_tells_the_tui_model_where_the_project_is() {
        // The TUI has no ACP session carrying a cwd; without this the model
        // guesses paths like `/path/to/repo/AGENTS.md`. Only assert on the
        // guidance, not the path: the cwd is process-global and other tests
        // move it briefly.
        let prompt = with_launch_context("BASE PROMPT");
        assert!(prompt.starts_with("BASE PROMPT\n\n"));
        assert!(prompt.contains("absolute paths"));
    }

    #[test]
    fn history_replay_redraws_the_conversation_for_the_client() {
        // A fixed path, not `std::env::current_dir()`: the cwd is process-global
        // and a handful of other tests (skills/commands/subagents discovery,
        // the subagent end-to-end test) briefly `set_current_dir` to a temp
        // directory behind `ENV_TEST_LOCK`. This test asserts on the exact
        // rendered title, so racing one of them mid-run doesn't just read a
        // stale value — it can hand back a temp path long enough to trip the
        // title's truncation, breaking an assertion that has nothing to do
        // with the cwd. A literal path sidesteps the shared state entirely.
        let changelog_path = if cfg!(windows) {
            PathBuf::from(r"C:\repo\CHANGELOG.md")
        } else {
            PathBuf::from("/repo/CHANGELOG.md")
        };
        let changelog_path_text = changelog_path.to_string_lossy().into_owned();
        let arguments = serde_json::json!({ "path": changelog_path_text }).to_string();
        let history = vec![
            serde_json::json!({ "role": "system", "content": "project context" }),
            serde_json::json!({ "role": "user", "content": "read the changelog" }),
            serde_json::json!({
                "role": "assistant",
                "content": "<think>which file?</think>Reading it now.",
                "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": { "name": "read_file", "arguments": arguments },
                }],
            }),
            serde_json::json!({ "role": "tool", "tool_call_id": "call_1", "content": "# Changelog" }),
            serde_json::json!({ "role": "assistant", "content": "It starts at v1.0." }),
        ];

        let updates = history_replay_updates(&history);

        // The system message seeded the model; it was never on screen.
        assert_eq!(updates.len(), 5, "{updates:#?}");

        match &updates[0] {
            SessionUpdate::UserMessageChunk(chunk) => {
                assert!(format!("{:?}", chunk.content).contains("read the changelog"));
            }
            other => panic!("expected the user message first, got {other:?}"),
        }
        // Reasoning comes back as a thought, apart from the reply, exactly
        // as it went out live.
        match &updates[1] {
            SessionUpdate::AgentThoughtChunk(chunk) => {
                assert!(format!("{:?}", chunk.content).contains("which file?"));
            }
            other => panic!("expected the reasoning, got {other:?}"),
        }
        match &updates[2] {
            SessionUpdate::AgentMessageChunk(chunk) => {
                let rendered = format!("{:?}", chunk.content);
                assert!(rendered.contains("Reading it now."));
                assert!(!rendered.contains("which file?"));
            }
            other => panic!("expected the assistant reply, got {other:?}"),
        }
        match &updates[3] {
            SessionUpdate::ToolCall(call) => {
                assert_eq!(call.title, format!("read_file · {changelog_path_text}"));
                assert_eq!(call.kind, ToolKind::Read);
                // Nothing is still running in a saved session.
                assert_eq!(call.status, ToolCallStatus::Completed);
                assert_eq!(
                    call.raw_input,
                    Some(serde_json::json!({"path": changelog_path_text}))
                );
                // The result is folded into its call rather than replayed loose.
                assert_eq!(
                    call.raw_output,
                    Some(serde_json::Value::String("# Changelog".to_string()))
                );
                // Replay is expandable exactly like a live card: the saved
                // output shows up as displayable content, not just raw_output.
                assert!(format!("{:?}", call.content).contains("# Changelog"));
                assert_eq!(call.locations.len(), 1);
                assert_eq!(call.locations[0].path, changelog_path);
            }
            other => panic!("expected the tool call, got {other:?}"),
        }
        assert!(matches!(updates[4], SessionUpdate::AgentMessageChunk(_)));

        // Each replayed message has an id of its own.
        let ids: Vec<_> = updates
            .iter()
            .filter_map(|update| match update {
                SessionUpdate::UserMessageChunk(chunk)
                | SessionUpdate::AgentMessageChunk(chunk) => Some(
                    chunk
                        .message_id
                        .clone()
                        .expect("replayed chunk has a messageId"),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(
            ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2],
            "{ids:?}"
        );
    }

    #[test]
    fn history_replay_redraws_a_forked_conversation_without_system_context() {
        let source = backend::carryover_history(vec![
            serde_json::json!({ "role": "system", "content": "source project context" }),
            serde_json::json!({ "role": "user", "content": "continue this thread" }),
            serde_json::json!({ "role": "assistant", "content": "Ready to continue." }),
        ]);

        let updates = history_replay_updates(&source);

        assert_eq!(updates.len(), 2, "{updates:#?}");
        assert!(matches!(updates[0], SessionUpdate::UserMessageChunk(_)));
        assert!(matches!(updates[1], SessionUpdate::AgentMessageChunk(_)));
        assert!(
            !format!("{updates:#?}").contains("source project context"),
            "fork replay must not expose backend-only system context"
        );
    }

    #[test]
    fn history_replay_renders_write_todos_as_a_plan() {
        let history = vec![serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {
                    "name": "write_todos",
                    "arguments": "{\"todos\":[{\"content\":\"Ship it\",\"status\":\"completed\"}]}",
                },
            }],
        })];

        match history_replay_updates(&history).as_slice() {
            [SessionUpdate::Plan(plan)] => {
                assert_eq!(plan.entries.len(), 1);
                assert_eq!(plan.entries[0].content, "Ship it");
                assert_eq!(plan.entries[0].status, PlanEntryStatus::Completed);
            }
            other => panic!("expected one plan update, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_todo_list_becomes_an_empty_plan_that_clears_the_client() {
        let plan = todos_arguments_to_plan(r#"{"todos":[]}"#).expect("empty list is a plan");
        assert!(plan.entries.is_empty());
    }

    #[test]
    fn history_replay_shows_a_placeholder_for_a_call_with_no_recorded_output() {
        // A session file can carry a tool call whose result was never saved
        // (e.g. an older session format). Replay must not show an empty card.
        let history = vec![serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": { "name": "run_command", "arguments": "{\"command\":\"git add -A\"}" },
            }],
        })];

        match history_replay_updates(&history).as_slice() {
            [SessionUpdate::ToolCall(call)] => {
                assert!(format!("{:?}", call.content).contains("(no output)"));
                assert_eq!(call.raw_output, None);
            }
            other => panic!("expected one tool call, got {other:?}"),
        }
    }

    #[test]
    fn history_replay_skips_messages_with_nothing_to_show() {
        // A tool-call-only assistant turn (`content: null`), an empty reply and
        // a blank user message must not become empty bubbles in the client.
        let history = vec![
            serde_json::json!({ "role": "user", "content": "   " }),
            serde_json::json!({ "role": "assistant", "content": null }),
            serde_json::json!({ "role": "assistant", "content": "" }),
        ];
        assert!(history_replay_updates(&history).is_empty());
    }

    #[test]
    fn history_replay_sends_reasoning_as_a_thought_under_the_reply_id() {
        let history = vec![serde_json::json!({
            "role": "assistant",
            "content": "<think>check the lockfile first</think>The lockfile is stale.",
        })];
        match history_replay_updates(&history).as_slice() {
            [
                SessionUpdate::AgentThoughtChunk(thought),
                SessionUpdate::AgentMessageChunk(reply),
            ] => {
                assert!(
                    matches!(&thought.content, ContentBlock::Text(t) if t.text.contains("check the lockfile first"))
                );
                assert!(
                    matches!(&reply.content, ContentBlock::Text(t) if t.text == "The lockfile is stale.")
                );
                assert!(thought.message_id.is_some());
                assert_eq!(thought.message_id, reply.message_id);
            }
            other => panic!("expected a thought and a reply, got {other:?}"),
        }
    }

    #[test]
    fn history_replay_gives_back_the_attachments_of_a_user_message() {
        let history = vec![serde_json::json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "what is in these?" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                { "type": "image_url", "image_url": { "url": "https://example.com/cat.png" } },
                { "type": "input_audio", "input_audio": { "data": "BBBB", "format": "mp3" } },
                { "type": "input_audio", "input_audio": { "data": "CCCC", "format": "wav" } },
            ],
        })];
        match history_replay_updates(&history).as_slice() {
            [
                SessionUpdate::UserMessageChunk(text),
                SessionUpdate::UserMessageChunk(image),
                SessionUpdate::UserMessageChunk(mp3),
                SessionUpdate::UserMessageChunk(wav),
            ] => {
                assert!(
                    matches!(&text.content, ContentBlock::Text(t) if t.text == "what is in these?")
                );
                assert!(
                    matches!(&image.content, ContentBlock::Image(i) if i.data == "AAAA" && i.mime_type == "image/png")
                );
                assert!(
                    matches!(&mp3.content, ContentBlock::Audio(a) if a.data == "BBBB" && a.mime_type == "audio/mpeg")
                );
                assert!(
                    matches!(&wav.content, ContentBlock::Audio(a) if a.data == "CCCC" && a.mime_type == "audio/wav")
                );
                assert!(text.message_id.is_some());
                for chunk in [image, mp3, wav] {
                    assert_eq!(chunk.message_id, text.message_id);
                }
            }
            other => panic!("expected the text and three attachments, got {other:?}"),
        }
    }

    fn listed(id: &str, modified_secs: u64) -> session_store::SessionEntry {
        session_store::SessionEntry {
            id: id.to_string(),
            modified: std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified_secs),
            message_count: 1,
            cwd: Some(PathBuf::from("/project")),
            additional_directories: Vec::new(),
            model_id: None,
            title: None,
        }
    }

    fn ids(page: &[session_store::SessionEntry]) -> Vec<&str> {
        page.iter().map(|entry| entry.id.as_str()).collect()
    }

    #[test]
    fn session_list_pages_follow_one_another_without_gaps_or_repeats() {
        // In `session_store::list` order: newest first, ties by id.
        let sessions = || {
            vec![
                listed("e", 50),
                listed("a", 40),
                listed("b", 40),
                listed("c", 40),
                listed("d", 10),
            ]
        };

        let (first, cursor) = session_list_page(sessions(), None, 2);
        assert_eq!(ids(&first), ["e", "a"]);
        let cursor = SessionListCursor::decode(&cursor.expect("more pages follow")).unwrap();

        let (second, cursor) = session_list_page(sessions(), Some(&cursor), 2);
        assert_eq!(ids(&second), ["b", "c"]);
        let cursor = SessionListCursor::decode(&cursor.expect("one more page")).unwrap();

        let (third, cursor) = session_list_page(sessions(), Some(&cursor), 2);
        assert_eq!(ids(&third), ["d"]);
        assert_eq!(cursor, None, "the last page carries no cursor");
    }

    #[test]
    fn session_list_has_no_cursor_when_everything_fits_on_one_page() {
        let (page, cursor) = session_list_page(vec![listed("a", 2), listed("b", 1)], None, 2);
        assert_eq!(ids(&page), ["a", "b"]);
        assert_eq!(cursor, None);
    }

    #[test]
    fn session_list_cursor_survives_the_session_it_names_being_deleted() {
        let (_, cursor) = session_list_page(
            vec![listed("a", 30), listed("b", 20), listed("c", 10)],
            None,
            2,
        );
        let cursor = SessionListCursor::decode(&cursor.unwrap()).unwrap();
        // "b" ended the first page and is gone by the second request.
        let (page, _) = session_list_page(vec![listed("a", 30), listed("c", 10)], Some(&cursor), 2);
        assert_eq!(ids(&page), ["c"]);
    }

    #[test]
    fn session_list_cursor_rejects_what_it_did_not_write() {
        for cursor in ["", "abc", "12", "12:", "x:session", ":session"] {
            assert_eq!(SessionListCursor::decode(cursor), None, "{cursor:?}");
        }
        let cursor = SessionListCursor {
            modified_nanos: 1_700_000_000_123_456_789,
            id: "a:b".to_string(),
        };
        assert_eq!(SessionListCursor::decode(&cursor.encode()), Some(cursor));
    }

    #[test]
    fn history_replay_reads_block_form_content() {
        // Some OpenAI-compatible endpoints hand back content blocks rather than
        // a plain string; both reach the session file.
        let history = vec![serde_json::json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "check " },
                { "type": "text", "text": "this file" },
            ],
        })];

        match history_replay_updates(&history).as_slice() {
            [SessionUpdate::UserMessageChunk(chunk)] => {
                assert!(format!("{:?}", chunk.content).contains("check this file"));
            }
            other => panic!("expected one user message, got {other:?}"),
        }
    }

    #[test]
    fn streamed_reply_sends_each_fragment_as_it_is_revealed() {
        let mut reply = StreamedReply::default();
        assert_eq!(reply.push("Hello").visible, Some("Hello".to_string()));
        assert_eq!(reply.push(", world").visible, Some(", world".to_string()));
        assert!(reply.streamed_any);
    }

    #[test]
    fn streamed_reply_opens_a_paragraph_after_a_tool_round() {
        let mut reply = StreamedReply::default();
        reply.push("I'll search for this pattern.");

        // …tool calls run, then the next round starts talking again.
        reply.interrupt();

        assert_eq!(
            reply.push("Let me broaden the search:").visible,
            Some("\n\nLet me broaden the search:".to_string()),
            "the new round must not run onto the end of the last sentence"
        );
        // Only the seam gets a break; the rest of the round streams as usual.
        assert_eq!(
            reply.push(" Found them.").visible,
            Some(" Found them.".to_string())
        );
    }

    #[test]
    fn streamed_reply_drops_the_models_own_whitespace_at_the_seam() {
        let mut reply = StreamedReply::default();
        reply.push("Checking that.");
        reply.interrupt();

        // A fragment of pure whitespace reveals nothing and must not consume
        // the pending break.
        assert_eq!(reply.push("\n").visible, None);
        assert_eq!(
            reply.push("  Done.").visible,
            Some("\n\nDone.".to_string()),
            "the break replaces the model's leading whitespace"
        );
    }

    #[test]
    fn streamed_reply_does_not_open_with_a_blank_paragraph() {
        // First round was tool calls only, so nothing is on the wire yet and
        // there is no sentence to break away from.
        let mut reply = StreamedReply::default();
        reply.interrupt();

        assert_eq!(
            reply.push("Found them.").visible,
            Some("Found them.".to_string())
        );
    }

    #[test]
    fn streamed_reply_keeps_reasoning_out_of_the_reply_and_still_breaks_the_paragraph() {
        let mut reply = StreamedReply::default();
        reply.push("Looking now.");
        reply.interrupt();

        // A round that opens with reasoning reveals no *visible* text until the
        // reply arrives — and that text still starts the new paragraph.
        assert_eq!(reply.push("<think>weigh").visible, None);
        assert_eq!(reply.push(" options</think>").visible, None);
        assert_eq!(
            reply.push("Here it is.").visible,
            Some("\n\nHere it is.".to_string()),
            "the break waits for the reasoning to end and rides out with the text"
        );
    }

    #[test]
    fn streamed_reply_surfaces_inline_think_reasoning_incrementally() {
        let mut reply = StreamedReply::default();

        // Inline `<think>` content is routed as reasoning, not reply text, and
        // only the newly-revealed suffix is emitted each time.
        let r = reply.push("<think>weigh");
        assert_eq!(r.visible, None);
        assert_eq!(r.reasoning, Some("weigh".to_string()));

        let r = reply.push(" options</think>");
        assert_eq!(r.visible, None);
        assert_eq!(r.reasoning, Some(" options".to_string()));

        // The visible answer carries no reasoning.
        let r = reply.push("Here it is.");
        assert_eq!(r.visible, Some("Here it is.".to_string()));
        assert_eq!(r.reasoning, None);
    }

    #[test]
    fn explicit_acp_flag_is_accepted_without_other_arguments() {
        assert_eq!(parse_explicit_acp(&["--acp".to_string()]), Ok(true));
        assert_eq!(parse_explicit_acp(&[]), Ok(false));
        assert!(parse_explicit_acp(&["--acp".to_string(), "--quiet".to_string()]).is_err());
    }

    #[test]
    fn system_prompt_advertises_the_commit_co_author_trailer() {
        // The prompt instructs the model with the exact trailer that
        // `tools::ensure_commit_co_author` enforces; if the two drift apart the
        // safety net would re-amend commits the model already attributed.
        let prompt = system_prompt_for_model(true);
        assert!(
            prompt.contains(&tools::commit_co_author_trailer()),
            "the system prompt must quote tools::commit_co_author_trailer() verbatim"
        );
        assert!(!prompt.contains(CO_AUTHOR_TRAILER_PLACEHOLDER));
    }

    #[test]
    fn parse_slash_maps_init() {
        assert!(matches!(parse_slash("/init"), Some(SlashCommand::Init)));
        // Trailing whitespace comes from editors that submit the raw line.
        assert!(matches!(parse_slash(" /init "), Some(SlashCommand::Init)));
    }

    #[test]
    fn parse_slash_finds_command_after_client_context_blocks() {
        let texts = [
            "<system-reminder>Xcode context</system-reminder>",
            "Project structure: App/App.swift",
            "/models",
        ];

        assert!(matches!(
            parse_slash_from_prompt_texts(texts.into_iter()),
            Some(SlashCommand::Models(None))
        ));
    }

    #[test]
    fn system_prompt_points_issue_and_pr_work_at_the_official_mcp_tools() {
        // The guidance must reference the exact namespaced names the official
        // server's tools get (see mcp::official_tool_name), or the model will
        // call tools that don't exist.
        for tool in [
            "list_issues",
            "get_issue",
            "create_issue",
            "list_pull_requests",
            "get_pull_request",
        ] {
            assert!(
                SYSTEM_PROMPT.contains(&mcp::official_tool_name(tool)),
                "SYSTEM_PROMPT must mention mcp__sigit__{tool}"
            );
        }
    }

    #[test]
    fn ascii_safe_replaces_multibyte_chars() {
        // The exact label that crashed Zed: the cloud tier name plus the old
        // "[☁ siGit Code Cloud]" badge. After sanitizing it must be pure ASCII so
        // Zed's fixed byte-offset truncation can never split a glyph.
        let crashing = "siGit Code Cloud · Balanced [☁ siGit Code Cloud]";
        let safe = ascii_safe(crashing);
        assert!(safe.is_ascii(), "sanitized label must be ASCII: {safe:?}");
        assert_eq!(safe, "siGit Code Cloud - Balanced [- siGit Code Cloud]");
    }

    #[test]
    fn ascii_safe_leaves_ascii_untouched() {
        let plain = "Qwen 2.5 3B [Onde]";
        assert_eq!(ascii_safe(plain), plain);
    }

    #[test]
    fn ascii_safe_output_has_only_char_boundaries() {
        // Every byte index in an ASCII string is a valid char boundary, so any
        // downstream truncation is panic-free regardless of where it cuts.
        let safe = ascii_safe("Onde · ◉ ↓ ☁ ○ test");
        for i in 0..=safe.len() {
            assert!(safe.is_char_boundary(i));
        }
    }

    #[cfg(feature = "on-device")]
    #[test]
    fn acp_config_option_labels_show_context_window() {
        // The picker reads the permission default, the local-inference
        // setting and the model cache from the environment, which other tests
        // rewrite while they hold this lock (#168).
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let config = std::env::temp_dir().join(format!("sigit-labels-{}", uuid::Uuid::new_v4()));
        let saved: Vec<_> = [
            "SIGIT_CONFIG_DIR",
            "SIGIT_PERMISSIONS",
            "SIGIT_LOCAL_INFERENCE",
        ]
        .into_iter()
        .map(|name| (name, std::env::var_os(name)))
        .collect();
        // SAFETY: serialized by ENV_TEST_LOCK and restored below.
        unsafe {
            std::env::set_var("SIGIT_CONFIG_DIR", &config);
            std::env::remove_var("SIGIT_PERMISSIONS");
            std::env::remove_var("SIGIT_LOCAL_INFERENCE");
        }
        let outcome = std::panic::catch_unwind(acp_config_option_labels_once);
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            for (name, value) in saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn model_kind_of_follows_the_cloud_prefix() {
        assert!(model_kind_of("sigit-cloud:oke") == models::InferenceKind::Cloud);
        assert!(model_kind_of("Qwen/Qwen3-4B-GGUF") == models::InferenceKind::Local);
    }

    #[cfg(feature = "on-device")]
    #[test]
    fn acp_model_picker_groups_by_inference_kind() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let config = std::env::temp_dir().join(format!("sigit-groups-{}", uuid::Uuid::new_v4()));
        let saved: Vec<_> = ["SIGIT_CONFIG_DIR", "SIGIT_LOCAL_INFERENCE"]
            .into_iter()
            .map(|name| (name, std::env::var_os(name)))
            .collect();
        // SAFETY: serialized by ENV_TEST_LOCK and restored below.
        unsafe { std::env::set_var("SIGIT_CONFIG_DIR", &config) };
        let outcome = std::panic::catch_unwind(acp_model_picker_groups_once);
        // SAFETY: serialized by ENV_TEST_LOCK.
        unsafe {
            for (name, value) in saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        let _ = std::fs::remove_dir_all(&config);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(feature = "on-device")]
    fn acp_model_picker_groups_once() {
        fn model_option(current: &str) -> serde_json::Value {
            let options =
                serde_json::to_value(build_config_options_for(current, "t-groups")).unwrap();
            options
                .as_array()
                .unwrap()
                .iter()
                .find(|option| option["id"] == MODEL_CONFIG_ID)
                .expect("model config option")
                .clone()
        }
        fn ids(group: &serde_json::Value) -> Vec<&str> {
            group["options"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|option| option["value"].as_str())
                .collect()
        }

        // SAFETY: the caller holds ENV_TEST_LOCK.
        unsafe { std::env::set_var("SIGIT_LOCAL_INFERENCE", "off") };
        let model = model_option("sigit-cloud:oke");
        let groups = model["options"].as_array().expect("groups");
        assert_eq!(groups[0]["group"], "sigit-cloud");
        assert!(
            ids(&groups[0])
                .iter()
                .all(|id| id.starts_with("sigit-cloud:"))
        );
        if let Some(local) = groups.get(1) {
            assert_eq!(local["group"], "sigit-on-device");
            assert!(
                local["name"]
                    .as_str()
                    .unwrap()
                    .contains("turn on Local inference")
            );
            for option in local["options"].as_array().unwrap() {
                assert!(
                    option["description"]
                        .as_str()
                        .unwrap()
                        .starts_with("Unavailable while Local inference is on")
                        || option["description"]
                            .as_str()
                            .unwrap()
                            .starts_with("Unavailable while Local inference is off")
                );
            }
        }

        // SAFETY: the caller holds ENV_TEST_LOCK.
        unsafe { std::env::set_var("SIGIT_LOCAL_INFERENCE", "on") };
        let model = model_option("sigit-cloud:oke");
        let groups = model["options"].as_array().expect("groups");
        assert_eq!(groups[0]["group"], "sigit-on-device");
        assert!(
            !ids(&groups[0])
                .iter()
                .any(|id| id.starts_with("sigit-cloud:"))
        );
        let cloud = groups.get(1).expect("cloud group second");
        assert_eq!(cloud["group"], "sigit-cloud");
        // The current model stays selected even though it sits in the inactive group.
        assert_eq!(model["currentValue"], "sigit-cloud:oke");
        assert!(ids(cloud).contains(&"sigit-cloud:oke"));
    }

    #[cfg(feature = "on-device")]
    fn acp_config_option_labels_once() {
        let current = ModelConfig {
            model_id: "sigit-cloud:oke".to_string(),
            files: Vec::new(),
            tok_model_id: None,
            display_name: provider::cloud_tier_label("oke"),
            approx_memory: "Cloud".to_string(),
            chat_template: None,
        };
        let options = serde_json::to_value(build_config_options(&current, "t-config")).unwrap();
        let all_options = options.as_array().expect("config options");

        let model = all_options
            .iter()
            .find(|option| option["id"] == MODEL_CONFIG_ID)
            .expect("model config option");
        let model_names: Vec<&str> = model["options"]
            .as_array()
            .expect("model select groups")
            .iter()
            .flat_map(|group| group["options"].as_array().expect("group options"))
            .filter_map(|option| option["name"].as_str())
            .collect();
        assert!(model_names.contains(&"Oke - 200K ctx"));
        assert!(
            !model_names
                .iter()
                .any(|name| name.contains("siGit Code Cloud")),
            "cloud branding belongs in descriptions, not selected-value labels: {model_names:?}"
        );
        assert!(
            model_names.iter().all(|name| name.contains(" ctx")),
            "every model option should expose its context window: {model_names:?}"
        );

        let inference = all_options
            .iter()
            .find(|option| option["id"] == LOCAL_INFERENCE_CONFIG_ID)
            .expect("inference config option");
        let inference_names: Vec<&str> = inference["options"]
            .as_array()
            .expect("inference select options")
            .iter()
            .filter_map(|option| option["name"].as_str())
            .collect();
        assert_eq!(inference_names, ["Local", "Cloud"]);

        let permissions = all_options
            .iter()
            .find(|option| option["id"] == PERMISSION_MODE_CONFIG_ID)
            .expect("permissions config option");
        assert_eq!(permissions["category"], "mode");
        assert_eq!(permissions["currentValue"], PERMISSION_MODE_MANUAL);
        let permission_names: Vec<&str> = permissions["options"]
            .as_array()
            .expect("permissions select options")
            .iter()
            .filter_map(|option| option["name"].as_str())
            .collect();
        assert_eq!(permission_names, ["Manual", "Auto", "Plan"]);
    }

    #[test]
    fn tool_output_content_shows_a_placeholder_for_empty_output() {
        let content = tool_output_content("");
        assert!(format!("{content:?}").contains("(no output)"));
    }

    #[test]
    fn tool_output_content_preserves_whitespace_only_output() {
        let content = tool_output_content("   \n\t  ");
        let rendered = format!("{content:?}");
        assert!(!rendered.contains("(no output)"));
        assert!(rendered.contains("   \\n\\t  "));
    }

    #[test]
    fn a_file_change_is_sent_as_diff_content_before_the_result() {
        let change = tools::FileChange {
            path: PathBuf::from("/repo/src/lib.rs"),
            old_text: Some("old\n".to_string()),
            new_text: "new\n".to_string(),
        };
        let content = serde_json::to_value(tool_result_content(
            "Edited file: /repo/src/lib.rs (4 bytes written)",
            Some(&change),
        ))
        .unwrap();
        assert_eq!(
            content[0],
            serde_json::json!({
                "type": "diff",
                "path": "/repo/src/lib.rs",
                "oldText": "old\n",
                "newText": "new\n",
            })
        );
        assert_eq!(content[1]["type"], "content");
        assert_eq!(content.as_array().unwrap().len(), 2);

        // A created file has no old text; ACP leaves `oldText` out.
        let created = tools::FileChange {
            old_text: None,
            ..change
        };
        let diff = serde_json::to_value(file_change_content(&created)).unwrap();
        assert!(diff.get("oldText").is_none_or(serde_json::Value::is_null));

        // Every other tool keeps the result text alone.
        let plain = serde_json::to_value(tool_result_content("ok", None)).unwrap();
        assert_eq!(plain.as_array().unwrap().len(), 1);
        assert_eq!(plain[0]["type"], "content");
    }

    #[test]
    fn tool_arguments_content_only_labels_valid_json() {
        let json = format!("{:?}", tool_arguments_content(r#"{"path":"src/main.rs"}"#));
        let malformed = format!("{:?}", tool_arguments_content("{not json"));
        assert!(json.contains("```json"));
        assert!(!malformed.contains("```json"));
        assert!(malformed.contains("{not json"));
    }

    #[test]
    fn fenced_code_block_drops_an_unsafe_language() {
        let block = fenced_code_block("json\nnot fenced", "{}");
        assert_eq!(block, "```\n{}\n```");
    }

    #[test]
    fn tool_output_content_widens_the_fence_around_embedded_backticks() {
        let output = "here is a fence:\n```\ncode\n```";
        let content = tool_output_content(output);
        let rendered = format!("{content:?}");
        // A three-backtick fence would terminate early on the embedded ```;
        // the wrapping fence must be longer than any run already present.
        assert!(rendered.contains("````"));
    }

    #[test]
    fn tool_output_content_caps_long_output_via_cap_output_preview() {
        // Comfortably past chat's internal preview cap without depending on
        // its exact value, which is private to that module.
        let output = "x".repeat(10_000);
        let content = tool_output_content(&output);
        let rendered = format!("{content:?}");
        assert!(rendered.contains("truncated"));
    }

    #[test]
    fn longest_backtick_run_finds_the_widest_run() {
        assert_eq!(longest_backtick_run("no backticks here"), 0);
        assert_eq!(longest_backtick_run("one ` two `` three ``` four"), 3);
    }

    fn png() -> ImageInput {
        ImageInput {
            mime_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        }
    }

    #[test]
    fn images_go_through_untouched_to_a_model_that_reads_them() {
        let (text, images, notice) =
            images_for_turn("look".to_string(), vec![png()], true, "Large", 3, "s-pass");
        assert_eq!(text, "look");
        assert_eq!(images.len(), 1);
        assert!(notice.is_none());
    }

    #[test]
    fn a_text_only_model_gets_a_note_and_the_user_is_told() {
        let (text, images, notice) =
            images_for_turn("look".to_string(), vec![png()], false, "Nova", 0, "s-drop");
        assert!(images.is_empty());
        assert!(
            text.starts_with("look\n\n[The user attached 1 image."),
            "{text}"
        );
        let notice = notice.expect("the user must be told the image was left out");
        assert!(notice.contains("Nova cannot read images"), "{notice}");
        assert!(notice.contains("reads images"), "{notice}");
    }

    #[test]
    fn switching_to_a_text_only_model_is_flagged_once() {
        let turn = || images_for_turn("next".to_string(), Vec::new(), false, "Nova", 2, "s-switch");

        let (text, _, notice) = turn();
        assert_eq!(text, "next", "nothing is added to a prompt with no image");
        let notice = notice.expect("earlier images going out of view must be flagged");
        assert!(notice.contains("2 images attached earlier"), "{notice}");

        let (_, _, again) = turn();
        assert!(
            again.is_none(),
            "the note is shown once, not on every prompt"
        );
    }

    #[test]
    fn a_model_without_audio_gets_a_note_and_the_user_is_told() {
        let clip = AudioInput {
            mime_type: "audio/wav".to_string(),
            data: "AAAA".to_string(),
        };
        let (text, audio, notice) = audio_for_turn(
            "listen".to_string(),
            vec![clip],
            false,
            "Nova",
            0,
            "s-audio",
        );
        assert!(audio.is_empty());
        assert!(
            text.starts_with("listen\n\n[The user attached 1 audio clip."),
            "{text}"
        );
        let notice = notice.expect("the user must be told the audio was left out");
        assert!(
            notice.starts_with("> **Audio not sent.** Nova cannot take audio"),
            "{notice}"
        );
        assert!(notice.contains("1 attached audio clip was"), "{notice}");
    }

    #[test]
    fn session_roots_must_be_absolute() {
        let absolute = std::env::temp_dir();
        let relative = PathBuf::from("relative").join("dir");

        assert!(validate_session_roots(&absolute, &[]).is_ok());
        assert!(validate_session_roots(&absolute, std::slice::from_ref(&absolute)).is_ok());

        let error = validate_session_roots(&relative, &[]).unwrap_err();
        assert_eq!(i32::from(error.code), -32602);
        assert!(error.message.contains("cwd"), "{}", error.message);

        let error = validate_session_roots(&absolute, &[absolute.clone(), relative]).unwrap_err();
        assert_eq!(i32::from(error.code), -32602);
        assert!(
            error.message.contains("additionalDirectories"),
            "{}",
            error.message
        );
    }

    #[test]
    fn tool_call_locations_require_a_known_tool_and_string_path() {
        assert!(tool_call_locations("read_file", "{not json").is_empty());
        assert!(tool_call_locations("read_file", r#"{"path":42}"#).is_empty());
        assert!(
            tool_call_locations("future_multi_file_tool", r#"{"path":"src/main.rs"}"#).is_empty()
        );

        let locations = tool_call_locations("multi_edit", r#"{"path":"src/main.rs"}"#);
        assert_eq!(locations.len(), 1);
        assert!(locations[0].path.ends_with("src/main.rs"));
    }
}
