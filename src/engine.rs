//! Single-session lifecycle. Browser wiring and persisted-history replay are
//! still under construction.

use crate::acp::{
    AcpCloseReason, AcpConnection, AcpEvent, AcpRemoteError, AcpRequestTimeout,
    PendingRequestScope, PendingResponse,
};
use crate::early_queue::EarlyQueue;
use crate::elicitation_form::FormSchema;
#[cfg(any(unix, windows))]
use crate::files::{DirectoryPage, FileAccessError, FileState, TextFile, WorkspaceFiles};
use crate::follow_up;
use crate::git::{GitContext, context as git_context};
use crate::history_search::{HistorySearchHit, HistorySearchPage, Matcher as HistoryMatcher};
use crate::media::{ImageInput, MediaInfo, validate_images};
use crate::provider::{
    CliFeatures, CopilotLaunch, FusionChange, FusionRequest, approval_changes,
    detect_cli_features_managed, ensure_safe_prefix, node_loader_environment,
    permission_bypass_environment,
};
use crate::replay_archive::{ReplayArchive, ReplayArchiveWriter, ReplayCaptureIdentity};
use crate::store::{
    DraftPage, DraftWrite, FileDraft, Goal, GoalFields, HistoryCursor, HistoryPage, HistorySource,
    NotificationPage, NotificationPreferenceState, NotificationPreferences, ReplayRecoveryConflict,
    ReplayRecoveryPlan, ReplaySnapshotInfo, ReplaySnapshotSaveResult, RequestedSettingsUpdate,
    SessionDeletionError, SessionDeletionPreview, SessionDeletionResult, SessionRecord, Store,
    WorkspacePreview, directory_identity,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore, broadcast, watch};
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const EVENT_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const PROMPT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(300);
const DISCONNECT_GRACE: Duration = Duration::from_secs(5);
const CANCEL_GRACE: Duration = Duration::from_secs(10);
const DISCOVERY_TTL: Duration = Duration::from_secs(300);
const MAX_REUSED_SESSIONS: usize = 1024;
const MAX_PEER_REQUEST_IDS: usize = 4096;
const MAX_PEER_REQUEST_ID_BYTES: usize = 1024;

// The Node version stored Fusion as {enabled, tier}; migrated sessions keep
// their original metadata. A present requestedFusion, including null, is a
// newer explicit setting and must never fall back to the old one.
fn saved_fusion_request(record: &SessionRecord) -> Result<Option<FusionRequest>> {
    let request = match record.metadata.get("requestedFusion") {
        Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value::<FusionRequest>(value.clone())
                .context("invalid saved Fusion request")?,
        ),
        None if record.agent_profile_id == "legacy-copilot" => {
            match record.metadata.get("fusion") {
                None | Some(Value::Null) => None,
                Some(Value::Object(value)) => match value.get("enabled") {
                    Some(Value::Bool(false)) => None,
                    Some(Value::Bool(true)) => {
                        let tier = match value.get("tier") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(tier)) => Some(tier.clone()),
                            Some(_) => bail!("invalid saved legacy Fusion tier"),
                        };
                        Some(FusionRequest { tier })
                    }
                    _ => bail!("invalid saved legacy Fusion request"),
                },
                Some(_) => bail!("invalid saved legacy Fusion request"),
            }
        }
        None => None,
    };
    if let Some(fusion) = &request {
        fusion.validate()?;
    }
    Ok(request)
}

#[derive(Clone, Copy)]
struct HistorySearchLimits {
    duration: Duration,
    records: usize,
    bytes: usize,
}
impl Default for HistorySearchLimits {
    fn default() -> Self {
        Self {
            duration: Duration::from_secs(3),
            records: 10_000,
            bytes: 32 * 1024 * 1024,
        }
    }
}

struct PendingApproval {
    rpc_id: Value,
    row_id: i64,
    agent_profile_id: String,
    session_id: String,
    epoch: String,
    tool_call: Value,
    choices: Vec<Value>,
}

struct PendingElicitation {
    rpc_id: Value,
    row_id: i64,
    agent_profile_id: String,
    session_id: String,
    epoch: String,
    message: String,
    tool_call_id: Option<String>,
    schema_json: Value,
    schema: FormSchema,
}

struct PendingSetupElicitation {
    rpc_id: Value,
    generation: u64,
    transport_id: u64,
    scope: PendingRequestScope,
    agent: String,
    operation: &'static str,
    workspace: String,
    workspace_identity: (u64, u64),
    message: String,
    schema_json: Value,
    schema: FormSchema,
}

#[derive(Clone)]
struct Active {
    row_id: i64,
    agent_profile_id: String,
    session_id: String,
    epoch: String,
    cwd: PathBuf,
    program: OsString,
    cwd_identity: (u64, u64),
    git: GitContext,
    configs: Vec<Value>,
    config_revision: u64,
    usage: Option<Value>,
    commands: Vec<Value>,
    plan: Option<Vec<Value>>,
    plan_invalid: bool,
    replay_unmerged: bool,
    replay_archive: Option<Arc<ReplayArchive>>,
    replay_basis_cursor: Option<HistoryCursor>,
    history_cursor: Option<HistoryCursor>,
    yolo_requested: bool,
    requested_model: Option<String>,
    requested_context: Option<String>,
    requested_fusion: Option<FusionRequest>,
    last_outcome: Option<TurnOutcome>,
    question_capture: Option<follow_up::Capture>,
    follow_up: Option<follow_up::Question>,
}

struct SessionOpenContext {
    cwd: PathBuf,
    program: OsString,
    cwd_identity: (u64, u64),
    yolo_requested: bool,
    requested_model: Option<String>,
    requested_context: Option<String>,
    requested_fusion: Option<FusionRequest>,
    cached_init: Option<Value>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TurnOutcome {
    Completed,
    Stopped,
    LimitReached,
    Refused,
    Unknown,
}

fn turn_outcome(kind: &str, payload: &Value) -> TurnOutcome {
    if kind != "turn_end" {
        return TurnOutcome::Unknown;
    }
    match payload.pointer("/data/stopReason").and_then(Value::as_str) {
        Some("end_turn") => TurnOutcome::Completed,
        Some("cancelled") => TurnOutcome::Stopped,
        Some("max_tokens" | "max_turn_requests") => TurnOutcome::LimitReached,
        Some("refusal") => TurnOutcome::Refused,
        _ => TurnOutcome::Unknown,
    }
}

struct Runtime {
    generation: u64,
    transport_id: u64,
    peer_launch_identity: Option<[u8; 32]>,
    peer_origin: Option<(PathBuf, (u64, u64))>,
    peer_sessions: HashMap<String, u64>,
    peer_request_generations: HashMap<String, u64>,
    peer_reused: bool,
    peer_reuse_blocked: bool,
    phase: &'static str,
    shutting_down: bool,
    shutdown_close_unconfirmed: bool,
    shutdown_process_unconfirmed: bool,
    context_configuring: bool,
    boot_id: String,
    seq: u64,
    agent: Value,
    capabilities: Value,
    active: Option<Active>,
    peer: Option<Arc<AcpConnection>>,
    peer_events_done: Option<watch::Receiver<bool>>,
    early: Option<EarlyQueue>,
    error: Option<String>,
    turn: Option<String>,
    subscribers: usize,
    unattended_since: Option<Uuid>,
    permissions: HashMap<String, PendingApproval>,
    elicitations: HashMap<String, PendingElicitation>,
    setup_elicitations: HashMap<String, PendingSetupElicitation>,
    setup_agent: String,
    setup_cwd: Option<PathBuf>,
    setup_cwd_identity: Option<(u64, u64)>,
    question_workspace_changed: bool,
    responding: Vec<(u64, Value)>,
    discovered: HashMap<String, DiscoveryCandidate>,
    pending_agent_deletion: Option<String>,
}

struct DiscoveryCandidate {
    generation: u64,
    epoch: String,
    workspace_id: i64,
    profile: String,
    session_id: String,
    cwd: PathBuf,
    cwd_identity: (u64, u64),
    title: Option<String>,
    updated_at: Option<String>,
    expires: Instant,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSession {
    session_id: String,
    cwd: String,
    title: Option<String>,
    updated_at: Option<String>,
    imported: bool,
    deleted_locally: bool,
    token: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryPage {
    sessions: Vec<DiscoveredSession>,
    next_cursor: Option<String>,
    incomplete: bool,
    can_load: bool,
}

#[derive(Debug)]
pub enum DiscoveryError {
    Unsupported,
    Stale,
    InvalidResponse,
}
impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "agent session discovery is unavailable or stale")
    }
}
impl std::error::Error for DiscoveryError {}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            generation: 0,
            transport_id: 0,
            peer_launch_identity: None,
            peer_origin: None,
            peer_sessions: HashMap::new(),
            peer_request_generations: HashMap::new(),
            peer_reused: false,
            peer_reuse_blocked: false,
            phase: "offline",
            shutting_down: false,
            shutdown_close_unconfirmed: false,
            shutdown_process_unconfirmed: false,
            context_configuring: false,
            boot_id: Uuid::new_v4().to_string(),
            seq: 0,
            agent: Value::Null,
            capabilities: json!({}),
            active: None,
            peer: None,
            peer_events_done: None,
            early: None,
            error: None,
            turn: None,
            subscribers: 0,
            unattended_since: None,
            permissions: HashMap::new(),
            elicitations: HashMap::new(),
            setup_elicitations: HashMap::new(),
            setup_agent: "エージェント".into(),
            setup_cwd: None,
            setup_cwd_identity: None,
            question_workspace_changed: false,
            responding: Vec::new(),
            discovered: HashMap::new(),
            pending_agent_deletion: None,
        }
    }
}

struct Shared {
    runtime: Mutex<Runtime>,
    shutdown_lock: Mutex<()>,
    store: StdMutex<Store>,
    early_directory: PathBuf,
    updates: broadcast::Sender<Value>,
    permission_timeout: Duration,
    disconnect_grace: Duration,
    cancel_grace: Duration,
    prompt_write_timeout: Duration,
    agent_deletion_timeout: Duration,
    cli_probes: Arc<Semaphore>,
    support_log: Arc<crate::support_log::SupportLog>,
}

pub struct EngineSubscription {
    receiver: broadcast::Receiver<Value>,
    shared: Weak<Shared>,
    pub snapshot: Value,
}

#[derive(Debug)]
pub struct BranchChanged {
    pub recorded: Option<String>,
    pub current: Option<String>,
}

#[derive(Debug)]
pub struct PromptNotReady;

impl std::fmt::Display for PromptNotReady {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("session is not ready or no browser is connected")
    }
}

impl std::error::Error for PromptNotReady {}

#[derive(Debug)]
pub enum CommandError {
    ShellEscape,
    Unsupported,
    NotAdvertised,
    InvalidForm,
    QuestionInput,
    QuestionUnavailable,
}
impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "command is unavailable or invalid")
    }
}
impl std::error::Error for CommandError {}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DirectoryIdentity {
    pub dev: String,
    pub ino: String,
}

impl From<(u64, u64)> for DirectoryIdentity {
    fn from(value: (u64, u64)) -> Self {
        Self {
            dev: value.0.to_string(),
            ino: value.1.to_string(),
        }
    }
}

#[derive(Debug)]
pub struct DirectoryChanged {
    pub path: PathBuf,
    pub recorded: Option<DirectoryIdentity>,
    pub current: DirectoryIdentity,
}

impl std::fmt::Display for DirectoryChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "the saved working directory needs confirmation")
    }
}

impl std::error::Error for DirectoryChanged {}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTarget {
    pub session_id: String,
    pub epoch: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedSessionSelection {
    pub row_id: i64,
    pub agent_profile_id: String,
    pub agent_session_id: String,
    pub workspace: String,
}

impl SavedSessionSelection {
    pub fn valid(&self) -> bool {
        self.row_id > 0
            && !self.agent_profile_id.trim().is_empty()
            && !self.agent_session_id.trim().is_empty()
            && !self.workspace.trim().is_empty()
    }

    fn matches(&self, record: &SessionRecord) -> bool {
        self.row_id == record.id
            && self.agent_profile_id == record.agent_profile_id
            && self.agent_session_id == record.agent_session_id
            && record.workspace.as_deref() == Some(self.workspace.as_str())
    }
}

#[derive(Debug)]
pub struct SavedSessionChanged;

enum SavedSessionRef<'a> {
    Row(i64),
    Selected(&'a SavedSessionSelection),
}

impl std::fmt::Display for SavedSessionChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "saved session changed while opening")
    }
}
impl std::error::Error for SavedSessionChanged {}

fn saved_session(store: &Store, row_id: i64) -> Result<SessionRecord> {
    store.session(row_id).map_err(|error| {
        if matches!(
            error.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::QueryReturnedNoRows)
        ) {
            SavedSessionChanged.into()
        } else {
            error
        }
    })
}

fn check_history_target(store: &Store, target: (i64, &str, &str)) -> Result<()> {
    let (row, profile, session) = target;
    let record = saved_session(store, row)?;
    if record.agent_profile_id != profile || record.agent_session_id != session {
        return Err(SavedSessionChanged.into());
    }
    Ok(())
}

pub struct FileTarget<'a> {
    pub session: &'a SessionTarget,
    pub workspace_id: i64,
    pub path: &'a str,
}

pub struct PromptAttachments<'a> {
    pub references: &'a [FileReference],
    pub images: &'a [ImageInput],
}

enum SubmissionSource<'a> {
    Prompt(Option<&'a str>),
    Question(&'a str),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDeletionTarget {
    pub row_id: i64,
    pub agent_profile_id: String,
    pub agent_session_id: String,
    pub confirm_session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDeletionReview {
    pub row_id: i64,
    pub agent_profile_id: String,
    pub agent_session_id: String,
    pub attempt_id: String,
    pub acknowledgement: String,
}

#[derive(Debug)]
pub struct AgentDeletionLoadConfirmation {
    pub attempt_id: String,
    pub status: String,
}
impl std::fmt::Display for AgentDeletionLoadConfirmation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "saved session has an agent deletion outcome to review"
        )
    }
}
impl std::error::Error for AgentDeletionLoadConfirmation {}

#[derive(Debug)]
pub enum AgentDeletionError {
    Unsupported,
    Unknown,
}
impl std::fmt::Display for AgentDeletionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "agent-side deletion is unavailable or unconfirmed"
        )
    }
}
impl std::error::Error for AgentDeletionError {}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileReference {
    pub workspace_id: i64,
    pub path: String,
    pub version: String,
}

#[derive(Debug)]
pub struct ReferenceChanged {
    pub path: String,
}

#[derive(Debug)]
pub enum AgentLaunchError {
    Missing,
    Denied,
    UnsupportedWindowsCommand,
    UnsupportedRelativeCommand,
}
impl std::fmt::Display for AgentLaunchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "the agent or its runtime could not be started")
    }
}
impl std::error::Error for AgentLaunchError {}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentProtocolError {
    UnsupportedVersion,
    InvalidInitialize,
}

impl std::fmt::Display for AgentProtocolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedVersion => "The agent's ACP protocol version is not supported. Check the agent version and compatibility.",
            Self::InvalidInitialize => "The agent's ACP initialization response is invalid. Check the agent and its compatibility.",
        })
    }
}
impl std::error::Error for AgentProtocolError {}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentCapabilityError {
    SessionLoading,
    PromptImages,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FusionUnavailable {
    InvalidSaved,
    CheckFailed,
    ModelUnsupported,
    TierUnsupported,
}

impl std::fmt::Display for FusionUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("saved Fusion request cannot be used with this agent")
    }
}
impl std::error::Error for FusionUnavailable {}

impl std::fmt::Display for AgentCapabilityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::SessionLoading => "The agent did not advertise session loading. The saved conversation remains available.",
            Self::PromptImages => "The agent did not advertise image support for prompts. Remove the images or use a compatible agent.",
        })
    }
}
impl std::error::Error for AgentCapabilityError {}

/// A `session/load` request returned ACP's resource-not-found code. This does
/// not establish which resource is missing or that local data was deleted.
#[derive(Debug, PartialEq, Eq)]
pub struct AgentLoadResourceNotFound;

impl AgentLoadResourceNotFound {
    pub const MESSAGE: &'static str = "エージェントは会話または必要なリソースが見つからないと応答しました。アプリ内の履歴と下書きは保持されています。エージェントの会話一覧と作業場所を確認してください。バックアップから復元した場合は、CLI 側の保存先と会話データも確認してください。必要なら「新しいチャット」で作業場所を選び、新しい会話を開始できます。新しい会話には既存の履歴は自動で引き継がれません。";
}

impl std::fmt::Display for AgentLoadResourceNotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}
impl std::error::Error for AgentLoadResourceNotFound {}

// Only the ACP internal error returned by session/load uses this type.
#[derive(Debug, PartialEq, Eq)]
pub struct AgentLoadInternalError;

impl AgentLoadInternalError {
    pub const MESSAGE: &'static str =
        "Copilot CLI が会話を再開できませんでした。履歴と下書きはアプリに残っています。";
}

impl std::fmt::Display for AgentLoadInternalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}
impl std::error::Error for AgentLoadInternalError {}

#[derive(Debug, PartialEq, Eq)]
pub struct AgentSessionCloseUnconfirmed;

impl std::fmt::Display for AgentSessionCloseUnconfirmed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("エージェント側の会話終了を確認できませんでした。子プロセスは停止を試みました。会話や作業場所の状態を確認してから再操作してください。")
    }
}
impl std::error::Error for AgentSessionCloseUnconfirmed {}

#[derive(Debug)]
pub struct AgentEventDrainUnconfirmed;
impl std::fmt::Display for AgentEventDrainUnconfirmed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("前のエージェントの最終通知を確認できず、会話の切替を中止しました。保存済み履歴と作業場所を確認してください。")
    }
}
impl std::error::Error for AgentEventDrainUnconfirmed {}

#[derive(Debug, PartialEq, Eq)]
pub struct ReplayArchiveUnavailable;

impl ReplayArchiveUnavailable {
    pub const MESSAGE: &'static str = "エージェントの再生履歴を一時保存できず、会話の再開を中止しました。ローカル履歴は保持しています。保存先の容量と権限を確認してください。";
}

impl std::fmt::Display for ReplayArchiveUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}
impl std::error::Error for ReplayArchiveUnavailable {}

#[derive(Debug, PartialEq, Eq)]
pub struct InitialHistoryUnavailable;

impl InitialHistoryUnavailable {
    pub const MESSAGE: &'static str = "エージェントから受け取った初期履歴の保存を確認できず、会話の開始・再開を中止しました。保存先の容量と権限、会話の状態を確認してください。";
}

impl std::fmt::Display for InitialHistoryUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}
impl std::error::Error for InitialHistoryUnavailable {}

#[derive(Debug)]
pub struct ReplayRecoveryOutcomeUnknown;

impl ReplayRecoveryOutcomeUnknown {
    pub const MESSAGE: &'static str =
        "履歴の復旧結果を確認できません。自動再試行せず、元の会話の履歴を確認してください。";
}

impl std::fmt::Display for ReplayRecoveryOutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}
impl std::error::Error for ReplayRecoveryOutcomeUnknown {}

#[derive(Debug)]
pub struct ReplaySaveOutcomeUnknown;
impl std::fmt::Display for ReplaySaveOutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "The replay may have been saved to the original session; check its saved replay list.",
        )
    }
}
impl std::error::Error for ReplaySaveOutcomeUnknown {}

#[derive(Debug, PartialEq, Eq)]
pub struct PermissionDeliveryUnknown;

impl std::fmt::Display for PermissionDeliveryUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("承認応答がエージェントに届いたか確認できません。自動再送はしていません。作業場所と履歴を確認してください。")
    }
}
impl std::error::Error for PermissionDeliveryUnknown {}

#[derive(Debug, PartialEq, Eq)]
pub struct ElicitationDeliveryUnknown;
impl std::fmt::Display for ElicitationDeliveryUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("質問への回答がエージェントに届いたか確認できません。自動再送はしていません。会話の状態を確認してください。")
    }
}
impl std::error::Error for ElicitationDeliveryUnknown {}

#[derive(Debug, PartialEq, Eq)]
pub struct QuestionWorkspaceChanged;
impl QuestionWorkspaceChanged {
    pub const MESSAGE: &'static str = "作業場所のフォルダーが変更されたため、回答を送らず質問のキャンセルを送信しました。作業場所を確認してください。";
}
impl std::fmt::Display for QuestionWorkspaceChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::MESSAGE)
    }
}
impl std::error::Error for QuestionWorkspaceChanged {}

impl std::fmt::Display for ReferenceChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "a selected file changed before sending")
    }
}
impl std::error::Error for ReferenceChanged {}

#[cfg(unix)]
fn file_uri(path: &Path) -> Result<String> {
    ensure!(path.is_absolute(), "file URI needs an absolute path");
    let path = path.to_str().context("file path is not UTF-8")?;
    let mut result = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            result.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(&mut result, "%{byte:02X}")?;
        }
    }
    Ok(result)
}

#[cfg(windows)]
fn file_uri(path: &Path) -> Result<String> {
    use std::fmt::Write;
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => bail!("file URI requires a local disk path"),
        },
        _ => bail!("file URI requires a local disk path"),
    };
    ensure!(
        components.next() == Some(Component::RootDir),
        "file URI requires an absolute path"
    );
    let mut result = format!("file:///{}:", char::from(drive.to_ascii_uppercase()));
    for component in components {
        let Component::Normal(name) = component else {
            bail!("invalid file URI path")
        };
        crate::native_process::windows_safe_component(name)?;
        result.push('/');
        for byte in name.to_str().context("file path is not UTF-8")?.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                result.push(byte as char);
            } else {
                write!(&mut result, "%{byte:02X}")?;
            }
        }
    }
    Ok(result)
}

#[cfg(any(unix, windows))]
fn prepare_file_references(
    shared: &Shared,
    row_id: i64,
    references: &[FileReference],
) -> Result<Vec<Value>> {
    let mut blocks = Vec::with_capacity(references.len());
    let mut seen = std::collections::HashSet::new();
    for reference in references {
        ensure!(
            reference.version.len() == 64
                && reference.version.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid file version"
        );
        ensure!(
            seen.insert((reference.workspace_id, &reference.path)),
            "duplicate file reference"
        );
        let (root, dev, ino) = shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .workspace_for_session(row_id, reference.workspace_id)?;
        let files = WorkspaceFiles::open_verified(&root, dev, ino)?;
        let path = Path::new(&reference.path);
        let current_version = match files.read_text(path) {
            Ok(file) => Some(file.version),
            Err(error)
                if error.downcast_ref::<FileAccessError>() == Some(&FileAccessError::Missing) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        if current_version.as_deref() != Some(reference.version.as_str()) {
            return Err(ReferenceChanged {
                path: reference.path.clone(),
            }
            .into());
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid file name")?;
        blocks.push(json!({"type":"resource_link","uri":file_uri(&root.join(path))?,"name":name}));
    }
    Ok(blocks)
}

fn active_target_matches<'a>(state: &'a Runtime, target: &SessionTarget) -> Result<&'a Active> {
    let active = state.active.as_ref().context("no active session")?;
    ensure!(
        active.session_id == target.session_id && active.epoch == target.epoch,
        "session changed"
    );
    Ok(active)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
    pub turn_id: String,
    /// True means a matching request was already recorded. It says nothing
    /// about whether the agent received or completed that request.
    pub already_recorded: bool,
}

impl std::fmt::Display for BranchChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the working branch changed and needs confirmation"
        )
    }
}

impl std::error::Error for BranchChanged {}

impl EngineSubscription {
    pub async fn recv(&mut self) -> std::result::Result<Value, broadcast::error::RecvError> {
        self.receiver.recv().await
    }
}

impl Drop for EngineSubscription {
    fn drop(&mut self) {
        let shared = self.shared.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(shared) = shared.upgrade() {
                    subscriber_disconnected(shared).await;
                }
            });
        }
    }
}

pub struct SessionEngine {
    shared: Arc<Shared>,
    agent_cleanup_tracker: Arc<std::sync::atomic::AtomicBool>,
    probe_cleanup_tracker: Arc<std::sync::atomic::AtomicBool>,
    command: OsString,
    executable_override: Option<PathBuf>,
    prefix: Vec<OsString>,
    extra_env_remove: Vec<String>,
    env_overrides: Vec<(OsString, OsString)>,
    reuse_key: Option<[u8; 32]>,
    supervisor: Option<PathBuf>,
}

const CONTEXT_CONFIG_IDS: &[&str] = &["contextTier", "context_tier", "context_size", "context"];

fn model_config(option: &Value) -> bool {
    option.get("id").and_then(Value::as_str) == Some("model")
        || option.get("category").and_then(Value::as_str) == Some("model")
}

fn safe_model_id(id: &str) -> bool {
    !matches!(
        id,
        "permission_mode"
            | "permissionMode"
            | "allow_all"
            | "allowAll"
            | "assisted_approval"
            | "assistedApproval"
            | "reasoning_effort"
            | "reasoningEffort"
            | "effort"
            | "fusionTier"
            | "fusion_tier"
            | "fusion-tier"
            | "contextTier"
            | "context_tier"
            | "context_size"
            | "context"
            | "mode"
    )
}

fn validate_fusion_change(
    state: &Runtime,
    existing: Option<&SessionRecord>,
    expected: Option<Option<&SessionTarget>>,
    change: &FusionChange,
) -> Result<()> {
    ensure!(
        state.phase == "idle" && state.subscribers > 0,
        "session is not ready"
    );
    let target = expected
        .flatten()
        .context("current session target is required")?;
    let active = active_target_matches(state, target)?;
    ensure!(
        existing.is_some_and(|record| record.id == active.row_id
            && record.agent_profile_id == active.agent_profile_id
            && record.agent_session_id == active.session_id),
        "Fusion change requires the current saved session"
    );
    let revision = match change {
        FusionChange::Fusion { revision, .. } | FusionChange::Model { revision, .. } => *revision,
    };
    ensure!(
        active.config_revision == revision,
        "configuration changed; refresh before retrying"
    );
    let models: Vec<_> = active
        .configs
        .iter()
        .filter(|option| model_config(option))
        .collect();
    ensure!(models.len() == 1, "model configuration is ambiguous");
    let model = models[0];
    let id = model
        .get("id")
        .and_then(Value::as_str)
        .context("invalid model configuration")?;
    ensure!(
        safe_model_id(id)
            && active
                .configs
                .iter()
                .filter(|option| option.get("id").and_then(Value::as_str) == Some(id))
                .count()
                == 1
            && model.get("type").and_then(Value::as_str) == Some("select"),
        "model configuration is ambiguous"
    );
    if let FusionChange::Model { model: value, .. } = change {
        ensure!(
            active.requested_fusion.is_some()
                && value != "fusion"
                && configurable(model, id, value),
            "model choice is unavailable for this Fusion request"
        );
    }
    Ok(())
}

fn validate_context_restart(
    state: &Runtime,
    existing: Option<&SessionRecord>,
    expected: Option<Option<&SessionTarget>>,
    revision: u64,
    requested_model: Option<&str>,
    requested_fusion: Option<&FusionRequest>,
) -> Result<()> {
    ensure!(
        state.phase == "idle" && state.subscribers > 0,
        "session is not ready"
    );
    let target = expected
        .flatten()
        .context("current session target is required")?;
    let active = active_target_matches(state, target)?;
    ensure!(
        existing.is_some_and(|record| record.id == active.row_id
            && record.agent_profile_id == active.agent_profile_id
            && record.agent_session_id == active.session_id),
        "context restart requires the current saved session"
    );
    ensure!(
        active.config_revision == revision
            && active.requested_model.as_deref() == requested_model
            && active.requested_fusion.as_ref() == requested_fusion,
        "configuration changed; refresh before retrying"
    );
    ensure!(
        !active.configs.iter().any(|option| option
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| CONTEXT_CONFIG_IDS.contains(&id))),
        "context configuration is now provided by the agent"
    );
    Ok(())
}

fn context_configuration_changed(previous: &[Value], next: &[Value]) -> bool {
    let mut old_models = previous.iter().filter(|option| model_config(option));
    let mut new_models = next.iter().filter(|option| model_config(option));
    let old_model = old_models.next();
    let new_model = new_models.next();
    if old_models.next().is_some() || new_models.next().is_some() {
        return true;
    }
    match (old_model, new_model) {
        (None, None) => {}
        (Some(a), Some(b)) => {
            let id = a["id"].as_str().filter(|id| !id.is_empty());
            let value = a["currentValue"].as_str().filter(|value| !value.is_empty());
            if id.is_none()
                || id != b["id"].as_str()
                || value.is_none()
                || value != b["currentValue"].as_str()
            {
                return true;
            }
        }
        _ => return true,
    }
    CONTEXT_CONFIG_IDS.iter().any(|id| {
        let mut before = previous
            .iter()
            .filter(|option| option["id"].as_str() == Some(id));
        let mut after = next
            .iter()
            .filter(|option| option["id"].as_str() == Some(id));
        let first_before = before.next();
        let first_after = after.next();
        if before.next().is_some() || after.next().is_some() {
            return true;
        }
        match (first_before, first_after) {
            (None, None) => false,
            (Some(a), Some(b)) => {
                let value = a["currentValue"].as_str().filter(|value| !value.is_empty());
                value.is_none() || value != b["currentValue"].as_str()
            }
            _ => true,
        }
    })
}

fn apply_control(active: &mut Active, update: &Value) {
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("available_commands_update") => {
            active.commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
        }
        Some("config_option_update") => {
            if let Some(configs) = update.get("configOptions").and_then(Value::as_array) {
                if context_configuration_changed(&active.configs, configs) {
                    invalidate_context_usage(active);
                }
                active.configs = configs.clone();
                active.config_revision += 1;
            }
        }
        Some("usage_update") => {
            active.usage = Some(usage_view(update));
        }
        Some("plan") => {
            let entries = update
                .get("entries")
                .and_then(Value::as_array)
                .filter(|entries| {
                    entries.len() <= 1024
                        && entries.iter().all(|entry| {
                            entry
                                .get("content")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty() && s.len() <= 16384)
                                && matches!(
                                    entry.get("status").and_then(Value::as_str),
                                    Some("pending" | "in_progress" | "completed")
                                )
                                && matches!(
                                    entry.get("priority").and_then(Value::as_str),
                                    Some("low" | "medium" | "high")
                                )
                        })
                });
            active.plan_invalid = entries.is_none();
            active.plan = entries.cloned();
        }
        _ => {}
    }
}

fn usage_view(update: &Value) -> Value {
    let used = update.get("used").and_then(Value::as_u64);
    let size = update.get("size").and_then(Value::as_u64);
    let cost = update.get("cost").filter(|cost| {
        cost.get("amount")
            .and_then(Value::as_f64)
            .is_some_and(|amount| amount.is_finite() && amount >= 0.0)
            && cost
                .get("currency")
                .and_then(Value::as_str)
                .is_some_and(|unit| !unit.is_empty() && unit.len() <= 32)
    });
    json!({"source":"ACP usage_update", "used":used, "size":size, "cost":cost})
}

fn invalidate_context_usage(active: &mut Active) {
    if let Some(usage) = active.usage.as_mut().and_then(Value::as_object_mut) {
        usage.insert("used".into(), Value::Null);
        usage.insert("size".into(), Value::Null);
    }
}

fn configurable(option: &Value, id: &str, value: &str) -> bool {
    if id == "mode" {
        return option.get("id").and_then(Value::as_str) == Some("mode")
            && option.get("category").and_then(Value::as_str) == Some("mode")
            && option.get("type").and_then(Value::as_str) == Some("select")
            && matches!(
                value,
                "https://agentclientprotocol.com/protocol/session-modes#agent"
                    | "https://agentclientprotocol.com/protocol/session-modes#plan"
                    | "https://agentclientprotocol.com/protocol/session-modes#autopilot"
            )
            && option
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item.get("value").and_then(Value::as_str) == Some(value))
                });
    }
    const SUPPORTED: &[&str] = &[
        "model",
        "reasoning_effort",
        "reasoningEffort",
        "effort",
        "contextTier",
        "context_tier",
        "context_size",
        "context",
        "fusionTier",
        "fusion_tier",
        "fusion-tier",
    ];
    if !(SUPPORTED.contains(&id) || (model_config(option) && safe_model_id(id)))
        || option.get("id").and_then(Value::as_str) != Some(id)
        || option.get("type").and_then(Value::as_str) != Some("select")
    {
        return false;
    }
    fn contains(items: &[Value], value: &str, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        items.iter().any(|item| {
            item.get("value").and_then(Value::as_str) == Some(value)
                || item
                    .get("options")
                    .and_then(Value::as_array)
                    .is_some_and(|nested| contains(nested, value, depth + 1))
        })
    }
    option
        .get("options")
        .and_then(Value::as_array)
        .is_some_and(|items| contains(items, value, 0))
}

fn validate_prompt_command(text: &str, commands: &[Value], has_references: bool) -> Result<()> {
    let trimmed = text.trim();
    if trimmed.starts_with('!') {
        return Err(CommandError::ShellEscape.into());
    }
    let Some(command) = trimmed.strip_prefix('/') else {
        return Ok(());
    };
    if has_references || text.contains(['\r', '\n', '\0']) {
        return Err(CommandError::InvalidForm.into());
    }
    let (name, argument) = command
        .split_once(char::is_whitespace)
        .map_or((command, ""), |(name, rest)| (name, rest.trim()));
    match name {
        "usage" | "context" | "help" if argument.is_empty() => {}
        // Copilot's informational subcommand reports the agent-side cwd and
        // session. Other /session operations can switch or delete sessions.
        "session" if text == "/session info" => {}
        "rename" if !argument.is_empty() && argument.encode_utf16().count() <= 200 => {}
        "plan" | "review" if argument.encode_utf16().count() <= 4096 => {}
        "usage" | "context" | "help" | "session" | "rename" | "plan" | "review" => {
            return Err(CommandError::InvalidForm.into());
        }
        _ => return Err(CommandError::Unsupported.into()),
    }
    if !commands
        .iter()
        .any(|item| item.get("name").and_then(Value::as_str) == Some(name))
    {
        return Err(CommandError::NotAdvertised.into());
    }
    Ok(())
}

fn setup_workspace<'a>(runtime: &'a Runtime, operation: &str) -> Option<(&'a str, (u64, u64))> {
    let (path, identity) = match operation {
        "初期化" | "会話開始" if runtime.phase == "loading" && runtime.active.is_none() => {
            (runtime.setup_cwd.as_deref()?, runtime.setup_cwd_identity?)
        }
        "既存会話の検索" if runtime.phase == "listing" => {
            let active = runtime.active.as_ref()?;
            (active.cwd.as_path(), active.cwd_identity)
        }
        _ => return None,
    };
    path.to_str()
        .filter(|value| !value.is_empty() && value.len() <= 16 * 1024)
        .map(|value| (value, identity))
}

fn setup_question_is_current(runtime: &Runtime, pending: &PendingSetupElicitation) -> bool {
    pending.scope.is_live()
        && setup_workspace(runtime, pending.operation)
            == Some((pending.workspace.as_str(), pending.workspace_identity))
}

fn state_snapshot(runtime: &Runtime) -> Value {
    let active = runtime.active.as_ref().map(|active| {
        json!({
            "sessionId":active.session_id,"epoch":active.epoch,"cwd":active.cwd,"rowId":active.row_id,
            "agentProfileId":active.agent_profile_id,
            "git":active.git,"branch":active.git.branch,
            "agentReplayNotMerged":active.replay_unmerged,
            "latestCursor":active.history_cursor,
            "configOptions":active.configs,"configRevision":active.config_revision,"commands":active.commands,
            "plan":active.plan,"planInvalid":active.plan_invalid,
            "usage":active.usage,
            "yoloRequested":active.yolo_requested,
            "requestedModel":active.requested_model,
            "requestedContext":active.requested_context,
            "requestedFusion":active.requested_fusion,
            "lastOutcome":active.last_outcome,
        })
    });
    let permissions: Vec<_> = runtime.permissions.iter().map(|(id, pending)| json!({
        "id":id,"rowId":pending.row_id,"agentProfileId":pending.agent_profile_id,
        "sessionId":pending.session_id,"epoch":pending.epoch,"toolCall":pending.tool_call,"choices":pending.choices,
    })).collect();
    let mut elicitations: Vec<_> = runtime
        .elicitations
        .iter()
        .map(|(id, pending)| {
            json!({
                "id":id,"rowId":pending.row_id,"agentProfileId":pending.agent_profile_id,
                "sessionId":pending.session_id,"epoch":pending.epoch,"message":pending.message,
                "toolCallId":pending.tool_call_id,"schema":pending.schema_json,
            })
        })
        .collect();
    if matches!(runtime.phase, "idle" | "preparing")
        && let Some(active) = &runtime.active
        && let Some(question) = active.follow_up.as_ref().filter(|q| q.current(&q.id))
    {
        elicitations.push(json!({
            "id":question.id,"rowId":active.row_id,"agentProfileId":active.agent_profile_id,
            "sessionId":active.session_id,"epoch":active.epoch,"message":question.message,
            "schema":question.schema,"followUp":true,
        }));
    }
    let setup_elicitations: Vec<_> = runtime
        .setup_elicitations
        .iter()
        // Parent completion and the async cleanup task can race with a state
        // snapshot. Never publish a stale setup question in the next phase.
        .filter(|(_, pending)| setup_question_is_current(runtime, pending))
        .map(|(id, pending)| {
            json!({"id":id,"agent":pending.agent,"operation":pending.operation,"workspace":pending.workspace,
                "message":pending.message,"schema":pending.schema_json})
        })
        .collect();
    let connected = runtime.active.is_some()
        && matches!(
            runtime.phase,
            "idle" | "listing" | "deleting" | "configuring" | "preparing" | "running" | "stopping"
        )
        && runtime.peer.as_ref().is_some_and(|peer| !peer.is_closed());
    json!({"phase":runtime.phase,"connected":connected,"error":runtime.error,"agent":runtime.agent,
        "capabilities":runtime.capabilities,"active":active,"permissions":permissions,"elicitations":elicitations,"setupElicitations":setup_elicitations,
        "bootId":runtime.boot_id,"seq":runtime.seq})
}

fn announce(shared: &Shared, runtime: &Runtime) {
    let _ = shared
        .updates
        .send(json!({"event":"state", "data":state_snapshot(runtime)}));
}

fn persist_event(shared: &Shared, runtime: &mut Runtime, kind: &str, data: &Value) -> Result<()> {
    if kind == "turn_error" {
        shared.support_log.record("agent_turn_failed", None);
    }
    persist_event_inner(shared, runtime, kind, data, false, &[])
}

fn persist_event_inner(
    shared: &Shared,
    runtime: &mut Runtime,
    kind: &str,
    data: &Value,
    replay: bool,
    media: &[MediaInfo],
) -> Result<()> {
    let active = runtime.active.as_ref().context("no active session")?;
    let next = runtime
        .seq
        .checked_add(1)
        .context("event sequence exhausted")?;
    let mut event = json!({"seq":next, "bootId":runtime.boot_id,
        "at":Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "sessionId":active.session_id, "rowId":active.row_id, "epoch":active.epoch,
        "agentProfileId":active.agent_profile_id,
        "turn":runtime.turn, "type":kind, "data":data});
    if replay {
        event["replay"] = Value::Bool(true);
    }
    let cursor = shared
        .store
        .lock()
        .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
        .append_event_with_media(Some(active.row_id), kind, &event, media)?;
    if let Some(active) = runtime.active.as_mut() {
        active.history_cursor = Some(HistoryCursor {
            source: HistorySource::Event,
            position: cursor,
        });
    }
    event["cursor"] = json!({"source":"event","position":cursor});
    runtime.seq = next;
    let _ = shared.updates.send(json!({"event":"record", "data":event}));
    if matches!(
        kind,
        "permission_requested"
            | "permission_result"
            | "elicitation_requested"
            | "elicitation_result"
            | "turn_end"
            | "turn_error"
            | "connection_closed"
    ) {
        let _ = shared
            .updates
            .send(json!({"event":"notifications_changed", "data":{}}));
    }
    Ok(())
}

fn persist_update(shared: &Shared, runtime: &mut Runtime, params: &Value) -> Result<()> {
    persist_update_inner(shared, runtime, params, false)
}

fn persist_update_inner(
    shared: &Shared,
    runtime: &mut Runtime,
    params: &Value,
    replay: bool,
) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .context("notification has no session ID")?;
    let update = params
        .get("update")
        .filter(|v| v.is_object())
        .context("notification has no update")?;
    ensure!(
        update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .is_some(),
        "notification has no update type"
    );
    let Some(active) = runtime.active.as_ref() else {
        return Ok(());
    };
    if active.session_id != session_id {
        return Ok(());
    }
    #[cfg(any(unix, windows))]
    let (event_update, media) = shared
        .store
        .lock()
        .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
        .externalize_update_media(update)?;
    #[cfg(not(any(unix, windows)))]
    let (event_update, media) = (update.clone(), Vec::new());
    persist_event_inner(shared, runtime, "update", &event_update, replay, &media)?;
    if update.get("sessionUpdate").and_then(Value::as_str) == Some("session_info_update") {
        let _ = shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
    }
    if runtime.phase != "loading"
        && matches!(
            update.get("sessionUpdate").and_then(Value::as_str),
            Some("tool_call" | "tool_call_update")
        )
    {
        // A tool can use saved permissions without an ACP permission
        // request. Do not carry that process into a different session until
        // cross-session tool and permission isolation has been verified.
        runtime.peer_reuse_blocked = true;
    }
    if runtime.phase != "loading"
        && update.get("sessionUpdate").and_then(Value::as_str) == Some("config_option_update")
        && let Some(configs) = update.get("configOptions").and_then(Value::as_array)
        && runtime
            .active
            .as_ref()
            .is_some_and(|active| active.configs.as_slice() != configs.as_slice())
    {
        runtime.peer_reuse_blocked = true;
    }
    if runtime.phase == "configuring"
        && update.get("sessionUpdate").and_then(Value::as_str) == Some("config_option_update")
        && let Some(configs) = update.get("configOptions").and_then(Value::as_array)
        && let Some(active) = runtime.active.as_ref()
        && context_configuration_changed(&active.configs, configs)
    {
        runtime.context_configuring = true;
    }
    if let Some(active) = runtime.active.as_mut() {
        if !replay
            && runtime.phase == "running"
            && let Some(capture) = &mut active.question_capture
        {
            capture.update(update);
        }
        apply_control(active, update);
        if runtime.phase == "configuring" && runtime.context_configuring {
            invalidate_context_usage(active);
        }
    }
    announce(shared, runtime);
    Ok(())
}

/// Commit the initial notifications together before publishing them. In a
/// session/load without local history, these notifications form the first
/// transcript, so a partial commit would look complete on the next attempt.
/// The bounded early queue is streamed, not collected.
fn persist_initial_updates(
    shared: &Shared,
    runtime: &mut Runtime,
    early: EarlyQueue,
    replay: bool,
) -> Result<()> {
    let mut active = runtime.active.clone().context("no active session")?;
    let initial_seq = runtime.seq;
    let mut next_seq = initial_seq;
    let mut first_cursor = None;
    let mut last_cursor = None;
    let mut count = 0_u64;
    let mut session_info_changed = false;
    let store = shared
        .store
        .lock()
        .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
    store.with_event_batch(|batch| {
        early.for_each(|params| {
            let session = params
                .get("sessionId")
                .and_then(Value::as_str)
                .context("notification has no session ID")?;
            let update = params
                .get("update")
                .filter(|value| value.is_object())
                .context("notification has no update")?;
            let update_kind = update
                .get("sessionUpdate")
                .and_then(Value::as_str)
                .context("notification has no update type")?;
            if session != active.session_id {
                return Ok(());
            }
            #[cfg(any(unix, windows))]
            let (event_update, media) = store.externalize_update_media(update)?;
            #[cfg(not(any(unix, windows)))]
            let (event_update, media) = (update.clone(), Vec::new());
            next_seq = next_seq
                .checked_add(1)
                .context("event sequence exhausted")?;
            let mut event = json!({"seq":next_seq,"bootId":runtime.boot_id,
                "at":Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                "sessionId":active.session_id,"rowId":active.row_id,"epoch":active.epoch,
                "agentProfileId":active.agent_profile_id,"turn":runtime.turn,
                "type":"update","data":event_update});
            if replay {
                event["replay"] = Value::Bool(true);
            }
            let cursor = batch.append_update(active.row_id, &event, &media)?;
            first_cursor.get_or_insert(cursor);
            last_cursor = Some(cursor);
            count += 1;
            active.history_cursor = Some(HistoryCursor {
                source: HistorySource::Event,
                position: cursor,
            });
            apply_control(&mut active, update);
            session_info_changed |= update_kind == "session_info_update";
            Ok(())
        })
    })?;

    runtime.seq = next_seq;
    runtime.active = Some(active);
    if let (Some(first), Some(last)) = (first_cursor, last_cursor) {
        let active = runtime.active.as_ref().context("no active session")?;
        let mut emitted = 0_u64;
        let result = store.visit_event_range(active.row_id, first, last, |cursor, mut event| {
            let expected_seq = initial_seq
                .checked_add(emitted + 1)
                .context("event sequence exhausted")?;
            ensure!(
                event.get("seq").and_then(Value::as_u64) == Some(expected_seq)
                    && event.get("sessionId").and_then(Value::as_str)
                        == Some(active.session_id.as_str())
                    && event.get("epoch").and_then(Value::as_str) == Some(active.epoch.as_str())
                    && event.get("replay").and_then(Value::as_bool) == replay.then_some(true),
                "committed initial event changed"
            );
            event["cursor"] = json!({"source":"event","position":cursor});
            emitted += 1;
            let _ = shared.updates.send(json!({"event":"record","data":event}));
            Ok(())
        });
        if result.is_err() || emitted != count {
            // A reader must fetch a fresh snapshot if the post-commit stream
            // could not be reconstructed completely.
            let _ = shared.updates.send(json!({"event":"resync","data":{}}));
        }
    }
    if session_info_changed {
        let _ = shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
    }
    Ok(())
}

fn close_error(reason: AcpCloseReason, during_turn: bool) -> String {
    let mut message = reason.to_string();
    if during_turn {
        message.push_str(" The turn outcome is unknown; check the workspace before retrying.");
    } else {
        message.push_str(" Check the agent and reconnect.");
    }
    message
}

async fn read_events(
    shared: Weak<Shared>,
    transport_id: u64,
    peer: Weak<AcpConnection>,
    mut events: tokio::sync::mpsc::Receiver<AcpEvent>,
) {
    while let Some(event) = events.recv().await {
        let Some(shared) = shared.upgrade() else {
            break;
        };
        match event {
            AcpEvent::PermissionRequest { id, params, ack } => {
                if let Some(peer) = peer.upgrade() {
                    let generation =
                        incoming_request_generation(&shared, transport_id, &id, &params).await;
                    let Some(generation) = generation else {
                        cancel_unregistered_request(&peer, PendingClientCancel::Approval(id)).await;
                        ack.processed();
                        let _ = peer.close().await;
                        break;
                    };
                    receive_permission(shared, generation, peer, id, params).await;
                    ack.processed();
                } else {
                    break;
                }
            }
            AcpEvent::FormRequest { id, params, ack } => {
                if let Some(peer) = peer.upgrade() {
                    let generation =
                        incoming_request_generation(&shared, transport_id, &id, &params).await;
                    let Some(generation) = generation else {
                        cancel_unregistered_request(&peer, PendingClientCancel::Form(id)).await;
                        ack.processed();
                        let _ = peer.close().await;
                        break;
                    };
                    receive_elicitation(shared, generation, peer, id, params).await;
                    ack.processed();
                } else {
                    break;
                }
            }
            AcpEvent::Notification {
                method,
                params,
                ack,
            } => {
                if method == "$/cancel_request" {
                    if let Some(peer) = peer.upgrade() {
                        let generation = {
                            let runtime = shared.runtime.lock().await;
                            (runtime.transport_id == transport_id).then_some(runtime.generation)
                        };
                        if let Some(generation) = generation {
                            cancel_incoming_request(&shared, generation, &peer, &params).await;
                        } else {
                            ack.processed();
                            break;
                        }
                    }
                    ack.processed();
                    continue;
                }
                if method != "session/update" {
                    ack.processed();
                    continue;
                }
                let mut runtime = shared.runtime.lock().await;
                if runtime.transport_id != transport_id {
                    break;
                }
                let early = runtime.active.is_none() && runtime.phase == "loading";
                let result = if early {
                    runtime
                        .early
                        .as_mut()
                        .context("early notification queue unavailable")
                        .and_then(|queue| queue.push(params))
                } else {
                    persist_update(&shared, &mut runtime, &params)
                };
                if result.is_err() {
                    runtime.phase = "offline";
                    runtime.error = Some(if early {
                        "エージェントの起動時の通知が上限に達したか、一時保存に失敗したため、会話の読み込みを中止しました。このアプリの保存済み履歴は削除していません。エージェント側の状態を確認してください。"
                    } else { "ACP の通知またはローカルへの保存に失敗しました。" }.into());
                    runtime.early = None;
                    announce(&shared, &runtime);
                    drop(runtime);
                    if let Some(peer) = peer.upgrade() {
                        let _ = peer.close().await;
                    }
                    break;
                }
                ack.processed();
            }
            AcpEvent::Closed { reason } => {
                let mut runtime = shared.runtime.lock().await;
                if runtime.transport_id == transport_id {
                    // A deliberate close owns the transition and will check
                    // the RPC and child exit itself. Do not overwrite it with
                    // an expected EOF from the agent's stdout.
                    if runtime.shutting_down || runtime.phase == "closing" {
                        break;
                    }
                    let had_turn = runtime.turn.is_some();
                    let preserve_error = runtime.phase == "offline" && runtime.error.is_some();
                    let _ = take_pending_requests(&shared, &mut runtime, "Agent disconnected");
                    if runtime.active.is_some() && runtime.phase != "offline" {
                        let _ = persist_event(
                            &shared,
                            &mut runtime,
                            "connection_closed",
                            &json!({"message":"Agent connection closed."}),
                        );
                    }
                    runtime.phase = "offline";
                    runtime.early = None;
                    if had_turn && let Some(active) = runtime.active.as_mut() {
                        active.last_outcome = Some(TurnOutcome::Unknown);
                    }
                    if !preserve_error {
                        runtime.error = Some(close_error(reason, had_turn));
                    }
                    announce(&shared, &runtime);
                }
                break;
            }
        }
    }
}

/// Agent-initiated JSON-RPC IDs must not become ambiguous across reused
/// session generations: an old cancellation contains an ID but no session.
async fn incoming_request_generation(
    shared: &Shared,
    transport_id: u64,
    id: &Value,
    params: &Value,
) -> Option<u64> {
    let mut state = shared.runtime.lock().await;
    if state.transport_id != transport_id {
        return None;
    }
    let generation = state.generation;
    // Until cross-session permission and form state is validated with the
    // actual agent, do not carry this process into another session after an
    // agent-initiated interaction.
    state.peer_reuse_blocked = true;
    let origin = params
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(|session| state.peer_sessions.get(session))
        .copied()
        .unwrap_or(u64::MAX);
    let encoded = serde_json::to_string(id).ok();
    let valid =
        if let Some(encoded) = encoded.filter(|value| value.len() <= MAX_PEER_REQUEST_ID_BYTES) {
            if let Some(previous) = state.peer_request_generations.get(&encoded) {
                !state.peer_reused || *previous == origin
            } else if state.peer_request_generations.len() < MAX_PEER_REQUEST_IDS {
                state.peer_request_generations.insert(encoded, origin);
                true
            } else {
                state.peer_reuse_blocked = true;
                !state.peer_reused
            }
        } else {
            state.peer_reuse_blocked = true;
            !state.peer_reused
        };
    if !valid {
        state.phase = "offline";
        state.error = Some(
            "エージェントの要求 ID を会話間で安全に区別できません。接続を終了しました。".into(),
        );
        if let Some(active) = state.active.as_mut() {
            active.last_outcome = Some(TurnOutcome::Unknown);
        }
        announce(shared, &state);
        None
    } else {
        Some(generation)
    }
}

enum PendingClientCancel {
    Approval(Value),
    Form(Value),
}

impl PendingClientCancel {
    fn rpc_id(&self) -> &Value {
        match self {
            Self::Approval(id) | Self::Form(id) => id,
        }
    }
}

fn reserve_responses(
    state: &mut Runtime,
    generation: u64,
    requests: &[PendingClientCancel],
) -> Vec<Value> {
    let ids = requests
        .iter()
        .map(|request| request.rpc_id().clone())
        .collect::<Vec<_>>();
    state
        .responding
        .extend(ids.iter().cloned().map(|id| (generation, id)));
    ids
}

fn release_responses(state: &mut Runtime, generation: u64, ids: &[Value]) {
    state
        .responding
        .retain(|(item_generation, id)| *item_generation != generation || !ids.contains(id));
}

async fn cancel_rpc_requests(
    peer: &AcpConnection,
    requests: Vec<PendingClientCancel>,
) -> Result<()> {
    for request in requests {
        let (id, result) = match request {
            PendingClientCancel::Approval(id) => (id, json!({"outcome":{"outcome":"cancelled"}})),
            PendingClientCancel::Form(id) => (id, json!({"action":"cancel"})),
        };
        peer.respond(id, result).await?;
    }
    Ok(())
}

async fn cancel_unregistered_request(peer: &AcpConnection, request: PendingClientCancel) {
    let sent = tokio::time::timeout(
        Duration::from_secs(2),
        cancel_rpc_requests(peer, vec![request]),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    if !sent {
        let _ = peer.close().await;
    }
}

fn supports_session_close(state: &Runtime) -> bool {
    state
        .capabilities
        .pointer("/sessionCapabilities/close")
        .is_some_and(Value::is_object)
}

// Bound both writing the request and waiting for the response. A timed-out
// request is not retried: it might already have reached the agent.
async fn close_agent_session(peer: &AcpConnection, session_id: &str) -> Result<()> {
    let response = tokio::time::timeout(
        SESSION_CLOSE_TIMEOUT,
        peer.request(
            "session/close",
            json!({"sessionId":session_id}),
            SESSION_CLOSE_TIMEOUT,
        ),
    )
    .await;
    match response {
        Ok(Ok(value)) if value.is_object() => Ok(()),
        Ok(Err(error))
            if error
                .downcast_ref::<AcpRemoteError>()
                .is_some_and(|remote| remote.code == -32002) =>
        {
            Ok(())
        }
        _ => Err(AgentSessionCloseUnconfirmed.into()),
    }
}

fn take_pending_requests(
    shared: &Shared,
    state: &mut Runtime,
    reason: &str,
) -> Result<Vec<PendingClientCancel>> {
    let pending = std::mem::take(&mut state.permissions);
    let forms = std::mem::take(&mut state.elicitations);
    let setup_forms = std::mem::take(&mut state.setup_elicitations);
    let mut ids = Vec::new();
    for (id, item) in pending {
        persist_event(
            shared,
            state,
            "permission_result",
            &json!({
                "id":id,"outcome":{"outcome":"cancelled"},"reason":reason
            }),
        )?;
        ids.push(PendingClientCancel::Approval(item.rpc_id));
    }
    for (id, item) in forms {
        persist_event(
            shared,
            state,
            "elicitation_result",
            &json!({"id":id,"action":"cancel","reason":reason}),
        )?;
        ids.push(PendingClientCancel::Form(item.rpc_id));
    }
    // Setup forms have no session or history row. Their content is ephemeral
    // and is never logged as a session event.
    for (_, item) in setup_forms {
        ids.push(PendingClientCancel::Form(item.rpc_id));
    }
    Ok(ids)
}

async fn receive_permission(
    shared: Arc<Shared>,
    generation: u64,
    peer: Arc<AcpConnection>,
    rpc_id: Value,
    params: Value,
) {
    let mut state = shared.runtime.lock().await;
    if state.generation != generation {
        drop(state);
        let _ = peer.close().await;
        return;
    }
    if client_request_id_in_use(&state, &rpc_id) {
        drop(state);
        let _ = peer.close().await;
        return;
    }
    let session = params.get("sessionId").and_then(Value::as_str);
    let tool_call = params.get("toolCall").filter(|v| v.is_object()).cloned();
    let offered = params.get("options").and_then(Value::as_array);
    let mut unique = std::collections::HashSet::new();
    let choices: Vec<Value> = offered
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let id = option.get("optionId").and_then(Value::as_str)?;
            if !unique.insert(id.to_owned()) {
                return None;
            }
            if matches!(
                option.get("kind").and_then(Value::as_str),
                Some("allow_once" | "reject_once")
            ) {
                Some(option.clone())
            } else {
                None
            }
        })
        .collect();
    let duplicate_id = offered.is_some_and(|options| {
        let mut ids = std::collections::HashSet::new();
        options
            .iter()
            .filter_map(|o| o.get("optionId").and_then(Value::as_str))
            .any(|id| !ids.insert(id))
    });
    let valid = state.generation == generation
        && state.phase == "running"
        && state.subscribers > 0
        && session.is_some()
        && state
            .active
            .as_ref()
            .is_some_and(|active| Some(active.session_id.as_str()) == session)
        && tool_call.is_some()
        && !choices.is_empty()
        && !duplicate_id
        && state.permissions.len() + state.responding.len() < 64
        && choices.len() <= 64;
    if !valid {
        drop(state);
        cancel_unregistered_request(&peer, PendingClientCancel::Approval(rpc_id)).await;
        return;
    }
    let id = Uuid::new_v4().to_string();
    let tool_call = tool_call.unwrap();
    let active = state
        .active
        .as_ref()
        .expect("valid permission has an active session");
    let row_id = active.row_id;
    let agent_profile_id = active.agent_profile_id.clone();
    let epoch = active.epoch.clone();
    if persist_event(
        &shared,
        &mut state,
        "permission_requested",
        &json!({
            "id":id,"toolCall":tool_call,"choices":choices
        }),
    )
    .is_err()
    {
        state.phase = "offline";
        state.error = Some("Could not save the approval request.".into());
        announce(&shared, &state);
        drop(state);
        let _ = cancel_rpc_requests(&peer, vec![PendingClientCancel::Approval(rpc_id)]).await;
        let _ = peer.close().await;
        return;
    }
    state.permissions.insert(
        id.clone(),
        PendingApproval {
            rpc_id,
            row_id,
            agent_profile_id,
            session_id: session.unwrap().to_owned(),
            epoch,
            tool_call,
            choices,
        },
    );
    announce(&shared, &state);
    let weak = Arc::downgrade(&shared);
    let timeout = shared.permission_timeout;
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        let Some(shared) = weak.upgrade() else { return };
        let mut state = shared.runtime.lock().await;
        if state.generation != generation {
            return;
        }
        let Some(item) = state.permissions.remove(&id) else {
            return;
        };
        let recorded = persist_event(
            &shared,
            &mut state,
            "permission_result",
            &json!({
                "id":id,"outcome":{"outcome":"cancelled"},"reason":"Approval timeout"
            }),
        );
        let peer = state.peer.clone();
        if recorded.is_err() {
            state.phase = "offline";
            state.error = Some("Could not save the approval result.".into());
        }
        let requests = vec![PendingClientCancel::Approval(item.rpc_id)];
        let ids = reserve_responses(&mut state, generation, &requests);
        announce(&shared, &state);
        drop(state);
        let sent = if let Some(peer) = &peer {
            tokio::time::timeout(Duration::from_secs(2), cancel_rpc_requests(peer, requests))
                .await
                .is_ok_and(|result| result.is_ok())
        } else {
            false
        };
        let mut state = shared.runtime.lock().await;
        release_responses(&mut state, generation, &ids);
        if !sent && state.generation == generation {
            state.phase = "offline";
            state.error = Some(PermissionDeliveryUnknown.to_string());
            announce(&shared, &state);
        }
        drop(state);
        if (recorded.is_err() || !sent)
            && let Some(peer) = peer
        {
            let _ = peer.close().await;
        }
    });
}

fn client_request_id_in_use(state: &Runtime, rpc_id: &Value) -> bool {
    state
        .permissions
        .values()
        .any(|item| &item.rpc_id == rpc_id)
        || state
            .elicitations
            .values()
            .any(|item| &item.rpc_id == rpc_id)
        || state
            .setup_elicitations
            .values()
            .any(|item| &item.rpc_id == rpc_id)
        || state
            .responding
            .iter()
            .any(|(generation, id)| *generation == state.generation && id == rpc_id)
}

async fn receive_elicitation(
    shared: Arc<Shared>,
    generation: u64,
    peer: Arc<AcpConnection>,
    rpc_id: Value,
    params: Value,
) {
    if params.get("sessionId").is_none_or(Value::is_null)
        && params
            .get("requestId")
            .is_some_and(|value| !value.is_null())
    {
        receive_setup_elicitation(shared, generation, peer, rpc_id, params).await;
        return;
    }
    let parsed = (|| {
        let session = params.get("sessionId")?.as_str()?.to_owned();
        if session.is_empty() || params.get("requestId").is_some_and(|v| !v.is_null()) {
            return None;
        }
        let message = params.get("message")?.as_str()?.to_owned();
        if message.is_empty() || message.len() > 16 * 1024 {
            return None;
        }
        let tool_call_id = match params.get("toolCallId") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() && value.len() <= 1024 => {
                Some(value.clone())
            }
            _ => return None,
        };
        let schema_json = params.get("requestedSchema")?.clone();
        let schema = FormSchema::parse(&schema_json).ok()?;
        Some((session, message, tool_call_id, schema_json, schema))
    })();
    let mut state = shared.runtime.lock().await;
    if state.generation != generation {
        drop(state);
        let _ = peer.close().await;
        return;
    }
    if client_request_id_in_use(&state, &rpc_id) {
        drop(state);
        let _ = peer.close().await;
        return;
    }
    let valid = state.generation == generation
        && state.phase == "running"
        && state.subscribers > 0
        && state.elicitations.len() < 8
        && state.responding.len() < 64
        && state
            .peer
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &peer))
        && parsed.as_ref().is_some_and(|(session, ..)| {
            state
                .active
                .as_ref()
                .is_some_and(|active| active.session_id == *session)
        });
    if !valid {
        let mut failed = false;
        if state.generation == generation && state.phase == "running" && state.active.is_some() {
            failed =
                persist_event(&shared, &mut state, "elicitation_unavailable", &json!({})).is_err();
            if failed {
                state.phase = "offline";
                state.error = Some("質問の中断を保存できませんでした。".into());
            } else {
                state.error = Some("エージェントの質問を安全に表示できなかったためキャンセルしました。対応していない形式や対象である可能性があります。".into());
            }
            announce(&shared, &state);
        }
        drop(state);
        cancel_unregistered_request(&peer, PendingClientCancel::Form(rpc_id)).await;
        if failed {
            let _ = peer.close().await;
        }
        return;
    }
    let (session_id, message, tool_call_id, schema_json, schema) = parsed.expect("validated form");
    let id = Uuid::new_v4().to_string();
    let active = state.active.as_ref().expect("validated active session");
    let row_id = active.row_id;
    let agent_profile_id = active.agent_profile_id.clone();
    let epoch = active.epoch.clone();
    if let Some(active) = &mut state.active {
        active.question_capture = None;
    }
    // Question text and answers are intentionally kept out of the local
    // event log; the agent/model may independently retain submitted answers.
    if persist_event(
        &shared,
        &mut state,
        "elicitation_requested",
        &json!({"id":id}),
    )
    .is_err()
    {
        state.phase = "offline";
        state.error = Some("質問の受信を保存できませんでした。".into());
        announce(&shared, &state);
        drop(state);
        let _ = cancel_rpc_requests(&peer, vec![PendingClientCancel::Form(rpc_id)]).await;
        let _ = peer.close().await;
        return;
    }
    state.elicitations.insert(
        id.clone(),
        PendingElicitation {
            rpc_id,
            row_id,
            agent_profile_id,
            session_id,
            epoch,
            message,
            tool_call_id,
            schema_json,
            schema,
        },
    );
    announce(&shared, &state);
    let weak = Arc::downgrade(&shared);
    let timeout = shared.permission_timeout;
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        let Some(shared) = weak.upgrade() else { return };
        let mut state = shared.runtime.lock().await;
        if state.generation != generation {
            return;
        }
        let Some(item) = state.elicitations.remove(&id) else {
            return;
        };
        let recorded = persist_event(
            &shared,
            &mut state,
            "elicitation_result",
            &json!({"id":id,"action":"cancel","reason":"Question timeout"}),
        );
        let peer = state.peer.clone();
        if recorded.is_err() {
            state.phase = "offline";
            state.error = Some("質問の中断を保存できませんでした。".into());
        }
        let requests = vec![PendingClientCancel::Form(item.rpc_id)];
        let ids = reserve_responses(&mut state, generation, &requests);
        announce(&shared, &state);
        drop(state);
        let sent = if let Some(peer) = &peer {
            tokio::time::timeout(Duration::from_secs(2), cancel_rpc_requests(peer, requests))
                .await
                .is_ok_and(|result| result.is_ok())
        } else {
            false
        };
        let mut state = shared.runtime.lock().await;
        release_responses(&mut state, generation, &ids);
        if !sent && state.generation == generation {
            state.phase = "offline";
            state.error = Some(ElicitationDeliveryUnknown.to_string());
            announce(&shared, &state);
        }
        drop(state);
        if (recorded.is_err() || !sent)
            && let Some(peer) = peer
        {
            let _ = peer.close().await;
        }
    });
}

async fn receive_setup_elicitation(
    shared: Arc<Shared>,
    generation: u64,
    peer: Arc<AcpConnection>,
    rpc_id: Value,
    params: Value,
) {
    let parsed = (|| {
        if params
            .get("toolCallId")
            .is_some_and(|value| !value.is_null())
        {
            return None;
        }
        let message = params.get("message")?.as_str()?.to_owned();
        if message.is_empty() || message.len() > 16 * 1024 {
            return None;
        }
        let schema_json = params.get("requestedSchema")?.clone();
        let schema = FormSchema::parse(&schema_json).ok()?;
        let scope = peer.enter_request_scope(params.get("requestId")?)?;
        let operation = match scope.method() {
            "initialize" => "初期化",
            "session/new" => "会話開始",
            "session/list" => "既存会話の検索",
            _ => return None,
        };
        Some((message, schema_json, schema, scope, operation))
    })();
    let mut state = shared.runtime.lock().await;
    if state.generation != generation || client_request_id_in_use(&state, &rpc_id) {
        drop(state);
        let _ = peer.close().await;
        return;
    }
    let workspace = parsed.as_ref().and_then(|(_, _, _, _, operation)| {
        setup_workspace(&state, operation).map(|(path, identity)| (path.to_owned(), identity))
    });
    let valid = workspace.is_some()
        && !state.shutting_down
        && state.subscribers > 0
        && state.setup_elicitations.len() < 8
        && state.responding.len() < 64
        && state
            .peer
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &peer))
        && parsed
            .as_ref()
            .is_some_and(|(_, _, _, scope, _)| scope.is_live());
    if !valid {
        drop(state);
        cancel_unregistered_request(&peer, PendingClientCancel::Form(rpc_id)).await;
        return;
    }
    let (message, schema_json, schema, scope, operation) = parsed.expect("validated setup form");
    let mut lifetime = scope.lifetime();
    let id = Uuid::new_v4().to_string();
    let transport_id = state.transport_id;
    let agent = state.setup_agent.clone();
    let (workspace, workspace_identity) = workspace.expect("validated setup workspace");
    state.setup_elicitations.insert(
        id.clone(),
        PendingSetupElicitation {
            rpc_id,
            generation,
            transport_id,
            scope,
            agent,
            operation,
            workspace,
            workspace_identity,
            message,
            schema_json,
            schema,
        },
    );
    announce(&shared, &state);
    let weak = Arc::downgrade(&shared);
    let timeout = shared.permission_timeout;
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(timeout) => {},
            _ = async { while lifetime.changed().await.is_ok() {} } => {},
        }
        let Some(shared) = weak.upgrade() else { return };
        let mut state = shared.runtime.lock().await;
        let Some(item) = state.setup_elicitations.remove(&id) else {
            return;
        };
        let live = item.scope.is_live();
        let current = state.generation == item.generation
            && state.transport_id == item.transport_id
            && state
                .peer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &peer));
        let requests = vec![PendingClientCancel::Form(item.rpc_id)];
        let ids = reserve_responses(&mut state, generation, &requests);
        announce(&shared, &state);
        drop(item.scope);
        drop(state);
        let sent = current
            && tokio::time::timeout(Duration::from_secs(2), cancel_rpc_requests(&peer, requests))
                .await
                .is_ok_and(|result| result.is_ok());
        let mut state = shared.runtime.lock().await;
        release_responses(&mut state, generation, &ids);
        if live && !sent && state.generation == generation && state.transport_id == transport_id {
            state.phase = "offline";
            state.error = Some(ElicitationDeliveryUnknown.to_string());
            announce(&shared, &state);
            drop(state);
            let _ = peer.close().await;
        }
    });
}

async fn cancel_incoming_request(
    shared: &Shared,
    generation: u64,
    peer: &AcpConnection,
    params: &Value,
) {
    let Some(rpc_id) = params.get("requestId") else {
        return;
    };
    let mut state = shared.runtime.lock().await;
    if state.generation != generation {
        return;
    }
    let form_id = state
        .elicitations
        .iter()
        .find_map(|(id, item)| (&item.rpc_id == rpc_id).then(|| id.clone()));
    let setup_form_id = state
        .setup_elicitations
        .iter()
        .find_map(|(id, item)| (&item.rpc_id == rpc_id).then(|| id.clone()));
    let permission_id = state
        .permissions
        .iter()
        .find_map(|(id, item)| (&item.rpc_id == rpc_id).then(|| id.clone()));
    let (request, recorded) = if let Some(id) = form_id {
        let item = state.elicitations.remove(&id).expect("pending form");
        let recorded = persist_event(
            shared,
            &mut state,
            "elicitation_result",
            &json!({"id":id,"action":"cancel","reason":"Agent cancelled"}),
        );
        (PendingClientCancel::Form(item.rpc_id), recorded)
    } else if let Some(id) = setup_form_id {
        let item = state
            .setup_elicitations
            .remove(&id)
            .expect("pending setup form");
        (PendingClientCancel::Form(item.rpc_id), Ok(()))
    } else if let Some(id) = permission_id {
        let item = state.permissions.remove(&id).expect("pending approval");
        let recorded = persist_event(
            shared,
            &mut state,
            "permission_result",
            &json!({"id":id,"outcome":{"outcome":"cancelled"},"reason":"Agent cancelled"}),
        );
        (PendingClientCancel::Approval(item.rpc_id), recorded)
    } else {
        return;
    };
    if recorded.is_err() {
        state.phase = "offline";
        state.error = Some("エージェントからの中断を保存できませんでした。".into());
    }
    let requests = vec![request];
    let ids = reserve_responses(&mut state, generation, &requests);
    announce(shared, &state);
    drop(state);
    let sent = tokio::time::timeout(Duration::from_secs(2), cancel_rpc_requests(peer, requests))
        .await
        .is_ok_and(|result| result.is_ok());
    let failed = recorded.is_err() || !sent;
    let mut state = shared.runtime.lock().await;
    release_responses(&mut state, generation, &ids);
    if !sent && state.generation == generation {
        state.phase = "offline";
        state.error = Some("エージェントからの中断への応答を確認できません。".into());
        announce(shared, &state);
    }
    drop(state);
    if failed {
        let _ = peer.close().await;
    }
}

async fn subscriber_disconnected(shared: Arc<Shared>) {
    let mut state = shared.runtime.lock().await;
    state.subscribers = state.subscribers.saturating_sub(1);
    if state.subscribers != 0 {
        return;
    }
    let unattended = Uuid::new_v4();
    state.unattended_since = Some(unattended);
    let generation = state.generation;
    let turn = state.turn.clone();
    let peer = state.peer.clone();
    let requests = match take_pending_requests(&shared, &mut state, "Browser disconnected") {
        Ok(requests) => requests,
        Err(_) => {
            state.phase = "offline";
            state.error = Some("Could not save approval cancellation.".into());
            announce(&shared, &state);
            drop(state);
            if let Some(peer) = peer {
                let _ = peer.close().await;
            }
            return;
        }
    };
    let ids = reserve_responses(&mut state, generation, &requests);
    announce(&shared, &state);
    drop(state);
    if let Some(turn) = turn {
        let weak = Arc::downgrade(&shared);
        let delay = shared.disconnect_grace;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(shared) = weak.upgrade() {
                let _ = begin_cancel(shared, generation, &turn, Some(unattended)).await;
            }
        });
    }
    let sent = if requests.is_empty() {
        true
    } else if let Some(peer) = &peer {
        tokio::time::timeout(Duration::from_secs(2), cancel_rpc_requests(peer, requests))
            .await
            .is_ok_and(|result| result.is_ok())
    } else {
        false
    };
    let mut state = shared.runtime.lock().await;
    release_responses(&mut state, generation, &ids);
    if !sent && state.generation == generation {
        state.phase = "offline";
        state.error = Some("中断した応答がエージェントに届いたか確認できません。".into());
        announce(&shared, &state);
    }
    drop(state);
    if !sent && let Some(peer) = peer {
        let _ = peer.close().await;
    }
}

async fn begin_cancel(
    shared: Arc<Shared>,
    generation: u64,
    turn: &str,
    unattended: Option<Uuid>,
) -> Result<()> {
    let mut state = shared.runtime.lock().await;
    if state.generation != generation
        || state.turn.as_deref() != Some(turn)
        || state.phase != "running"
        || unattended.is_some_and(|id| state.subscribers != 0 || state.unattended_since != Some(id))
    {
        return Ok(());
    }
    let session_id = state
        .active
        .as_ref()
        .context("no active session")?
        .session_id
        .clone();
    let peer = state.peer.clone().context("agent is not connected")?;
    let requests = match take_pending_requests(&shared, &mut state, "Turn stopped") {
        Ok(requests) => requests,
        Err(err) => {
            state.phase = "offline";
            state.error = Some("Could not save approval cancellation.".into());
            announce(&shared, &state);
            drop(state);
            let _ = peer.close().await;
            return Err(err);
        }
    };
    if let Err(err) = persist_event(&shared, &mut state, "cancel_requested", &json!({})) {
        state.phase = "offline";
        state.error = Some("Could not save cancellation.".into());
        announce(&shared, &state);
        drop(state);
        let _ = cancel_rpc_requests(&peer, requests).await;
        let _ = peer.close().await;
        return Err(err);
    }
    state.phase = "stopping";
    announce(&shared, &state);
    // Keep the state locked until cancellation is sent. Otherwise a finishing
    // turn could become idle and a new turn could start before this notification,
    // causing session/cancel to affect the new turn.
    let sent = tokio::time::timeout(Duration::from_secs(2), async {
        cancel_rpc_requests(&peer, requests).await?;
        peer.notify("session/cancel", json!({"sessionId":session_id}))
            .await
    })
    .await;
    drop(state);
    if !matches!(sent, Ok(Ok(()))) {
        let _ = peer.close().await;
        return Ok(());
    }
    let weak = Arc::downgrade(&shared);
    let turn = turn.to_owned();
    let delay = shared.cancel_grace;
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let Some(shared) = weak.upgrade() else { return };
        let mut state = shared.runtime.lock().await;
        if state.generation != generation
            || state.turn.as_deref() != Some(turn.as_str())
            || state.phase != "stopping"
        {
            return;
        }
        let peer = state.peer.clone();
        state.phase = "offline";
        if let Some(active) = state.active.as_mut() {
            active.last_outcome = Some(TurnOutcome::Unknown);
        }
        state.error =
            Some("The agent did not stop; completed changes were not rolled back.".into());
        announce(&shared, &state);
        drop(state);
        if let Some(peer) = peer {
            let _ = peer.close().await;
        }
    });
    Ok(())
}

async fn execute_turn(
    shared: Weak<Shared>,
    generation: u64,
    peer: Arc<AcpConnection>,
    turn: String,
    pending: PendingResponse,
) {
    let response = pending.wait(None).await;
    let Some(shared) = shared.upgrade() else {
        let _ = peer.close().await;
        return;
    };
    let mut state = shared.runtime.lock().await;
    if state.generation != generation || state.turn.as_deref() != Some(turn.as_str()) {
        return;
    }
    let cancellations = match take_pending_requests(&shared, &mut state, "Turn ended") {
        Ok(requests) => {
            tokio::time::timeout(Duration::from_secs(2), cancel_rpc_requests(&peer, requests))
                .await
                .is_ok_and(|result| result.is_ok())
        }
        Err(_) => false,
    };
    let valid_response = response
        .as_ref()
        .ok()
        .and_then(|value| value.get("stopReason"))
        .and_then(Value::as_str)
        .is_some();
    let replies_pending = state
        .responding
        .iter()
        .any(|(item_generation, _)| *item_generation == generation);
    let reliable = valid_response && cancellations && !replies_pending && state.phase != "offline";
    let event = match &response {
        Ok(value) if reliable => persist_event(&shared, &mut state, "turn_end", value),
        _ => persist_event(
            &shared,
            &mut state,
            "turn_error",
            &json!({"message":"Agent result is unavailable or incomplete."}),
        ),
    };
    let outcome = match (&response, event.is_ok()) {
        (Ok(value), true) if reliable => turn_outcome("turn_end", &json!({"data":value})),
        _ => TurnOutcome::Unknown,
    };
    let question_timeout = shared.permission_timeout;
    let mut show_follow_up = false;
    let mut follow_up_unavailable = false;
    if let Some(active) = state.active.as_mut() {
        active.last_outcome = Some(outcome);
        if let Some(capture) = active.question_capture.take()
            && outcome == TurnOutcome::Completed
        {
            active.follow_up = capture.finish(&turn, std::time::Instant::now() + question_timeout);
            show_follow_up = active.follow_up.is_some();
            follow_up_unavailable = !show_follow_up;
        }
    }
    if follow_up_unavailable
        && persist_event(&shared, &mut state, "follow_up_unavailable", &json!({})).is_err()
    {
        state.error = Some("確認質問の通知を履歴に保存できませんでした。".into());
    }
    state.turn = None;
    if reliable && event.is_ok() {
        state.phase = "idle";
    } else {
        let preserve_error = state.phase == "offline" && state.error.is_some();
        state.phase = "offline";
        if !preserve_error {
            state.error = Some(
                response
                    .as_ref()
                    .err()
                    .and_then(|err| err.downcast_ref::<AcpCloseReason>())
                    .map(|reason| close_error(*reason, true))
                    .unwrap_or_else(|| {
                        "The turn did not finish reliably; check the workspace before retrying."
                            .into()
                    }),
            );
        }
    }
    let close = state.phase == "offline";
    announce(&shared, &state);
    drop(state);
    if show_follow_up {
        let shared = Arc::downgrade(&shared);
        tokio::spawn(async move {
            tokio::time::sleep(question_timeout).await;
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let mut state = shared.runtime.lock().await;
            if state.generation == generation
                && let Some(active) = &mut state.active
                && active
                    .follow_up
                    .as_ref()
                    .is_some_and(|question| question.id == turn)
            {
                active.follow_up = None;
                announce(&shared, &state);
            }
        });
    }
    if close {
        let _ = peer.close().await;
    }
}

impl SessionEngine {
    pub(crate) fn support_log(&self) -> Arc<crate::support_log::SupportLog> {
        self.shared.support_log.clone()
    }

    /// The prefix is for a known adapter executable, not a shell command.
    pub fn new(store: Store, command: OsString, prefix: Vec<OsString>) -> Self {
        let (updates, _) = broadcast::channel(512);
        let early_directory = store.data_directory().to_path_buf();
        let agent_cleanup_tracker = store.agent_cleanup_tracker();
        let probe_cleanup_tracker = store.probe_cleanup_tracker();
        let mut key = [0_u8; 32];
        let reuse_key = getrandom::fill(&mut key).ok().map(|()| key);
        Self {
            agent_cleanup_tracker,
            probe_cleanup_tracker,
            shared: Arc::new(Shared {
                runtime: Mutex::new(Runtime::default()),
                shutdown_lock: Mutex::new(()),
                store: StdMutex::new(store),
                early_directory,
                updates,
                permission_timeout: PERMISSION_TIMEOUT,
                disconnect_grace: DISCONNECT_GRACE,
                cancel_grace: CANCEL_GRACE,
                prompt_write_timeout: PROMPT_WRITE_TIMEOUT,
                agent_deletion_timeout: REQUEST_TIMEOUT,
                cli_probes: Arc::new(Semaphore::new(1)),
                support_log: Arc::default(),
            }),
            command,
            executable_override: None,
            prefix,
            extra_env_remove: Vec::new(),
            env_overrides: Vec::new(),
            reuse_key,
            supervisor: None,
        }
    }

    fn launch_identity(&self, program: &OsStr, args: &[OsString], cwd: &Path) -> Option<[u8; 32]> {
        // An arbitrary adapter prefix can contain cwd-relative options or
        // scripts. Only a single absolute regular-file adapter is understood.
        if !self.prefix.is_empty()
            && !(self.prefix.len() == 1
                && Path::new(&self.prefix[0]).is_absolute()
                && std::fs::metadata(&self.prefix[0]).is_ok_and(|metadata| metadata.is_file()))
        {
            return None;
        }
        #[cfg(unix)]
        let overrides = {
            let mut overrides = self.env_overrides.clone();
            let removed = self
                .extra_env_remove
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            let filtered =
                crate::native_process::unix_path_for_workspace(&removed, &overrides, cwd).ok()?;
            // ACP children retain their original environment when reused. A
            // switch is safe only when the filtered child PATH also matches.
            overrides.push((OsString::from("PATH"), filtered));
            overrides
        };
        #[cfg(not(unix))]
        let overrides = {
            let _ = cwd;
            self.env_overrides.clone()
        };
        crate::launch_identity::fingerprint(
            self.reuse_key.as_ref()?,
            program,
            args,
            &std::env::vars_os().collect::<Vec<_>>(),
            &self.extra_env_remove,
            &overrides,
        )
    }

    pub fn with_removed_environment(mut self, keys: Vec<String>) -> Self {
        self.extra_env_remove = keys;
        self
    }

    pub fn with_environment(mut self, pairs: Vec<(OsString, OsString)>) -> Self {
        self.env_overrides = pairs;
        self
    }

    /// The native launcher may select the binary while keeping the stable
    /// Copilot profile name used by existing conversations.
    pub(crate) fn with_executable_override(mut self, path: Option<PathBuf>) -> Self {
        self.executable_override = path;
        self
    }

    /// Selected only by the local launcher; never by a browser request.
    pub fn with_supervisor(mut self, path: Option<PathBuf>) -> Self {
        self.supervisor = path;
        self
    }

    async fn probe_cli(&self, cwd: &Path, program: &OsStr) -> Result<CliFeatures> {
        let permit = self
            .shared
            .cli_probes
            .clone()
            .try_acquire_owned()
            .context("CLI capability probe is busy")?;
        ensure!(
            !self.shared.runtime.lock().await.shutting_down,
            "application is shutting down"
        );
        let receipts = {
            let mut store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            store.mark_agent_processes_possible(self.supervisor.is_some())?;
            if self.supervisor.is_some() {
                match (
                    store.reserve_process_receipt()?,
                    store.reserve_process_receipt()?,
                ) {
                    (Some(help), Some(version)) => Some([help, version]),
                    (None, None) => None,
                    _ => anyhow::bail!("process receipt journal changed"),
                }
            } else {
                None
            }
        };
        let program = program.to_os_string();
        let prefix = self.prefix.clone();
        let cwd = cwd.to_path_buf();
        let extra_remove_env = self.extra_env_remove.clone();
        let overrides = self.env_overrides.clone();
        let supervisor = self.supervisor.clone();
        let cleanup = self.probe_cleanup_tracker.clone();
        // An HTTP client can disappear while a probe is running. Keep the
        // owned permit and cleanup task alive so cancellation of that caller
        // does not discard the supervisor's eventual stop confirmation.
        tokio::spawn(async move {
            let _permit = permit;
            detect_cli_features_managed(
                &program,
                &prefix,
                &cwd,
                &extra_remove_env,
                &overrides,
                supervisor.as_deref(),
                crate::provider::ProbeResources { cleanup, receipts },
            )
            .await
        })
        .await
        .context("CLI capability probe task failed")?
    }

    pub async fn cli_features(&self, target: &SessionTarget, revision: u64) -> Result<CliFeatures> {
        let (cwd, identity, generation, program) = {
            let state = self.shared.runtime.lock().await;
            let active = active_target_matches(&state, target)?;
            ensure!(
                state.phase == "idle"
                    && state.peer.as_ref().is_some_and(|peer| !peer.is_closed())
                    && active.config_revision == revision,
                "session configuration is not current"
            );
            (
                active.cwd.clone(),
                active.cwd_identity,
                state.generation,
                active.program.clone(),
            )
        };
        ensure!(
            directory_identity(&cwd)? == identity,
            "working directory changed"
        );
        let features = self.probe_cli(&cwd, &program).await?;
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target)?;
        ensure!(
            state.phase == "idle"
                && state.generation == generation
                && state.peer.as_ref().is_some_and(|peer| !peer.is_closed())
                && active.config_revision == revision
                && directory_identity(&cwd)? == identity,
            "session configuration changed during CLI capability probe"
        );
        Ok(features)
    }

    #[cfg(test)]
    fn with_test_timeouts(mut self) -> Self {
        let shared = Arc::get_mut(&mut self.shared).expect("engine is not shared yet");
        shared.permission_timeout = Duration::from_millis(400);
        shared.disconnect_grace = Duration::from_millis(80);
        shared.cancel_grace = Duration::from_millis(300);
        shared.prompt_write_timeout = Duration::from_millis(300);
        shared.agent_deletion_timeout = Duration::from_millis(400);
        self
    }

    /// Open one new session; this method never sends a model prompt.
    pub async fn open_new(&self, cwd: &Path, launch: CopilotLaunch) -> Result<Value> {
        self.open_session(cwd, launch, None, None, None, None).await
    }

    /// Open only if the currently active session still matches the browser's
    /// last observed target (or both have no active session).
    pub async fn open_new_checked(
        &self,
        cwd: &Path,
        launch: CopilotLaunch,
        expected: Option<&SessionTarget>,
    ) -> Result<Value> {
        self.open_session(cwd, launch, None, None, None, Some(expected))
            .await
    }

    /// Resume only the saved agent identity and saved working directory. This
    /// never sends a model prompt and requires the agent to advertise loading.
    pub async fn open_existing(
        &self,
        row_id: i64,
        launch: CopilotLaunch,
        confirmed_branch: Option<&str>,
    ) -> Result<Value> {
        self.open_existing_inner(
            SavedSessionRef::Row(row_id),
            launch,
            confirmed_branch,
            None,
            None,
            None,
        )
        .await
    }

    pub async fn open_existing_checked(
        &self,
        row_id: i64,
        launch: CopilotLaunch,
        confirmed_branch: Option<&str>,
        confirmed_directory: Option<&DirectoryIdentity>,
        expected: Option<&SessionTarget>,
        confirmed_agent_deletion_attempt: Option<&str>,
    ) -> Result<Value> {
        self.open_existing_inner(
            SavedSessionRef::Row(row_id),
            launch,
            confirmed_branch,
            confirmed_directory,
            Some(expected),
            confirmed_agent_deletion_attempt,
        )
        .await
    }

    pub async fn open_existing_selected_checked(
        &self,
        selection: &SavedSessionSelection,
        launch: CopilotLaunch,
        confirmed_branch: Option<&str>,
        confirmed_directory: Option<&DirectoryIdentity>,
        expected: Option<&SessionTarget>,
        confirmed_agent_deletion_attempt: Option<&str>,
    ) -> Result<Value> {
        ensure!(selection.valid(), "invalid saved session selection");
        self.open_existing_inner(
            SavedSessionRef::Selected(selection),
            launch,
            confirmed_branch,
            confirmed_directory,
            Some(expected),
            confirmed_agent_deletion_attempt,
        )
        .await
    }

    async fn open_existing_inner(
        &self,
        selected: SavedSessionRef<'_>,
        launch: CopilotLaunch,
        confirmed_branch: Option<&str>,
        confirmed_directory: Option<&DirectoryIdentity>,
        expected: Option<Option<&SessionTarget>>,
        confirmed_agent_deletion_attempt: Option<&str>,
    ) -> Result<Value> {
        let row_id = match selected {
            SavedSessionRef::Row(id) => id,
            SavedSessionRef::Selected(selection) => selection.row_id,
        };
        let record = {
            let store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            let record = saved_session(&store, row_id)?;
            if matches!(selected, SavedSessionRef::Selected(selection) if !selection.matches(&record))
            {
                return Err(SavedSessionChanged.into());
            }
            record
        };
        ensure!(
            record.agent_kind == "copilot",
            "session belongs to a different agent kind"
        );
        if let Some(executable) = &record.agent_executable {
            ensure!(
                self.command.to_str() == Some(executable.as_str()),
                "session belongs to a different agent executable"
            );
        }
        if let Some(deletion) = record.metadata.get("_acpLocalAgentDeletion") {
            let status = deletion
                .get("status")
                .and_then(Value::as_str)
                .context("invalid agent deletion status")?;
            let attempt = deletion
                .get("attemptId")
                .and_then(Value::as_str)
                .filter(|value| Uuid::parse_str(value).is_ok_and(|id| id.to_string() == *value))
                .context("invalid agent deletion attempt")?;
            ensure!(
                matches!(
                    status,
                    "pending" | "unknown" | "reviewed_unknown" | "removed_from_list"
                ),
                "invalid agent deletion status"
            );
            if confirmed_agent_deletion_attempt != Some(attempt) {
                return Err(AgentDeletionLoadConfirmation {
                    attempt_id: attempt.to_owned(),
                    status: status.to_owned(),
                }
                .into());
            }
        }
        let cwd = PathBuf::from(
            record
                .workspace
                .as_deref()
                .context("session has no saved working directory")?,
        );
        self.open_session(
            &cwd,
            launch,
            Some(record),
            confirmed_branch,
            confirmed_directory,
            expected,
        )
        .await
    }

    async fn close_and_drain_for_switch(
        &self,
        peer: &AcpConnection,
        reader: Option<watch::Receiver<bool>>,
        generation: u64,
    ) -> Result<()> {
        #[cfg(test)]
        let benchmark_started = (std::env::var("ACP_LOCAL_IDE_BENCHMARK_PHASES").as_deref()
            == Ok("1"))
        .then(std::time::Instant::now);
        if let Err(error) = peer.close().await {
            let mut state = self.shared.runtime.lock().await;
            if state.generation == generation && state.phase == "closing" {
                state.phase = "offline";
                state.error = Some("Could not stop the previous agent process.".into());
                announce(&self.shared, &state);
            }
            return Err(error);
        }
        #[cfg(test)]
        let close_elapsed = benchmark_started.map(|started| started.elapsed().as_micros());
        // Process exit does not imply that the independent event consumer has
        // processed the last notification or observed EOF. Keep the old
        // session active in the closing phase until it has finished.
        let drained = tokio::time::timeout(EVENT_DRAIN_TIMEOUT, async {
            let Some(mut reader) = reader else {
                return false;
            };
            loop {
                if *reader.borrow_and_update() {
                    return true;
                }
                if reader.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        if !drained {
            let mut state = self.shared.runtime.lock().await;
            if state.generation == generation && state.phase == "closing" {
                state.phase = "offline";
                state.error = Some(AgentEventDrainUnconfirmed.to_string());
                announce(&self.shared, &state);
            }
            return Err(AgentEventDrainUnconfirmed.into());
        }
        #[cfg(test)]
        if let (Some(started), Some(close)) = (benchmark_started, close_elapsed) {
            eprintln!(
                "SESSION_SWITCH_DRAIN {} {}",
                close,
                started.elapsed().as_micros().saturating_sub(close)
            );
        }
        Ok(())
    }

    async fn open_session(
        &self,
        cwd: &Path,
        mut launch: CopilotLaunch,
        existing: Option<SessionRecord>,
        confirmed_branch: Option<&str>,
        confirmed_directory: Option<&DirectoryIdentity>,
        expected: Option<Option<&SessionTarget>>,
    ) -> Result<Value> {
        #[cfg(test)]
        let benchmark_started = (std::env::var("ACP_LOCAL_IDE_BENCHMARK_PHASES").as_deref()
            == Ok("1"))
        .then(std::time::Instant::now);
        let yolo_requested = launch.yolo_requested;
        let saved_context = match existing
            .as_ref()
            .and_then(|record| record.metadata.get("requestedContext"))
        {
            None | Some(Value::Null) => None,
            Some(Value::String(value))
                if matches!(value.as_str(), "inherit" | "default" | "long_context") =>
            {
                Some(value.clone())
            }
            Some(_) => anyhow::bail!("invalid saved context setting"),
        };
        let requested_context = match launch.context.as_deref() {
            None | Some("inherit") => {
                if existing.is_some() {
                    saved_context
                } else {
                    Some("inherit".into())
                }
            }
            Some("default" | "long_context") => launch.context.clone(),
            Some(_) => anyhow::bail!("invalid context setting"),
        };
        launch.context = requested_context
            .as_ref()
            .filter(|value| value.as_str() != "inherit")
            .cloned();
        ensure!(launch.fusion_tier.is_none(), "invalid direct Fusion tier");
        // A model explicitly chosen in the resume dialog replaces the saved
        // Fusion request. This also allows recovery from a legacy value that
        // can no longer be parsed or is unsupported by the installed CLI.
        // A context-only restart must keep its existing revision checks.
        let explicit_resume_model = existing.is_some()
            && launch.model.is_some()
            && launch.fusion_change.is_none()
            && launch.context_restart_revision.is_none();
        let saved_fusion = if explicit_resume_model {
            None
        } else {
            existing
                .as_ref()
                .map(saved_fusion_request)
                .transpose()
                .context(FusionUnavailable::InvalidSaved)?
                .flatten()
        };
        let requested_fusion = match &launch.fusion_change {
            Some(FusionChange::Fusion { tier, .. }) => {
                ensure!(
                    launch.model.is_none() && launch.reasoning.is_none(),
                    "conflicting launch settings"
                );
                let fusion = FusionRequest { tier: tier.clone() };
                fusion.validate()?;
                Some(fusion)
            }
            Some(FusionChange::Model { model, .. }) => {
                ensure!(
                    launch.model.is_none() && launch.reasoning.is_none(),
                    "conflicting launch settings"
                );
                launch.model = Some(model.clone());
                None
            }
            None => {
                ensure!(
                    launch.model.as_deref() != Some("fusion")
                        && (saved_fusion.is_none()
                            || (launch.model.is_none() && launch.reasoning.is_none())),
                    "explicit Fusion change is required"
                );
                saved_fusion
            }
        };
        if let Some(fusion) = &requested_fusion {
            launch.model = Some("fusion".into());
            launch.fusion_tier = fusion.tier.clone();
        }
        // This is the startup request for this process, not an ACP-confirmed
        // model and not a setting to silently reapply on a later resume.
        let requested_model = if requested_fusion.is_none() {
            launch.model.clone()
        } else {
            None
        };
        if launch.context_restart_revision.is_some() {
            ensure!(
                launch.fusion_change.is_none()
                    && launch.reasoning.is_none()
                    && !launch.yolo_requested
                    && matches!(
                        requested_context.as_deref(),
                        Some("default" | "long_context")
                    ),
                "invalid context restart request"
            );
        }
        ensure_safe_prefix(&self.prefix)?;
        let override_keys = self
            .env_overrides
            .iter()
            .map(|(key, _)| {
                key.to_str()
                    .map(str::to_owned)
                    .context("invalid environment variable name")
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            permission_bypass_environment(override_keys.clone()).is_empty(),
            "permission-bypass environment overrides are not allowed"
        );
        ensure!(
            node_loader_environment(override_keys).is_empty(),
            "Node loader environment overrides are not allowed for managed agents"
        );
        let mut args = self.prefix.clone();
        args.extend(launch.arguments()?);
        let (workspace_id, cwd) = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .authorize_workspace(cwd)?;
        // Bind automatic discovery to the selected workspace before executing
        // either a capability probe or the agent itself.
        let agent_program = crate::native_process::resolve_for_workspace(
            self.executable_override
                .as_deref()
                .map_or(self.command.as_os_str(), Path::as_os_str),
            &self
                .extra_env_remove
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>(),
            &self.env_overrides,
            &cwd,
        )
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => anyhow::Error::from(AgentLaunchError::Missing),
            std::io::ErrorKind::PermissionDenied => anyhow::Error::from(AgentLaunchError::Denied),
            std::io::ErrorKind::InvalidInput => anyhow::Error::from(if cfg!(windows) {
                AgentLaunchError::UnsupportedWindowsCommand
            } else {
                AgentLaunchError::UnsupportedRelativeCommand
            }),
            _ => error.into(),
        })?;
        if let Some(record) = &existing {
            ensure!(
                record.workspace.as_deref().map(Path::new) == Some(cwd.as_path()),
                "saved working directory no longer resolves to the same location"
            );
        }
        let cwd_identity = directory_identity(&cwd)?;
        if let Some(record) = &existing {
            let recorded = (
                record
                    .metadata
                    .pointer("/cwdIdentity/dev")
                    .and_then(Value::as_u64),
                record
                    .metadata
                    .pointer("/cwdIdentity/ino")
                    .and_then(Value::as_u64),
            );
            if recorded != (Some(cwd_identity.0), Some(cwd_identity.1)) {
                let current = DirectoryIdentity::from(cwd_identity);
                if confirmed_directory != Some(&current) {
                    let recorded = match recorded {
                        (Some(dev), Some(ino)) => Some(DirectoryIdentity::from((dev, ino))),
                        _ => None,
                    };
                    return Err(DirectoryChanged {
                        path: cwd.clone(),
                        recorded,
                        current,
                    }
                    .into());
                }
            }
        }
        let git = git_context(&cwd).await?;
        if let Some(record) = &existing
            && let Some(saved_branch) = record.metadata.get("branch")
        {
            let recorded = saved_branch.as_str();
            let current = git.branch.as_deref();
            if recorded != current {
                ensure!(
                    current.is_some(),
                    "the saved Git branch can no longer be verified"
                );
                if confirmed_branch != current {
                    return Err(BranchChanged {
                        recorded: recorded.map(str::to_owned),
                        current: current.map(str::to_owned),
                    }
                    .into());
                }
            }
        }
        if let Some(change) = &launch.fusion_change {
            let state = self.shared.runtime.lock().await;
            validate_fusion_change(&state, existing.as_ref(), expected, change)?;
        }
        if let Some(revision) = launch.context_restart_revision {
            let state = self.shared.runtime.lock().await;
            validate_context_restart(
                &state,
                existing.as_ref(),
                expected,
                revision,
                requested_model.as_deref(),
                requested_fusion.as_ref(),
            )?;
        }
        if let Some(fusion) = &requested_fusion {
            let features = self
                .probe_cli(&cwd, &agent_program)
                .await
                .context(FusionUnavailable::CheckFailed)?;
            if !features.fusion_model {
                return Err(FusionUnavailable::ModelUnsupported.into());
            }
            if fusion.tier.is_some() && !features.fusion_tier_flag {
                return Err(FusionUnavailable::TierUnsupported.into());
            }
        }
        // Make the lock transition durable before stopping or spawning any
        // peer. A failed write leaves the current session untouched.
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .mark_agent_processes_possible(self.supervisor.is_some())?;
        let requested_identity = self.launch_identity(&agent_program, &args, &cwd);
        let (
            previous_generation,
            previous,
            previous_reader,
            close_session,
            reuse_candidate,
            cached_init,
            origin,
        ) = {
            let mut state = self.shared.runtime.lock().await;
            ensure!(!state.shutting_down, "application is stopping");
            if let Some(expected) = expected {
                let matches = match (expected, state.active.as_ref()) {
                    (None, None) => true,
                    (Some(target), Some(active)) => {
                        target.session_id == active.session_id && target.epoch == active.epoch
                    }
                    _ => false,
                };
                ensure!(matches, "session changed; review the current conversation");
            }
            if let Some(change) = &launch.fusion_change {
                validate_fusion_change(&state, existing.as_ref(), expected, change)?;
            }
            if let Some(revision) = launch.context_restart_revision {
                validate_context_restart(
                    &state,
                    existing.as_ref(),
                    expected,
                    revision,
                    requested_model.as_deref(),
                    requested_fusion.as_ref(),
                )?;
            }
            ensure!(
                matches!(state.phase, "offline" | "idle"),
                "another session operation is in progress"
            );
            ensure!(
                state.pending_agent_deletion.is_none(),
                "agent deletion is still being resolved"
            );
            // An inactive session may have been deleted while its Git and
            // directory were checked above. Recheck while holding the same
            // runtime lock used by deletion, before starting any agent.
            if let Some(record) = &existing {
                let store = self
                    .shared
                    .store
                    .lock()
                    .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
                let current = saved_session(&store, record.id)?;
                if !(current.agent_profile_id == record.agent_profile_id
                    && current.agent_session_id == record.agent_session_id
                    && current.agent_kind == record.agent_kind
                    && current.agent_executable == record.agent_executable
                    && current.workspace == record.workspace
                    && current.metadata.get("cwdIdentity") == record.metadata.get("cwdIdentity")
                    && current.metadata.get("branch") == record.metadata.get("branch")
                    && current.metadata.get("requestedContext")
                        == record.metadata.get("requestedContext")
                    && current.metadata.get("requestedFusion")
                        == record.metadata.get("requestedFusion")
                    && current.metadata.get("fusion") == record.metadata.get("fusion")
                    && current.metadata.get("_acpLocalAgentDeletion")
                        == record.metadata.get("_acpLocalAgentDeletion"))
                {
                    return Err(SavedSessionChanged.into());
                }
            }
            let close_session = if state.phase == "idle"
                && supports_session_close(&state)
                && state.peer.as_ref().is_some_and(|peer| !peer.is_closed())
            {
                state
                    .active
                    .as_ref()
                    .map(|active| active.session_id.clone())
            } else {
                None
            };
            let reuse_candidate = close_session.is_some()
                && requested_identity.is_some()
                && state.peer_launch_identity == requested_identity
                && state.peer_origin.is_some()
                && !state.peer_reuse_blocked
                && state.peer_sessions.len() < MAX_REUSED_SESSIONS
                && state.peer_request_generations.len() < MAX_PEER_REQUEST_IDS
                && state.permissions.is_empty()
                && state.elicitations.is_empty()
                && state.setup_elicitations.is_empty()
                && state.responding.is_empty()
                && state.turn.is_none()
                && existing.as_ref().is_none_or(|record| {
                    !state.peer_sessions.contains_key(&record.agent_session_id)
                });
            let cached_init = reuse_candidate.then(|| {
                json!({
                    "protocolVersion":1,
                    "agentInfo":state.agent,
                    "agentCapabilities":state.capabilities,
                })
            });
            state.phase = "closing";
            state.error = None;
            state.question_workspace_changed = false;
            state.discovered.clear();
            announce(&self.shared, &state);
            // Keep the old peer reachable until it is stopped, so a concurrent
            // shutdown can also wait for it. Keep its generation and session
            // while closing so the reader can persist its final notifications.
            (
                state.generation,
                state.peer.clone(),
                state.peer_events_done.clone(),
                close_session,
                reuse_candidate,
                cached_init,
                state.peer_origin.clone(),
            )
        };
        let mut session_close_result = Ok(());
        let mut reuse = false;
        if let Some(old) = &previous {
            if let Some(id) = &close_session {
                session_close_result = close_agent_session(old, id).await;
            }
            reuse = reuse_candidate
                && session_close_result.is_ok()
                && !old.is_closed()
                && self.launch_identity(&agent_program, &args, &cwd) == requested_identity
                && origin.as_ref().is_some_and(|(path, identity)| {
                    directory_identity(path).is_ok_and(|current| current == *identity)
                });
            #[cfg(test)]
            if let Some(started) = benchmark_started {
                eprintln!(
                    "SESSION_SWITCH_PHASE {} close_session {}",
                    if reuse { "reuse" } else { "restart" },
                    started.elapsed().as_micros()
                );
            }
            if !reuse
                && let Err(error) = self
                    .close_and_drain_for_switch(old, previous_reader.clone(), previous_generation)
                    .await
            {
                return Err(error);
            }
            #[cfg(test)]
            if let Some(started) = benchmark_started {
                eprintln!(
                    "SESSION_SWITCH_PHASE {} close_process {}",
                    if reuse { "reuse" } else { "restart" },
                    started.elapsed().as_micros()
                );
            }
        }
        let mut session_close_error = session_close_result.err();
        let generation_result = loop {
            let mut state = self.shared.runtime.lock().await;
            if state.shutting_down
                || state.generation != previous_generation
                || state.phase != "closing"
            {
                break Err(anyhow::anyhow!("session operation was interrupted"));
            } else if let Some(error) = session_close_error.take() {
                state.phase = "offline";
                state.error = Some(AgentSessionCloseUnconfirmed.to_string());
                announce(&self.shared, &state);
                break Err(error);
            } else if reuse
                && !previous.as_ref().is_some_and(|old| {
                    state
                        .peer
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, old))
                        && !old.is_closed()
                })
            {
                state.phase = "offline";
                state.error = Some("Agent process changed during the session switch.".into());
                announce(&self.shared, &state);
                break Err(anyhow::anyhow!(
                    "agent process changed during session switch"
                ));
            } else if reuse
                && (state.peer_reuse_blocked
                    || !state.permissions.is_empty()
                    || !state.elicitations.is_empty()
                    || !state.setup_elicitations.is_empty()
                    || !state.responding.is_empty()
                    || state.turn.is_some())
            {
                // The close response is a transport barrier, but final
                // notifications and requests may have tainted the process
                // after the initial reuse decision. Keep the peer registered
                // while stopping it so concurrent shutdown can also reap it.
                reuse = false;
                drop(state);
                if let Some(old) = &previous
                    && let Err(error) = self
                        .close_and_drain_for_switch(
                            old,
                            previous_reader.clone(),
                            previous_generation,
                        )
                        .await
                {
                    break Err(error);
                }
            } else {
                state.generation += 1;
                state.phase = "loading";
                state.active = None;
                state.setup_cwd = Some(cwd.clone());
                state.setup_cwd_identity = Some(cwd_identity);
                state.setup_agent = Path::new(&agent_program)
                    .file_name()
                    .map(|name| name.to_string_lossy().chars().take(128).collect())
                    .filter(|name: &String| !name.is_empty())
                    .unwrap_or_else(|| "エージェント".into());
                state.early = Some(EarlyQueue::new(&self.shared.early_directory));
                if reuse {
                    state.peer_reused = true;
                }
                announce(&self.shared, &state);
                break Ok(state.generation);
            }
        };
        let generation = match generation_result {
            Ok(generation) => generation,
            Err(error) => {
                if reuse && let Some(peer) = &previous {
                    let _ = peer.close().await;
                }
                return Err(error);
            }
        };
        let keys = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
        let mut remove_env = permission_bypass_environment(keys.clone());
        remove_env.extend(node_loader_environment(keys));
        remove_env.extend(self.extra_env_remove.iter().map(OsString::from));
        let spawned = if reuse {
            let peer = previous.context("reused agent process unavailable")?;
            Ok((peer, None, 0))
        } else if let Ok(Ok(_probe_gate)) =
            tokio::time::timeout(Duration::from_secs(12), self.shared.cli_probes.acquire()).await
        {
            if self
                .probe_cleanup_tracker
                .load(std::sync::atomic::Ordering::Acquire)
            {
                Err(crate::acp::AcpProcessCleanupUnconfirmed.into())
            } else {
                let mut state = self.shared.runtime.lock().await;
                ensure!(
                    !state.shutting_down
                        && state.generation == generation
                        && state.phase == "loading",
                    "session operation was interrupted"
                );
                state.peer = None;
                state.peer_events_done = None;
                state.transport_id = state
                    .transport_id
                    .checked_add(1)
                    .context("transport identity exhausted")?;
                let transport_id = state.transport_id;
                state.peer_launch_identity = None;
                state.peer_origin = None;
                state.peer_sessions.clear();
                state.peer_request_generations.clear();
                state.peer_reused = false;
                state.peer_reuse_blocked = false;
                let identity_before = self.launch_identity(&agent_program, &args, &cwd);
                let receipt = if self.supervisor.is_some() {
                    self.shared
                        .store
                        .lock()
                        .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
                        .reserve_process_receipt()?
                } else {
                    None
                };
                // Starting the child while holding this lock prevents a shutdown
                // from completing between the generation check and process spawn.
                AcpConnection::spawn_with_env_and_supervisor(
                    &agent_program,
                    &args,
                    &cwd,
                    &remove_env,
                    &self.env_overrides,
                    self.supervisor.as_deref(),
                    crate::acp::ProcessTracking {
                        cleanup: Some(self.agent_cleanup_tracker.clone()),
                        receipt,
                    },
                )
                .map(|(peer, events)| {
                    let peer = Arc::new(peer);
                    let (done, reader) = watch::channel(false);
                    let identity_after = self.launch_identity(&agent_program, &args, &cwd);
                    if identity_before.is_some() && identity_before == identity_after {
                        state.peer_launch_identity = identity_before;
                        state.peer_origin = Some((cwd.clone(), cwd_identity));
                    }
                    state.peer = Some(peer.clone());
                    state.peer_events_done = Some(reader);
                    (peer, Some((events, done)), transport_id)
                })
            }
        } else {
            Err(anyhow::anyhow!("CLI capability probe is busy"))
        };
        let (peer, events, transport_id) = match spawned {
            Ok(result) => result,
            Err(err) => {
                if err
                    .downcast_ref::<crate::acp::AcpProcessCleanupUnconfirmed>()
                    .is_some()
                {
                    self.failed_with_error(generation, Some(&err)).await;
                    return Err(err);
                }
                self.failed(generation).await;
                if directory_identity(&cwd).is_ok_and(|identity| identity == cwd_identity)
                    && let Some(io) = err.root_cause().downcast_ref::<std::io::Error>()
                {
                    match io.kind() {
                        std::io::ErrorKind::NotFound => {
                            return Err(AgentLaunchError::Missing.into());
                        }
                        std::io::ErrorKind::PermissionDenied => {
                            return Err(AgentLaunchError::Denied.into());
                        }
                        _ => {}
                    }
                }
                return Err(err);
            }
        };
        #[cfg(test)]
        if let Some(started) = benchmark_started {
            eprintln!(
                "SESSION_SWITCH_PHASE {} spawn {}",
                if reuse { "reuse" } else { "restart" },
                started.elapsed().as_micros()
            );
        }
        {
            let state = self.shared.runtime.lock().await;
            ensure!(
                state.generation == generation && state.phase == "loading",
                "session operation was superseded"
            );
        }
        if let Some((events, done)) = events {
            let shared = Arc::downgrade(&self.shared);
            let event_peer = Arc::downgrade(&peer);
            tokio::spawn(async move {
                read_events(shared, transport_id, event_peer, events).await;
                done.send_replace(true);
            });
        }
        let result = self
            .initialize_and_open(
                generation,
                &peer,
                workspace_id,
                SessionOpenContext {
                    cwd,
                    program: agent_program,
                    cwd_identity,
                    yolo_requested,
                    requested_model,
                    requested_context,
                    requested_fusion,
                    cached_init: if reuse { cached_init } else { None },
                },
                git,
                existing,
            )
            .await;
        #[cfg(test)]
        if let Some(started) = benchmark_started {
            eprintln!(
                "SESSION_SWITCH_PHASE {} open {}",
                if reuse { "reuse" } else { "restart" },
                started.elapsed().as_micros()
            );
        }
        match result {
            Ok(opened) => Ok(opened),
            Err(error) => {
                // An initialization failure may be followed by an uncertain
                // process shutdown. In that case the lock is retained and a
                // new agent cannot start, so report the cleanup failure rather
                // than suggesting that only the original request failed.
                let cleanup_failed = peer.close().await.is_err();
                let workspace_changed = {
                    let state = self.shared.runtime.lock().await;
                    state.generation == generation && state.question_workspace_changed
                };
                let error = if cleanup_failed {
                    anyhow::Error::new(crate::acp::AcpProcessCleanupUnconfirmed)
                } else if workspace_changed {
                    anyhow::Error::new(QuestionWorkspaceChanged)
                } else {
                    error
                };
                self.failed_with_error(generation, Some(&error)).await;
                Err(error)
            }
        }
    }

    async fn failed(&self, generation: u64) {
        self.failed_with_error(generation, None).await;
    }

    async fn failed_with_error(&self, generation: u64, error: Option<&anyhow::Error>) {
        let mut state = self.shared.runtime.lock().await;
        if state.generation == generation {
            let detail = error.and_then(|err| {
                if let Some(protocol) = err.downcast_ref::<AgentProtocolError>() {
                    Some(protocol.to_string())
                } else if let Some(missing) = err.downcast_ref::<AgentLoadResourceNotFound>() {
                    Some(missing.to_string())
                } else if let Some(load) = err.downcast_ref::<AgentLoadInternalError>() {
                    Some(load.to_string())
                } else if let Some(capability) = err.downcast_ref::<AgentCapabilityError>() {
                    Some(capability.to_string())
                } else if let Some(archive) = err.downcast_ref::<ReplayArchiveUnavailable>() {
                    Some(archive.to_string())
                } else if let Some(import) = err.downcast_ref::<InitialHistoryUnavailable>() {
                    Some(import.to_string())
                } else if let Some(reason) = err.downcast_ref::<AcpCloseReason>() {
                    Some(close_error(*reason, false))
                } else if let Some(reason) = err.downcast_ref::<crate::acp::AcpProcessCleanupUnconfirmed>() {
                    Some(reason.to_string())
                } else if err.downcast_ref::<AcpRequestTimeout>().is_some() {
                    Some("The agent did not respond in time; the operation was not retried. Check the agent state before retrying.".into())
                } else {
                    None
                }
            });
            let is_close_error = [
                AcpCloseReason::Connection,
                AcpCloseReason::MessageLimit,
                AcpCloseReason::InvalidMessage,
                AcpCloseReason::EventProcessing,
            ]
            .iter()
            .any(|reason| state.error.as_deref() == Some(close_error(*reason, false).as_str()));
            let cleanup_unconfirmed = error.is_some_and(|err| {
                err.downcast_ref::<crate::acp::AcpProcessCleanupUnconfirmed>()
                    .is_some()
            });
            if let Some(detail) = detail
                && (cleanup_unconfirmed || state.error.is_none() || is_close_error)
            {
                state.error = Some(detail);
            }
            state.phase = "offline";
            state
                .error
                .get_or_insert_with(|| "Unable to start a verified ACP session.".into());
            state.early = None;
            announce(&self.shared, &state);
        }
    }

    async fn initialize_and_open(
        &self,
        generation: u64,
        peer: &AcpConnection,
        workspace_id: i64,
        workspace: SessionOpenContext,
        git: GitContext,
        existing: Option<SessionRecord>,
    ) -> Result<Value> {
        let SessionOpenContext {
            cwd,
            program: agent_program,
            cwd_identity,
            yolo_requested,
            requested_model,
            requested_context,
            requested_fusion,
            cached_init,
        } = workspace;
        let init = if let Some(init) = cached_init {
            init
        } else {
            peer.enable_form_elicitation();
            peer.request(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{"elicitation":{"form":{}}},
                "clientInfo":{"name":"acp-local-ide","version":env!("CARGO_PKG_VERSION")}}),
                REQUEST_TIMEOUT,
            )
            .await?
        };
        match init.get("protocolVersion").and_then(Value::as_u64) {
            Some(1) => {}
            Some(_) => return Err(AgentProtocolError::UnsupportedVersion.into()),
            None => return Err(AgentProtocolError::InvalidInitialize.into()),
        }
        let loading = existing.is_some();
        let response = if let Some(record) = &existing {
            if init
                .pointer("/agentCapabilities/loadSession")
                .and_then(Value::as_bool)
                != Some(true)
            {
                return Err(AgentCapabilityError::SessionLoading.into());
            }
            peer.request(
                "session/load",
                json!({"sessionId":record.agent_session_id,"cwd":cwd,"mcpServers":[]}),
                REQUEST_TIMEOUT,
            )
            .await
            .map_err(|error| {
                match error
                    .downcast_ref::<AcpRemoteError>()
                    .map(|remote| remote.code)
                {
                    Some(-32002) => AgentLoadResourceNotFound.into(),
                    Some(-32603) => AgentLoadInternalError.into(),
                    _ => error,
                }
            })?
        } else {
            peer.request(
                "session/new",
                json!({"cwd":cwd,"mcpServers":[]}),
                REQUEST_TIMEOUT,
            )
            .await?
        };
        let id = if let Some(record) = &existing {
            record.agent_session_id.clone()
        } else {
            response
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 4096)
                .context("agent returned no session ID")?
                .to_owned()
        };
        ensure!(
            !id.is_empty() && id.len() <= 4096,
            "invalid agent session ID"
        );
        {
            let state = self.shared.runtime.lock().await;
            ensure!(
                state.generation == generation && state.phase == "loading",
                "session operation was interrupted"
            );
            ensure!(
                !state.peer_sessions.contains_key(&id),
                "agent reused a session identity within the same process"
            );
        }
        let mut configs = response
            .get("configOptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !yolo_requested {
            let initial_changes = approval_changes(&configs)?;
            for change in initial_changes {
                let changed = peer
                    .request(
                        "session/set_config_option",
                        json!({"sessionId":id,"configId":change.id,"value":change.value}),
                        REQUEST_TIMEOUT,
                    )
                    .await?;
                configs = changed
                    .get("configOptions")
                    .and_then(Value::as_array)
                    .cloned()
                    .context("agent did not confirm its settings")?;
            }
            ensure!(
                approval_changes(&configs)?.is_empty(),
                "manual approval was not confirmed"
            );
        }
        ensure!(
            directory_identity(&cwd)? == cwd_identity,
            "working directory changed while starting the agent"
        );
        let cwd_text = cwd.to_str().context("workspace path is not UTF-8")?;
        let command = self
            .command
            .to_str()
            .context("CLI executable path is not UTF-8")?;
        let (row_id, agent_profile_id, prior_history, history_cursor, last_outcome) = {
            let store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            if let Some(record) = &existing {
                let saved = store.session(record.id)?;
                ensure!(
                    saved.agent_profile_id == record.agent_profile_id
                        && saved.agent_session_id == id,
                    "saved session changed while opening"
                );
                let prior_history = store.has_conversation_history(record.id)?;
                store.update_requested_settings(
                    record.id,
                    &record.agent_profile_id,
                    &record.agent_session_id,
                    RequestedSettingsUpdate {
                        expected_context: record.metadata.get("requestedContext"),
                        expected_fusion: record.metadata.get("requestedFusion"),
                        expected_legacy_fusion: record.metadata.get("fusion"),
                        context: requested_context.as_deref(),
                        fusion: requested_fusion.as_ref(),
                    },
                )?;
                let previous = record
                    .metadata
                    .get("cwdIdentity")
                    .cloned()
                    .unwrap_or(Value::Null);
                let saved_identity = (
                    previous.get("dev").and_then(Value::as_u64),
                    previous.get("ino").and_then(Value::as_u64),
                );
                if saved_identity != (Some(cwd_identity.0), Some(cwd_identity.1)) {
                    store.confirm_session_directory(record.id, &previous, cwd_identity)?;
                }
                store.observe_branch(record.id, git.branch.as_deref())?;
                (
                    record.id,
                    saved.agent_profile_id,
                    prior_history,
                    store.latest_history_cursor(record.id)?,
                    store
                        .last_turn_event(record.id)?
                        .map(|(kind, event)| turn_outcome(&kind, &event))
                        .or(prior_history.then_some(TurnOutcome::Unknown)),
                )
            } else {
                store.upsert_agent("copilot", "copilot", command)?;
                let row_id = store.add_session(
                    "copilot", &id, workspace_id,
                    &json!({"sessionId":id,"cwd":cwd_text,"title":"New conversation","branch":git.branch,
                        "cwdIdentity":{"dev":cwd_identity.0,"ino":cwd_identity.1},
                        "requestedContext":requested_context, "requestedFusion":requested_fusion}),
                )?;
                let saved = store.session(row_id)?;
                ensure!(
                    saved.agent_session_id == id,
                    "saved session identity changed"
                );
                (row_id, saved.agent_profile_id, false, None, None)
            }
        };
        let _ = self
            .shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
        let mut state = self.shared.runtime.lock().await;
        ensure!(
            state.generation == generation && state.phase == "loading",
            "session operation was interrupted"
        );
        ensure!(
            state.peer_sessions.insert(id.clone(), generation).is_none(),
            "agent session identity was already used by this process"
        );
        let epoch = Uuid::new_v4().to_string();
        state.agent = init.get("agentInfo").cloned().unwrap_or(Value::Null);
        state.capabilities = init
            .get("agentCapabilities")
            .cloned()
            .unwrap_or_else(|| json!({}));
        state.active = Some(Active {
            row_id,
            agent_profile_id,
            session_id: id.clone(),
            epoch: epoch.clone(),
            cwd,
            program: agent_program,
            cwd_identity,
            git,
            configs,
            config_revision: 1,
            usage: None,
            commands: Vec::new(),
            plan: None,
            plan_invalid: false,
            replay_unmerged: false,
            replay_archive: None,
            replay_basis_cursor: if loading && prior_history {
                history_cursor.clone()
            } else {
                None
            },
            history_cursor,
            yolo_requested,
            requested_model,
            requested_context,
            requested_fusion,
            last_outcome,
            question_capture: None,
            follow_up: None,
        });
        if yolo_requested {
            persist_event(
                &self.shared,
                &mut state,
                "launch_policy",
                &json!({"yoloRequested":true}),
            )?;
        }
        let early = state
            .early
            .take()
            .context("early notification queue unavailable")?;
        let mut replay_writer: Option<ReplayArchiveWriter> = None;
        let mut replay_unmerged = false;
        if !prior_history {
            persist_initial_updates(&self.shared, &mut state, early, loading)
                .map_err(|_| InitialHistoryUnavailable)?;
        } else {
            early.for_each(|params| {
            if loading && prior_history {
                if params.get("sessionId").and_then(Value::as_str) == Some(id.as_str())
                    && let Some(update) = params.get("update")
                {
                    if replay_writer.is_none() {
                        let active = state.active.as_ref().context("no active session")?;
                        replay_writer = Some(ReplayArchiveWriter::new(
                            &self.shared.early_directory,
                            &json!({"source":"manifest","format":"acp-local-ide-agent-replay", "schemaVersion":1,
                                "rowId":active.row_id,"agentProfileId":active.agent_profile_id,
                                "sessionId":active.session_id,"epoch":active.epoch,
                                "scope":"Session updates received while loading; not merged or compared with app history.","sensitive":true}),
                        ).map_err(|_| ReplayArchiveUnavailable)?);
                    }
                    replay_writer.as_mut().context("replay archive unavailable")?
                        .push(&params).map_err(|_| ReplayArchiveUnavailable)?;
                    let active = state.active.as_mut().context("no active session")?;
                    if update.get("sessionUpdate").and_then(Value::as_str) != Some("plan") {
                        // Replay has not been reconciled with the saved local history.
                        apply_control(active, update);
                    }
                    if !matches!(
                        update.get("sessionUpdate").and_then(Value::as_str),
                        Some(
                            "available_commands_update" | "config_option_update" | "usage_update"
                        )
                    ) {
                        replay_unmerged = true;
                    }
                }
            } else {
                persist_update_inner(&self.shared, &mut state, &params, loading)?;
            }
            Ok(())
            })?;
        }
        if replay_unmerged {
            let archive = replay_writer
                .context("replay archive unavailable")?
                .finish()
                .map_err(|_| ReplayArchiveUnavailable)?;
            let active = state.active.as_mut().context("no active session")?;
            active.replay_unmerged = true;
            active.replay_archive = Some(archive);
        }
        state.phase = "idle";
        announce(&self.shared, &state);
        Ok(json!({"sessionId":id,"epoch":epoch}))
    }

    pub async fn snapshot(&self) -> Value {
        let state = self.shared.runtime.lock().await;
        state_snapshot(&state)
    }

    pub(crate) async fn agent_replay_archive(
        &self,
        target: &SessionTarget,
    ) -> Result<Option<Arc<ReplayArchive>>> {
        let state = self.shared.runtime.lock().await;
        ensure!(!state.shutting_down, "application is stopping");
        Ok(active_target_matches(&state, target)?
            .replay_archive
            .clone())
    }

    pub(crate) async fn agent_replay_page(
        &self,
        target: &SessionTarget,
        start: usize,
    ) -> Result<Option<crate::replay_archive::ReplayPage>> {
        let (archive, row, profile, generation) = {
            let state = self.shared.runtime.lock().await;
            ensure!(!state.shutting_down, "application is stopping");
            let active = active_target_matches(&state, target)?;
            (
                active
                    .replay_archive
                    .clone()
                    .context("agent replay unavailable")?,
                active.row_id,
                active.agent_profile_id.clone(),
                state.generation,
            )
        };
        let source = archive.clone();
        let session = target.session_id.clone();
        let page = tokio::task::spawn_blocking(move || source.page(&session, start))
            .await
            .context("replay page task failed")??;
        let state = self.shared.runtime.lock().await;
        ensure!(!state.shutting_down, "application is stopping");
        let active = active_target_matches(&state, target)?;
        ensure!(
            state.generation == generation
                && active.row_id == row
                && active.agent_profile_id == profile
                && active
                    .replay_archive
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &archive)),
            "replay target changed while reading"
        );
        Ok(page)
    }

    /// Offer recovery only for a replay that exactly extends the unchanged
    /// locally recorded replay prefix. The review itself never writes files.
    pub(crate) async fn plan_replay_recovery(
        &self,
        target: &SessionTarget,
    ) -> Result<ReplayRecoveryPlan> {
        let (archive, row, profile, basis, generation) = {
            let state = self.shared.runtime.lock().await;
            ensure!(
                !state.shutting_down && state.phase == "idle",
                ReplayRecoveryConflict
            );
            let active = active_target_matches(&state, target)?;
            let basis = active
                .replay_basis_cursor
                .clone()
                .ok_or(ReplayRecoveryConflict)?;
            ensure!(
                active.history_cursor.as_ref() == Some(&basis),
                ReplayRecoveryConflict
            );
            (
                active
                    .replay_archive
                    .clone()
                    .ok_or(ReplayRecoveryConflict)?,
                active.row_id,
                active.agent_profile_id.clone(),
                basis,
                state.generation,
            )
        };
        let shared = self.shared.clone();
        let source = archive.clone();
        let session = target.session_id.clone();
        let epoch = target.epoch.clone();
        let profile_for_task = profile.clone();
        let basis_for_task = basis.clone();
        let plan = tokio::task::spawn_blocking(move || {
            let store = shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            store.replay_recovery_plan(
                &source,
                &ReplayCaptureIdentity {
                    row,
                    profile: &profile_for_task,
                    session: &session,
                    epoch: &epoch,
                },
                &basis_for_task,
            )
        })
        .await
        .context("replay recovery review failed")??;
        let state = self.shared.runtime.lock().await;
        let current = !state.shutting_down
            && state.phase == "idle"
            && state.generation == generation
            && active_target_matches(&state, target).is_ok_and(|active| {
                active.row_id == row
                    && active.agent_profile_id == profile
                    && active.history_cursor.as_ref() == Some(&basis)
                    && active.replay_basis_cursor.as_ref() == Some(&basis)
                    && active
                        .replay_archive
                        .as_ref()
                        .is_some_and(|value| Arc::ptr_eq(value, &archive))
            });
        ensure!(current, ReplayRecoveryConflict);
        Ok(plan)
    }

    /// Append a reviewed, exact replay suffix in a single transaction. Local
    /// records are retained; the captured agent updates are never re-executed.
    pub(crate) async fn recover_replay_suffix(
        &self,
        target: &SessionTarget,
        expected: ReplayRecoveryPlan,
    ) -> Result<Value> {
        ensure!(
            expected.matched > 0
                && expected.remaining > 0
                && expected
                    .matched
                    .checked_add(expected.remaining)
                    .is_some_and(|count| count <= 8192)
                && expected.digest.len() == 64
                && expected
                    .digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            ReplayRecoveryConflict
        );
        let mut state = self.shared.runtime.lock().await;
        ensure!(
            !state.shutting_down && state.phase == "idle" && state.subscribers > 0,
            ReplayRecoveryConflict
        );
        let active = active_target_matches(&state, target)?;
        let basis = active
            .replay_basis_cursor
            .clone()
            .ok_or(ReplayRecoveryConflict)?;
        ensure!(
            active.history_cursor.as_ref() == Some(&basis),
            ReplayRecoveryConflict
        );
        let archive = active
            .replay_archive
            .clone()
            .ok_or(ReplayRecoveryConflict)?;
        let row = active.row_id;
        let profile = active.agent_profile_id.clone();
        let session = active.session_id.clone();
        let epoch = active.epoch.clone();
        let boot_id = state.boot_id.clone();
        let turn = state.turn.clone();
        let initial_seq = state.seq;
        let previous_basis = basis.clone();
        let generation = state.generation;
        // If the write outcome becomes unknown, reserving this range avoids
        // reusing sequence numbers that may already have been committed.
        let reserved_seq = initial_seq
            .checked_add(expected.remaining as u64)
            .context("event sequence exhausted")?;
        let shared = self.shared.clone();
        let expected_for_task = expected.clone();
        let task = tokio::task::spawn_blocking(move || -> Result<(u64, i64, bool)> {
            let store = shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            let identity = ReplayCaptureIdentity {
                row,
                profile: &profile,
                session: &session,
                epoch: &epoch,
            };
            let (last_seq, first, last, session_info_changed) =
                store.with_event_batch(|batch| {
                    let plan = batch.replay_recovery_plan(&archive, &identity, &basis)?;
                    ensure!(
                        plan == expected_for_task && plan.remaining > 0,
                        ReplayRecoveryConflict
                    );
                    let mut next_seq = initial_seq;
                    let mut first = None;
                    let mut last = None;
                    let mut session_info_changed = false;
                    let stats = archive.visit(&identity, |index, raw| {
                        if index < plan.matched {
                            return Ok(());
                        }
                        let params: Value = serde_json::from_str(raw)?;
                        let update = params
                            .get("update")
                            .and_then(Value::as_object)
                            .context("invalid captured replay update")?;
                        let kind = update
                            .get("sessionUpdate")
                            .and_then(Value::as_str)
                            .context("captured replay update has no kind")?;
                        let update = Value::Object(update.clone());
                        #[cfg(any(unix, windows))]
                        let (event_update, media) = store.externalize_update_media(&update)?;
                        #[cfg(not(any(unix, windows)))]
                        let (event_update, media) = (update, Vec::new());
                        next_seq = next_seq
                            .checked_add(1)
                            .context("event sequence exhausted")?;
                        let event = json!({"seq":next_seq,"bootId":boot_id,
                        "at":Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                        "sessionId":session,"rowId":row,"epoch":epoch,"agentProfileId":profile,
                        "turn":turn,"type":"update","data":event_update,"replay":true});
                        let cursor = batch.append_update(row, &event, &media)?;
                        first.get_or_insert(cursor);
                        last = Some(cursor);
                        session_info_changed |= kind == "session_info_update";
                        Ok(())
                    })?;
                    ensure!(
                        stats.digest == plan.digest && stats.count == plan.matched + plan.remaining,
                        ReplayRecoveryOutcomeUnknown
                    );
                    Ok((
                        next_seq,
                        first.ok_or(ReplayRecoveryOutcomeUnknown)?,
                        last.ok_or(ReplayRecoveryOutcomeUnknown)?,
                        session_info_changed,
                    ))
                })?;
            let mut emitted = 0_usize;
            let published = store.visit_event_range(row, first, last, |cursor, mut event| {
                let seq = initial_seq
                    .checked_add((emitted + 1) as u64)
                    .context("event sequence exhausted")?;
                ensure!(
                    event.get("seq").and_then(Value::as_u64) == Some(seq)
                        && event.get("sessionId").and_then(Value::as_str) == Some(session.as_str())
                        && event.get("epoch").and_then(Value::as_str) == Some(epoch.as_str())
                        && event.get("replay").and_then(Value::as_bool) == Some(true),
                    "committed replay recovery changed"
                );
                event["cursor"] = json!({"source":"event","position":cursor});
                emitted += 1;
                let _ = shared.updates.send(json!({"event":"record","data":event}));
                Ok(())
            });
            if published.is_err() || emitted != expected_for_task.remaining {
                let _ = shared.updates.send(json!({"event":"resync","data":{}}));
            }
            Ok((last_seq, last, session_info_changed))
        })
        .await;
        let result = match task {
            Ok(Ok(result)) => result,
            Ok(Err(error)) if error.downcast_ref::<ReplayRecoveryConflict>().is_some() => {
                return Err(error);
            }
            _ => {
                // The response or commit may have been lost. Re-establish the
                // history watermark before clients can submit another action.
                state.seq = reserved_seq;
                let shared = self.shared.clone();
                let cursor = tokio::task::spawn_blocking(move || {
                    let store = shared
                        .store
                        .lock()
                        .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
                    store.recovery_history_cursor(row)
                })
                .await;
                if let Ok(Ok(Some(cursor))) = cursor
                    && cursor.source == HistorySource::Event
                    && cursor.position >= previous_basis.position
                {
                    if let Some(active) = state.active.as_mut() {
                        active.history_cursor = Some(cursor);
                    }
                    let _ = self
                        .shared
                        .updates
                        .send(json!({"event":"resync","data":{}}));
                    announce(&self.shared, &state);
                } else {
                    state.active = None;
                    state.phase = "offline";
                    state.error = Some(ReplayRecoveryOutcomeUnknown::MESSAGE.into());
                    let peer = state.peer.clone();
                    announce(&self.shared, &state);
                    drop(state);
                    if let Some(peer) = peer
                        && peer.close().await.is_err()
                    {
                        let error = anyhow::Error::new(crate::acp::AcpProcessCleanupUnconfirmed);
                        self.failed_with_error(generation, Some(&error)).await;
                        return Err(error);
                    }
                }
                return Err(ReplayRecoveryOutcomeUnknown.into());
            }
        };
        state.seq = result.0;
        if let Some(active) = state.active.as_mut() {
            active.history_cursor = Some(HistoryCursor {
                source: HistorySource::Event,
                position: result.1,
            });
        }
        if result.2 {
            let _ = self
                .shared
                .updates
                .send(json!({"event":"sessions_changed","data":{}}));
        }
        announce(&self.shared, &state);
        Ok(json!({"added":expected.remaining}))
    }

    /// Persist a captured replay without adding it to the event timeline.
    /// If the caller changes sessions during the write, the operation remains
    /// scoped to the original identity and the result is reported as unknown.
    pub(crate) async fn save_agent_replay(
        &self,
        target: &SessionTarget,
    ) -> Result<ReplaySnapshotSaveResult> {
        let (archive, row, profile, basis, generation) = {
            let state = self.shared.runtime.lock().await;
            ensure!(!state.shutting_down, "application is stopping");
            let active = active_target_matches(&state, target)?;
            (
                active
                    .replay_archive
                    .clone()
                    .context("agent replay unavailable")?,
                active.row_id,
                active.agent_profile_id.clone(),
                active
                    .replay_basis_cursor
                    .clone()
                    .context("replay basis unavailable")?,
                state.generation,
            )
        };
        let shared = self.shared.clone();
        let source = archive.clone();
        let profile_for_task = profile.clone();
        let session = target.session_id.clone();
        let epoch = target.epoch.clone();
        let result = tokio::task::spawn_blocking(move || {
            let store = shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            store.save_replay_snapshot(
                &source,
                &ReplayCaptureIdentity {
                    row,
                    profile: &profile_for_task,
                    session: &session,
                    epoch: &epoch,
                },
                &basis,
            )
        })
        .await
        .context("replay save task failed")??;
        let state = self.shared.runtime.lock().await;
        let current = !state.shutting_down
            && state.generation == generation
            && active_target_matches(&state, target).is_ok_and(|active| {
                active.row_id == row
                    && active.agent_profile_id == profile
                    && active
                        .replay_archive
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &archive))
            });
        if !current {
            return Err(ReplaySaveOutcomeUnknown.into());
        }
        Ok(result)
    }

    pub(crate) fn saved_replays(
        &self,
        target: (i64, &str, &str),
    ) -> Result<Vec<ReplaySnapshotInfo>> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .replay_snapshots(target.0, target.1, target.2)
    }

    pub(crate) fn saved_replay_page(
        &self,
        target: (i64, &str, &str),
        id: &str,
        start: usize,
    ) -> Result<Option<crate::replay_archive::ReplayPage>> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .saved_replay_page(target.0, target.1, target.2, id, start)
    }

    pub(crate) fn delete_saved_replay(&self, target: (i64, &str, &str), id: &str) -> Result<()> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .delete_replay_snapshot(target.0, target.1, target.2, id)
    }

    pub(crate) fn export_saved_replay(
        &self,
        target: (i64, &str, &str),
        id: &str,
    ) -> Result<Vec<u8>> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .export_saved_replay(target.0, target.1, target.2, id)
    }

    /// Read-only comparison of bounded role/text and final tool projections.
    /// This never marks the histories as reconciled or merges their records.
    pub(crate) async fn compare_agent_replay_text(
        &self,
        target: &SessionTarget,
    ) -> Result<crate::replay_text::TextComparison> {
        let (archive, row, profile, basis, generation) = {
            let state = self.shared.runtime.lock().await;
            ensure!(!state.shutting_down, "application is stopping");
            let active = active_target_matches(&state, target)?;
            (
                active
                    .replay_archive
                    .clone()
                    .context("agent replay unavailable")?,
                active.row_id,
                active.agent_profile_id.clone(),
                active
                    .replay_basis_cursor
                    .clone()
                    .context("replay comparison basis unavailable")?,
                state.generation,
            )
        };
        let archive_for_task = archive.clone();
        let shared = self.shared.clone();
        let session = target.session_id.clone();
        let epoch = target.epoch.clone();
        let profile_for_task = profile.clone();
        let basis_for_task = basis.clone();
        let report = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut comparison = crate::replay_text::TextComparator::default();
            shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
                .feed_replay_text_comparison(
                    row,
                    &profile_for_task,
                    &session,
                    &basis_for_task,
                    &mut comparison,
                )?;
            archive_for_task.feed_text_comparison(
                row,
                &profile_for_task,
                &session,
                &epoch,
                &mut comparison,
            )?;
            Ok(comparison.finish())
        })
        .await
        .context("replay comparison task failed")??;
        let state = self.shared.runtime.lock().await;
        ensure!(!state.shutting_down, "application is stopping");
        let active = active_target_matches(&state, target)?;
        ensure!(
            state.generation == generation
                && active.row_id == row
                && active.agent_profile_id == profile
                && active.replay_basis_cursor.as_ref() == Some(&basis)
                && active
                    .replay_archive
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &archive)),
            "replay target changed during comparison"
        );
        Ok(report)
    }

    pub async fn app_state(&self) -> Result<Value> {
        let state = self.shared.runtime.lock().await;
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        let workspaces = store.list_workspaces()?;
        let sessions = store.list_sessions()?;
        let sessions = sessions
            .into_iter()
            .map(|session| {
                let outcome = store
                    .last_turn_event(session.id)?
                    .map(|(kind, event)| turn_outcome(&kind, &event))
                    .unwrap_or(TurnOutcome::Unknown);
                let mut value = serde_json::to_value(session)?;
                value["persistedOutcome"] = json!(outcome);
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut snapshot = state_snapshot(&state);
        snapshot["workspaces"] = json!(workspaces.into_iter().map(|(id, canonical, display)|
            json!({"id":id,"path":canonical,"displayPath":display})).collect::<Vec<_>>());
        snapshot["sessions"] = json!(sessions);
        snapshot["mediaCleanupPending"] = match store.pending_media_deletions() {
            Ok(count) => json!(count),
            Err(_) => Value::Null,
        };
        Ok(snapshot)
    }

    pub fn workspaces(&self) -> Result<Vec<(i64, String, String)>> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .list_workspaces()
    }

    pub fn data_directory(&self) -> Result<PathBuf> {
        Ok(self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .data_directory()
            .to_path_buf())
    }

    pub fn approve_workspace(&self, path: &Path) -> Result<(i64, String, String)> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        let id = store.add_workspace(path)?;
        store
            .list_workspaces()?
            .into_iter()
            .find(|entry| entry.0 == id)
            .context("saved workspace unavailable")
    }

    pub fn approve_workspace_verified(
        &self,
        path: &Path,
        preview: &WorkspacePreview,
    ) -> Result<(i64, String, String)> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        let id = store.add_workspace_verified(path, preview)?;
        store
            .list_workspaces()?
            .into_iter()
            .find(|entry| entry.0 == id)
            .context("saved workspace unavailable")
    }

    pub fn sessions(&self) -> Result<Vec<SessionRecord>> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .list_sessions()
    }

    #[cfg(any(unix, windows))]
    pub fn session_media(
        &self,
        target: (i64, &str, &str),
        asset_id: &str,
    ) -> Result<(&'static str, Vec<u8>)> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        check_history_target(&store, target)?;
        store.read_session_media(target.0, asset_id)
    }

    pub fn legacy_image(
        &self,
        target: (i64, &str, &str),
        position: i64,
        pointer: &str,
        content_hash: &str,
    ) -> Result<(&'static str, Vec<u8>)> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        check_history_target(&store, target)?;
        store.read_legacy_image(target.0, position, pointer, content_hash)
    }

    /// Discover only sessions reported for the current, already-approved cwd.
    /// Candidate tokens are short-lived and cannot be fabricated by a tab.
    pub async fn discover_sessions(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        cursor: Option<&str>,
    ) -> Result<DiscoveryPage> {
        ensure!(
            cursor.is_none_or(|value| !value.is_empty()
                && value.len() <= 2048
                && !value.contains('\0')),
            "invalid discovery cursor"
        );
        let (peer, generation, cwd, identity, profile, can_load) = {
            let mut state = self.shared.runtime.lock().await;
            ensure!(
                state.phase == "idle" && state.subscribers > 0,
                "session is not ready"
            );
            if !state
                .capabilities
                .pointer("/sessionCapabilities/list")
                .is_some_and(Value::is_object)
            {
                return Err(DiscoveryError::Unsupported.into());
            }
            let active = active_target_matches(&state, target)?;
            let (cwd, identity, row) = (active.cwd.clone(), active.cwd_identity, active.row_id);
            let store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            store.workspace_for_session(row, workspace_id)?;
            ensure!(
                directory_identity(&cwd)? == identity,
                "working directory changed"
            );
            let profile = store.session(row)?.agent_profile_id;
            drop(store);
            let can_load = state
                .capabilities
                .get("loadSession")
                .and_then(Value::as_bool)
                == Some(true);
            let peer = state.peer.clone().context("agent is not connected")?;
            let generation = state.generation;
            if cursor.is_none() {
                state.discovered.clear();
            }
            state.question_workspace_changed = false;
            state.phase = "listing";
            announce(&self.shared, &state);
            (peer, generation, cwd, identity, profile, can_load)
        };
        let mut params = json!({"cwd":cwd});
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        let response = peer.request("session/list", params, REQUEST_TIMEOUT).await;
        let mut state = self.shared.runtime.lock().await;
        if state.generation == generation && state.question_workspace_changed {
            let cleanup_message = crate::acp::AcpProcessCleanupUnconfirmed.to_string();
            if state.error.as_deref() == Some(cleanup_message.as_str()) {
                return Err(crate::acp::AcpProcessCleanupUnconfirmed.into());
            }
            return Err(QuestionWorkspaceChanged.into());
        }
        if state.generation != generation
            || state.phase != "listing"
            || active_target_matches(&state, target).is_err()
        {
            return Err(DiscoveryError::Stale.into());
        }
        state.phase = "idle";
        announce(&self.shared, &state);
        let response = response?;
        let entries = response
            .get("sessions")
            .and_then(Value::as_array)
            .ok_or(DiscoveryError::InvalidResponse)?;
        if entries.len() > 100 {
            return Err(DiscoveryError::InvalidResponse.into());
        }
        let next_cursor = match response.get("nextCursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(value))
                if !value.is_empty() && value.len() <= 2048 && !value.contains('\0') =>
            {
                Some(value.clone())
            }
            _ => return Err(DiscoveryError::InvalidResponse.into()),
        };
        let active = active_target_matches(&state, target)?;
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        store.workspace_for_session(active.row_id, workspace_id)?;
        ensure!(
            active.cwd == cwd && directory_identity(&cwd)? == identity,
            "working directory changed"
        );
        let cwd_text = cwd.to_str().context("working directory is not UTF-8")?;
        let mut seen = std::collections::HashSet::new();
        let mut output = Vec::new();
        let mut candidates = Vec::new();
        let mut incomplete = false;
        for item in entries {
            let Some(id) = item.get("sessionId").and_then(Value::as_str).filter(|id| {
                !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control)
            }) else {
                incomplete = true;
                continue;
            };
            if item.get("cwd").and_then(Value::as_str) != Some(cwd_text)
                || !seen.insert(id.to_owned())
            {
                incomplete = true;
                continue;
            }
            let optional = |key: &str, max: usize| -> Option<String> {
                item.get(key)
                    .and_then(Value::as_str)
                    .filter(|value| value.len() <= max && !value.contains('\0'))
                    .map(str::to_owned)
            };
            let title = optional("title", 4096);
            let updated_at = optional("updatedAt", 128);
            if item.get("title").is_some_and(|value| !value.is_null()) && title.is_none() {
                incomplete = true;
            }
            if item.get("updatedAt").is_some_and(|value| !value.is_null()) && updated_at.is_none() {
                incomplete = true;
            }
            let existing = store.find_session_id(&profile, id)?;
            if let Some(row) = existing
                && store.session(row)?.workspace.as_deref() != Some(cwd_text)
            {
                incomplete = true;
                continue;
            }
            let deleted = store.session_was_deleted(&profile, id)?;
            let token =
                (can_load && existing.is_none() && !deleted).then(|| Uuid::new_v4().to_string());
            if let Some(token) = &token {
                candidates.push((
                    token.clone(),
                    DiscoveryCandidate {
                        generation,
                        epoch: target.epoch.clone(),
                        workspace_id,
                        profile: profile.clone(),
                        session_id: id.to_owned(),
                        cwd: cwd.clone(),
                        cwd_identity: identity,
                        title: title.clone(),
                        updated_at: updated_at.clone(),
                        expires: Instant::now() + DISCOVERY_TTL,
                    },
                ));
            }
            output.push(DiscoveredSession {
                session_id: id.to_owned(),
                cwd: cwd_text.to_owned(),
                title,
                updated_at,
                imported: existing.is_some(),
                deleted_locally: deleted,
                token,
            });
        }
        drop(store);
        state
            .discovered
            .retain(|_, candidate| candidate.expires > Instant::now());
        ensure!(
            state.discovered.len() + candidates.len() <= 256,
            "discovery candidate limit reached"
        );
        state.discovered.extend(candidates);
        Ok(DiscoveryPage {
            sessions: output,
            next_cursor,
            incomplete,
            can_load,
        })
    }

    pub async fn import_discovered_session(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        token: &str,
    ) -> Result<SessionRecord> {
        ensure!(
            Uuid::parse_str(token).is_ok_and(|id| id.to_string() == token),
            "invalid discovery token"
        );
        let mut state = self.shared.runtime.lock().await;
        ensure!(state.phase == "idle", "session is not ready");
        let active = active_target_matches(&state, target)?;
        let active_row = active.row_id;
        let candidate = state.discovered.get(token).ok_or(DiscoveryError::Stale)?;
        if candidate.generation != state.generation
            || candidate.epoch != target.epoch
            || candidate.workspace_id != workspace_id
            || candidate.expires <= Instant::now()
            || active.cwd != candidate.cwd
        {
            return Err(DiscoveryError::Stale.into());
        }
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        store.workspace_for_session(active_row, workspace_id)?;
        ensure!(
            directory_identity(&candidate.cwd)? == candidate.cwd_identity,
            "working directory changed"
        );
        ensure!(
            store.session(active_row)?.agent_profile_id == candidate.profile,
            "agent changed"
        );
        ensure!(
            store
                .find_session_id(&candidate.profile, &candidate.session_id)?
                .is_none(),
            "session already imported"
        );
        ensure!(
            !store.session_was_deleted(&candidate.profile, &candidate.session_id)?,
            "session was deleted locally"
        );
        let (cwd_id, resolved) = store.authorize_workspace(&candidate.cwd)?;
        ensure!(
            resolved == candidate.cwd && directory_identity(&resolved)? == candidate.cwd_identity,
            "working directory changed"
        );
        let row = store.add_session(
            &candidate.profile,
            &candidate.session_id,
            cwd_id,
            &json!({
                "sessionId":candidate.session_id,"cwd":candidate.cwd,"title":candidate.title,
                "updatedAt":candidate.updated_at,"source":"agent_session_list",
                "cwdIdentity":{"dev":candidate.cwd_identity.0,"ino":candidate.cwd_identity.1}
            }),
        )?;
        let result = store.session(row)?;
        drop(store);
        state.discovered.remove(token);
        let _ = self
            .shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
        Ok(result)
    }

    pub fn update_session_labels(
        &self,
        row_id: i64,
        agent_profile_id: &str,
        agent_session_id: &str,
        revision: u64,
        alias: &str,
        archived: bool,
    ) -> Result<SessionRecord> {
        let session = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .update_session_labels(
                row_id,
                agent_profile_id,
                agent_session_id,
                revision,
                alias,
                archived,
            )?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
        Ok(session)
    }

    /// Ask the current agent to remove one inactive, same-workspace session
    /// from its list. ACP does not promise physical or remote erasure.
    pub async fn delete_agent_session(
        &self,
        target: &SessionTarget,
        selection: &AgentDeletionTarget,
    ) -> Result<bool> {
        ensure!(
            selection.row_id > 0
                && !selection.agent_session_id.is_empty()
                && selection.agent_session_id == selection.confirm_session_id,
            "agent deletion confirmation does not match"
        );
        let (peer, generation, attempt) = {
            let mut state = self.shared.runtime.lock().await;
            ensure!(
                state.phase == "idle"
                    && state.subscribers > 0
                    && state.pending_agent_deletion.is_none(),
                "session is not ready"
            );
            if !state
                .capabilities
                .pointer("/sessionCapabilities/delete")
                .is_some_and(Value::is_object)
            {
                return Err(AgentDeletionError::Unsupported.into());
            }
            let active = active_target_matches(&state, target)?;
            ensure!(
                active.row_id != selection.row_id,
                "cannot delete the active agent session"
            );
            let store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            let current = store.session(active.row_id)?;
            let selected = store.session(selection.row_id)?;
            ensure!(
                selected.agent_profile_id == selection.agent_profile_id
                    && selected.agent_session_id == selection.agent_session_id
                    && selected.agent_profile_id == current.agent_profile_id
                    && active
                        .cwd
                        .to_str()
                        .is_some_and(|cwd| selected.workspace.as_deref() == Some(cwd))
                    && directory_identity(&active.cwd)? == active.cwd_identity,
                "saved session or working directory changed"
            );
            let peer = state.peer.clone().context("agent is not connected")?;
            let attempt = Uuid::new_v4().to_string();
            store.begin_agent_session_deletion(
                selection.row_id,
                &selection.agent_profile_id,
                &selection.agent_session_id,
                &attempt,
            )?;
            drop(store);
            let generation = state.generation;
            state.pending_agent_deletion = Some(attempt.clone());
            state.phase = "deleting";
            announce(&self.shared, &state);
            let _ = self
                .shared
                .updates
                .send(json!({"event":"sessions_changed","data":{}}));
            (peer, generation, attempt)
        };
        let response = peer
            .request(
                "session/delete",
                json!({"sessionId":selection.agent_session_id}),
                self.shared.agent_deletion_timeout,
            )
            .await;
        let confirmed = response.as_ref().is_ok_and(Value::is_object)
            || response
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<AcpRemoteError>())
                .is_some_and(|error| error.code == -32002);
        let mut state = self.shared.runtime.lock().await;
        let stored = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))
            .and_then(|store| {
                store.finish_agent_session_deletion(
                    selection.row_id,
                    &selection.agent_profile_id,
                    &selection.agent_session_id,
                    &attempt,
                    confirmed,
                )
            });
        if state.pending_agent_deletion.as_deref() == Some(attempt.as_str()) {
            state.pending_agent_deletion = None;
        }
        if state.generation == generation && state.phase == "deleting" {
            if confirmed && stored.is_ok() {
                state.phase = "idle";
            } else {
                state.phase = "offline";
                state.error =
                    Some("Agent deletion outcome is unconfirmed; it was not retried.".into());
            }
            announce(&self.shared, &state);
        }
        let _ = self
            .shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
        drop(state);
        if !confirmed || stored.is_err() {
            let _ = peer.close().await;
            return Err(AgentDeletionError::Unknown.into());
        }
        Ok(true)
    }

    pub async fn acknowledge_agent_deletion_unknown(
        &self,
        review: &AgentDeletionReview,
    ) -> Result<()> {
        ensure!(
            review.acknowledgement == "agent-state-reviewed",
            "explicit review is required"
        );
        let state = self.shared.runtime.lock().await;
        ensure!(
            matches!(state.phase, "offline" | "idle") && state.pending_agent_deletion.is_none(),
            "agent operation is still in progress"
        );
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .acknowledge_agent_deletion_unknown(
                review.row_id,
                &review.agent_profile_id,
                &review.agent_session_id,
                &review.attempt_id,
            )?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
        Ok(())
    }

    pub async fn preview_session_deletion(
        &self,
        row_id: i64,
        agent: &str,
        session: &str,
    ) -> Result<SessionDeletionPreview> {
        let state = self.shared.runtime.lock().await;
        if !matches!(state.phase, "offline" | "idle")
            || state.pending_agent_deletion.is_some()
            || state
                .active
                .as_ref()
                .is_some_and(|active| active.row_id == row_id)
        {
            return Err(SessionDeletionError::Active.into());
        }
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .preview_session_deletion(row_id, agent, session)
    }

    pub async fn delete_local_session(
        &self,
        expected: &SessionDeletionPreview,
    ) -> Result<SessionDeletionResult> {
        let state = self.shared.runtime.lock().await;
        if !matches!(state.phase, "offline" | "idle")
            || state.pending_agent_deletion.is_some()
            || state
                .active
                .as_ref()
                .is_some_and(|active| active.row_id == expected.row_id)
        {
            return Err(SessionDeletionError::Active.into());
        }
        let result = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .delete_local_session(expected)?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"sessions_changed","data":{}}));
        let _ = self
            .shared
            .updates
            .send(json!({"event":"notifications_changed","data":{}}));
        Ok(result)
    }

    pub fn pending_media_deletions(&self) -> Result<usize> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .pending_media_deletions()
    }

    #[cfg(any(unix, windows))]
    pub fn inspect_media(&self) -> Result<crate::store::MediaAudit> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .inspect_media()
    }

    #[cfg(any(unix, windows))]
    pub fn unconfirmed_media(&self) -> Result<crate::store::UnconfirmedMedia> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .unconfirmed_media()
    }

    #[cfg(any(unix, windows))]
    pub fn read_unconfirmed_media(&self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .read_unconfirmed_media(id)
    }

    #[cfg(any(unix, windows))]
    pub fn missing_referenced_media(&self) -> Result<crate::store::MissingReferencedMedia> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .missing_referenced_media()
    }

    #[cfg(any(unix, windows))]
    pub fn restore_missing_referenced_media(&self, id: &str, bytes: Vec<u8>) -> Result<()> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .restore_missing_referenced_media(id, bytes)
    }

    #[cfg(any(unix, windows))]
    pub fn process_media_deletions(&self) -> Result<usize> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .process_media_deletions()
    }

    pub fn notifications(&self, before: Option<i64>, limit: usize) -> Result<NotificationPage> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .notifications(before, limit)
    }

    pub fn mark_notifications_read(&self, ids: &[String]) -> Result<()> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .mark_notifications_read(ids)?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"notifications_changed","data":{}}));
        Ok(())
    }

    pub fn delete_notification(&self, id: &str) -> Result<()> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .delete_notification(id)?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"notifications_changed","data":{}}));
        Ok(())
    }

    pub fn desktop_notifications_enabled(&self) -> Result<bool> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .desktop_notifications_enabled()
    }

    pub fn set_desktop_notifications_enabled(&self, enabled: bool) -> Result<()> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .set_desktop_notifications_enabled(enabled)?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"notifications_changed","data":{}}));
        Ok(())
    }

    pub fn notification_preferences(&self) -> Result<NotificationPreferenceState> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .notification_preferences()
    }

    pub fn set_notification_preferences(
        &self,
        expected_revision: i64,
        values: NotificationPreferences,
    ) -> Result<NotificationPreferenceState> {
        let result = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .set_notification_preferences(expected_revision, values)?;
        let _ = self
            .shared
            .updates
            .send(json!({"event":"notifications_changed","data":{}}));
        Ok(result)
    }

    pub fn history_page(
        &self,
        row: i64,
        before: Option<&HistoryCursor>,
        through: Option<&HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage> {
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .history_page_through(row, before, through, limit)
    }

    pub fn history_page_checked(
        &self,
        target: (i64, &str, &str),
        before: Option<&HistoryCursor>,
        through: Option<&HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        check_history_target(&store, target)?;
        store.history_page_through(target.0, before, through, limit)
    }

    pub fn export_history_jsonl(&self, target: (i64, &str, &str)) -> Result<Vec<u8>> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        check_history_target(&store, target)?;
        store.export_history_jsonl(target.0)
    }

    pub fn export_raw_history_record(
        &self,
        target: (i64, &str, &str),
        cursor: &HistoryCursor,
    ) -> Result<Vec<u8>> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        check_history_target(&store, target)?;
        store.export_raw_history_record(target.0, cursor)
    }

    pub fn export_all_history_jsonl(&self) -> Result<Vec<u8>> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        store.export_all_history_jsonl()
    }

    pub fn prepare_history_export(
        &self,
        target: Option<(i64, &str, &str)>,
    ) -> Result<crate::store::PreparedHistoryExport> {
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        if let Some(identity) = target {
            check_history_target(&store, identity)?;
        }
        store.prepare_history_export(target.map(|identity| identity.0))
    }

    /// Search is deliberately bounded until the persistent search index is
    /// available. The database lock is released between history pages.
    pub async fn search_history(
        &self,
        query: &str,
        include_body: bool,
        include_archived: bool,
        before: Option<i64>,
        limit: usize,
    ) -> Result<HistorySearchPage> {
        self.search_history_with_limits(
            query,
            include_body,
            include_archived,
            before,
            limit,
            HistorySearchLimits::default(),
        )
        .await
    }

    async fn search_history_with_limits(
        &self,
        query: &str,
        include_body: bool,
        include_archived: bool,
        before: Option<i64>,
        limit: usize,
        limits: HistorySearchLimits,
    ) -> Result<HistorySearchPage> {
        ensure!(
            (1..=50).contains(&limit) && before.is_none_or(|value| value > 0),
            "invalid history search page"
        );
        HistoryMatcher::new(query)?;
        let sessions = self.sessions()?;
        let started = std::time::Instant::now();
        let mut hits = Vec::new();
        let mut scanned_records = 0usize;
        let mut scanned_bytes = 0usize;
        let mut partial = false;
        let mut truncated_session = false;
        let mut next_before = None;
        let mut last_examined = before;
        'sessions: for session in sessions
            .into_iter()
            .filter(|row| before.is_none_or(|before| row.id < before))
        {
            if !include_archived
                && session.metadata.get("archived").and_then(Value::as_bool) == Some(true)
            {
                last_examined = Some(session.id);
                continue;
            }
            if started.elapsed() >= limits.duration {
                if last_examined == before {
                    bail!(crate::history_search::SearchNoProgress);
                }
                partial = true;
                next_before = last_examined;
                break;
            }
            let mut matcher = HistoryMatcher::new(query)?;
            let mut matched = matcher.metadata(&session).then_some(("metadata", None));
            if matched.is_none() && include_body {
                let mut cursor = None;
                loop {
                    let page = self.history_page_checked(
                        (
                            session.id,
                            &session.agent_profile_id,
                            &session.agent_session_id,
                        ),
                        cursor.as_ref(),
                        None,
                        100,
                    )?;
                    for record in page.records.iter().rev() {
                        if started.elapsed() > limits.duration
                            || scanned_records >= limits.records
                            || scanned_bytes >= limits.bytes
                        {
                            partial = true;
                            truncated_session = true;
                            next_before = Some(session.id);
                            break 'sessions;
                        }
                        scanned_records += 1;
                        if record.invalid_legacy_line || record.omitted_bytes.is_some() {
                            partial = true;
                            continue;
                        }
                        if let Some(payload) = &record.payload {
                            scanned_bytes += serde_json::to_vec(payload)?.len();
                            if let Some(snippet) = matcher.record(payload) {
                                matched = Some(("body", Some(snippet)));
                                break;
                            }
                        }
                    }
                    partial |= matcher.partial;
                    if matched.is_some() || page.next_before.is_none() {
                        break;
                    }
                    cursor = page.next_before;
                    tokio::task::yield_now().await;
                }
            }
            let id = session.id;
            last_examined = Some(id);
            if let Some((matched, snippet)) = matched {
                hits.push(HistorySearchHit {
                    session,
                    matched,
                    snippet,
                });
            }
            if hits.len() == limit {
                next_before = Some(id);
                break;
            }
            tokio::task::yield_now().await;
        }
        {
            let store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            for hit in &hits {
                check_history_target(
                    &store,
                    (
                        hit.session.id,
                        &hit.session.agent_profile_id,
                        &hit.session.agent_session_id,
                    ),
                )?;
            }
        }
        Ok(HistorySearchPage {
            hits,
            next_before,
            partial,
            truncated_session,
            scanned_records,
        })
    }

    #[cfg(any(unix, windows))]
    pub async fn list_files(
        &self,
        target: FileTarget<'_>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        let (root, dev, ino) = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .workspace_for_session(active.row_id, target.workspace_id)?;
        WorkspaceFiles::open_verified(&root, dev, ino)?.list(Path::new(target.path), after, limit)
    }

    #[cfg(any(unix, windows))]
    pub async fn read_file(&self, target: FileTarget<'_>) -> Result<TextFile> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        let (root, dev, ino) = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .workspace_for_session(active.row_id, target.workspace_id)?;
        WorkspaceFiles::open_verified(&root, dev, ino)?.read_text(Path::new(target.path))
    }

    #[cfg(any(unix, windows))]
    pub(crate) async fn file_state(&self, target: FileTarget<'_>) -> Result<FileState> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        let (root, dev, ino) = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .workspace_for_session(active.row_id, target.workspace_id)?;
        WorkspaceFiles::open_verified(&root, dev, ino)?.file_state(Path::new(target.path))
    }

    #[cfg(any(unix, windows))]
    pub async fn search_workspace(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
    ) -> Result<WorkspaceFiles> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target)?;
        let (root, dev, ino) = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .workspace_for_session(active.row_id, workspace_id)?;
        WorkspaceFiles::open_verified(&root, dev, ino)
    }

    #[cfg(any(unix, windows))]
    pub async fn check_current_target(&self, target: &SessionTarget) -> Result<()> {
        let state = self.shared.runtime.lock().await;
        active_target_matches(&state, target)?;
        Ok(())
    }

    pub async fn list_drafts(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<DraftPage> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target)?;
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .list_file_drafts(active.row_id, workspace_id, after, limit)
    }

    pub async fn read_draft(&self, target: FileTarget<'_>) -> Result<Option<FileDraft>> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .file_draft(active.row_id, target.workspace_id, target.path)
    }

    pub async fn write_draft(
        &self,
        target: FileTarget<'_>,
        text: &str,
        base_version: Option<&str>,
        expected_revision: Option<i64>,
    ) -> Result<FileDraft> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .save_file_draft(DraftWrite {
                session_id: active.row_id,
                workspace_id: target.workspace_id,
                relative_path: target.path,
                text,
                base_version,
                expected_revision,
            })
    }

    pub async fn delete_draft(&self, target: FileTarget<'_>, revision: i64) -> Result<()> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        self.shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
            .delete_file_draft(active.row_id, target.workspace_id, target.path, revision)
    }

    async fn with_goal_store<T>(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        operation: impl FnOnce(&Store, &str) -> Result<T>,
    ) -> Result<T> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target)?;
        let cwd = active
            .cwd
            .to_str()
            .context("session directory is not UTF-8")?;
        let store = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
        store.workspace_for_session(active.row_id, workspace_id)?;
        operation(&store, cwd)
    }

    pub async fn goals(&self, target: &SessionTarget, workspace_id: i64) -> Result<Vec<Goal>> {
        self.with_goal_store(target, workspace_id, Store::goals)
            .await
    }

    pub async fn create_goal(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        id: &str,
        fields: &GoalFields,
    ) -> Result<Goal> {
        let goal = self
            .with_goal_store(target, workspace_id, |store, cwd| {
                store.create_goal(cwd, id, fields)
            })
            .await?;
        self.goals_changed(target, workspace_id);
        Ok(goal)
    }

    pub async fn update_goal(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        id: &str,
        revision: i64,
        fields: &GoalFields,
    ) -> Result<Goal> {
        let goal = self
            .with_goal_store(target, workspace_id, |store, cwd| {
                store.update_goal(cwd, id, revision, fields)
            })
            .await?;
        self.goals_changed(target, workspace_id);
        Ok(goal)
    }

    pub async fn delete_goal(
        &self,
        target: &SessionTarget,
        workspace_id: i64,
        id: &str,
        revision: i64,
    ) -> Result<()> {
        self.with_goal_store(target, workspace_id, |store, cwd| {
            store.delete_goal(cwd, id, revision)
        })
        .await?;
        self.goals_changed(target, workspace_id);
        Ok(())
    }

    fn goals_changed(&self, target: &SessionTarget, workspace_id: i64) {
        let _ = self
            .shared
            .updates
            .send(json!({"event":"goals_changed", "data":{
                "sessionId":target.session_id,"epoch":target.epoch,"workspaceId":workspace_id
            }}));
    }

    #[cfg(any(target_os = "macos", windows))]
    pub async fn save_file_from_draft(
        &self,
        target: FileTarget<'_>,
        revision: i64,
    ) -> Result<TextFile> {
        let state = self.shared.runtime.lock().await;
        let active = active_target_matches(&state, target.session)?;
        let (draft, root, dev, ino) = {
            let store = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?;
            let draft = store
                .file_draft(active.row_id, target.workspace_id, target.path)?
                .context("draft not found")?;
            ensure!(draft.revision == revision, "draft changed in another tab");
            let (root, dev, ino) =
                store.workspace_for_session(active.row_id, target.workspace_id)?;
            (draft, root, dev, ino)
        };
        let files = WorkspaceFiles::open_verified(&root, dev, ino)?;
        match draft.base_version.as_deref() {
            Some(version) => files.save_text(Path::new(target.path), version, &draft.text),
            None => files.create_text(Path::new(target.path), &draft.text),
        }
    }

    pub async fn subscribe(&self) -> EngineSubscription {
        let mut state = self.shared.runtime.lock().await;
        // Both the subscription and snapshot are established while holding
        // the same lock used by publishers. A reconnect therefore cannot
        // miss an update between those two operations.
        let receiver = self.shared.updates.subscribe();
        state.subscribers += 1;
        state.unattended_since = None;
        EngineSubscription {
            receiver,
            shared: Arc::downgrade(&self.shared),
            snapshot: state_snapshot(&state),
        }
    }

    /// Apply only an advertised model, reasoning, context or known mode to the
    /// exact current session. Unknown outcomes close the agent connection.
    pub async fn set_config_option(
        &self,
        target: &SessionTarget,
        id: &str,
        value: &str,
        revision: u64,
    ) -> Result<()> {
        ensure!(
            !id.is_empty() && id.len() <= 128 && !value.is_empty() && value.len() <= 256,
            "invalid configuration value"
        );
        let mut state = self.shared.runtime.lock().await;
        ensure!(
            state.phase == "idle" && state.subscribers > 0,
            "session is not ready"
        );
        let active = active_target_matches(&state, target)?;
        ensure!(
            active.config_revision == revision,
            "configuration changed; refresh before retrying"
        );
        let options: Vec<_> = active
            .configs
            .iter()
            .filter(|option| option.get("id").and_then(Value::as_str) == Some(id))
            .collect();
        ensure!(
            options.len() == 1 && configurable(options[0], id, value),
            "configuration choice is not available"
        );
        let is_model = model_config(options[0]);
        ensure!(
            !is_model
                || (safe_model_id(id)
                    && active.configs.iter().filter(|v| model_config(v)).count() == 1),
            "model configuration is ambiguous"
        );
        ensure!(
            !is_model || active.requested_fusion.is_none() || value == "fusion",
            "leaving a requested Fusion launch requires a session restart"
        );
        let yolo_requested = active.yolo_requested;
        ensure!(
            id != "mode"
                || value != "https://agentclientprotocol.com/protocol/session-modes#autopilot"
                || yolo_requested,
            "Autopilot requires reopening this session with an explicit CLI all-permissions request"
        );
        ensure!(
            yolo_requested || approval_changes(&active.configs)?.is_empty(),
            "manual approval is not confirmed"
        );
        if options[0].get("currentValue").and_then(Value::as_str) == Some(value) {
            return Ok(());
        }
        // Session-scoped configuration must not silently become a default in
        // another conversation if an agent applies it process-wide.
        state.peer_reuse_blocked = true;
        let affects_context = is_model || CONTEXT_CONFIG_IDS.contains(&id);
        let peer = state.peer.clone().context("agent is not connected")?;
        let generation = state.generation;
        state.phase = "configuring";
        state.context_configuring = affects_context;
        if affects_context {
            invalidate_context_usage(state.active.as_mut().context("session unavailable")?);
        }
        if let Err(error) = persist_event(
            &self.shared,
            &mut state,
            "config_requested",
            &json!({"id":id,"value":value}),
        ) {
            state.phase = "offline";
            announce(&self.shared, &state);
            drop(state);
            let _ = peer.close().await;
            return Err(error);
        }
        announce(&self.shared, &state);
        drop(state);
        let response = peer
            .request(
                "session/set_config_option",
                json!({"sessionId":target.session_id,"configId":id,"value":value}),
                REQUEST_TIMEOUT,
            )
            .await;
        let mut state = self.shared.runtime.lock().await;
        ensure!(
            state.generation == generation
                && state.phase == "configuring"
                && active_target_matches(&state, target).is_ok(),
            "session changed during configuration"
        );
        let confirmed = response
            .as_ref()
            .ok()
            .and_then(|response| response.get("configOptions"))
            .and_then(Value::as_array)
            .filter(|configs| {
                yolo_requested || approval_changes(configs).is_ok_and(|changes| changes.is_empty())
            })
            .filter(|configs| {
                configs
                    .iter()
                    .filter(|option| option.get("id").and_then(Value::as_str) == Some(id))
                    .count()
                    == 1
            })
            .filter(|configs| {
                !is_model
                    || (configs.iter().filter(|v| model_config(v)).count() == 1
                        && configs.iter().any(|v| {
                            v.get("id").and_then(Value::as_str) == Some(id) && model_config(v)
                        }))
            })
            .filter(|configs| {
                configs.iter().any(|option| {
                    configurable(option, id, value)
                        && option.get("currentValue").and_then(Value::as_str) == Some(value)
                })
            })
            .cloned();
        if let Some(configs) = confirmed {
            let context_configuring = state.context_configuring;
            let active = state.active.as_mut().context("session unavailable")?;
            let context_changed = context_configuration_changed(&active.configs, &configs);
            active.configs = configs;
            active.config_revision += 1;
            if context_configuring || context_changed {
                invalidate_context_usage(active);
            }
            if persist_event(
                &self.shared,
                &mut state,
                "config_confirmed",
                &json!({"id":id,"value":value}),
            )
            .is_ok()
            {
                state.context_configuring = false;
                state.phase = "idle";
                announce(&self.shared, &state);
                return Ok(());
            }
        }
        let _ = persist_event(
            &self.shared,
            &mut state,
            "config_unknown",
            &json!({"id":id,"value":value}),
        );
        state.phase = "offline";
        state.error =
            Some("Setting outcome is unconfirmed; reopen the session before continuing.".into());
        announce(&self.shared, &state);
        drop(state);
        let _ = peer.close().await;
        bail!("configuration result was not confirmed")
    }

    /// Submit once to the exact active session. A live subscriber is required
    /// so that a tool request cannot silently become unattended execution.
    pub async fn submit(&self, session_id: &str, epoch: &str, text: &str) -> Result<String> {
        self.submit_with_confirmation(session_id, epoch, text, None)
            .await
    }

    pub async fn submit_with_confirmation(
        &self,
        session_id: &str,
        epoch: &str,
        text: &str,
        confirmed_branch: Option<&str>,
    ) -> Result<String> {
        Ok(self
            .submit_inner(
                session_id,
                epoch,
                text,
                confirmed_branch,
                SubmissionSource::Prompt(None),
                PromptAttachments {
                    references: &[],
                    images: &[],
                },
            )
            .await?
            .turn_id)
    }

    /// A retry with the same operation ID never triggers another agent turn.
    pub async fn submit_once(
        &self,
        session_id: &str,
        epoch: &str,
        text: &str,
        confirmed_branch: Option<&str>,
        operation_id: &str,
    ) -> Result<Submission> {
        self.submit_inner(
            session_id,
            epoch,
            text,
            confirmed_branch,
            SubmissionSource::Prompt(Some(operation_id)),
            PromptAttachments {
                references: &[],
                images: &[],
            },
        )
        .await
    }

    pub async fn submit_once_with_references(
        &self,
        session_id: &str,
        epoch: &str,
        text: &str,
        confirmed_branch: Option<&str>,
        operation_id: &str,
        references: &[FileReference],
    ) -> Result<Submission> {
        self.submit_once_with_attachments(
            session_id,
            epoch,
            text,
            confirmed_branch,
            operation_id,
            PromptAttachments {
                references,
                images: &[],
            },
        )
        .await
    }

    pub async fn submit_once_with_attachments(
        &self,
        session_id: &str,
        epoch: &str,
        text: &str,
        confirmed_branch: Option<&str>,
        operation_id: &str,
        attachments: PromptAttachments<'_>,
    ) -> Result<Submission> {
        self.submit_inner(
            session_id,
            epoch,
            text,
            confirmed_branch,
            SubmissionSource::Prompt(Some(operation_id)),
            attachments,
        )
        .await
    }

    async fn submit_inner(
        &self,
        session_id: &str,
        epoch: &str,
        text: &str,
        confirmed_branch: Option<&str>,
        source: SubmissionSource<'_>,
        attachments: PromptAttachments<'_>,
    ) -> Result<Submission> {
        let (operation_id, question_reply) = match source {
            SubmissionSource::Prompt(id) => (id, None),
            SubmissionSource::Question(id) => (Some(id), Some(id)),
        };
        let PromptAttachments { references, images } = attachments;
        ensure!(
            (!text.trim().is_empty() || !images.is_empty() || !references.is_empty())
                && text.len() <= 128 * 1024,
            "invalid prompt length"
        );
        let question = follow_up::request(text).map_err(|_| CommandError::QuestionInput)?;
        let turn = Uuid::new_v4().to_string();
        let question_prompt = question.map(follow_up::prompt);
        let wire_text = question_prompt.as_deref().unwrap_or(text);
        if wire_text.len() > 128 * 1024 {
            return Err(CommandError::QuestionInput.into());
        }
        let command_text = question.unwrap_or(text);
        ensure!(references.len() <= 8, "too many file references");
        let images = validate_images(images)?;
        #[cfg(not(any(unix, windows)))]
        ensure!(
            images.is_empty(),
            "image storage is unavailable on this platform"
        );
        let image_infos: Vec<MediaInfo> = images.iter().map(|image| image.info()).collect();
        let fingerprint = if let Some(operation_id) = operation_id {
            let parsed = Uuid::parse_str(operation_id).context("invalid operation ID")?;
            ensure!(
                parsed.to_string() == operation_id,
                "operation ID must use canonical UUID format"
            );
            let contents = if references.is_empty() && images.is_empty() {
                serde_json::to_vec(&json!([session_id, epoch, text, confirmed_branch]))?
            } else if images.is_empty() {
                serde_json::to_vec(&json!([
                    session_id,
                    epoch,
                    text,
                    confirmed_branch,
                    references
                ]))?
            } else {
                serde_json::to_vec(&json!([
                    session_id,
                    epoch,
                    text,
                    confirmed_branch,
                    references,
                    image_infos
                ]))?
            };
            Some(format!("{:x}", Sha256::digest(contents)))
        } else {
            None
        };
        let mut state = self.shared.runtime.lock().await;
        if let Some(operation_id) = operation_id {
            let previous = self
                .shared
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock unavailable"))?
                .operation_event(operation_id)?;
            if let Some(previous) = previous {
                ensure!(
                    previous
                        .pointer("/data/requestHash")
                        .and_then(Value::as_str)
                        == fingerprint.as_deref(),
                    "operation ID was already used for a different request"
                );
                let turn_id = previous
                    .get("turn")
                    .and_then(Value::as_str)
                    .context("recorded operation has no turn ID")?
                    .to_owned();
                return Ok(Submission {
                    turn_id,
                    already_recorded: true,
                });
            }
        }
        let active = state
            .active
            .as_ref()
            .filter(|active| active.session_id == session_id && active.epoch == epoch)
            .filter(|_| state.phase == "idle" && state.subscribers > 0)
            .ok_or(PromptNotReady)?;
        if question.is_some() && state.agent.get("name").and_then(Value::as_str) != Some("Copilot")
        {
            return Err(CommandError::QuestionUnavailable.into());
        }
        ensure!(
            question_reply
                .is_none_or(|id| active.follow_up.as_ref().is_some_and(|q| q.current(id))),
            "question expired"
        );
        if !images.is_empty()
            && state
                .capabilities
                .pointer("/promptCapabilities/image")
                .and_then(Value::as_bool)
                != Some(true)
        {
            return Err(AgentCapabilityError::PromptImages.into());
        }
        validate_prompt_command(
            command_text,
            &active.commands,
            !references.is_empty() || !images.is_empty(),
        )?;
        ensure!(
            active.yolo_requested || approval_changes(&active.configs)?.is_empty(),
            "manual approval is not confirmed"
        );
        let peer = state.peer.clone().context("agent is not connected")?;
        let generation = state.generation;
        let previous_git = active.git.clone();
        let cwd = active.cwd.clone();
        let expected_directory = active.cwd_identity;
        #[cfg(any(unix, windows))]
        let row_id = active.row_id;
        state.phase = "preparing";
        announce(&self.shared, &state);
        drop(state);
        let current_git = match git_context(&cwd).await {
            Ok(context) => context,
            Err(error) => {
                self.restore_preparing(generation).await;
                return Err(error);
            }
        };
        let authorization = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))
            .and_then(|store| store.authorize_workspace(&cwd))
            .and_then(|(_, resolved)| {
                ensure!(
                    resolved == cwd && directory_identity(&resolved)? == expected_directory,
                    "session working directory changed; review before continuing"
                );
                Ok(())
            });
        if let Err(error) = authorization {
            self.restore_preparing(generation).await;
            return Err(error);
        }
        #[cfg(any(unix, windows))]
        let resource_blocks = match prepare_file_references(&self.shared, row_id, references) {
            Ok(blocks) => blocks,
            Err(error) => {
                self.restore_preparing(generation).await;
                return Err(error);
            }
        };
        #[cfg(not(any(unix, windows)))]
        let resource_blocks: Vec<Value> = {
            if !references.is_empty() {
                self.restore_preparing(generation).await;
                bail!("file references are unavailable on this platform");
            }
            Vec::new()
        };
        let resource_link_digests = resource_blocks
            .iter()
            .map(|block| {
                let uri = block
                    .get("uri")
                    .and_then(Value::as_str)
                    .context("resource URI missing")?;
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .context("resource name missing")?;
                Ok(
                    json!({"uriSha256":format!("{:x}", Sha256::digest(uri.as_bytes())),
                      "nameSha256":format!("{:x}", Sha256::digest(name.as_bytes()))}),
                )
            })
            .collect::<Result<Vec<_>>>();
        let resource_link_digests = match resource_link_digests {
            Ok(digests) => digests,
            Err(error) => {
                self.restore_preparing(generation).await;
                return Err(error);
            }
        };
        let mut state = self.shared.runtime.lock().await;
        let valid = state.generation == generation
            && state.phase == "preparing"
            && state.subscribers > 0
            && state.active.as_ref().is_some_and(|active| {
                active.session_id == session_id
                    && active.epoch == epoch
                    && question_reply
                        .is_none_or(|id| active.follow_up.as_ref().is_some_and(|q| q.current(id)))
            });
        if !valid {
            if state.generation == generation && state.phase == "preparing" {
                state.phase = "idle";
                announce(&self.shared, &state);
            }
            return Err(PromptNotReady.into());
        }
        if !state.active.as_ref().unwrap().yolo_requested
            && !approval_changes(&state.active.as_ref().unwrap().configs)
                .is_ok_and(|changes| changes.is_empty())
        {
            state.phase = "idle";
            announce(&self.shared, &state);
            bail!("manual approval is no longer confirmed");
        }
        if let Err(error) = validate_prompt_command(
            command_text,
            &state.active.as_ref().unwrap().commands,
            !references.is_empty() || !images.is_empty(),
        ) {
            state.phase = "idle";
            announce(&self.shared, &state);
            return Err(error);
        }
        if current_git.available != previous_git.available
            || current_git.is_git != previous_git.is_git
            || current_git.root != previous_git.root
        {
            state.phase = "idle";
            announce(&self.shared, &state);
            bail!("Git repository context changed; reopen the session before sending");
        }
        if current_git.branch != previous_git.branch
            && (confirmed_branch.is_none() || confirmed_branch != current_git.branch.as_deref())
        {
            state.phase = "idle";
            announce(&self.shared, &state);
            return Err(BranchChanged {
                recorded: previous_git.branch,
                current: current_git.branch,
            }
            .into());
        }
        #[cfg(any(unix, windows))]
        let persisted_images = match self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))
            .and_then(|store| store.put_images(&images))
        {
            Ok(value) => value,
            Err(error) => {
                state.phase = "idle";
                announce(&self.shared, &state);
                return Err(error);
            }
        };
        #[cfg(not(any(unix, windows)))]
        let persisted_images: Vec<MediaInfo> = Vec::new();
        let row_id = state.active.as_ref().unwrap().row_id;
        let observed = self
            .shared
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock unavailable"))
            .and_then(|store| store.observe_branch(row_id, current_git.branch.as_deref()));
        if let Err(err) = observed {
            state.phase = "offline";
            state.error = Some("Could not save the working context; nothing was sent.".into());
            announce(&self.shared, &state);
            drop(state);
            let _ = peer.close().await;
            return Err(err);
        }
        if let Some(active) = state.active.as_mut() {
            active.git = current_git.clone();
        }
        if let Err(err) = persist_event(
            &self.shared,
            &mut state,
            "turn_workspace",
            &serde_json::to_value(&current_git)?,
        ) {
            state.phase = "offline";
            state.error = Some("Could not save the working context; nothing was sent.".into());
            announce(&self.shared, &state);
            drop(state);
            let _ = peer.close().await;
            return Err(err);
        }
        state.turn = Some(turn.clone());
        state.phase = "running";
        let mut user = json!({
            "id":Uuid::new_v4().to_string(),"text":wire_text,"images":persisted_images,"references":references
        });
        if let Some(body) = question {
            user["displayText"] = Value::String(body.to_owned());
        }
        if !resource_link_digests.is_empty() {
            // Capture what this operation is about to send, without persisting
            // the absolute URI or depending on a workspace path that may later
            // change. A recorded operation can still have an unknown outcome.
            user["resourceLinkDigests"] = json!(resource_link_digests);
        }
        if let (Some(operation_id), Some(fingerprint)) = (operation_id, fingerprint) {
            user["operationId"] = Value::String(operation_id.to_owned());
            user["requestHash"] = Value::String(fingerprint);
        }
        if let Err(err) = persist_event_inner(
            &self.shared,
            &mut state,
            "user",
            &user,
            false,
            &persisted_images,
        ) {
            state.turn = None;
            state.phase = "offline";
            state.error = Some("Could not save the prompt; nothing was sent.".into());
            announce(&self.shared, &state);
            drop(state);
            let _ = peer.close().await;
            return Err(err);
        }
        if let Some(active) = state.active.as_mut() {
            active.last_outcome = Some(TurnOutcome::Unknown);
            active.plan = None;
            active.plan_invalid = false;
            active.follow_up = None;
            active.question_capture = question.map(|_| follow_up::Capture::default());
        }
        let mut prompt = Vec::new();
        if !wire_text.is_empty() {
            prompt.push(json!({"type":"text","text":wire_text}));
        }
        prompt.extend(resource_blocks);
        prompt.extend(images.iter().map(|image| image.prompt_block()));
        // Keep the runtime lock until the prompt is written. A concurrent stop
        // must not overtake the prompt and cancel an earlier or nonexistent turn.
        // A partial or timed-out write has an unknown outcome and is never retried.
        let started = tokio::time::timeout(
            self.shared.prompt_write_timeout,
            peer.start_request(
                "session/prompt",
                json!({"sessionId":session_id,"prompt":prompt}),
            ),
        )
        .await;
        let pending = match started {
            Ok(Ok(pending)) => pending,
            _ => {
                let _ = persist_event(
                    &self.shared,
                    &mut state,
                    "turn_error",
                    &json!({"message":"Prompt delivery is unknown; it was not retried."}),
                );
                state.turn = None;
                state.phase = "offline";
                state.error =
                    Some("Prompt delivery is unknown; check the workspace before retrying.".into());
                if let Some(active) = state.active.as_mut() {
                    active.last_outcome = Some(TurnOutcome::Unknown);
                }
                announce(&self.shared, &state);
                drop(state);
                let _ = peer.close().await;
                bail!("prompt delivery is unknown");
            }
        };
        announce(&self.shared, &state);
        drop(state);
        tokio::spawn(execute_turn(
            Arc::downgrade(&self.shared),
            generation,
            peer,
            turn.clone(),
            pending,
        ));
        Ok(Submission {
            turn_id: turn,
            already_recorded: false,
        })
    }

    async fn restore_preparing(&self, generation: u64) {
        let mut state = self.shared.runtime.lock().await;
        if state.generation == generation && state.phase == "preparing" {
            state.phase = "idle";
            announce(&self.shared, &state);
        }
    }

    pub async fn answer_permission(
        &self,
        session_id: &str,
        epoch: &str,
        request_id: &str,
        option_id: Option<&str>,
    ) -> Result<()> {
        let mut state = self.shared.runtime.lock().await;
        let active = state.active.as_ref().context("no active session")?;
        ensure!(
            active.session_id == session_id && active.epoch == epoch,
            "session changed"
        );
        let pending = state
            .permissions
            .get(request_id)
            .context("approval request expired")?;
        ensure!(
            pending.row_id == active.row_id
                && pending.agent_profile_id == active.agent_profile_id
                && pending.session_id == active.session_id
                && pending.epoch == active.epoch,
            "approval request belongs to another session"
        );
        if let Some(option) = option_id {
            ensure!(
                pending
                    .choices
                    .iter()
                    .any(|choice| choice.get("optionId").and_then(Value::as_str) == Some(option)),
                "invalid approval choice"
            );
        }
        let outcome = match option_id {
            Some(option) => json!({"outcome":"selected","optionId":option}),
            None => json!({"outcome":"cancelled"}),
        };
        let peer = state.peer.clone().context("agent is not connected")?;
        let recorded = persist_event(
            &self.shared,
            &mut state,
            "permission_result",
            &json!({
                "id":request_id,"outcome":outcome
            }),
        );
        let pending = state
            .permissions
            .remove(request_id)
            .context("approval request expired")?;
        if recorded.is_err() {
            state.phase = "offline";
            state.error = Some("Could not save the approval result.".into());
        }
        announce(&self.shared, &state);
        if let Err(err) = recorded {
            drop(state);
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                cancel_rpc_requests(&peer, vec![PendingClientCancel::Approval(pending.rpc_id)]),
            )
            .await;
            let _ = peer.close().await;
            return Err(err);
        }
        // Keep the current turn reserved until its approval response has
        // either been written or timed out. Otherwise a late write failure
        // could close a peer already serving a newer turn.
        let delivered = tokio::time::timeout(
            Duration::from_secs(2),
            peer.respond(pending.rpc_id, json!({"outcome":outcome})),
        )
        .await;
        if matches!(delivered, Ok(Ok(()))) {
            return Ok(());
        }
        let _ = persist_event(
            &self.shared,
            &mut state,
            "permission_delivery_unknown",
            &json!({"id":request_id}),
        );
        let _ = take_pending_requests(&self.shared, &mut state, "Approval delivery unknown");
        state.phase = "offline";
        state.error = Some(PermissionDeliveryUnknown.to_string());
        announce(&self.shared, &state);
        drop(state);
        let _ = peer.close().await;
        Err(PermissionDeliveryUnknown.into())
    }

    pub async fn answer_setup_elicitation(
        &self,
        request_id: &str,
        action: &str,
        content: Option<Value>,
    ) -> Result<()> {
        let mut state = self.shared.runtime.lock().await;
        ensure!(
            state.subscribers > 0 && !state.shutting_down,
            "question is no longer active"
        );
        let pending = state
            .setup_elicitations
            .get(request_id)
            .context("question expired")?;
        ensure!(
            pending.generation == state.generation
                && pending.transport_id == state.transport_id
                && setup_question_is_current(&state, pending),
            "parent request is no longer active"
        );
        let mut workspace_changed = false;
        let result = match action {
            "accept" => {
                let value = content.as_ref().context("answer is missing")?;
                pending.schema.validate_answer(value)?;
                if directory_identity(Path::new(&pending.workspace)).ok()
                    != Some(pending.workspace_identity)
                {
                    // Cancel instead of sending the answer after the selected
                    // directory was removed or replaced. Do not leave a
                    // disabled card holding the parent request until expiry.
                    workspace_changed = true;
                    json!({"action":"cancel"})
                } else {
                    json!({"action":"accept","content":value})
                }
            }
            "decline" | "cancel" if content.is_none() => json!({"action":action}),
            _ => bail!("invalid question action"),
        };
        let peer = state.peer.clone().context("agent is not connected")?;
        let pending = state
            .setup_elicitations
            .remove(request_id)
            .context("question expired")?;
        announce(&self.shared, &state);
        let delivered =
            tokio::time::timeout(Duration::from_secs(2), peer.respond(pending.rpc_id, result))
                .await;
        drop(pending.scope);
        if matches!(delivered, Ok(Ok(()))) {
            if workspace_changed {
                let _ =
                    take_pending_requests(&self.shared, &mut state, "Working directory changed");
                state.phase = "offline";
                state.question_workspace_changed = true;
                state.error = Some(QuestionWorkspaceChanged::MESSAGE.into());
                let generation = state.generation;
                announce(&self.shared, &state);
                drop(state);
                if peer.close().await.is_err() {
                    let mut state = self.shared.runtime.lock().await;
                    if state.generation == generation {
                        state.error = Some(crate::acp::AcpProcessCleanupUnconfirmed.to_string());
                        announce(&self.shared, &state);
                    }
                    return Err(crate::acp::AcpProcessCleanupUnconfirmed.into());
                }
                return Err(QuestionWorkspaceChanged.into());
            }
            return Ok(());
        }
        let _ = take_pending_requests(&self.shared, &mut state, "Question delivery unknown");
        state.phase = "offline";
        state.error = Some(ElicitationDeliveryUnknown.to_string());
        announce(&self.shared, &state);
        drop(state);
        let _ = peer.close().await;
        Err(ElicitationDeliveryUnknown.into())
    }

    pub async fn answer_elicitation(
        &self,
        session_id: &str,
        epoch: &str,
        request_id: &str,
        action: &str,
        content: Option<Value>,
    ) -> Result<()> {
        let mut state = self.shared.runtime.lock().await;
        if state.phase == "idle" {
            ensure!(state.subscribers > 0, "question is no longer active");
            let active = state.active.as_mut().context("no active session")?;
            ensure!(
                active.session_id == session_id && active.epoch == epoch,
                "session changed"
            );
            let question = active
                .follow_up
                .as_ref()
                .filter(|q| q.current(request_id))
                .context("question expired")?;
            let Some(text) = question.answer(action, content)? else {
                active.follow_up = None;
                announce(&self.shared, &state);
                return Ok(());
            };
            drop(state);
            self.submit_inner(
                session_id,
                epoch,
                &text,
                None,
                SubmissionSource::Question(request_id),
                PromptAttachments {
                    references: &[],
                    images: &[],
                },
            )
            .await?;
            return Ok(());
        }
        ensure!(
            state.phase == "running" && state.subscribers > 0,
            "question is no longer active"
        );
        let active = state.active.as_ref().context("no active session")?;
        ensure!(
            active.session_id == session_id && active.epoch == epoch,
            "session changed"
        );
        let pending = state
            .elicitations
            .get(request_id)
            .context("question expired")?;
        ensure!(
            pending.row_id == active.row_id
                && pending.agent_profile_id == active.agent_profile_id
                && pending.session_id == active.session_id
                && pending.epoch == active.epoch,
            "question belongs to another session"
        );
        let result = match action {
            "accept" => {
                let value = content.as_ref().context("answer is missing")?;
                pending.schema.validate_answer(value)?;
                json!({"action":"accept","content":value})
            }
            "decline" | "cancel" if content.is_none() => json!({"action":action}),
            _ => bail!("invalid question action"),
        };
        let peer = state.peer.clone().context("agent is not connected")?;
        let recorded = persist_event(
            &self.shared,
            &mut state,
            "elicitation_result",
            &json!({"id":request_id,"action":action}),
        );
        let pending = state
            .elicitations
            .remove(request_id)
            .context("question expired")?;
        if recorded.is_err() {
            state.phase = "offline";
            state.error = Some("質問の回答を保存できませんでした。".into());
        }
        announce(&self.shared, &state);
        if let Err(error) = recorded {
            drop(state);
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                cancel_rpc_requests(&peer, vec![PendingClientCancel::Form(pending.rpc_id)]),
            )
            .await;
            let _ = peer.close().await;
            return Err(error);
        }
        let delivered =
            tokio::time::timeout(Duration::from_secs(2), peer.respond(pending.rpc_id, result))
                .await;
        if matches!(delivered, Ok(Ok(()))) {
            return Ok(());
        }
        let _ = persist_event(
            &self.shared,
            &mut state,
            "elicitation_delivery_unknown",
            &json!({"id":request_id}),
        );
        let _ = take_pending_requests(&self.shared, &mut state, "Question delivery unknown");
        state.phase = "offline";
        state.error = Some(ElicitationDeliveryUnknown.to_string());
        announce(&self.shared, &state);
        drop(state);
        let _ = peer.close().await;
        Err(ElicitationDeliveryUnknown.into())
    }

    pub async fn cancel(&self, session_id: &str, epoch: &str) -> Result<()> {
        let state = self.shared.runtime.lock().await;
        let active = state.active.as_ref().context("no active session")?;
        ensure!(
            active.session_id == session_id && active.epoch == epoch,
            "session changed"
        );
        let turn = state.turn.clone().context("no running turn")?;
        let generation = state.generation;
        drop(state);
        begin_cancel(self.shared.clone(), generation, &turn, None).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        // Concurrent shutdown callers must wait for the same child to be
        // reaped, not return while another caller is still closing it.
        let _shutdown = self.shared.shutdown_lock.lock().await;
        let retry_peer = {
            let state = self.shared.runtime.lock().await;
            if !state.shutting_down {
                None
            } else if state.shutdown_process_unconfirmed {
                Some(state.peer.clone())
            } else if state.shutdown_close_unconfirmed {
                return Err(AgentSessionCloseUnconfirmed.into());
            } else {
                return Ok(());
            }
        };
        if let Some(peer) = retry_peer {
            let result = match peer {
                Some(peer) => peer
                    .close()
                    .await
                    .context(crate::acp::AcpProcessCleanupUnconfirmed),
                None if !self
                    .agent_cleanup_tracker
                    .load(std::sync::atomic::Ordering::Acquire) =>
                {
                    Ok(())
                }
                None => Err(crate::acp::AcpProcessCleanupUnconfirmed.into()),
            };
            let confirmed = result.is_ok()
                && !self
                    .agent_cleanup_tracker
                    .load(std::sync::atomic::Ordering::Acquire)
                && !self
                    .probe_cleanup_tracker
                    .load(std::sync::atomic::Ordering::Acquire);
            let mut state = self.shared.runtime.lock().await;
            state.shutdown_process_unconfirmed = !confirmed;
            if confirmed {
                state.peer = None;
            }
            let close_unconfirmed = state.shutdown_close_unconfirmed;
            announce(&self.shared, &state);
            drop(state);
            result?;
            ensure!(confirmed, crate::acp::AcpProcessCleanupUnconfirmed);
            if close_unconfirmed {
                return Err(AgentSessionCloseUnconfirmed.into());
            }
            return Ok(());
        }
        let (peer, requests, session_id, close_session, generation, reserved) = {
            let mut state = self.shared.runtime.lock().await;
            ensure!(!state.shutting_down, "application shutdown state changed");
            state.shutting_down = true;
            let requests = take_pending_requests(&self.shared, &mut state, "Application stopped");
            let generation = state.generation;
            let reserved = requests
                .as_ref()
                .map(|requests| reserve_responses(&mut state, generation, requests))
                .unwrap_or_default();
            let session_id = if state.turn.is_some() {
                state
                    .active
                    .as_ref()
                    .map(|active| active.session_id.clone())
            } else {
                None
            };
            if state.turn.is_some() {
                let _ = persist_event(
                    &self.shared,
                    &mut state,
                    "turn_error",
                    &json!({"message":"Application stopped; the result may be incomplete."}),
                );
            }
            // A switch already owns its session/close request. Interrupt that
            // transition and stop its child without sending another request.
            // Otherwise keep the reader on the same generation until the
            // close response so any preceding final updates are persisted.
            let can_finish_session = !matches!(state.phase, "offline" | "loading" | "closing")
                && state.active.is_some()
                && state.peer.as_ref().is_some_and(|peer| !peer.is_closed());
            let close_session = if can_finish_session && supports_session_close(&state) {
                state
                    .active
                    .as_ref()
                    .map(|active| active.session_id.clone())
            } else {
                None
            };
            if can_finish_session {
                state.phase = "closing";
            } else {
                state.generation += 1;
                state.phase = "offline";
            }
            state.turn = None;
            state.early = None;
            announce(&self.shared, &state);
            (
                state.peer.take(),
                requests,
                session_id,
                close_session,
                generation,
                reserved,
            )
        };
        let mut session_close_result = Ok(());
        let mut process_result = Ok(());
        let mut retry_peer = None;
        if let Some(peer) = peer {
            // A full or locked input pipe must not prevent application exit.
            // A timed-out write has an unknown delivery result and is not retried.
            let close_expected = close_session.is_some();
            session_close_result = match tokio::time::timeout(SESSION_CLOSE_TIMEOUT, async {
                if let Ok(ids) = requests {
                    cancel_rpc_requests(&peer, ids).await?;
                }
                if let Some(id) = session_id {
                    let _ = peer.notify("session/cancel", json!({"sessionId":id})).await;
                }
                if let Some(id) = close_session {
                    close_agent_session(&peer, &id).await?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await
            {
                Ok(result) => result,
                Err(_) if close_expected => Err(AgentSessionCloseUnconfirmed.into()),
                Err(_) => Ok(()),
            };
            process_result = peer
                .close()
                .await
                .context(crate::acp::AcpProcessCleanupUnconfirmed);
            if process_result.is_err() {
                retry_peer = Some(peer);
            }
        }
        // A capability probe can outlive its HTTP caller. Wait for the probe
        // permit so shutdown cannot release the store while it is starting or
        // stopping; an abandoned or timed-out probe remains unconfirmed.
        if !matches!(
            tokio::time::timeout(Duration::from_secs(12), self.shared.cli_probes.acquire()).await,
            Ok(Ok(_))
        ) {
            self.probe_cleanup_tracker
                .store(true, std::sync::atomic::Ordering::Release);
            process_result = Err(crate::acp::AcpProcessCleanupUnconfirmed.into());
        }
        // A failed supervisor handshake can leave no peer handle, yet still
        // leave a process whose cleanup could not be confirmed.
        if process_result.is_ok()
            && (self
                .agent_cleanup_tracker
                .load(std::sync::atomic::Ordering::Acquire)
                || self
                    .probe_cleanup_tracker
                    .load(std::sync::atomic::Ordering::Acquire))
        {
            process_result = Err(crate::acp::AcpProcessCleanupUnconfirmed.into());
        }
        let mut state = self.shared.runtime.lock().await;
        release_responses(&mut state, generation, &reserved);
        state.generation += 1;
        state.phase = "offline";
        state.shutdown_process_unconfirmed = process_result.is_err();
        state.peer = retry_peer;
        state.shutdown_close_unconfirmed = session_close_result.is_err();
        if session_close_result.is_err() {
            state.error = Some(AgentSessionCloseUnconfirmed.to_string());
        }
        announce(&self.shared, &state);
        drop(state);
        process_result?;
        session_close_result
    }
}

impl Drop for SessionEngine {
    fn drop(&mut self) {
        if let Ok(state) = self.shared.runtime.try_lock() {
            if let Some(peer) = &state.peer {
                peer.abort();
            }
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let shared = self.shared.clone();
            handle.spawn(async move {
                if let Some(peer) = &shared.runtime.lock().await.peer {
                    peer.abort();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    mod synthetic_history {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/synthetic_history.rs"
        ));
    }

    #[tokio::test]
    #[ignore = "synthetic performance measurement; run explicitly in release mode"]
    async fn synthetic_history_storage_measurement() -> Result<()> {
        let temp = tempdir()?;
        let data = temp.path().join("data");
        drop(Store::open(&data)?);
        synthetic_history::populate(&data.join(crate::store::DB_NAME), None)?;
        let engine = SessionEngine::new(Store::open(&data)?, "unused".into(), vec![]);

        let mut samples = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let mut misses_partial = 0;
        let mut misses_scanned = 0;
        for run in 0..=20 {
            let started = Instant::now();
            let page =
                engine.history_page_checked((1000, "bench", "session-1000"), None, None, 100)?;
            let page_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(page.records.len(), 100);

            let started = Instant::now();
            let metadata = engine
                .search_history("fixture conversation", false, false, None, 25)
                .await?;
            let metadata_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(metadata.hits.len(), 25);

            let started = Instant::now();
            let body = engine
                .search_history("body-fixture", true, false, None, 25)
                .await?;
            let body_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(body.hits.len(), 25);

            let started = Instant::now();
            let missing = engine
                .search_history("no-such-synthetic-term", true, false, None, 25)
                .await?;
            let missing_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert!(missing.hits.is_empty());
            if run > 0 {
                for (bucket, sample) in
                    samples
                        .iter_mut()
                        .zip([page_ms, metadata_ms, body_ms, missing_ms])
                {
                    bucket.push(sample);
                }
                misses_partial += usize::from(missing.partial);
                misses_scanned = missing.scanned_records;
            }
        }
        for (name, times) in [
            "history page 100",
            "metadata hit 25",
            "body hit 25",
            "body absent",
        ]
        .into_iter()
        .zip(&mut samples)
        {
            times.sort_by(f64::total_cmp);
            println!(
                "{name}: warm p50={:.2}ms p95={:.2}ms n={}",
                times[9],
                times[18],
                times.len()
            );
        }
        println!(
            "body absent: partial={misses_partial}/20, last scanned={misses_scanned}; backend only, warm cache, no HTTP or UI"
        );
        Ok(())
    }

    fn run_git(cwd: &Path, args: &[&str]) -> Result<()> {
        let mut command = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(key);
            }
        }
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let hook = format!("core.hooksPath={null}");
        let status = command
            .args(["-c", &hook, "-c", "core.fsmonitor=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null)
            .current_dir(cwd)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        ensure!(status.success(), "test Git command failed");
        Ok(())
    }

    async fn fixture_engine()
    -> Result<(tempfile::TempDir, SessionEngine, EngineSubscription, Value)> {
        fixture_engine_with_disconnect_grace(Duration::from_millis(80)).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lock_is_marked_before_both_cli_probe_and_agent_spawn() -> Result<()> {
        for probe in [true, false] {
            let temp = tempdir()?;
            let workspace = temp.path().join("project");
            std::fs::create_dir(&workspace)?;
            let data = temp.path().join("data");
            let store = Store::open(&data)?;
            store.add_workspace(&workspace)?;
            let path = data.join("instance.lock");
            let initial: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            assert_eq!(initial["agentProcessesPossible"], false);
            let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
            let remove = std::env::vars_os()
                .filter_map(|(key, _)| key.into_string().ok())
                .filter(|key| key.starts_with("FAKE_"))
                .collect();
            let engine =
                SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                    .with_removed_environment(remove)
                    .with_environment(vec![(
                        "FAKE_REQUIRE_AGENT_LOCK".into(),
                        path.clone().into_os_string(),
                    )]);
            if probe {
                engine.probe_cli(&workspace, OsStr::new("node")).await?;
            } else {
                let _subscription = engine.subscribe().await;
                engine
                    .open_new(&workspace, CopilotLaunch::default())
                    .await?;
                engine.shutdown().await?;
            }
            let marked: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            assert_eq!(marked["agentProcessesPossible"], true);
            drop(engine);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changed_pre_agent_lock_prevents_launch_and_keeps_state_offline() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        let lock = data.join("instance.lock");
        let marker = temp.path().join("agent-pid");
        std::fs::write(&lock, b"changed")?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_environment(vec![(
                    "FAKE_AGENT_PID_FILE".into(),
                    marker.clone().into_os_string(),
                )]);
        assert!(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["phase"], "offline");
        assert!(!marker.exists());
        drop(engine);
        assert_eq!(std::fs::read(&lock)?, b"changed");
        Ok(())
    }

    async fn setup_question_fixture(
        extra: Vec<(OsString, OsString)>,
    ) -> Result<(
        tempfile::TempDir,
        Arc<SessionEngine>,
        EngineSubscription,
        tokio::task::JoinHandle<Result<Value>>,
    )> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let short_timeout = extra
            .iter()
            .any(|(key, _)| key == "FAKE_REQUEST_SCOPED_SHORT_TIMEOUT");
        let mut engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_removed_environment(remove_env)
            .with_environment(extra);
        if short_timeout {
            Arc::get_mut(&mut engine.shared).unwrap().permission_timeout =
                Duration::from_millis(250);
        }
        let engine = Arc::new(engine);
        let subscription = engine.subscribe().await;
        let running = engine.clone();
        let task =
            tokio::spawn(
                async move { running.open_new(&workspace, CopilotLaunch::default()).await },
            );
        Ok((temp, engine, subscription, task))
    }

    async fn setup_questions(engine: &SessionEngine, count: usize) -> Result<Vec<Value>> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = engine.snapshot().await;
                if let Some(questions) = snapshot["setupElicitations"].as_array()
                    && questions.len() == count
                {
                    break questions.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("setup questions did not arrive")
    }

    #[tokio::test]
    async fn setup_questions_are_bound_to_the_live_parent_and_answered_once() -> Result<()> {
        for stage in ["initialize", "session-new"] {
            let (temp, engine, _subscription, task) = setup_question_fixture(vec![
                ("FAKE_REQUEST_SCOPED_FORM".into(), stage.into()),
                ("FAKE_REQUEST_SCOPED_FIELDS".into(), "1".into()),
                ("FAKE_REQUEST_SCOPED_TWO".into(), "1".into()),
            ])
            .await?;
            let questions = setup_questions(&engine, 2).await?;
            let first = questions
                .iter()
                .find(|item| item["message"] == "synthetic setup question")
                .unwrap();
            let second = questions
                .iter()
                .find(|item| item["message"] == "second synthetic setup question")
                .unwrap();
            assert_eq!(first["agent"], "node");
            assert_eq!(
                first["operation"],
                if stage == "initialize" {
                    "初期化"
                } else {
                    "会話開始"
                }
            );
            assert!(first.get("requestId").is_none());
            let first_id = first["id"].as_str().unwrap();
            let second_id = second["id"].as_str().unwrap();
            assert!(
                engine
                    .answer_setup_elicitation(first_id, "accept", Some(json!({})))
                    .await
                    .is_err()
            );
            assert!(
                engine
                    .answer_setup_elicitation(first_id, "decline", Some(json!({})))
                    .await
                    .is_err()
            );
            let (one, duplicate) = tokio::join!(
                engine.answer_setup_elicitation(
                    first_id,
                    "accept",
                    Some(json!({"answer":"private-synthetic-answer"}))
                ),
                engine.answer_setup_elicitation(first_id, "cancel", None),
            );
            assert_ne!(one.is_ok(), duplicate.is_ok());
            engine
                .answer_setup_elicitation(second_id, "decline", None)
                .await?;
            tokio::time::timeout(Duration::from_secs(5), task).await???;
            assert!(
                engine
                    .answer_setup_elicitation(second_id, "cancel", None)
                    .await
                    .is_err()
            );
            assert!(
                engine.snapshot().await["setupElicitations"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            let row = engine.snapshot().await["active"]["rowId"].as_i64().unwrap();
            let history = engine
                .shared
                .store
                .lock()
                .unwrap()
                .history_page(row, None, 100)?;
            assert!(!serde_json::to_string(&history)?.contains("private-synthetic-answer"));
            engine.shutdown().await?;
            drop(temp);
        }
        Ok(())
    }

    #[tokio::test]
    async fn setup_questions_cancel_on_disconnect_or_invalid_parent() -> Result<()> {
        let disconnect_result_dir = tempdir()?;
        let disconnect_result = disconnect_result_dir.path().join("answers.json");
        let (temp, engine, subscription, task) = setup_question_fixture(vec![
            ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
            (
                "FAKE_REQUEST_SCOPED_RESULT_FILE".into(),
                disconnect_result.clone().into_os_string(),
            ),
        ])
        .await?;
        let question = setup_questions(&engine, 1).await?.remove(0);
        drop(subscription);
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(disconnect_result)?)?,
            json!([{"action":"cancel"}])
        );
        assert!(
            engine
                .answer_setup_elicitation(
                    question["id"].as_str().unwrap(),
                    "accept",
                    Some(json!({}))
                )
                .await
                .is_err()
        );
        assert!(
            engine.snapshot().await["setupElicitations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        engine.shutdown().await?;
        drop(temp);

        let result_dir = tempdir()?;
        let result_path = result_dir.path().join("answers.json");
        let (_temp, engine, _subscription, task) = setup_question_fixture(vec![
            ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
            ("FAKE_REQUEST_SCOPED_FORGED".into(), "1".into()),
            (
                "FAKE_REQUEST_SCOPED_RESULT_FILE".into(),
                result_path.clone().into_os_string(),
            ),
        ])
        .await?;
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        let results: Value = serde_json::from_slice(&std::fs::read(result_path)?)?;
        assert_eq!(results, json!([{"action":"cancel"}]));
        assert!(
            engine.snapshot().await["setupElicitations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn setup_questions_expire_on_timeout_and_agent_cancellation() -> Result<()> {
        for variable in [
            "FAKE_REQUEST_SCOPED_SHORT_TIMEOUT",
            "FAKE_REQUEST_SCOPED_AGENT_CANCEL",
        ] {
            let result_dir = tempdir()?;
            let result_path = result_dir.path().join("answers.json");
            let (_temp, engine, _subscription, task) = setup_question_fixture(vec![
                ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
                (variable.into(), "1".into()),
                (
                    "FAKE_REQUEST_SCOPED_RESULT_FILE".into(),
                    result_path.clone().into_os_string(),
                ),
            ])
            .await?;
            if variable == "FAKE_REQUEST_SCOPED_SHORT_TIMEOUT" {
                setup_questions(&engine, 1).await?;
            }
            tokio::time::timeout(Duration::from_secs(5), task).await???;
            let results: Value = serde_json::from_slice(&std::fs::read(result_path)?)?;
            assert_eq!(results, json!([{"action":"cancel"}]));
            assert!(
                engine.snapshot().await["setupElicitations"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn setup_question_is_removed_if_the_parent_finishes_first() -> Result<()> {
        let (_temp, engine, mut subscription, task) = setup_question_fixture(vec![
            ("FAKE_REQUEST_SCOPED_FORM".into(), "initialize".into()),
            ("FAKE_REQUEST_SCOPED_EARLY_COMPLETE".into(), "1".into()),
        ])
        .await?;
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if engine.snapshot().await["setupElicitations"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        while let Ok(event) = subscription.receiver.try_recv() {
            let data = &event["data"];
            if data["setupElicitations"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                assert_eq!(data["phase"], "loading");
                assert!(data["active"].is_null());
            }
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn setup_question_is_cancelled_during_shutdown() -> Result<()> {
        let (_temp, engine, _subscription, task) =
            setup_question_fixture(vec![("FAKE_REQUEST_SCOPED_FORM".into(), "1".into())]).await?;
        let question = setup_questions(&engine, 1).await?.remove(0);
        engine.shutdown().await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await?;
        assert!(
            engine
                .answer_setup_elicitation(question["id"].as_str().unwrap(), "cancel", None)
                .await
                .is_err()
        );
        assert!(
            engine.snapshot().await["setupElicitations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn setup_question_rejects_accept_if_workspace_was_replaced() -> Result<()> {
        let result_dir = tempdir()?;
        let result_path = result_dir.path().join("answers.json");
        let (temp, engine, _subscription, task) = setup_question_fixture(vec![
            ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
            (
                "FAKE_REQUEST_SCOPED_RESULT_FILE".into(),
                result_path.clone().into_os_string(),
            ),
        ])
        .await?;
        let question = setup_questions(&engine, 1).await?.remove(0);
        let workspace = temp.path().join("project");
        std::fs::rename(&workspace, temp.path().join("original-project"))?;
        std::fs::create_dir(&workspace)?;
        let id = question["id"].as_str().unwrap();
        let answer_error = engine
            .answer_setup_elicitation(id, "accept", Some(json!({})))
            .await
            .unwrap_err();
        assert!(
            answer_error
                .downcast_ref::<QuestionWorkspaceChanged>()
                .is_some()
        );
        // The server sent a cancellation, not the answer, and resolves once.
        assert!(
            engine
                .answer_setup_elicitation(id, "cancel", None)
                .await
                .is_err()
        );
        let open_error = tokio::time::timeout(Duration::from_secs(5), task)
            .await??
            .unwrap_err();
        assert!(
            open_error
                .downcast_ref::<QuestionWorkspaceChanged>()
                .is_some()
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(result_path)?)?,
            json!([{"action":"cancel"}])
        );
        assert!(
            engine.snapshot().await["error"]
                .as_str()
                .unwrap_or_default()
                .contains("作業場所のフォルダーが変更")
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn setup_question_response_timeout_closes_peer_without_retry() -> Result<()> {
        let (_temp, engine, _subscription, task) =
            setup_question_fixture(vec![("FAKE_REQUEST_SCOPED_FORM".into(), "1".into())]).await?;
        let question = setup_questions(&engine, 1).await?.remove(0);
        let id = question["id"].as_str().unwrap().to_owned();
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let writer = peer.lock_writer_for_test().await;
        let answering = engine.clone();
        let id_for_answer = id.clone();
        let answer = tokio::spawn(async move {
            answering
                .answer_setup_elicitation(&id_for_answer, "accept", Some(json!({})))
                .await
        });
        tokio::time::sleep(Duration::from_millis(2200)).await;
        drop(writer);
        let error = tokio::time::timeout(Duration::from_secs(5), answer)
            .await??
            .unwrap_err();
        assert!(error.downcast_ref::<ElicitationDeliveryUnknown>().is_some());
        assert!(
            engine
                .answer_setup_elicitation(&id, "accept", Some(json!({})))
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await??
                .is_err()
        );
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["phase"], "offline");
        assert!(snapshot["setupElicitations"].as_array().unwrap().is_empty());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn reused_peer_setup_question_requires_the_new_live_parent() -> Result<()> {
        for stale in [false, true] {
            let result_dir = tempdir()?;
            let result_path = result_dir.path().join("answers.json");
            let mut environment = vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
                ("FAKE_REQUEST_SCOPED_SECOND_ONLY".into(), "1".into()),
                (
                    "FAKE_REQUEST_SCOPED_RESULT_FILE".into(),
                    result_path.clone().into_os_string(),
                ),
            ];
            if stale {
                environment.push(("FAKE_REQUEST_SCOPED_STALE".into(), "1".into()));
            }
            let (temp, engine, _subscription, first) =
                fixture_engine_with_environment(Duration::from_millis(80), environment).await?;
            let transport = {
                let state = engine.shared.runtime.lock().await;
                ensure!(
                    state.peer_launch_identity.is_some(),
                    "test launch could not be identified"
                );
                state.transport_id
            };
            let target = SessionTarget {
                session_id: first["sessionId"].as_str().unwrap().to_owned(),
                epoch: first["epoch"].as_str().unwrap().to_owned(),
            };
            let workspace = temp.path().join("project");
            let engine = Arc::new(engine);
            let opening = engine.clone();
            let task = tokio::spawn(async move {
                opening
                    .open_new_checked(&workspace, CopilotLaunch::default(), Some(&target))
                    .await
            });
            if !stale {
                let question = setup_questions(&engine, 1).await?.remove(0);
                let state = engine.shared.runtime.lock().await;
                assert_eq!(state.transport_id, transport);
                assert!(state.peer_reused);
                drop(state);
                engine
                    .answer_setup_elicitation(
                        question["id"].as_str().unwrap(),
                        "accept",
                        Some(json!({})),
                    )
                    .await?;
            }
            tokio::time::timeout(Duration::from_secs(5), task).await???;
            let results: Value = serde_json::from_slice(&std::fs::read(result_path)?)?;
            assert_eq!(
                results,
                if stale {
                    json!([{"action":"cancel"}])
                } else {
                    json!([{"action":"accept","content":{}}])
                }
            );
            let state = engine.shared.runtime.lock().await;
            assert_eq!(state.transport_id, transport);
            assert!(state.peer_reuse_blocked);
            assert!(state.setup_elicitations.is_empty());
            drop(state);
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn discovery_question_requires_the_live_list_request_and_workspace() -> Result<()> {
        let (_temp, engine, _subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_REQUEST_SCOPED_LIST".into(), "1".into())],
        )
        .await?;
        let target: SessionTarget = serde_json::from_value(first)?;
        let workspace = engine.workspaces()?[0].clone();
        let engine = Arc::new(engine);
        let listing = engine.clone();
        let task =
            tokio::spawn(
                async move { listing.discover_sessions(&target, workspace.0, None).await },
            );
        let question = setup_questions(&engine, 1).await?.remove(0);
        assert_eq!(question["operation"], "既存会話の検索");
        assert_eq!(
            question["workspace"],
            engine.snapshot().await["active"]["cwd"]
        );
        assert_eq!(engine.snapshot().await["phase"], "listing");
        let id = question["id"].as_str().unwrap();
        engine
            .answer_setup_elicitation(id, "accept", Some(json!({})))
            .await?;
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        assert!(
            engine
                .answer_setup_elicitation(id, "cancel", None)
                .await
                .is_err()
        );
        assert!(
            engine.snapshot().await["setupElicitations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(engine.shared.runtime.lock().await.peer_reuse_blocked);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_question_reports_a_replaced_workspace() -> Result<()> {
        let (temp, engine, _subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_REQUEST_SCOPED_LIST".into(), "1".into())],
        )
        .await?;
        let target: SessionTarget = serde_json::from_value(first)?;
        let workspace_id = engine.workspaces()?[0].0;
        let engine = Arc::new(engine);
        let listing = engine.clone();
        let task =
            tokio::spawn(
                async move { listing.discover_sessions(&target, workspace_id, None).await },
            );
        let question = setup_questions(&engine, 1).await?.remove(0);
        let workspace = temp.path().join("project");
        std::fs::rename(&workspace, temp.path().join("original-project"))?;
        std::fs::create_dir(&workspace)?;
        let error = engine
            .answer_setup_elicitation(question["id"].as_str().unwrap(), "accept", Some(json!({})))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<QuestionWorkspaceChanged>().is_some());
        let error = tokio::time::timeout(Duration::from_secs(5), task)
            .await??
            .err()
            .context("discovery unexpectedly succeeded")?;
        assert!(error.downcast_ref::<QuestionWorkspaceChanged>().is_some());
        assert_eq!(
            engine.snapshot().await["error"],
            QuestionWorkspaceChanged::MESSAGE
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn unconfirmed_cleanup_overrides_the_question_workspace_warning() -> Result<()> {
        let temp = tempdir()?;
        let engine = SessionEngine::new(
            Store::open(&temp.path().join("data"))?,
            "unused".into(),
            vec![],
        );
        {
            let mut state = engine.shared.runtime.lock().await;
            state.error = Some(QuestionWorkspaceChanged::MESSAGE.into());
            state.question_workspace_changed = true;
        }
        let error = anyhow::Error::new(crate::acp::AcpProcessCleanupUnconfirmed);
        engine.failed_with_error(0, Some(&error)).await;
        assert_eq!(
            engine.snapshot().await["error"],
            crate::acp::AcpProcessCleanupUnconfirmed.to_string()
        );
        engine.shutdown().await?;
        Ok(())
    }

    async fn fixture_engine_with_disconnect_grace(
        disconnect_grace: Duration,
    ) -> Result<(tempfile::TempDir, SessionEngine, EngineSubscription, Value)> {
        fixture_engine_with_environment(disconnect_grace, vec![]).await
    }

    async fn fixture_engine_with_environment(
        disconnect_grace: Duration,
        environment: Vec<(OsString, OsString)>,
    ) -> Result<(tempfile::TempDir, SessionEngine, EngineSubscription, Value)> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let mut engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(environment)
                .with_test_timeouts();
        Arc::get_mut(&mut engine.shared).unwrap().disconnect_grace = disconnect_grace;
        let subscription = engine.subscribe().await;
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        Ok((temp, engine, subscription, target))
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit synthetic preview supervisor diagnosis"]
    async fn synthetic_new_session_after_tool_with_preview_supervisor() -> Result<()> {
        let supervisor = std::env::var_os("ACP_TEST_SUPERVISOR")
            .map(PathBuf::from)
            .context("preview supervisor is required")?;
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_environment(vec![(
                "FAKE_SESSION_FILE".into(),
                temp.path().join("sessions.json").into_os_string(),
            )])
            .with_supervisor(Some(supervisor));
        let _subscription = engine.subscribe().await;
        let launch = || CopilotLaunch {
            context: Some("inherit".into()),
            ..Default::default()
        };
        let first = engine.open_new_checked(&workspace, launch(), None).await?;
        let target = SessionTarget {
            session_id: first["sessionId"]
                .as_str()
                .context("session unavailable")?
                .to_owned(),
            epoch: first["epoch"]
                .as_str()
                .context("epoch unavailable")?
                .to_owned(),
        };
        engine
            .submit_once(
                first["sessionId"].as_str().context("session unavailable")?,
                first["epoch"].as_str().context("epoch unavailable")?,
                "no-permission synthetic replay test",
                None,
                &Uuid::new_v4().to_string(),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while engine.snapshot().await["phase"] != "idle" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        engine
            .open_new_checked(&workspace, launch(), Some(&target))
            .await?;
        ensure!(
            engine.sessions()?.len() == 2,
            "second synthetic session unavailable"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn switching_waits_for_final_old_events_before_starting_the_next_session() -> Result<()> {
        let (temp, engine, _subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_EOF_FINAL_UPDATE".into(), "1".into())],
        )
        .await?;
        let old_row = engine.snapshot().await["active"]["rowId"]
            .as_i64()
            .context("missing row")?;
        let target = SessionTarget {
            session_id: first["sessionId"]
                .as_str()
                .context("missing session")?
                .to_owned(),
            epoch: first["epoch"].as_str().context("missing epoch")?.to_owned(),
        };
        // Hold the old reader's completion while allowing its final notification
        // to be delivered. The next session must not start until release.
        let (release, reader) = watch::channel(false);
        engine.shared.runtime.lock().await.peer_events_done = Some(reader);
        let engine = Arc::new(engine);
        let switching_engine = engine.clone();
        let workspace = temp.path().join("project");
        let switching = tokio::spawn(async move {
            switching_engine
                .open_new_checked(&workspace, CopilotLaunch::default(), Some(&target))
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let history = engine
                    .shared
                    .store
                    .lock()
                    .unwrap()
                    .history_page(old_row, None, 100)
                    .unwrap();
                if history
                    .records
                    .iter()
                    .filter_map(|record| record.payload.as_ref())
                    .any(|event| {
                        event.pointer("/data/content/text").and_then(Value::as_str)
                            == Some("synthetic final EOF notification")
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !switching.is_finished(),
            "new session started before the previous reader finished"
        );
        assert_eq!(engine.snapshot().await["phase"], "closing");
        release.send(true)?;
        let opened = switching.await??;
        assert_ne!(opened["sessionId"], first["sessionId"]);
        let new_row = engine.snapshot().await["active"]["rowId"]
            .as_i64()
            .context("missing new row")?;
        let new_history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(new_row, None, 100)?;
        assert!(!serde_json::to_string(&new_history)?.contains("synthetic final EOF notification"));
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn switching_refuses_to_start_if_old_event_drain_cannot_be_confirmed() -> Result<()> {
        let (temp, engine, _subscription, first) = fixture_engine().await?;
        let (sender, reader) = watch::channel(false);
        drop(sender);
        engine.shared.runtime.lock().await.peer_events_done = Some(reader);
        let target = SessionTarget {
            session_id: first["sessionId"]
                .as_str()
                .context("missing session")?
                .to_owned(),
            epoch: first["epoch"].as_str().context("missing epoch")?.to_owned(),
        };
        let error = engine
            .open_new_checked(
                &temp.path().join("project"),
                CopilotLaunch::default(),
                Some(&target),
            )
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<AgentEventDrainUnconfirmed>().is_some());
        assert_eq!(engine.sessions()?.len(), 1);
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["phase"], "offline");
        assert_eq!(snapshot["active"]["sessionId"], first["sessionId"]);
        engine.shutdown().await?;
        Ok(())
    }

    fn absolute_test_path() -> Result<OsString> {
        let path = std::env::var_os("PATH").context("test PATH unavailable")?;
        let directories = std::env::split_paths(&path).filter(|part| part.is_absolute());
        Ok(std::env::join_paths(directories)?)
    }

    async fn wait_for_permission(subscription: &mut EngineSubscription) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if let Some(permission) = event["data"]["permissions"]
                    .as_array()
                    .and_then(|p| p.first())
                {
                    return Ok::<Value, anyhow::Error>(permission.clone());
                }
            }
        })
        .await?
    }

    async fn wait_for_elicitation(subscription: &mut EngineSubscription) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if let Some(question) = event["data"]["elicitations"]
                    .as_array()
                    .and_then(|p| p.first())
                {
                    return Ok::<Value, anyhow::Error>(question.clone());
                }
            }
        })
        .await?
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_answers_cannot_cross_a_session_switch() -> Result<()> {
        let (temp, engine, mut subscription, opened) = fixture_engine_with_environment(
            Duration::from_secs(1),
            vec![("FAKE_AGENT_NAME".into(), "Copilot".into())],
        )
        .await?;
        let first = SessionTarget {
            session_id: opened["sessionId"]
                .as_str()
                .context("missing session")?
                .into(),
            epoch: opened["epoch"].as_str().context("missing epoch")?.into(),
        };
        engine
            .submit(
                &first.session_id,
                &first.epoch,
                "/question question-fixture",
            )
            .await?;
        let question = wait_for_elicitation(&mut subscription).await?;
        assert_eq!(question["followUp"], true);
        let id = question["id"].as_str().context("missing question ID")?;
        assert!(
            engine
                .answer_elicitation(
                    &first.session_id,
                    &first.epoch,
                    id,
                    "accept",
                    Some(json!({"choice":"green","note":"fixture"}))
                )
                .await
                .is_err()
        );
        let second = engine
            .open_new_checked(
                &temp.path().join("project"),
                CopilotLaunch::default(),
                Some(&first),
            )
            .await?;
        let second_id = second["sessionId"]
            .as_str()
            .context("missing second session")?;
        let second_epoch = second["epoch"].as_str().context("missing second epoch")?;
        assert_ne!(first.session_id, second_id);
        let answer = json!({"choice":"blue","note":"fixture"});
        for (session, epoch) in [
            (first.session_id.as_str(), first.epoch.as_str()),
            (second_id, second_epoch),
        ] {
            assert!(
                engine
                    .answer_elicitation(session, epoch, id, "accept", Some(answer.clone()))
                    .await
                    .is_err()
            );
        }
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["elicitations"], json!([]));
        assert_eq!(snapshot["phase"], "idle");
        assert_eq!(snapshot["active"]["lastOutcome"], Value::Null);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn invalid_follow_up_keeps_the_completed_turn_and_records_a_notice() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine_with_environment(
            Duration::from_secs(1),
            vec![("FAKE_AGENT_NAME".into(), "Copilot".into())],
        )
        .await?;
        engine
            .submit(
                target["sessionId"].as_str().context("missing session")?,
                target["epoch"].as_str().context("missing epoch")?,
                "/question question-invalid-fixture",
            )
            .await?;
        wait_idle(&engine).await?;
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["elicitations"], json!([]));
        assert_eq!(snapshot["active"]["lastOutcome"], "completed");
        let row = snapshot["active"]["rowId"]
            .as_i64()
            .context("missing row")?;
        let history = engine.history_page(row, None, None, 100)?;
        let terminal = history
            .records
            .iter()
            .filter_map(|item| item.payload.as_ref())
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("turn_end" | "follow_up_unavailable")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(terminal.len(), 2);
        assert_eq!(terminal[0]["type"], "turn_end");
        assert_eq!(terminal[1]["type"], "follow_up_unavailable");
        assert_eq!(terminal[0]["turn"], terminal[1]["turn"]);
        assert_eq!(terminal[1]["data"], json!({}));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn initializes_with_form_capability_but_not_url_capability() -> Result<()> {
        let (_temp, engine, _subscription, _target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_REQUIRE_FORM".into(), "1".into())],
        )
        .await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn form_answers_require_the_live_target_and_valid_schema_without_persisting_contents()
    -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "elicitation-test").await?;
        let question = wait_for_elicitation(&mut subscription).await?;
        assert_eq!(question["sessionId"], session);
        assert_eq!(question["epoch"], epoch);
        assert_eq!(question["toolCallId"], "synthetic-tool");
        let id = question["id"].as_str().unwrap();
        let answer = json!({"answer":"private-answer-sentinel","enabled":false});
        assert!(
            engine
                .answer_elicitation(session, "wrong", id, "accept", Some(answer.clone()))
                .await
                .is_err()
        );
        assert!(
            engine
                .answer_elicitation(session, epoch, id, "accept", Some(json!({"answer":"bad"})))
                .await
                .is_err()
        );
        assert!(
            engine
                .answer_elicitation(session, epoch, id, "decline", Some(answer.clone()))
                .await
                .is_err()
        );
        engine
            .answer_elicitation(session, epoch, id, "accept", Some(answer))
            .await?;
        assert!(
            engine
                .answer_elicitation(session, epoch, id, "cancel", None)
                .await
                .is_err()
        );
        wait_idle(&engine).await?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let events = history
            .records
            .iter()
            .filter_map(|item| item.payload.as_ref())
            .collect::<Vec<_>>();
        let contents = serde_json::to_string(&events)?;
        assert!(contents.contains("FORM:accept:true"));
        assert!(!contents.contains("private-answer-sentinel"));
        assert!(!contents.contains("synthetic question text"));
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "elicitation_result"
                    && event["data"]["action"] == "accept")
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn form_reject_cancel_agent_cancellation_and_timeout_are_distinct() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        for action in ["decline", "cancel"] {
            let mut subscription = engine.subscribe().await;
            engine.submit(session, epoch, "elicitation-test").await?;
            let question = wait_for_elicitation(&mut subscription).await?;
            engine
                .answer_elicitation(
                    session,
                    epoch,
                    question["id"].as_str().unwrap(),
                    action,
                    None,
                )
                .await?;
            wait_idle(&engine).await?;
        }
        let mut subscription = engine.subscribe().await;
        engine
            .submit(session, epoch, "elicitation-test-agent-cancel")
            .await?;
        let cancelled = wait_for_elicitation(&mut subscription).await?;
        wait_idle(&engine).await?;
        assert!(
            engine
                .answer_elicitation(
                    session,
                    epoch,
                    cancelled["id"].as_str().unwrap(),
                    "decline",
                    None
                )
                .await
                .is_err()
        );
        let mut subscription = engine.subscribe().await;
        engine
            .submit(session, epoch, "elicitation-test-timeout")
            .await?;
        let expired = wait_for_elicitation(&mut subscription).await?;
        wait_idle(&engine).await?;
        assert!(
            engine
                .answer_elicitation(
                    session,
                    epoch,
                    expired["id"].as_str().unwrap(),
                    "cancel",
                    None
                )
                .await
                .is_err()
        );
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let text = serde_json::to_string(
            &history
                .records
                .iter()
                .filter_map(|r| r.payload.as_ref())
                .collect::<Vec<_>>(),
        )?;
        assert!(text.contains("FORM:decline:false"));
        assert!(text.contains("FORM:cancel:false"));
        assert!(text.contains("Agent cancelled"));
        assert!(text.contains("Question timeout"));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn unsupported_or_foreign_forms_are_cancelled_and_user_is_notified() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        for text in ["elicitation-test-unsupported", "elicitation-test-foreign"] {
            engine.submit(session, epoch, text).await?;
            wait_idle(&engine).await?;
            let state = engine.snapshot().await;
            assert_eq!(state["elicitations"], json!([]));
            assert!(
                state["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("質問"))
            );
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_one_tab_can_answer_a_form_and_stop_cancels_an_unanswered_form() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "elicitation-test").await?;
        let question = wait_for_elicitation(&mut subscription).await?;
        let id = question["id"].as_str().unwrap();
        let (first, second) = tokio::join!(
            engine.answer_elicitation(session, epoch, id, "decline", None),
            engine.answer_elicitation(session, epoch, id, "cancel", None),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        wait_idle(&engine).await?;
        let mut subscription = engine.subscribe().await;
        engine.submit(session, epoch, "elicitation-test").await?;
        let question = wait_for_elicitation(&mut subscription).await?;
        engine.cancel(session, epoch).await?;
        wait_idle(&engine).await?;
        assert!(
            engine
                .answer_elicitation(
                    session,
                    epoch,
                    question["id"].as_str().unwrap(),
                    "decline",
                    None
                )
                .await
                .is_err()
        );
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let text = serde_json::to_string(
            &history
                .records
                .iter()
                .filter_map(|r| r.payload.as_ref())
                .collect::<Vec<_>>(),
        )?;
        assert!(text.contains("Turn stopped"));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn unanswered_forms_are_cancelled_on_disconnect_or_turn_end() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "elicitation-test").await?;
        let question = wait_for_elicitation(&mut subscription).await?;
        drop(subscription);
        wait_idle(&engine).await?;
        assert!(
            engine
                .answer_elicitation(
                    session,
                    epoch,
                    question["id"].as_str().unwrap(),
                    "decline",
                    None
                )
                .await
                .is_err()
        );
        let _subscription = engine.subscribe().await;
        engine
            .submit(session, epoch, "elicitation-test-end-early")
            .await?;
        wait_idle(&engine).await?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let text = serde_json::to_string(
            &history
                .records
                .iter()
                .filter_map(|r| r.payload.as_ref())
                .collect::<Vec<_>>(),
        )?;
        assert!(text.contains("Browser disconnected"));
        assert!(text.contains("Turn ended"));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_form_rpc_id_during_blocked_cancellation_closes_the_peer() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine
            .submit(session, epoch, "elicitation-test-duplicate-id")
            .await?;
        let _question = wait_for_elicitation(&mut subscription).await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let writer = peer.lock_writer_for_test().await;
        drop(subscription);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !peer.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        drop(writer);
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.snapshot().await["phase"] != "offline" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn multiple_forms_and_their_notifications_resolve_independently() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine
            .submit(session, epoch, "elicitation-test-two")
            .await?;
        let questions = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = engine.snapshot().await;
                if snapshot["elicitations"]
                    .as_array()
                    .is_some_and(|items| items.len() == 2)
                {
                    break snapshot["elicitations"].as_array().unwrap().clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let first = questions[0]["id"].as_str().unwrap();
        let second = questions[1]["id"].as_str().unwrap();
        let page = engine.notifications(None, 10)?;
        assert_eq!(
            page.notifications
                .iter()
                .filter(|n| n.kind == "question" && !n.resolved)
                .count(),
            2
        );
        engine
            .answer_elicitation(session, epoch, first, "decline", None)
            .await?;
        assert_eq!(
            engine.snapshot().await["elicitations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            engine
                .notifications(None, 10)?
                .notifications
                .iter()
                .filter(|n| n.kind == "question" && !n.resolved)
                .count(),
            1
        );
        engine
            .answer_elicitation(session, epoch, second, "cancel", None)
            .await?;
        wait_idle(&engine).await?;
        assert_eq!(
            engine
                .notifications(None, 10)?
                .notifications
                .iter()
                .filter(|n| n.kind == "question" && n.resolved)
                .count(),
            2
        );
        engine.shutdown().await?;
        Ok(())
    }

    async fn wait_idle(engine: &SessionEngine) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if engine.snapshot().await["phase"] == "idle" {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn active_plan_survives_state_updates_and_resets_for_a_new_turn() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "/plan no-permission").await?;
        wait_idle(&engine).await?;
        let snapshot = engine.snapshot().await;
        let plan = snapshot["active"]["plan"].as_array().unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0]["content"], "Inspect");
        assert_eq!(plan[1]["content"], "Implement");
        assert_eq!(snapshot["active"]["planInvalid"], false);
        let reconnect = engine.subscribe().await;
        assert_eq!(
            reconnect.snapshot["active"]["plan"],
            snapshot["active"]["plan"]
        );
        drop(reconnect);

        engine
            .submit(session, epoch, "invalid-plan-test no-permission")
            .await?;
        wait_idle(&engine).await?;
        let invalid = engine.snapshot().await;
        assert!(invalid["active"]["plan"].is_null());
        assert_eq!(invalid["active"]["planInvalid"], true);

        engine
            .submit(session, epoch, "no-permission next turn")
            .await?;
        wait_idle(&engine).await?;
        let cleared = engine.snapshot().await;
        assert!(cleared["active"]["plan"].is_null());
        assert_eq!(cleared["active"]["planInvalid"], false);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn offered_rejection_is_sent_as_selected_option_not_cancellation() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "synthetic approval").await?;
        let permission = wait_for_permission(&mut subscription).await?;
        engine
            .answer_permission(
                session,
                epoch,
                permission["id"].as_str().unwrap(),
                Some("reject-once"),
            )
            .await?;
        wait_idle(&engine).await?;
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if event["event"] == "record" && event["data"]["type"] == "permission_result" {
                    return Ok::<Value, anyhow::Error>(event["data"]["data"]["outcome"].clone());
                }
            }
        })
        .await??;
        assert_eq!(
            outcome,
            json!({"outcome":"selected", "optionId":"reject-once"})
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn connection_snapshot_tracks_initialization_and_peer_failure() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        assert_eq!(subscription.snapshot["connected"], false);
        let mut saw_loading = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                match event["data"]["phase"].as_str() {
                    Some("loading") => {
                        assert_eq!(event["data"]["connected"], false);
                        saw_loading = true;
                    }
                    Some("idle") => {
                        assert_eq!(event["data"]["connected"], true);
                        return Ok::<(), anyhow::Error>(());
                    }
                    _ => {}
                }
            }
        })
        .await??;
        assert!(saw_loading);
        assert_eq!(engine.snapshot().await["connected"], true);

        engine
            .submit(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                "crash-peer",
            )
            .await?;
        {
            let runtime = engine.shared.runtime.lock().await;
            tokio::time::timeout(Duration::from_secs(3), async {
                while !runtime.peer.as_ref().unwrap().is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            assert_eq!(state_snapshot(&runtime)["connected"], false);
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if event["data"]["phase"] == "offline" {
                    assert_eq!(event["data"]["connected"], false);
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;
        assert_eq!(engine.snapshot().await["connected"], false);
        engine.shutdown().await?;
        assert_eq!(engine.snapshot().await["connected"], false);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_peer_message_reports_safe_reason_and_unknown_turn() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        wait_idle(&engine).await?;
        engine
            .submit(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                "invalid-peer",
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = engine.shared.runtime.lock().await;
                if state.phase == "offline" && state.turn.is_none() {
                    let error = state.error.as_deref().unwrap();
                    assert!(error.contains("invalid ACP message"), "{error}");
                    assert!(error.contains("outcome is unknown"), "{error}");
                    assert!(!error.contains("synthetic-"), "{error}");
                    return;
                }
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn close_event_preserves_an_existing_offline_error() -> Result<()> {
        let (_temp, engine, _subscription, _target) = fixture_engine().await?;
        wait_idle(&engine).await?;
        let generation = {
            let mut state = engine.shared.runtime.lock().await;
            state.phase = "offline";
            state.error = Some("Specific storage failure".into());
            state.generation
        };
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender
            .send(AcpEvent::Closed {
                reason: AcpCloseReason::Connection,
            })
            .await?;
        read_events(
            Arc::downgrade(&engine.shared),
            generation,
            Weak::new(),
            receiver,
        )
        .await;
        assert_eq!(engine.snapshot().await["error"], "Specific storage failure");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn oversized_early_notifications_stop_loading_without_silent_truncation() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_TOO_MANY_EARLY"),
                    OsString::from("1"),
                )]);
        let _subscription = engine.subscribe().await;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(20),
                engine.open_new(&workspace, CopilotLaunch::default())
            )
            .await?
            .is_err()
        );
        let runtime = engine.shared.runtime.lock().await;
        assert_eq!(runtime.phase, "offline");
        assert!(
            runtime
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("上限")
        );
        assert!(runtime.early.is_none());
        drop(runtime);
        assert!(engine.sessions()?.is_empty());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn large_early_streams_are_ordered_and_replay_does_not_duplicate_local_history()
    -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    (
                        "FAKE_SESSION_FILE".into(),
                        temp.path().join("fake-sessions.json").into_os_string(),
                    ),
                    ("FAKE_EARLY_COUNT".into(), "550".into()),
                    ("FAKE_LOAD_EARLY_COUNT".into(), "700".into()),
                ]),
        );
        let _subscription = engine.subscribe().await;
        let opened = tokio::time::timeout(
            Duration::from_secs(30),
            engine.open_new(&workspace, CopilotLaunch::default()),
        )
        .await??;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let read_chunks = || -> Result<Vec<String>> {
            let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
            let mut statement = db.prepare("SELECT json_extract(payload,'$.data.content.text') FROM events WHERE session_id=?1 AND kind='update' AND json_extract(payload,'$.data.content.text') LIKE 'synthetic %' ORDER BY cursor")?;
            let rows = statement
                .query_map([row], |record| record.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        };
        let before = read_chunks()?;
        assert_eq!(
            before,
            (0..550)
                .map(|i| format!("synthetic new {i}"))
                .collect::<Vec<_>>()
        );
        let reopened = tokio::time::timeout(
            Duration::from_secs(30),
            engine.open_existing(row, CopilotLaunch::default(), None),
        )
        .await??;
        assert_eq!(reopened["sessionId"], opened["sessionId"]);
        assert_eq!(
            engine.snapshot().await["active"]["agentReplayNotMerged"],
            true
        );
        assert_eq!(read_chunks()?, before);
        let target = SessionTarget {
            session_id: reopened["sessionId"].as_str().unwrap().to_owned(),
            epoch: reopened["epoch"].as_str().unwrap().to_owned(),
        };
        let archive = engine
            .agent_replay_archive(&target)
            .await?
            .context("missing replay archive")?;
        let bytes = archive.read()?;
        let values: Vec<Value> = std::str::from_utf8(&bytes)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(values[0]["format"], "acp-local-ide-agent-replay");
        assert_eq!(values[0]["rowId"], row);
        let chunks: Vec<_> = values
            .iter()
            .filter_map(|value| {
                value
                    .pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    .filter(|text| text.starts_with("synthetic replay "))
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(
            chunks,
            (0..700)
                .map(|i| format!("synthetic replay {i}"))
                .collect::<Vec<_>>()
        );
        let mut page_start = 0;
        let mut page_chunks = Vec::new();
        loop {
            let page = engine
                .agent_replay_page(&target, page_start)
                .await?
                .context("invalid replay page")?;
            for entry in page.entries {
                if let Some(text) = entry
                    .params
                    .as_ref()
                    .and_then(|params| params.pointer("/update/content/text"))
                    .and_then(Value::as_str)
                    .filter(|text| text.starts_with("synthetic replay "))
                {
                    page_chunks.push(text.to_owned());
                }
            }
            match page.next {
                Some(next) => page_start = next,
                None => break,
            }
        }
        assert_eq!(page_chunks, chunks);
        assert_eq!(read_chunks()?, before);
        assert!(
            engine
                .agent_replay_page(&target, usize::MAX)
                .await?
                .is_none()
        );
        assert!(
            engine
                .agent_replay_archive(&SessionTarget {
                    session_id: target.session_id.clone(),
                    epoch: "old-epoch".into(),
                })
                .await
                .is_err()
        );
        // Hold the archive read across a session switch. The old page must not
        // be returned after the active target changes, even if reading began
        // while that target was still current.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held = archive.clone();
        let holder = std::thread::spawn(move || {
            let _lock = held.lock_for_test();
            let _ = ready_tx.send(());
            let _ = release_rx.recv();
        });
        ready_rx.recv_timeout(Duration::from_secs(2))?;
        let before_read = Arc::strong_count(&archive);
        let pending_engine = engine.clone();
        let pending_target = SessionTarget {
            session_id: target.session_id.clone(),
            epoch: target.epoch.clone(),
        };
        let pending =
            tokio::spawn(async move { pending_engine.agent_replay_page(&pending_target, 0).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&archive) <= before_read {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let replacement = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        release_tx.send(())?;
        holder.join().expect("archive holder thread");
        assert!(pending.await?.is_err());
        drop(archive);
        assert!(engine.agent_replay_archive(&target).await.is_err());
        assert!(engine.agent_replay_page(&target, 0).await.is_err());
        let next = SessionTarget {
            session_id: replacement["sessionId"].as_str().unwrap().to_owned(),
            epoch: replacement["epoch"].as_str().unwrap().to_owned(),
        };
        assert!(engine.agent_replay_archive(&next).await?.is_none());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn replay_text_comparison_uses_the_saved_prefix_and_never_merges_history() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    temp.path().join("sessions.json").into_os_string(),
                )]);
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = opened["sessionId"].as_str().unwrap();
        let epoch = opened["epoch"].as_str().unwrap();
        engine
            .submit(session, epoch, "no-permission comparison")
            .await?;
        wait_idle(&engine).await?;
        let row = engine.sessions()?[0].id;
        let reopened = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        let target = SessionTarget {
            session_id: reopened["sessionId"].as_str().unwrap().into(),
            epoch: reopened["epoch"].as_str().unwrap().into(),
        };
        let first = engine.compare_agent_replay_text(&target).await?;
        assert_eq!(first.status, "matches");
        assert!(first.other_content_uncompared); // Non-text content is outside text comparison.
        assert_eq!(first.tool_calls.status, "matches");
        assert_eq!(
            (first.tool_calls.local_calls, first.tool_calls.agent_calls),
            (1, 1)
        );
        assert!(engine.snapshot().await["active"]["agentReplayNotMerged"] == true);
        engine
            .submit(&target.session_id, &target.epoch, "no-permission later")
            .await?;
        wait_idle(&engine).await?;
        let after = engine.compare_agent_replay_text(&target).await?;
        assert_eq!(after, first); // Later local turns are outside the saved basis.
        assert!(
            engine
                .compare_agent_replay_text(&SessionTarget {
                    session_id: target.session_id.clone(),
                    epoch: "stale".into(),
                })
                .await
                .is_err()
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn early_stream_above_memory_byte_limit_is_stored_without_truncation() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_LARGE_EARLY".into(), "1".into())]);
        tokio::time::timeout(
            Duration::from_secs(30),
            engine.open_new(&workspace, CopilotLaunch::default()),
        )
        .await??;
        let row = engine.sessions()?[0].id;
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        let (count, size): (i64, i64) = db.query_row(
            "SELECT count(*),coalesce(sum(length(json_extract(payload,'$.data.content.text'))),0) FROM events WHERE session_id=?1 AND kind='update' AND json_extract(payload,'$.data.sessionUpdate')='agent_message_chunk'",
            [row], |record| Ok((record.get(0)?, record.get(1)?)),
        )?;
        assert_eq!(count, 9);
        assert_eq!(size, 9 * 2 * 1024 * 1024);
        drop(db);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn turn_outcomes_do_not_treat_stopped_or_unknown_as_success() -> Result<()> {
        for (reason, expected) in [
            ("end_turn", TurnOutcome::Completed),
            ("cancelled", TurnOutcome::Stopped),
            ("max_tokens", TurnOutcome::LimitReached),
            ("max_turn_requests", TurnOutcome::LimitReached),
            ("refusal", TurnOutcome::Refused),
            ("future_reason", TurnOutcome::Unknown),
        ] {
            assert_eq!(
                turn_outcome("turn_end", &json!({"data":{"stopReason":reason}})),
                expected
            );
        }
        assert_eq!(turn_outcome("user", &json!({})), TurnOutcome::Unknown);
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "no-permission").await?;
        wait_idle(&engine).await?;
        assert_eq!(
            engine.snapshot().await["active"]["lastOutcome"],
            "completed"
        );
        engine.submit(session, epoch, "slow").await?;
        engine.cancel(session, epoch).await?;
        wait_idle(&engine).await?;
        assert_eq!(engine.snapshot().await["active"]["lastOutcome"], "stopped");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn app_state_reports_only_the_latest_persisted_turn_outcome() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let row = engine.snapshot().await["active"]["rowId"].as_i64().unwrap();
        let legacy_row = {
            let store = engine.shared.store.lock().unwrap();
            let workspace = store.list_workspaces()?[0].0;
            store.add_session(
                "copilot",
                "legacy-only",
                workspace,
                &json!({"activity":{"state":"complete"}}),
            )?
        };
        engine.submit(session, epoch, "no-permission").await?;
        wait_idle(&engine).await?;
        let snapshot = engine.app_state().await?;
        assert_eq!(snapshot["active"]["lastOutcome"], "completed");
        let rows = snapshot["sessions"].as_array().unwrap();
        assert_eq!(
            rows.iter().find(|entry| entry["id"] == row).unwrap()["persistedOutcome"],
            "completed"
        );
        assert_eq!(
            rows.iter().find(|entry| entry["id"] == legacy_row).unwrap()["persistedOutcome"],
            "unknown"
        );
        engine.submit(session, epoch, "slow").await?;
        let snapshot = engine.app_state().await?;
        assert_eq!(snapshot["phase"], "running");
        assert_eq!(
            snapshot["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == row)
                .unwrap()["persistedOutcome"],
            "unknown"
        );
        engine.cancel(session, epoch).await?;
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_prompt_write_is_unknown_and_never_retried() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_STALL_INPUT".into(), "1".into())])
                .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let operation = Uuid::new_v4().to_string();
        let prompt = "x".repeat(128 * 1024);
        let error = engine
            .submit_once(session, epoch, &prompt, None, &operation)
            .await
            .unwrap_err();
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["phase"], "offline", "{error:#}");
        assert!(!snapshot["active"].is_null(), "{error:#}; {snapshot}");
        assert_eq!(
            snapshot["active"]["lastOutcome"], "unknown",
            "{error:#}; {snapshot}"
        );
        assert!(
            engine
                .submit_once(session, epoch, &prompt, None, &operation)
                .await?
                .already_recorded
        );
        let row = snapshot["active"]["rowId"].as_i64().unwrap();
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        assert_eq!(
            history
                .records
                .iter()
                .filter(|record| record
                    .payload
                    .as_ref()
                    .is_some_and(|payload| payload["type"] == "user"))
                .count(),
            1
        );
        assert!(history.records.iter().any(|record| {
            record
                .payload
                .as_ref()
                .is_some_and(|payload| payload["type"] == "turn_error")
        }));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn agent_session_title_is_saved_without_overwriting_local_labels() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = engine
            .sessions()?
            .into_iter()
            .next()
            .context("missing session")?;
        engine.update_session_labels(
            session.id,
            &session.agent_profile_id,
            &session.agent_session_id,
            0,
            "ローカル名",
            true,
        )?;
        engine
            .submit(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                "/rename エージェント名",
            )
            .await?;
        wait_idle(&engine).await?;
        let session = engine.sessions()?.into_iter().next().unwrap();
        assert_eq!(session.metadata["title"], "エージェント名");
        assert_eq!(session.metadata["alias"], "ローカル名");
        assert_eq!(session.metadata["archived"], true);
        assert_eq!(session.metadata["_acpLocalLabelsRevision"], 1);
        let mut notices = 0;
        while let Ok(event) =
            tokio::time::timeout(Duration::from_millis(20), subscription.recv()).await
        {
            if event?["event"] == "sessions_changed" {
                notices += 1;
            }
        }
        assert!(
            notices >= 2,
            "local and agent updates must refresh session lists"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_supported_advertised_single_line_commands_are_sent() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let before = engine.snapshot().await["active"]["latestCursor"].clone();
        for text in [
            "!pwd",
            "/permissions auto",
            "/unknown",
            "/help extra",
            "/rename",
            "/rename one\ntwo",
        ] {
            assert!(
                engine.submit(session, epoch, text).await.is_err(),
                "must refuse {text:?}"
            );
            assert_eq!(engine.snapshot().await["active"]["latestCursor"], before);
        }
        engine.submit(session, epoch, "/usage").await?;
        wait_idle(&engine).await?;
        assert_ne!(engine.snapshot().await["active"]["latestCursor"], before);
        let commands = vec![json!({"name":"usage"}), json!({"name":"rename"})];
        assert!(validate_prompt_command("/usage", &commands, true).is_err());
        assert!(validate_prompt_command("/context", &commands, false).is_err());
        assert!(validate_prompt_command("/rename new title", &commands, false).is_ok());
        assert!(validate_prompt_command("/plan test", &commands, false).is_err());
        let interactive = vec![json!({"name":"plan"}), json!({"name":"review"})];
        assert!(validate_prompt_command("/plan test", &interactive, false).is_ok());
        assert!(validate_prompt_command("/review", &interactive, false).is_ok());
        assert!(validate_prompt_command("/plan test\nextra", &interactive, false).is_err());
        assert!(validate_prompt_command("/session info", &commands, false).is_err());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn session_info_requires_advertisement_and_does_not_allow_session_mutations() -> Result<()>
    {
        let (_temp, engine, _subscription, target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_SESSION_INFO".into(), "1".into())],
        )
        .await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let before = engine.snapshot().await["active"]["latestCursor"].clone();
        for rejected in [
            "/session",
            "/session delete",
            "/session delete-all",
            "/session resume",
            "/session info extra",
            "/session  info",
            "/session\tinfo",
            " /session info",
            "/session info ",
            "/session info\n",
            "/session info\u{0}",
        ] {
            assert!(
                engine.submit(session, epoch, rejected).await.is_err(),
                "{rejected:?}"
            );
            assert_eq!(engine.snapshot().await["active"]["latestCursor"], before);
        }
        let advertised = vec![json!({"name":"session"})];
        assert!(validate_prompt_command("/session info", &advertised, true).is_err());
        engine.submit(session, epoch, "/session info").await?;
        wait_idle(&engine).await?;
        let active = engine.snapshot().await["active"].clone();
        let row = active["rowId"].as_i64().unwrap();
        let cwd = active["cwd"].as_str().unwrap();
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        assert!(history.records.iter().any(|record| {
            record
                .payload
                .as_ref()
                .and_then(|value| value.pointer("/data/content/text"))
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(cwd) && text.contains(session))
        }));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn opens_one_session_and_checks_manual_approval() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env);
        let mut subscription = engine.subscribe().await;
        let result = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if subscription.recv().await?["event"] == "sessions_changed" {
                    break Result::<()>::Ok(());
                }
            }
        })
        .await??;
        assert_eq!(engine.sessions()?.len(), 1);
        assert!(result["sessionId"].as_str().is_some());
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["phase"], "idle");
        assert_eq!(snapshot["active"]["yoloRequested"], false);
        assert_eq!(snapshot["active"]["sessionId"], result["sessionId"]);
        assert_eq!(snapshot["active"]["usage"]["used"], 1234);
        assert_eq!(snapshot["active"]["usage"]["size"], 200000);
        assert_eq!(snapshot["active"]["usage"]["cost"]["currency"], "AIC");
        assert_eq!(
            snapshot["active"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["id"] == "allow_all")
                .unwrap()["currentValue"],
            "false"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn requested_context_is_saved_inherited_and_explicitly_overridden() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let fake_file = temp.path().join("fake.json");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    fake_file.clone().into_os_string(),
                )])
                .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    context: Some("long_context".into()),
                    ..Default::default()
                },
            )
            .await?;
        let row = engine.sessions()?.into_iter().next().unwrap();
        assert_eq!(row.metadata["requestedContext"], "long_context");
        assert_eq!(
            engine.snapshot().await["active"]["requestedContext"],
            "long_context"
        );
        // Change the fixture's own persisted value to prove that the next CLI
        // launch supplies the stored request instead of relying on the agent.
        let mut fake: Value = serde_json::from_slice(&std::fs::read(&fake_file)?)?;
        fake[opened["sessionId"].as_str().unwrap()]["context"] = json!("default");
        std::fs::write(&fake_file, serde_json::to_vec(&fake)?)?;
        engine
            .open_existing(row.id, CopilotLaunch::default(), None)
            .await?;
        assert_eq!(engine.snapshot().await["active"]["usage"]["size"], 872000);
        engine
            .open_existing(
                row.id,
                CopilotLaunch {
                    context: Some("default".into()),
                    ..Default::default()
                },
                None,
            )
            .await?;
        assert_eq!(engine.snapshot().await["active"]["usage"]["size"], 200000);
        assert_eq!(
            engine.sessions()?[0].metadata["requestedContext"],
            "default"
        );
        assert_eq!(
            engine.snapshot().await["active"]["requestedContext"],
            "default"
        );
        assert!(
            engine
                .open_existing(
                    row.id,
                    CopilotLaunch {
                        context: Some("invalid".into()),
                        ..Default::default()
                    },
                    None
                )
                .await
                .is_err()
        );
        assert_eq!(
            engine.snapshot().await["active"]["requestedContext"],
            "default"
        );
        let (legacy_id, invalid_id) = {
            let store = engine.shared.store.lock().unwrap();
            assert!(
                store
                    .update_requested_settings(
                        row.id,
                        &row.agent_profile_id,
                        &row.agent_session_id,
                        RequestedSettingsUpdate {
                            expected_context: Some(&json!("long_context")),
                            expected_fusion: row.metadata.get("requestedFusion"),
                            expected_legacy_fusion: row.metadata.get("fusion"),
                            context: Some("long_context"),
                            fusion: None,
                        }
                    )
                    .is_err()
            );
            assert_eq!(
                store.session(row.id)?.metadata["requestedContext"],
                "default"
            );
            let workspace_id = store.authorize_workspace(&workspace)?.0;
            store.upsert_agent("legacy", "copilot", "node")?;
            let mut legacy = row.metadata.clone();
            legacy.as_object_mut().unwrap().remove("requestedContext");
            let legacy_id =
                store.add_session("legacy", &row.agent_session_id, workspace_id, &legacy)?;
            store.upsert_agent("invalid", "copilot", "node")?;
            legacy["requestedContext"] = json!("unrecognized");
            let invalid_id =
                store.add_session("invalid", &row.agent_session_id, workspace_id, &legacy)?;
            (legacy_id, invalid_id)
        };
        engine
            .open_existing(legacy_id, CopilotLaunch::default(), None)
            .await?;
        assert!(engine.snapshot().await["active"]["requestedContext"].is_null());
        assert!(
            engine
                .sessions()?
                .into_iter()
                .find(|item| item.id == legacy_id)
                .unwrap()
                .metadata
                .get("requestedContext")
                .is_none()
        );
        assert!(
            engine
                .open_existing(invalid_id, CopilotLaunch::default(), None)
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["active"]["rowId"], legacy_id);
        engine
            .open_existing(
                legacy_id,
                CopilotLaunch {
                    context: Some("long_context".into()),
                    ..Default::default()
                },
                None,
            )
            .await?;
        assert_eq!(engine.snapshot().await["active"]["usage"]["size"], 872000);
        assert_eq!(
            engine
                .sessions()?
                .into_iter()
                .find(|item| item.id == legacy_id)
                .unwrap()
                .metadata["requestedContext"],
            "long_context"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn startup_model_is_reported_as_a_request_and_not_reapplied_on_resume() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_removed_environment(remove_env)
            .with_environment(vec![(
                "FAKE_SESSION_FILE".into(),
                temp.path().join("fake.json").into_os_string(),
            )])
            .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    model: Some("demo-gpt".into()),
                    ..Default::default()
                },
            )
            .await?;
        let first = engine.snapshot().await;
        assert_eq!(first["active"]["requestedModel"], "demo-gpt");
        assert!(
            first["active"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["id"] == "model" && option["currentValue"] == "demo-gpt")
        );
        let row = engine.sessions()?.into_iter().next().unwrap();
        assert!(row.metadata.get("requestedModel").is_none());
        assert!(
            engine
                .open_new(
                    &workspace,
                    CopilotLaunch {
                        model: Some("--yolo".into()),
                        ..Default::default()
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["active"]["rowId"], row.id);
        engine
            .open_existing(row.id, CopilotLaunch::default(), None)
            .await?;
        assert!(engine.snapshot().await["active"]["requestedModel"].is_null());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn context_restart_checks_current_revision_and_preserves_explicit_startup_model()
    -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_removed_environment(remove_env)
            .with_environment(vec![(
                "FAKE_SESSION_FILE".into(),
                temp.path().join("fake.json").into_os_string(),
            )])
            .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    model: Some("demo-gpt".into()),
                    ..Default::default()
                },
            )
            .await?;
        let first = engine.snapshot().await;
        let row = first["active"]["rowId"].as_i64().unwrap();
        let target = SessionTarget {
            session_id: first["active"]["sessionId"].as_str().unwrap().into(),
            epoch: first["active"]["epoch"].as_str().unwrap().into(),
        };
        let revision = first["active"]["configRevision"].as_u64().unwrap();
        for (model, version) in [
            (Some("demo-gpt"), revision + 1),
            (Some("other"), revision),
            (None, revision),
        ] {
            let attempt = CopilotLaunch {
                context: Some("long_context".into()),
                model: model.map(str::to_owned),
                context_restart_revision: Some(version),
                ..Default::default()
            };
            assert!(
                engine
                    .open_existing_checked(row, attempt, None, None, Some(&target), None)
                    .await
                    .is_err()
            );
            let unchanged = engine.snapshot().await;
            assert_eq!(unchanged["active"]["epoch"], target.epoch);
            assert_eq!(unchanged["phase"], "idle");
        }
        let launch = CopilotLaunch {
            context: Some("long_context".into()),
            model: Some("demo-gpt".into()),
            context_restart_revision: Some(revision),
            ..Default::default()
        };
        engine
            .open_existing_checked(row, launch, None, None, Some(&target), None)
            .await?;
        let after = engine.snapshot().await;
        assert_eq!(after["active"]["rowId"], row);
        assert_eq!(after["active"]["sessionId"], target.session_id);
        assert_ne!(after["active"]["epoch"], target.epoch);
        assert_eq!(after["active"]["requestedModel"], "demo-gpt");
        assert_eq!(after["active"]["requestedContext"], "long_context");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn fusion_launch_is_verified_saved_inherited_and_explicitly_cleared() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let fake_file = temp.path().join("fake.json");
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let mut engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_removed_environment(remove_env)
            .with_environment(vec![(
                "FAKE_SESSION_FILE".into(),
                fake_file.into_os_string(),
            )])
            .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let mut target: SessionTarget = serde_json::from_value(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?,
        )?;
        let row = engine.sessions()?.into_iter().next().unwrap();
        let features = engine.cli_features(&target, 1).await?;
        assert!(features.fusion_model && features.fusion_tier_flag);
        assert!(engine.cli_features(&target, 2).await.is_err());
        let change = |tier: Option<&str>, revision| CopilotLaunch {
            fusion_change: Some(FusionChange::Fusion {
                tier: tier.map(str::to_owned),
                revision,
            }),
            ..Default::default()
        };
        assert!(
            engine
                .open_existing_checked(row.id, change(None, 2), None, None, Some(&target), None)
                .await
                .is_err()
        );
        target = serde_json::from_value(
            engine
                .open_existing_checked(
                    row.id,
                    change(Some("high"), 1),
                    None,
                    None,
                    Some(&target),
                    None,
                )
                .await?,
        )?;
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["active"]["requestedFusion"]["tier"], "high");
        assert_eq!(
            snapshot["active"]["configOptions"][0]["currentValue"],
            "auto"
        );
        assert_eq!(
            engine.sessions()?[0].metadata["requestedFusion"]["tier"],
            "high"
        );
        {
            let store = engine.shared.store.lock().unwrap();
            let current = store.session(row.id)?;
            assert!(
                store
                    .update_requested_settings(
                        row.id,
                        &row.agent_profile_id,
                        &row.agent_session_id,
                        RequestedSettingsUpdate {
                            expected_context: current.metadata.get("requestedContext"),
                            expected_fusion: Some(&json!({"tier":"standard"})),
                            expected_legacy_fusion: current.metadata.get("fusion"),
                            context: Some("default"),
                            fusion: None,
                        }
                    )
                    .is_err()
            );
            assert_eq!(store.session(row.id)?.metadata, current.metadata);
        }
        assert!(
            engine
                .set_config_option(&target, "model", "demo-gpt", 1)
                .await
                .is_err()
        );
        target = serde_json::from_value(
            engine
                .open_existing_checked(
                    row.id,
                    CopilotLaunch::default(),
                    None,
                    None,
                    Some(&target),
                    None,
                )
                .await?,
        )?;
        assert_eq!(
            engine.snapshot().await["active"]["requestedFusion"]["tier"],
            "high"
        );
        engine
            .env_overrides
            .push(("FAKE_NO_FUSION_TIER".into(), "1".into()));
        let old_epoch = target.epoch.clone();
        assert!(
            engine
                .open_existing_checked(
                    row.id,
                    CopilotLaunch::default(),
                    None,
                    None,
                    Some(&target),
                    None
                )
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["active"]["epoch"], old_epoch);
        assert_eq!(
            engine.sessions()?[0].metadata["requestedFusion"]["tier"],
            "high"
        );
        let leave = CopilotLaunch {
            fusion_change: Some(FusionChange::Model {
                model: "demo-gpt".into(),
                revision: 1,
            }),
            ..Default::default()
        };
        target = serde_json::from_value(
            engine
                .open_existing_checked(row.id, leave, None, None, Some(&target), None)
                .await?,
        )?;
        assert!(engine.snapshot().await["active"]["requestedFusion"].is_null());
        assert!(engine.sessions()?[0].metadata["requestedFusion"].is_null());
        assert_eq!(
            engine.snapshot().await["active"]["configOptions"][0]["currentValue"],
            "demo-gpt"
        );
        assert!(engine.cli_features(&target, 1).await?.fusion_model);
        assert!(!engine.cli_features(&target, 1).await?.fusion_tier_flag);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn migrated_legacy_fusion_is_resumed_and_an_explicit_change_stays_cleared() -> Result<()>
    {
        let temp = tempdir()?;
        let base = temp.path().canonicalize()?;
        let workspace = base.join("project");
        let migrated = base.join("migrated");
        std::fs::create_dir(&workspace)?;
        let index = json!({
            "version": 1,
            "workspaces": [workspace],
            "sessions": [
                {"sessionId":"legacy-one", "cwd":workspace,
                    "requestedContext":"long_context", "fusion":{"enabled":true,"tier":"high"}},
                {"sessionId":"legacy-two", "cwd":workspace,
                    "fusion":{"enabled":true,"tier":"unrecognized"}}
            ]
        });
        drop(Store::open(&migrated)?);
        crate::migrated_store_fixture::seed(
            &rusqlite::Connection::open(migrated.join(crate::store::DB_NAME))?,
            &index,
            &[],
        )?;

        let fake_file = base.join("fake.json");
        std::fs::write(
            &fake_file,
            serde_json::to_vec(&json!({
                "legacy-one": {
                    "cwd": workspace, "title": "old conversation", "model": "demo-sonnet",
                    "fusionTier": "standard", "effort": "high", "context": "default",
                    "used": 0, "aic": 0, "history": [], "allowAll": "false"
                },
                "legacy-two": {
                    "cwd": workspace, "title": "other conversation", "model": "demo-sonnet",
                    "fusionTier": "standard", "effort": "high", "context": "default",
                    "used": 0, "aic": 0, "history": [], "allowAll": "false"
                }
            }))?,
        )?;
        let store = Store::open(&migrated)?;
        let rows = store.list_sessions()?;
        let row = rows
            .iter()
            .find(|row| row.agent_session_id == "legacy-one")
            .context("missing migrated session")?
            .clone();
        let invalid_row = rows
            .iter()
            .find(|row| row.agent_session_id == "legacy-two")
            .context("missing second migrated session")?
            .clone();
        assert_eq!(row.agent_profile_id, "legacy-copilot");
        let mut invalid = row.clone();
        invalid.metadata["fusion"]["tier"] = json!("invalid");
        assert!(saved_fusion_request(&invalid).is_err());
        invalid.metadata["requestedFusion"] = Value::Null;
        assert!(saved_fusion_request(&invalid)?.is_none());
        let mut disabled = row.clone();
        disabled.metadata["fusion"]["enabled"] = json!(false);
        assert!(saved_fusion_request(&disabled)?.is_none());
        let mut other = row.clone();
        other.agent_profile_id = "copilot".into();
        assert!(saved_fusion_request(&other)?.is_none());
        assert!(
            store
                .update_requested_settings(
                    row.id,
                    &row.agent_profile_id,
                    &row.agent_session_id,
                    RequestedSettingsUpdate {
                        expected_context: row.metadata.get("requestedContext"),
                        expected_fusion: row.metadata.get("requestedFusion"),
                        expected_legacy_fusion: Some(&json!({"enabled":true,"tier":"max"})),
                        context: Some("long_context"),
                        fusion: None,
                    }
                )
                .is_err()
        );
        assert_eq!(store.session(row.id)?.metadata, row.metadata);
        // An imported root has no filesystem identity until the user confirms it.
        let unconfirmed = store.authorize_workspace(&workspace).unwrap_err();
        assert_eq!(
            unconfirmed.downcast_ref::<crate::store::WorkspaceAuthorizationError>(),
            Some(&crate::store::WorkspaceAuthorizationError::ApprovalRequired)
        );
        store.add_workspace(&workspace)?;

        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let mut engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_removed_environment(remove_env)
            .with_environment(vec![(
                "FAKE_SESSION_FILE".into(),
                fake_file.clone().into_os_string(),
            )])
            .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let confirmed = DirectoryIdentity::from(directory_identity(&workspace)?);
        let target: SessionTarget = serde_json::from_value(
            engine
                .open_existing_checked(
                    row.id,
                    CopilotLaunch::default(),
                    None,
                    Some(&confirmed),
                    None,
                    None,
                )
                .await?,
        )?;
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["active"]["requestedFusion"]["tier"], "high");
        assert_eq!(snapshot["active"]["requestedContext"], "long_context");
        let launched: Value = serde_json::from_slice(&std::fs::read(&fake_file)?)?;
        assert_eq!(launched["legacy-one"]["model"], "auto");
        assert_eq!(launched["legacy-one"]["fusionTier"], "high");
        assert_eq!(launched["legacy-one"]["context"], "long_context");
        let current = engine
            .sessions()?
            .into_iter()
            .find(|item| item.id == row.id)
            .unwrap();
        assert_eq!(current.metadata["fusion"], row.metadata["fusion"]);
        assert_eq!(current.metadata["requestedFusion"]["tier"], "high");

        engine
            .env_overrides
            .push(("FAKE_NO_FUSION_TIER".into(), "1".into()));
        let unavailable = engine
            .open_existing_checked(
                row.id,
                CopilotLaunch::default(),
                None,
                None,
                Some(&target),
                None,
            )
            .await
            .expect_err("unsupported saved Fusion must not silently change");
        assert_eq!(
            unavailable.downcast_ref::<FusionUnavailable>(),
            Some(&FusionUnavailable::TierUnsupported)
        );
        assert_eq!(engine.snapshot().await["active"]["epoch"], target.epoch);
        assert_eq!(
            engine
                .sessions()?
                .into_iter()
                .find(|item| item.id == row.id)
                .unwrap()
                .metadata,
            current.metadata
        );
        let explicit_model = || CopilotLaunch {
            model: Some("demo-gpt".into()),
            ..Default::default()
        };
        engine
            .open_existing_checked(row.id, explicit_model(), None, None, Some(&target), None)
            .await?;
        let reopened: SessionTarget = serde_json::from_value(
            engine
                .open_existing(row.id, CopilotLaunch::default(), None)
                .await?,
        )?;
        assert!(engine.snapshot().await["active"]["requestedFusion"].is_null());
        let current = engine
            .sessions()?
            .into_iter()
            .find(|item| item.id == row.id)
            .unwrap();
        assert!(current.metadata["requestedFusion"].is_null());
        assert_eq!(current.metadata["fusion"], row.metadata["fusion"]);
        let bad_saved = engine
            .open_existing_checked(
                invalid_row.id,
                CopilotLaunch::default(),
                None,
                Some(&confirmed),
                Some(&reopened),
                None,
            )
            .await
            .expect_err("invalid saved Fusion must not be used");
        assert_eq!(
            bad_saved.downcast_ref::<FusionUnavailable>(),
            Some(&FusionUnavailable::InvalidSaved)
        );
        assert_eq!(engine.snapshot().await["active"]["epoch"], reopened.epoch);
        engine
            .env_overrides
            .push(("FAKE_LOAD_NOT_FOUND".into(), "1".into()));
        assert!(
            engine
                .open_existing_checked(
                    invalid_row.id,
                    explicit_model(),
                    None,
                    Some(&confirmed),
                    Some(&reopened),
                    None
                )
                .await
                .is_err()
        );
        let still_saved = engine
            .sessions()?
            .into_iter()
            .find(|item| item.id == invalid_row.id)
            .unwrap();
        assert_eq!(still_saved.metadata, invalid_row.metadata);
        assert_eq!(engine.snapshot().await["phase"], "offline");
        engine
            .env_overrides
            .retain(|(key, _)| key != "FAKE_LOAD_NOT_FOUND");
        engine
            .open_existing_checked(
                invalid_row.id,
                explicit_model(),
                None,
                Some(&confirmed),
                None,
                None,
            )
            .await?;
        let loaded = engine
            .sessions()?
            .into_iter()
            .find(|item| item.id == invalid_row.id)
            .unwrap();
        assert!(loaded.metadata["requestedFusion"].is_null());
        assert_eq!(loaded.metadata["fusion"], invalid_row.metadata["fusion"]);
        assert_eq!(
            engine.snapshot().await["active"]["requestedModel"],
            "demo-gpt"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn fusion_probe_rejects_concurrent_and_stale_configuration() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let signal = temp.path().join("probe-started");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
            .with_removed_environment(remove_env)
            .with_environment(vec![
                (
                    "FAKE_SESSION_FILE".into(),
                    temp.path().join("fake.json").into_os_string(),
                ),
                ("FAKE_PROBE_SIGNAL".into(), signal.clone().into_os_string()),
                ("FAKE_PROBE_DELAY_MS".into(), "500".into()),
            ])
            .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let target: SessionTarget = serde_json::from_value(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?,
        )?;
        let concurrent = async {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !signal.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            assert!(engine.cli_features(&target, 1).await.is_err());
            engine
                .set_config_option(&target, "model", "demo-gpt", 1)
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        let (probe, changed) = tokio::join!(engine.cli_features(&target, 1), concurrent);
        changed?;
        assert!(probe.is_err());
        let revision = engine.snapshot().await["active"]["configRevision"]
            .as_u64()
            .context("missing configuration revision")?;
        assert!(engine.cli_features(&target, revision).await?.fusion_model);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn local_delete_refuses_a_session_that_became_active() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    temp.path().join("fake.json").into_os_string(),
                )])
                .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let first = engine.sessions()?.into_iter().next().unwrap();
        assert!(matches!(
            engine
                .preview_session_deletion(
                    first.id,
                    &first.agent_profile_id,
                    &first.agent_session_id
                )
                .await
                .unwrap_err()
                .downcast_ref::<SessionDeletionError>(),
            Some(SessionDeletionError::Active)
        ));
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let second = engine
            .sessions()?
            .into_iter()
            .find(|row| row.id != first.id)
            .unwrap();
        let preview = engine
            .preview_session_deletion(first.id, &first.agent_profile_id, &first.agent_session_id)
            .await?;
        engine
            .open_existing(first.id, CopilotLaunch::default(), None)
            .await?;
        assert!(matches!(
            engine
                .delete_local_session(&preview)
                .await
                .unwrap_err()
                .downcast_ref::<SessionDeletionError>(),
            Some(SessionDeletionError::Active)
        ));
        engine
            .open_existing(second.id, CopilotLaunch::default(), None)
            .await?;
        let preview = engine
            .preview_session_deletion(first.id, &first.agent_profile_id, &first.agent_session_id)
            .await?;
        engine.delete_local_session(&preview).await?;
        let agent_data: Value =
            serde_json::from_slice(&std::fs::read(temp.path().join("fake.json"))?)?;
        assert!(
            agent_data.get(&first.agent_session_id).is_some(),
            "agent-owned session must remain"
        );
        assert!(
            engine
                .open_existing(first.id, CopilotLaunch::default(), None)
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["active"]["rowId"], second.id);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn agent_session_discovery_imports_only_listed_current_workspace_candidates() -> Result<()>
    {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&outside)?;
        let workspace = std::fs::canonicalize(workspace)?;
        let outside = std::fs::canonicalize(outside)?;
        let file = temp.path().join("fake.json");
        let make = |cwd: &Path, title: &str| {
            json!({"cwd":cwd,"title":title,"updatedAt":"2026-10-31T00:00:00Z",
            "model":"demo-sonnet","effort":"high","context":"default","used":0,"aic":0,"allowAll":"false","history":[]})
        };
        std::fs::write(
            &file,
            serde_json::to_vec(&json!({"a-remote":make(&workspace,"remote"),
            "b-outside":make(&outside,"outside"),"c-remote":make(&workspace,"remote two")}))?,
        )?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace_id = store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_SESSION_FILE".into(), file.into_os_string())])
                .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let target: SessionTarget = serde_json::from_value(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?,
        )?;
        let active_row = engine.snapshot().await["active"]["rowId"].as_i64().unwrap();
        let page = engine
            .discover_sessions(&target, workspace_id, None)
            .await?;
        assert!(page.incomplete);
        assert!(page.can_load);
        assert!(page.next_cursor.is_some());
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, "a-remote");
        assert!(
            engine
                .import_discovered_session(&target, workspace_id, &Uuid::new_v4().to_string())
                .await
                .is_err()
        );
        let token = page.sessions[0].token.as_deref().unwrap();
        let imported = engine
            .import_discovered_session(&target, workspace_id, token)
            .await?;
        assert_eq!(imported.agent_session_id, "a-remote");
        assert!(
            engine
                .import_discovered_session(&target, workspace_id, token)
                .await
                .is_err()
        );
        let next = engine
            .discover_sessions(&target, workspace_id, page.next_cursor.as_deref())
            .await?;
        let stale = next
            .sessions
            .iter()
            .find(|row| row.session_id == "c-remote")
            .unwrap()
            .token
            .clone()
            .unwrap();
        let loaded: SessionTarget = serde_json::from_value(
            engine
                .open_existing(imported.id, CopilotLaunch::default(), None)
                .await?,
        )?;
        assert!(
            engine
                .import_discovered_session(&loaded, workspace_id, &stale)
                .await
                .is_err()
        );
        engine
            .open_existing(active_row, CopilotLaunch::default(), None)
            .await?;
        let preview = engine
            .preview_session_deletion(
                imported.id,
                &imported.agent_profile_id,
                &imported.agent_session_id,
            )
            .await?;
        engine.delete_local_session(&preview).await?;
        let current: SessionTarget = serde_json::from_value(
            json!({"sessionId":engine.snapshot().await["active"]["sessionId"],
            "epoch":engine.snapshot().await["active"]["epoch"]}),
        )?;
        let again = engine
            .discover_sessions(&current, workspace_id, None)
            .await?;
        let deleted = again
            .sessions
            .iter()
            .find(|row| row.session_id == "a-remote")
            .unwrap();
        assert!(deleted.deleted_locally);
        assert!(deleted.token.is_none());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn session_discovery_respects_missing_capabilities() -> Result<()> {
        for flag in ["FAKE_NO_SESSION_LIST", "FAKE_NO_LOAD_SESSION"] {
            let temp = tempdir()?;
            let workspace = temp.path().join("project");
            std::fs::create_dir(&workspace)?;
            let store = Store::open(&temp.path().join("data"))?;
            let workspace_id = store.add_workspace(&workspace)?;
            let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
            let remove_env = std::env::vars_os()
                .filter_map(|(key, _)| key.into_string().ok())
                .filter(|key| key.starts_with("FAKE_"))
                .collect();
            let engine =
                SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                    .with_removed_environment(remove_env)
                    .with_environment(vec![(flag.into(), "1".into())]);
            let _subscription = engine.subscribe().await;
            let target: SessionTarget = serde_json::from_value(
                engine
                    .open_new(&workspace, CopilotLaunch::default())
                    .await?,
            )?;
            if flag == "FAKE_NO_SESSION_LIST" {
                let error = engine
                    .discover_sessions(&target, workspace_id, None)
                    .await
                    .err()
                    .unwrap();
                assert!(matches!(
                    error.downcast_ref::<DiscoveryError>(),
                    Some(DiscoveryError::Unsupported)
                ));
            } else {
                let page = engine
                    .discover_sessions(&target, workspace_id, None)
                    .await?;
                assert!(!page.can_load);
                assert!(page.sessions.iter().all(|session| session.token.is_none()));
            }
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn agent_deletion_is_separate_capability_checked_and_never_retried_after_unknown()
    -> Result<()> {
        for flag in [
            "normal",
            "FAKE_NO_SESSION_DELETE",
            "FAKE_DELETE_NOT_FOUND",
            "FAKE_DELETE_HANG_AFTER_DELETE",
            "FAKE_SOFT_DELETE",
        ] {
            let temp = tempdir()?;
            let workspace = temp.path().join("project");
            std::fs::create_dir(&workspace)?;
            let store = Store::open(&temp.path().join("data"))?;
            store.add_workspace(&workspace)?;
            let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
            let remove_env = std::env::vars_os()
                .filter_map(|(key, _)| key.into_string().ok())
                .filter(|key| key.starts_with("FAKE_"))
                .collect();
            let mut environment = vec![(
                "FAKE_SESSION_FILE".into(),
                temp.path().join("fake.json").into_os_string(),
            )];
            if flag != "normal" {
                environment.push((flag.into(), "1".into()));
            }
            let engine =
                SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                    .with_removed_environment(remove_env)
                    .with_environment(environment)
                    .with_test_timeouts();
            let _subscription = engine.subscribe().await;
            let first = engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?;
            let first_id = first["sessionId"].as_str().unwrap().to_owned();
            let saved = engine
                .sessions()?
                .into_iter()
                .find(|row| row.agent_session_id == first_id)
                .unwrap();
            let second = engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?;
            let current: SessionTarget = serde_json::from_value(second)?;
            let selection = AgentDeletionTarget {
                row_id: saved.id,
                agent_profile_id: saved.agent_profile_id.clone(),
                agent_session_id: first_id.clone(),
                confirm_session_id: first_id.clone(),
            };
            let active_row = engine
                .sessions()?
                .into_iter()
                .find(|row| row.agent_session_id == current.session_id)
                .unwrap();
            let active_selection = AgentDeletionTarget {
                row_id: active_row.id,
                agent_profile_id: active_row.agent_profile_id,
                agent_session_id: current.session_id.clone(),
                confirm_session_id: current.session_id.clone(),
            };
            assert!(
                engine
                    .delete_agent_session(&current, &active_selection)
                    .await
                    .is_err()
            );
            let wrong = AgentDeletionTarget {
                confirm_session_id: "different".into(),
                ..selection.clone()
            };
            assert!(engine.delete_agent_session(&current, &wrong).await.is_err());
            let result = engine.delete_agent_session(&current, &selection).await;
            let row = engine
                .sessions()?
                .into_iter()
                .find(|row| row.id == saved.id)
                .unwrap();
            if flag == "FAKE_NO_SESSION_DELETE" {
                assert!(matches!(
                    result.unwrap_err().downcast_ref::<AgentDeletionError>(),
                    Some(AgentDeletionError::Unsupported)
                ));
                assert!(row.metadata.get("_acpLocalAgentDeletion").is_none());
            } else if flag == "FAKE_DELETE_HANG_AFTER_DELETE" {
                assert!(matches!(
                    result.unwrap_err().downcast_ref::<AgentDeletionError>(),
                    Some(AgentDeletionError::Unknown)
                ));
                assert_eq!(row.metadata["_acpLocalAgentDeletion"]["status"], "unknown");
                let fake: Value =
                    serde_json::from_slice(&std::fs::read(temp.path().join("fake.json"))?)?;
                assert!(
                    fake.get(&first_id).is_none(),
                    "fixture deleted the agent session before dropping the response"
                );
                let second_row = engine
                    .sessions()?
                    .into_iter()
                    .find(|row| row.agent_session_id == current.session_id)
                    .unwrap();
                let reopened: SessionTarget = serde_json::from_value(
                    engine
                        .open_existing(second_row.id, CopilotLaunch::default(), None)
                        .await?,
                )?;
                assert!(
                    engine
                        .delete_agent_session(&reopened, &selection)
                        .await
                        .is_err()
                );
            } else {
                assert!(result?);
                assert_eq!(
                    row.metadata["_acpLocalAgentDeletion"]["status"],
                    "removed_from_list"
                );
                assert!(
                    engine
                        .delete_agent_session(&current, &selection)
                        .await
                        .is_err()
                );
                let warning = engine
                    .open_existing(saved.id, CopilotLaunch::default(), None)
                    .await
                    .unwrap_err();
                let warning = warning
                    .downcast_ref::<AgentDeletionLoadConfirmation>()
                    .context("expected deletion review")?;
                assert_eq!(warning.status, "removed_from_list");
                let attempt_id = warning.attempt_id.clone();
                assert!(
                    engine
                        .open_existing_checked(
                            saved.id,
                            CopilotLaunch::default(),
                            None,
                            None,
                            Some(&current),
                            Some("different")
                        )
                        .await
                        .is_err()
                );
                let fake: Value =
                    serde_json::from_slice(&std::fs::read(temp.path().join("fake.json"))?)?;
                if flag == "FAKE_SOFT_DELETE" {
                    assert_eq!(fake[&first_id]["deleted"], true);
                    let reopened = engine
                        .open_existing_checked(
                            saved.id,
                            CopilotLaunch::default(),
                            None,
                            None,
                            Some(&current),
                            Some(&attempt_id),
                        )
                        .await?;
                    assert_eq!(reopened["sessionId"], first_id);
                } else {
                    assert!(fake.get(&first_id).is_none());
                }
                assert!(fake.get(&current.session_id).is_some());
            }
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_yolo_is_labeled_and_still_handles_agent_permission_requests() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    temp.path().join("fake-sessions.json").into_os_string(),
                )])
                .with_test_timeouts();
        let mut subscription = engine.subscribe().await;
        let target: SessionTarget = serde_json::from_value(
            engine
                .open_new(
                    &workspace,
                    CopilotLaunch {
                        yolo_requested: true,
                        ..Default::default()
                    },
                )
                .await?,
        )?;
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["active"]["yoloRequested"], true);
        assert_eq!(
            snapshot["active"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|option| option["id"] == "allow_all")
                .unwrap()["currentValue"],
            "true"
        );
        let row = snapshot["active"]["rowId"].as_i64().unwrap();
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        assert!(history.records.iter().any(|record| {
            record.payload.as_ref().is_some_and(|payload| {
                payload["type"] == "launch_policy" && payload["data"]["yoloRequested"] == true
            })
        }));
        let revision = snapshot["active"]["configRevision"].as_u64().unwrap();
        engine
            .set_config_option(&target, "model", "demo-gpt", revision)
            .await?;
        engine
            .submit(&target.session_id, &target.epoch, "ask permission")
            .await?;
        let permission = wait_for_permission(&mut subscription).await?;
        let id = permission["id"].as_str().unwrap();
        assert!(
            engine
                .answer_permission(&target.session_id, &target.epoch, id, Some("allow-always"))
                .await
                .is_err()
        );
        engine
            .answer_permission(&target.session_id, &target.epoch, id, None)
            .await?;
        wait_idle(&engine).await?;
        engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        let reopened = engine.snapshot().await;
        assert_eq!(reopened["active"]["yoloRequested"], false);
        assert_eq!(
            reopened["active"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|option| option["id"] == "allow_all")
                .unwrap()["currentValue"],
            "false"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_rejects_mixed_case_permission_bypass_before_spawning() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let marker = temp.path().join("spawned");
        let script = temp.path().join("agent.sh");
        std::fs::write(&script, "#!/bin/sh\ntouch \"$MARKER\"\n")?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;
        let engine =
            SessionEngine::new(store, script.into_os_string(), vec![]).with_environment(vec![
                ("CoPiLoT_AlLoW_AlL_tools".into(), "1".into()),
                ("MARKER".into(), marker.clone().into_os_string()),
            ]);
        assert!(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await
                .is_err()
        );
        assert!(!marker.exists());
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_distinguishes_missing_runtime_and_agent_authentication() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("missing-data"))?;
        store.add_workspace(&workspace)?;
        let missing = SessionEngine::new(
            store,
            OsString::from("/definitely-missing-acp-executable"),
            vec![],
        );
        let error = missing
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<AgentLaunchError>(),
            Some(AgentLaunchError::Missing)
        ));
        missing.shutdown().await?;
        drop(missing);
        let store = Store::open(&temp.path().join("auth-data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_AUTH_REQUIRED".into(), "1".into())]);
        let error = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::acp::AcpRemoteError>()
                .unwrap()
                .code,
            -32000
        );
        assert!(!error.to_string().contains("synthetic private detail"));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn startup_distinguishes_unsupported_and_invalid_protocol_versions() -> Result<()> {
        for (version, exit, expected) in [
            ("unsupported", false, AgentProtocolError::UnsupportedVersion),
            ("invalid", false, AgentProtocolError::InvalidInitialize),
            ("unsupported", true, AgentProtocolError::UnsupportedVersion),
        ] {
            let temp = tempdir()?;
            let workspace = temp.path().join("project");
            std::fs::create_dir(&workspace)?;
            let store = Store::open(&temp.path().join("data"))?;
            store.add_workspace(&workspace)?;
            let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
            let remove_env = std::env::vars_os()
                .filter_map(|(key, _)| key.into_string().ok())
                .filter(|key| key.starts_with("FAKE_"))
                .collect();
            let mut environment = vec![("FAKE_PROTOCOL_VERSION".into(), version.into())];
            if exit {
                environment.push(("FAKE_PROTOCOL_EXIT".into(), "1".into()));
            }
            let engine =
                SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                    .with_removed_environment(remove_env)
                    .with_environment(environment);
            let error = engine
                .open_new(&workspace, CopilotLaunch::default())
                .await
                .unwrap_err();
            assert_eq!(error.downcast_ref::<AgentProtocolError>(), Some(&expected));
            let snapshot = engine.snapshot().await;
            assert_eq!(snapshot["phase"], "offline");
            assert_eq!(snapshot["connected"], false);
            assert_eq!(snapshot["error"], expected.to_string());
            assert!(!snapshot.to_string().contains("synthetic-private-value"));
            assert!(engine.sessions()?.is_empty());
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[test]
    fn usage_keeps_unknown_and_zero_distinct_without_inferring_cost() {
        let unknown =
            usage_view(&json!({"used":-1,"size":"unknown","cost":{"amount":-2,"currency":"USD"}}));
        assert!(unknown["used"].is_null());
        assert!(unknown["size"].is_null());
        assert!(unknown["cost"].is_null());
        let zero =
            usage_view(&json!({"used":0,"size":200000,"cost":{"amount":0,"currency":"credits"}}));
        assert_eq!(zero["used"], 0);
        assert_eq!(zero["cost"]["amount"], 0);
        assert_eq!(zero["cost"]["currency"], "credits");
        assert!(usage_view(&json!({"used":1,"size":2}))["cost"].is_null());
    }

    #[test]
    fn configuration_notifications_detect_context_changes_and_ambiguity() {
        let model = json!({"id":"model","currentValue":"a"});
        let reasoning = json!({"id":"reasoning_effort","currentValue":"low"});
        assert!(!context_configuration_changed(
            &[model.clone(), reasoning],
            &[
                model.clone(),
                json!({"id":"reasoning_effort","currentValue":"high"})
            ],
        ));
        assert!(context_configuration_changed(
            std::slice::from_ref(&model),
            &[json!({"id":"model","currentValue":"b"})],
        ));
        assert!(context_configuration_changed(
            std::slice::from_ref(&model),
            &[model.clone(), model.clone()],
        ));
        assert!(context_configuration_changed(
            std::slice::from_ref(&model),
            &[json!({"id":"model"})],
        ));
        assert!(context_configuration_changed(
            std::slice::from_ref(&model),
            &[]
        ));
        let alternate = json!({"id":"model_choice","category":"model","currentValue":"a"});
        assert!(!context_configuration_changed(
            std::slice::from_ref(&alternate),
            std::slice::from_ref(&alternate),
        ));
        assert!(context_configuration_changed(
            std::slice::from_ref(&alternate),
            &[json!({"id":"model_choice","category":"model","currentValue":"b"})],
        ));
        assert!(context_configuration_changed(
            std::slice::from_ref(&alternate),
            &[alternate.clone(), model],
        ));
    }

    #[tokio::test]
    async fn alternate_advertised_model_and_effort_ids_work_without_preserving_stale_context()
    -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_ALTERNATE_CONFIG_IDS".into(), "1".into()),
                ("FAKE_CONFIG_USAGE".into(), "1".into()),
            ],
        )
        .await?;
        let target: SessionTarget = serde_json::from_value(target)?;
        let initial = engine.snapshot().await;
        assert_eq!(initial["active"]["usage"]["used"], 1234);
        let revision = initial["active"]["configRevision"].as_u64().unwrap();
        engine
            .set_config_option(&target, "model_choice", "demo-gpt", revision)
            .await?;
        let changed = engine.snapshot().await;
        assert!(changed["active"]["usage"]["used"].is_null());
        assert!(changed["active"]["usage"]["size"].is_null());
        assert_eq!(changed["active"]["usage"]["cost"]["amount"], 0.75);
        let revision = changed["active"]["configRevision"].as_u64().unwrap();
        engine
            .set_config_option(&target, "effort", "low", revision)
            .await?;
        let changed = engine.snapshot().await;
        assert!(
            changed["active"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["id"] == "effort" && option["currentValue"] == "low")
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_model_categories_cannot_be_changed() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_AMBIGUOUS_MODEL".into(), "1".into())],
        )
        .await?;
        let target: SessionTarget = serde_json::from_value(target)?;
        let initial = engine.snapshot().await;
        let revision = initial["active"]["configRevision"].as_u64().unwrap();
        for id in ["model", "other_model"] {
            assert!(
                engine
                    .set_config_option(&target, id, "demo-gpt", revision)
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            engine.snapshot().await["active"]["configRevision"],
            revision
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[test]
    fn model_category_does_not_authorize_known_policy_settings() {
        let option = json!({"id":"allow_all","category":"model","type":"select",
            "options":[{"value":"true"}]});
        assert!(!configurable(&option, "allow_all", "true"));
        assert!(!safe_model_id("context"));
        assert!(!safe_model_id("mode"));
        assert!(!configurable(
            &json!({"id":"mode","category":"model","type":"select",
            "options":[{"value":"https://agentclientprotocol.com/protocol/session-modes#autopilot"}]}),
            "mode",
            "https://agentclientprotocol.com/protocol/session-modes#autopilot"
        ));
        assert!(safe_model_id("model_choice"));
    }

    #[tokio::test]
    async fn session_mode_switches_preserve_manual_approval_and_gate_autopilot() -> Result<()> {
        const AGENT: &str = "https://agentclientprotocol.com/protocol/session-modes#agent";
        const PLAN: &str = "https://agentclientprotocol.com/protocol/session-modes#plan";
        const AUTOPILOT: &str = "https://agentclientprotocol.com/protocol/session-modes#autopilot";
        for yolo_requested in [false, true] {
            let temp = tempdir()?;
            let workspace = temp.path().join("project");
            std::fs::create_dir(&workspace)?;
            let store = Store::open(&temp.path().join("data"))?;
            store.add_workspace(&workspace)?;
            let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
            let remove_env = std::env::vars_os()
                .filter_map(|(key, _)| key.into_string().ok())
                .filter(|key| key.starts_with("FAKE_"))
                .collect();
            let engine =
                SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                    .with_removed_environment(remove_env)
                    .with_environment(vec![("FAKE_SESSION_MODES".into(), "1".into())])
                    .with_test_timeouts();
            let _subscription = engine.subscribe().await;
            let target: SessionTarget = serde_json::from_value(
                engine
                    .open_new(
                        &workspace,
                        CopilotLaunch {
                            yolo_requested,
                            ..Default::default()
                        },
                    )
                    .await?,
            )?;
            for mode in [PLAN, AGENT] {
                let revision = engine.snapshot().await["active"]["configRevision"]
                    .as_u64()
                    .unwrap();
                engine
                    .set_config_option(&target, "mode", mode, revision)
                    .await?;
                let snapshot = engine.snapshot().await;
                let configs = snapshot["active"]["configOptions"].as_array().unwrap();
                assert!(
                    configs
                        .iter()
                        .any(|option| option["id"] == "mode" && option["currentValue"] == mode)
                );
                if !yolo_requested {
                    assert!(approval_changes(configs)?.is_empty());
                }
            }
            let revision = engine.snapshot().await["active"]["configRevision"]
                .as_u64()
                .unwrap();
            assert!(
                engine
                    .set_config_option(&target, "mode", "autopilot", revision)
                    .await
                    .is_err()
            );
            let changed = engine
                .set_config_option(&target, "mode", AUTOPILOT, revision)
                .await;
            assert_eq!(changed.is_ok(), yolo_requested);
            assert_eq!(engine.snapshot().await["phase"], "idle");
            if !yolo_requested {
                assert_eq!(
                    engine.snapshot().await["active"]["configRevision"],
                    revision
                );
            }
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn configuration_invalidates_only_context_measurements_until_a_later_update() -> Result<()>
    {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    ("FAKE_LIVE_CONTEXT".into(), "1".into()),
                    ("FAKE_CONFIG_USAGE".into(), "1".into()),
                ])
                .with_test_timeouts();
        let mut subscription = engine.subscribe().await;
        let target: SessionTarget = serde_json::from_value(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?,
        )?;
        let initial = engine.snapshot().await;
        let revision = initial["active"]["configRevision"].as_u64().unwrap();
        assert_eq!(initial["active"]["usage"]["used"], 1234);
        engine
            .set_config_option(&target, "model", "demo-sonnet", revision)
            .await?;
        let unchanged = engine.snapshot().await;
        assert_eq!(unchanged["active"]["configRevision"], revision);
        assert_eq!(unchanged["active"]["usage"], initial["active"]["usage"]);

        engine
            .set_config_option(&target, "model", "demo-gpt", revision)
            .await?;
        let changed = engine.snapshot().await;
        assert!(changed["active"]["usage"]["used"].is_null());
        assert!(changed["active"]["usage"]["size"].is_null());
        assert_eq!(changed["active"]["usage"]["cost"]["amount"], 0.75);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if event["data"]["phase"] == "configuring"
                    && event["data"]["active"]["usage"]["cost"]["amount"] == 0.75
                {
                    assert!(event["data"]["active"]["usage"]["used"].is_null());
                    assert!(event["data"]["active"]["usage"]["size"].is_null());
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;

        engine
            .submit(&target.session_id, &target.epoch, "hello")
            .await?;
        wait_idle(&engine).await?;
        let recovered = engine.snapshot().await;
        assert_eq!(recovered["active"]["usage"]["used"], 4441);
        assert_eq!(recovered["active"]["usage"]["size"], 200000);
        let revision = recovered["active"]["configRevision"].as_u64().unwrap();
        engine
            .set_config_option(&target, "reasoning_effort", "low", revision)
            .await?;
        let reasoning = engine.snapshot().await;
        assert_eq!(reasoning["active"]["usage"], recovered["active"]["usage"]);
        let revision = reasoning["active"]["configRevision"].as_u64().unwrap();
        engine
            .set_config_option(&target, "context_tier", "long_context", revision)
            .await?;
        let context = engine.snapshot().await;
        assert!(context["active"]["usage"]["used"].is_null());
        assert!(context["active"]["usage"]["size"].is_null());
        assert_eq!(context["active"]["usage"]["cost"]["amount"], 0.75);
        engine
            .submit(&target.session_id, &target.epoch, "no-permission")
            .await?;
        wait_idle(&engine).await?;
        let recovered = engine.snapshot().await;
        assert_eq!(recovered["active"]["usage"]["size"], 872000);
        let cost = recovered["active"]["usage"]["cost"].clone();
        engine
            .submit(&target.session_id, &target.epoch, "external-config-change")
            .await?;
        wait_idle(&engine).await?;
        let external = engine.snapshot().await;
        assert!(external["active"]["usage"]["used"].is_null());
        assert!(external["active"]["usage"]["size"].is_null());
        assert_eq!(external["active"]["usage"]["cost"], cost);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn configuration_response_can_invalidate_context_after_an_unrelated_setting() -> Result<()>
    {
        for mode in ["response-only", "notify"] {
            let (_temp, engine, _subscription, target) = fixture_engine_with_environment(
                Duration::from_millis(80),
                vec![("FAKE_CONFIG_SIDE_EFFECT".into(), mode.into())],
            )
            .await?;
            let target: SessionTarget = serde_json::from_value(target)?;
            let initial = engine.snapshot().await;
            assert_eq!(initial["active"]["usage"]["used"], 1234);
            let revision = initial["active"]["configRevision"].as_u64().unwrap();
            engine
                .set_config_option(&target, "reasoning_effort", "low", revision)
                .await?;
            let changed = engine.snapshot().await;
            assert!(changed["active"]["usage"]["used"].is_null());
            assert!(changed["active"]["usage"]["size"].is_null());
            assert_eq!(
                changed["active"]["usage"]["cost"]["amount"],
                if mode == "notify" {
                    json!(0.75)
                } else {
                    json!(0)
                }
            );
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn configuration_requires_an_advertised_choice_and_current_revision() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let target: SessionTarget = serde_json::from_value(target)?;
        let snapshot = engine.snapshot().await;
        let revision = snapshot["active"]["configRevision"].as_u64().unwrap();
        engine
            .set_config_option(&target, "model", "demo-gpt", revision)
            .await?;
        let snapshot = engine.snapshot().await;
        let config = snapshot["active"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == "model")
            .unwrap();
        assert_eq!(config["currentValue"], "demo-gpt");
        let next_revision = snapshot["active"]["configRevision"].as_u64().unwrap();
        assert!(next_revision > revision);
        assert!(
            engine
                .set_config_option(&target, "model", "demo-sonnet", revision)
                .await
                .is_err()
        );
        assert!(
            engine
                .set_config_option(&target, "model", "not-offered", next_revision)
                .await
                .is_err()
        );
        assert!(
            engine
                .set_config_option(&target, "allow_all", "true", next_revision)
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["phase"], "idle");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn unconfirmed_configuration_takes_the_agent_offline() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_CONFIG_UNCONFIRMED".into(), "1".into())]);
        let _subscription = engine.subscribe().await;
        let target: SessionTarget = serde_json::from_value(
            engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?,
        )?;
        let revision = engine.snapshot().await["active"]["configRevision"]
            .as_u64()
            .unwrap();
        assert!(
            engine
                .set_config_option(&target, "model", "demo-gpt", revision)
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["phase"], "offline");
        assert!(
            engine
                .submit(&target.session_id, &target.epoch, "no-permission")
                .await
                .is_err()
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn history_search_matches_metadata_and_streamed_chunks_without_guessing_archives()
    -> Result<()> {
        let (_temp, engine, _subscription, _target) = fixture_engine().await?;
        let workspace_id = engine.shared.store.lock().unwrap().list_workspaces()?[0].0;
        let row = engine.snapshot().await["active"]["rowId"].as_i64().unwrap();
        {
            let store = engine.shared.store.lock().unwrap();
            for text in ["こん", "にちは"] {
                store.append_event(Some(row), "update", &json!({"type":"update","turn":"t1","data":{
                    "sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":text}}}))?;
            }
            store.upsert_agent("search-test", "test", "fake")?;
            store.add_session(
                "search-test",
                "archived-one",
                workspace_id,
                &json!({"title":"archived marker","archived":true}),
            )?;
        }
        let result = engine
            .search_history("こんにちは", true, false, None, 25)
            .await?;
        assert!(
            result
                .hits
                .iter()
                .any(|hit| hit.session.id == row && hit.matched == "body")
        );
        assert!(
            engine
                .search_history("archived marker", false, false, None, 25)
                .await?
                .hits
                .is_empty()
        );
        assert_eq!(
            engine
                .search_history("archived marker", false, true, None, 25)
                .await?
                .hits
                .len(),
            1
        );
        assert!(
            engine
                .search_history("", true, false, None, 25)
                .await
                .is_err()
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn history_search_timeout_before_progress_is_retryable() -> Result<()> {
        let (_temp, engine, _subscription, _target) = fixture_engine().await?;
        let row = engine.snapshot().await["active"]["rowId"].as_i64().unwrap();
        let limits = HistorySearchLimits {
            duration: Duration::ZERO,
            records: 10,
            bytes: 1024,
        };
        for before in [None, Some(row + 1)] {
            let error = engine
                .search_history_with_limits("needle", false, true, before, 25, limits)
                .await
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<crate::history_search::SearchNoProgress>()
                    .is_some()
            );
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn history_search_continues_with_older_sessions_after_a_body_limit() -> Result<()> {
        let (_temp, engine, _subscription, _target) = fixture_engine().await?;
        let (older, newest) = {
            let store = engine.shared.store.lock().unwrap();
            let workspace = store.list_workspaces()?[0].0;
            store.upsert_agent("limit-test", "test", "fake")?;
            let older = store.add_session(
                "limit-test",
                "older",
                workspace,
                &json!({"title":"needle-meta"}),
            )?;
            let newest = store.add_session(
                "limit-test",
                "newest",
                workspace,
                &json!({"title":"unmatched"}),
            )?;
            for number in 0..3 {
                store.append_event(
                    Some(newest),
                    "user",
                    &json!({"type":"user","data":{"text":format!("chunk {number}")}}),
                )?;
            }
            (older, newest)
        };
        let limits = HistorySearchLimits {
            duration: Duration::from_secs(30),
            records: 1,
            bytes: 1024 * 1024,
        };
        let first = engine
            .search_history_with_limits("needle-meta", true, true, None, 1, limits)
            .await?;
        assert!(first.partial && first.truncated_session);
        assert_eq!(first.next_before, Some(newest));
        assert!(first.hits.is_empty());
        let second = engine
            .search_history_with_limits("needle-meta", true, true, first.next_before, 1, limits)
            .await?;
        assert!(!second.partial && !second.truncated_session);
        assert_eq!(second.hits.len(), 1);
        assert_eq!(second.hits[0].session.id, older);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn history_search_rejects_replaced_sessions_between_pages_or_before_return() -> Result<()>
    {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        for metadata_match in [false, true] {
            let (temp, engine, _subscription, _target) = fixture_engine().await?;
            let row = {
                let store = engine.shared.store.lock().unwrap();
                let workspace = store.list_workspaces()?[0].0;
                store.upsert_agent("original", "test", "fake")?;
                store.upsert_agent("replacement", "test", "fake")?;
                let row = store.add_session(
                    "original",
                    "same-session",
                    workspace,
                    &json!({"title":if metadata_match { "needle" } else { "unmatched" }}),
                )?;
                if !metadata_match {
                    store.append_event(
                        Some(row),
                        "user",
                        &json!({"type":"user","data":{"text":"needle"}}),
                    )?;
                    for _ in 0..100 {
                        store.append_event(
                            Some(row),
                            "user",
                            &json!({"type":"user","data":{"text":"unmatched"}}),
                        )?;
                    }
                }
                row
            };
            let mut search = Box::pin(engine.search_history("needle", true, true, None, 25));
            poll_fn(|cx| {
                assert!(matches!(search.as_mut().poll(cx), Poll::Pending));
                Poll::Ready(())
            })
            .await;
            let db =
                rusqlite::Connection::open(temp.path().join("data").join(crate::store::DB_NAME))?;
            db.pragma_update(None, "foreign_keys", false)?;
            let (workspace, metadata): (Option<i64>, String) = db.query_row(
                "SELECT workspace_id,metadata FROM sessions WHERE id=?1",
                [row],
                |record| Ok((record.get(0)?, record.get(1)?)),
            )?;
            db.execute("DELETE FROM sessions WHERE id=?1", [row])?;
            db.execute("INSERT INTO sessions(id,agent_profile_id,agent_session_id,workspace_id,metadata) VALUES(?1,'replacement','same-session',?2,?3)",
                rusqlite::params![row, workspace, metadata])?;
            drop(db);
            let error = search
                .await
                .expect_err("replaced session must not produce a search hit");
            assert!(error.downcast_ref::<SavedSessionChanged>().is_some());
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn goals_are_workspace_scoped_revision_checked_and_not_recreated_after_deletion()
    -> Result<()> {
        let (temp, engine, subscription, target) = fixture_engine().await?;
        let target: SessionTarget = serde_json::from_value(target)?;
        let workspace_id = engine.shared.store.lock().unwrap().list_workspaces()?[0].0;
        let id = Uuid::new_v4().to_string();
        let fields = GoalFields {
            title: "  Ship  ".into(),
            now: "doing".into(),
            blocker: "".into(),
            next: "test".into(),
        };
        let created = engine
            .create_goal(&target, workspace_id, &id, &fields)
            .await?;
        assert_eq!(created.fields.title, "Ship");
        assert_eq!(created.revision, 1);
        assert_eq!(
            engine
                .create_goal(&target, workspace_id, &id, &fields)
                .await?
                .revision,
            1
        );
        let changed = GoalFields {
            title: "Other".into(),
            ..fields.clone()
        };
        assert!(
            engine
                .create_goal(&target, workspace_id, &id, &changed)
                .await
                .is_err()
        );
        assert!(engine.goals(&target, workspace_id + 999).await.is_err());
        let stale = SessionTarget {
            session_id: target.session_id.clone(),
            epoch: "stale".into(),
        };
        assert!(engine.goals(&stale, workspace_id).await.is_err());
        let updated = engine
            .update_goal(&target, workspace_id, &id, 1, &changed)
            .await?;
        assert_eq!(updated.revision, 2);
        assert!(
            engine
                .update_goal(&target, workspace_id, &id, 1, &fields)
                .await
                .is_err()
        );
        assert!(
            engine
                .delete_goal(&target, workspace_id, &id, 1)
                .await
                .is_err()
        );
        engine.delete_goal(&target, workspace_id, &id, 2).await?;
        assert!(
            engine
                .create_goal(&target, workspace_id, &id, &fields)
                .await
                .is_err()
        );
        engine.shutdown().await?;
        drop(subscription);
        drop(engine);
        let store = Store::open(&temp.path().join("data"))?;
        let cwd = std::fs::canonicalize(temp.path().join("project"))?;
        assert!(store.goals(cwd.to_str().unwrap())?.is_empty());
        assert!(
            store
                .create_goal(cwd.to_str().unwrap(), &id, &fields)
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_reference_sends_only_confirmed_link_and_rejects_changed_or_outside_paths()
    -> Result<()> {
        let (temp, engine, _subscription, target) = fixture_engine().await?;
        let workspace = temp.path().join("project");
        let name = "日本語 #.txt";
        std::fs::write(workspace.join(name), "synthetic file content")?;
        let workspace_id = engine.shared.store.lock().unwrap().list_workspaces()?[0].0;
        let session: SessionTarget = serde_json::from_value(target.clone())?;
        let read = engine
            .read_file(FileTarget {
                session: &session,
                workspace_id,
                path: name,
            })
            .await?;
        let mut reference = FileReference {
            workspace_id,
            path: name.into(),
            version: read.version,
        };
        std::fs::write(workspace.join(name), "changed before send")?;
        let operation = Uuid::new_v4().to_string();
        let error = engine
            .submit_once_with_references(
                &session.session_id,
                &session.epoch,
                "reference-check",
                None,
                &operation,
                &[reference.clone()],
            )
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<ReferenceChanged>().is_some());
        assert_eq!(engine.snapshot().await["phase"], "idle");
        reference.version = engine
            .read_file(FileTarget {
                session: &session,
                workspace_id,
                path: name,
            })
            .await?
            .version;
        let sent = engine
            .submit_once_with_references(
                &session.session_id,
                &session.epoch,
                "reference-check",
                None,
                &operation,
                &[reference.clone()],
            )
            .await?;
        assert!(!sent.already_recorded);
        wait_idle(&engine).await?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let response = history
            .records
            .iter()
            .filter_map(|row| row.payload.as_ref())
            .filter_map(|event| event.pointer("/data/content/text").and_then(Value::as_str))
            .find(|text| text.starts_with("[{") && text.contains("resource_link"))
            .context("fake agent did not receive the prompt")?;
        let blocks: Value = serde_json::from_str(response)?;
        assert_eq!(blocks[1]["type"], "resource_link");
        assert_eq!(blocks[1]["name"], name);
        assert!(
            blocks[1]["uri"]
                .as_str()
                .unwrap()
                .ends_with("/%E6%97%A5%E6%9C%AC%E8%AA%9E%20%23.txt")
        );
        assert!(!response.contains("changed before send"));
        let recorded_user = history
            .records
            .iter()
            .filter_map(|row| row.payload.as_ref())
            .find(|event| {
                event.get("type").and_then(Value::as_str) == Some("user")
                    && event.pointer("/data/text").and_then(Value::as_str)
                        == Some("reference-check")
            })
            .context("recorded prompt missing")?;
        let uri = blocks[1]["uri"].as_str().context("sent URI missing")?;
        assert_eq!(
            recorded_user["data"]["resourceLinkDigests"][0]["uriSha256"],
            format!("{:x}", Sha256::digest(uri.as_bytes()))
        );
        assert_eq!(
            recorded_user["data"]["resourceLinkDigests"][0]["nameSha256"],
            format!("{:x}", Sha256::digest(name.as_bytes()))
        );
        assert!(!recorded_user.to_string().contains(uri));
        assert!(
            engine
                .submit_once_with_references(
                    &session.session_id,
                    &session.epoch,
                    "reference-check",
                    None,
                    &operation,
                    &[reference.clone()]
                )
                .await?
                .already_recorded
        );
        let only_reference = engine
            .submit_once_with_references(
                &session.session_id,
                &session.epoch,
                "",
                None,
                &Uuid::new_v4().to_string(),
                &[reference.clone()],
            )
            .await?;
        assert!(!only_reference.already_recorded);
        wait_idle(&engine).await?;
        let page = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let blocks = page
            .records
            .iter()
            .filter_map(|row| row.payload.as_ref())
            .filter_map(|event| event.pointer("/data/content/text").and_then(Value::as_str))
            .filter_map(|text| serde_json::from_str::<Value>(text).ok())
            .rfind(|blocks| {
                blocks.as_array().is_some_and(|items| items.len() == 1)
                    && blocks[0]["type"] == "resource_link"
            })
            .context("fake agent did not receive the reference-only prompt")?;
        assert_eq!(blocks.as_array().map(Vec::len), Some(1));
        assert_eq!(blocks[0]["type"], "resource_link");
        assert_eq!(blocks[0]["name"], name);
        assert!(
            page.records
                .iter()
                .filter_map(|row| row.payload.as_ref())
                .any(|event| {
                    event.get("type").and_then(Value::as_str) == Some("user")
                        && event.pointer("/data/text").and_then(Value::as_str) == Some("")
                        && event
                            .pointer("/data/references/0/path")
                            .and_then(Value::as_str)
                            == Some(name)
                })
        );
        reference.path = "../outside.txt".into();
        assert!(
            engine
                .submit_once_with_references(
                    &session.session_id,
                    &session.epoch,
                    "reference-check",
                    None,
                    &Uuid::new_v4().to_string(),
                    &[reference]
                )
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["phase"], "idle");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn resumes_same_workspace_without_duplicating_local_history() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_SESSION_FILE"),
                    temp.path().join("fake-sessions.json").into_os_string(),
                )]);
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        assert_eq!(
            engine.snapshot().await["active"]["agentProfileId"],
            "copilot"
        );
        engine
            .submit(
                opened["sessionId"].as_str().unwrap(),
                opened["epoch"].as_str().unwrap(),
                "no-permission",
            )
            .await?;
        wait_idle(&engine).await?;
        let (row_id, before) = {
            let store = engine.shared.store.lock().unwrap();
            let row = store.list_sessions()?[0].id;
            (
                row,
                serde_json::to_value(store.history_page(row, None, 100)?)?,
            )
        };
        let reopened = engine
            .open_existing(row_id, CopilotLaunch::default(), None)
            .await?;
        assert_eq!(reopened["sessionId"], opened["sessionId"]);
        assert_ne!(reopened["epoch"], opened["epoch"]);
        assert_eq!(
            engine.snapshot().await["active"]["agentProfileId"],
            "copilot"
        );
        assert_eq!(
            engine.snapshot().await["active"]["agentReplayNotMerged"],
            true
        );
        {
            let store = engine.shared.store.lock().unwrap();
            assert_eq!(store.list_sessions()?.len(), 1);
            assert_eq!(
                serde_json::to_value(store.history_page(row_id, None, 100)?)?,
                before
            );
        }
        let other_row = {
            let store = engine.shared.store.lock().unwrap();
            let saved = store.session(row_id)?;
            let (workspace_id, _) = store.authorize_workspace(&workspace)?;
            store.upsert_agent("other-profile", "copilot", "node")?;
            store.add_session(
                "other-profile",
                &saved.agent_session_id,
                workspace_id,
                &saved.metadata,
            )?
        };
        let other = engine
            .open_existing(other_row, CopilotLaunch::default(), None)
            .await?;
        let snapshot = engine.snapshot().await;
        assert_eq!(other["sessionId"], opened["sessionId"]);
        assert_eq!(snapshot["active"]["rowId"], other_row);
        assert_eq!(snapshot["active"]["agentProfileId"], "other-profile");
        assert_eq!(snapshot["active"]["epoch"], other["epoch"]);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_load_preserves_the_saved_session_history_and_draft() -> Result<()> {
        for code in [-32002, -32603, -32602] {
            let temp = tempdir()?;
            let workspace = temp.path().join("project");
            std::fs::create_dir(&workspace)?;
            let store = Store::open(&temp.path().join("data"))?;
            store.add_workspace(&workspace)?;
            let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
            let remove_env = std::env::vars_os()
                .filter_map(|(key, _)| key.into_string().ok())
                .filter(|key| key.starts_with("FAKE_"))
                .collect();
            let engine =
                SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                    .with_removed_environment(remove_env)
                    .with_environment(vec![
                        (
                            "FAKE_SESSION_FILE".into(),
                            temp.path().join("fake-sessions.json").into_os_string(),
                        ),
                        ("FAKE_OPEN_ERROR_METHOD".into(), "session/load".into()),
                        ("FAKE_OPEN_ERROR_CODE".into(), code.to_string().into()),
                    ]);
            let _subscription = engine.subscribe().await;
            let opened = engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?;
            let session = opened["sessionId"].as_str().unwrap();
            engine
                .submit(session, opened["epoch"].as_str().unwrap(), "no-permission")
                .await?;
            wait_idle(&engine).await?;
            let (row, workspace_id, history, draft) = {
                let store = engine.shared.store.lock().unwrap();
                let row = store.list_sessions()?[0].id;
                let (workspace_id, _) = store.authorize_workspace(&workspace)?;
                let draft = store.save_file_draft(DraftWrite {
                    session_id: row,
                    workspace_id,
                    relative_path: "draft.txt",
                    text: "saved WIP",
                    base_version: None,
                    expected_revision: None,
                })?;
                (
                    row,
                    workspace_id,
                    serde_json::to_value(store.history_page(row, None, 100)?)?,
                    serde_json::to_value(draft)?,
                )
            };
            let error = engine
                .open_existing(row, CopilotLaunch::default(), None)
                .await
                .unwrap_err();
            let state = engine.snapshot().await;
            assert_eq!(state["phase"], "offline");
            match code {
                -32002 => {
                    assert!(error.is::<AgentLoadResourceNotFound>());
                    assert_eq!(state["error"], AgentLoadResourceNotFound::MESSAGE);
                }
                -32603 => {
                    assert!(error.is::<AgentLoadInternalError>());
                    assert_eq!(state["error"], AgentLoadInternalError::MESSAGE);
                }
                _ => {
                    assert_eq!(error.downcast_ref::<AcpRemoteError>().unwrap().code, code);
                    assert_ne!(state["error"], AgentLoadInternalError::MESSAGE);
                }
            }
            {
                let store = engine.shared.store.lock().unwrap();
                let sessions = store.list_sessions()?;
                assert_eq!(sessions.len(), 1, "a failed resume must not create a chat");
                assert_eq!(sessions[0].id, row);
                assert_eq!(sessions[0].agent_session_id, session);
                assert_eq!(
                    serde_json::to_value(store.history_page(row, None, 100)?)?,
                    history
                );
                assert_eq!(
                    serde_json::to_value(store.file_draft(row, workspace_id, "draft.txt")?)?,
                    draft
                );
            }
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn internal_error_on_new_session_keeps_its_remote_type() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    ("FAKE_OPEN_ERROR_METHOD".into(), "session/new".into()),
                    ("FAKE_OPEN_ERROR_CODE".into(), "-32603".into()),
                ]);
        let error = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .unwrap_err();
        assert_eq!(error.downcast_ref::<AcpRemoteError>().unwrap().code, -32603);
        assert!(engine.sessions()?.is_empty());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_during_previous_agent_exit_does_not_start_another_session() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let marker = temp.path().join("previous-eof");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    ("FAKE_IGNORE_EOF".into(), "1".into()),
                    ("FAKE_EOF_MARKER".into(), marker.clone().into_os_string()),
                ]),
        );
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let old_peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let opening = {
            let engine = engine.clone();
            let workspace = workspace.clone();
            tokio::spawn(async move { engine.open_new(&workspace, CopilotLaunch::default()).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await??;
        assert!(opening.await?.is_err());
        assert_eq!(engine.sessions()?.len(), 1);
        assert_eq!(engine.snapshot().await["phase"], "offline");
        assert!(engine.shared.runtime.lock().await.peer.is_none());
        assert!(old_peer.child_exited_for_test().await?);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_during_agent_initialization_reaps_the_registered_child() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_INITIALIZE_DELAY_MS".into(), "2000".into())]),
        );
        let opening = {
            let engine = engine.clone();
            let workspace = workspace.clone();
            tokio::spawn(async move { engine.open_new(&workspace, CopilotLaunch::default()).await })
        };
        let peer = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = engine.shared.runtime.lock().await;
                if state.phase == "loading"
                    && let Some(peer) = state.peer.clone()
                {
                    return peer;
                }
                drop(state);
                tokio::task::yield_now().await;
            }
        })
        .await?;
        tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await??;
        assert!(opening.await?.is_err());
        assert!(peer.is_closed());
        assert!(peer.child_exited_for_test().await?);
        assert!(engine.sessions()?.is_empty());
        assert!(engine.shared.runtime.lock().await.peer.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn compatible_switch_reuses_process_but_reloading_a_seen_id_restarts_it() -> Result<()> {
        let saved_peer = tempdir()?;
        let (temp, engine, _subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_UPDATE".into(), "1".into()),
                ("FAKE_SESSION_INFO".into(), "1".into()),
                (
                    "FAKE_SESSION_FILE".into(),
                    saved_peer.path().join("sessions.json").into_os_string(),
                ),
            ],
        )
        .await?;
        let first_row = engine.sessions()?[0].id;
        let first_peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "test launch could not be identified"
            );
            state.peer.clone().unwrap()
        };
        let second_cwd = temp.path().join("second project");
        std::fs::create_dir(&second_cwd)?;
        engine
            .shared
            .store
            .lock()
            .unwrap()
            .add_workspace(&second_cwd)?;
        let second = engine
            .open_new(&second_cwd, CopilotLaunch::default())
            .await?;
        assert_ne!(first["sessionId"], second["sessionId"]);
        assert_ne!(first["epoch"], second["epoch"]);
        let second_peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(Arc::ptr_eq(&first_peer, &second_peer));
        assert!(!first_peer.child_exited_for_test().await?);
        assert!(
            engine
                .submit(
                    first["sessionId"].as_str().unwrap(),
                    first["epoch"].as_str().unwrap(),
                    "stale"
                )
                .await
                .is_err()
        );
        let first_history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(first_row, None, 100)?;
        assert!(
            first_history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
                .any(
                    |event| event.pointer("/data/content/text").and_then(Value::as_str)
                        == Some("synthetic final close update")
                )
        );
        let second_row = engine.snapshot().await["active"]["rowId"].as_i64().unwrap();
        let second_history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(second_row, None, 100)?;
        assert!(
            !second_history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
                .any(
                    |event| event.pointer("/data/content/text").and_then(Value::as_str)
                        == Some("synthetic final close update")
                )
        );
        let session = second["sessionId"].as_str().unwrap();
        let epoch = second["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "/session info").await?;
        wait_idle(&engine).await?;
        assert!(!engine.shared.runtime.lock().await.peer_reuse_blocked);
        let reopened = engine
            .open_existing(first_row, CopilotLaunch::default(), None)
            .await?;
        assert_eq!(reopened["sessionId"], first["sessionId"]);
        assert_ne!(reopened["epoch"], first["epoch"]);
        let third_peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&first_peer, &third_peer));
        assert!(first_peer.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_switch_restarts_when_filtered_child_path_changes() -> Result<()> {
        let outer_temp = tempdir()?;
        let outer = outer_temp.path().canonicalize()?.join("outer");
        let workspace = outer.join("nested");
        let project_bin = outer.join("bin");
        std::fs::create_dir_all(outer.join(".git"))?;
        std::fs::create_dir_all(&workspace)?;
        std::fs::create_dir_all(&project_bin)?;
        std::fs::write(workspace.join(".git"), b"gitdir: unused")?;
        let mut entries = vec![project_bin.clone()];
        entries.extend(std::env::split_paths(&absolute_test_path()?));
        let path = std::env::join_paths(entries)?;
        let (_temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), path),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
            ],
        )
        .await?;
        let first_peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "test launch was not identified"
            );
            state.peer.clone().unwrap()
        };
        engine
            .shared
            .store
            .lock()
            .unwrap()
            .add_workspace(&workspace)?;
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let second_peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&first_peer, &second_peer));
        assert!(first_peer.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_process_origin_forces_a_fresh_agent() -> Result<()> {
        let (temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
            ],
        )
        .await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let original = temp.path().join("project");
        std::fs::rename(&original, temp.path().join("moved-project"))?;
        std::fs::create_dir(&original)?;
        let second = temp.path().join("second-project");
        std::fs::create_dir(&second)?;
        engine.shared.store.lock().unwrap().add_workspace(&second)?;
        engine.open_new(&second, CopilotLaunch::default()).await?;
        let replacement = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&peer, &replacement));
        assert!(peer.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_notification_during_close_prevents_reuse() -> Result<()> {
        let (temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_TOOL_UPDATE".into(), "1".into()),
            ],
        )
        .await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        let replacement = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&peer, &replacement));
        assert!(peer.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permission_on_reused_process_is_bound_to_current_session_and_then_restarts()
    -> Result<()> {
        let (temp, engine, mut subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
            ],
        )
        .await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let second = engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        assert!(Arc::ptr_eq(
            &peer,
            engine.shared.runtime.lock().await.peer.as_ref().unwrap()
        ));
        let session = second["sessionId"].as_str().unwrap();
        let epoch = second["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask for permission").await?;
        let permission = wait_for_permission(&mut subscription).await?;
        assert_eq!(permission["sessionId"], session);
        assert!(
            engine
                .answer_permission(
                    first["sessionId"].as_str().unwrap(),
                    first["epoch"].as_str().unwrap(),
                    permission["id"].as_str().unwrap(),
                    None
                )
                .await
                .is_err()
        );
        engine
            .answer_permission(session, epoch, permission["id"].as_str().unwrap(), None)
            .await?;
        wait_idle(&engine).await?;
        assert!(engine.shared.runtime.lock().await.peer_reuse_blocked);
        engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        let replacement = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&peer, &replacement));
        assert!(peer.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changed_launch_arguments_or_environment_restart_the_process() -> Result<()> {
        let (temp, mut engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
            ],
        )
        .await?;
        let first = engine.shared.runtime.lock().await.peer.clone().unwrap();
        engine
            .open_new(
                &temp.path().join("project"),
                CopilotLaunch {
                    model: Some("demo-gpt".into()),
                    ..Default::default()
                },
            )
            .await?;
        let second = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(first.child_exited_for_test().await?);
        engine
            .env_overrides
            .push(("SYNTHETIC_SETTING".into(), "changed".into()));
        engine
            .open_new(
                &temp.path().join("project"),
                CopilotLaunch {
                    model: Some("demo-gpt".into()),
                    ..Default::default()
                },
            )
            .await?;
        let third = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(!Arc::ptr_eq(&second, &third));
        assert!(second.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_configuration_or_permission_interaction_prevents_process_reuse() -> Result<()>
    {
        for scenario in ["configuration", "permission", "tool"] {
            let (temp, engine, mut subscription, first) = fixture_engine_with_environment(
                Duration::from_millis(80),
                vec![
                    ("PATH".into(), absolute_test_path()?),
                    ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ],
            )
            .await?;
            let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
            let target: SessionTarget = serde_json::from_value(first.clone())?;
            if scenario == "configuration" {
                let revision = engine.snapshot().await["active"]["configRevision"]
                    .as_u64()
                    .unwrap();
                engine
                    .set_config_option(&target, "model", "demo-gpt", revision)
                    .await?;
            } else if scenario == "permission" {
                engine
                    .submit(&target.session_id, &target.epoch, "ask permission")
                    .await?;
                let permission = wait_for_permission(&mut subscription).await?;
                engine
                    .answer_permission(
                        &target.session_id,
                        &target.epoch,
                        permission["id"].as_str().unwrap(),
                        None,
                    )
                    .await?;
                wait_idle(&engine).await?;
            } else {
                engine
                    .submit(&target.session_id, &target.epoch, "no-permission")
                    .await?;
                wait_idle(&engine).await?;
            }
            assert!(engine.shared.runtime.lock().await.peer_reuse_blocked);
            engine
                .open_new(&temp.path().join("project"), CopilotLaunch::default())
                .await?;
            let replacement = engine.shared.runtime.lock().await.peer.clone().unwrap();
            assert!(!Arc::ptr_eq(&peer, &replacement), "{scenario}");
            assert!(peer.child_exited_for_test().await?);
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_during_a_reusable_session_close_stops_the_same_process() -> Result<()> {
        let log = tempdir()?;
        let log_path = log.path().join("close.jsonl");
        let (temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_DELAY_MS".into(), "1500".into()),
                ("FAKE_CLOSE_LOG".into(), log_path.clone().into_os_string()),
            ],
        )
        .await?;
        let engine = Arc::new(engine);
        let peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "test launch could not be identified"
            );
            state.peer.clone().unwrap()
        };
        let opening = {
            let engine = engine.clone();
            let cwd = temp.path().join("project");
            tokio::spawn(async move { engine.open_new(&cwd, CopilotLaunch::default()).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while !log_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await??;
        assert!(opening.await?.is_err());
        assert!(peer.child_exited_for_test().await?);
        assert_eq!(std::fs::read_to_string(log_path)?.lines().count(), 1);
        assert_eq!(engine.sessions()?.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unconfirmed_close_never_reuses_the_process() -> Result<()> {
        let (temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_ERROR".into(), "1".into()),
            ],
        )
        .await?;
        let peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "test launch could not be identified"
            );
            state.peer.clone().unwrap()
        };
        let error = engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<AgentSessionCloseUnconfirmed>()
                .is_some()
        );
        assert!(peer.child_exited_for_test().await?);
        assert_eq!(engine.sessions()?.len(), 1);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_notifications_from_a_closed_session_do_not_enter_another_history() -> Result<()> {
        let (temp, engine, _subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_LATE_CLOSED_UPDATE".into(), "1".into()),
            ],
        )
        .await?;
        let first_row = engine.sessions()?[0].id;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let second = engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        assert_ne!(first["sessionId"], second["sessionId"]);
        assert!(Arc::ptr_eq(
            &peer,
            engine.shared.runtime.lock().await.peer.as_ref().unwrap()
        ));
        for row in [
            first_row,
            engine.snapshot().await["active"]["rowId"].as_i64().unwrap(),
        ] {
            let history = engine
                .shared
                .store
                .lock()
                .unwrap()
                .history_page(row, None, 100)?;
            assert!(
                !history
                    .records
                    .iter()
                    .filter_map(|record| record.payload.as_ref())
                    .any(
                        |event| event.pointer("/data/content/text").and_then(Value::as_str)
                            == Some("synthetic late closed-session update")
                    )
            );
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn duplicate_session_identity_from_reused_process_fails_without_merging_history()
    -> Result<()> {
        let (temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_DUPLICATE_SESSION_ID".into(), "1".into()),
            ],
        )
        .await?;
        let original = engine.sessions()?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        assert!(
            engine
                .open_new(&temp.path().join("project"), CopilotLaunch::default())
                .await
                .is_err()
        );
        assert_eq!(engine.sessions()?.len(), original.len());
        assert_eq!(engine.snapshot().await["phase"], "offline");
        assert!(peer.child_exited_for_test().await?);
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reused_agent_request_id_cannot_target_a_different_session() -> Result<()> {
        let (temp, engine, _subscription, _first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("PATH".into(), absolute_test_path()?),
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_REUSE_AGENT_REQUEST_ID".into(), "1".into()),
                ("FAKE_LATE_CLOSED_PERMISSION".into(), "1".into()),
            ],
        )
        .await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let second = engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        assert!(Arc::ptr_eq(
            &peer,
            engine.shared.runtime.lock().await.peer.as_ref().unwrap()
        ));
        engine
            .submit(
                second["sessionId"].as_str().unwrap(),
                second["epoch"].as_str().unwrap(),
                "ask permission again",
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if engine.snapshot().await["phase"] == "offline" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let snapshot = engine.snapshot().await;
        assert!(snapshot["permissions"].as_array().unwrap().is_empty());
        assert!(snapshot["error"].as_str().unwrap().contains("要求 ID"));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if peer.child_exited_for_test().await? {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn advertised_session_close_preserves_final_update_before_switching() -> Result<()> {
        let log = tempdir()?;
        let log_path = log.path().join("close.jsonl");
        let (temp, engine, _subscription, first) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_UPDATE".into(), "1".into()),
                ("FAKE_CLOSE_LOG".into(), log_path.clone().into_os_string()),
            ],
        )
        .await?;
        let row = engine.sessions()?[0].id;
        let second = engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        assert_ne!(first["sessionId"], second["sessionId"]);
        let calls: Vec<Value> = std::fs::read_to_string(&log_path)?
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(calls, vec![json!({"sessionId":first["sessionId"]})]);
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        assert!(
            history
                .records
                .iter()
                .filter_map(|r| r.payload.as_ref())
                .any(
                    |event| event.pointer("/data/content/text").and_then(Value::as_str)
                        == Some("synthetic final close update")
                )
        );
        let next_row = engine.snapshot().await["active"]["rowId"]
            .as_i64()
            .context("new session has no row ID")?;
        let next_history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(next_row, None, 100)?;
        assert!(
            !next_history
                .records
                .iter()
                .filter_map(|r| r.payload.as_ref())
                .any(
                    |event| event.pointer("/data/content/text").and_then(Value::as_str)
                        == Some("synthetic final close update")
                )
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn session_close_is_not_sent_without_advertised_capability() -> Result<()> {
        let log = tempdir()?;
        let log_path = log.path().join("close.jsonl");
        let (temp, engine, _subscription, _target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![("FAKE_CLOSE_LOG".into(), log_path.clone().into_os_string())],
        )
        .await?;
        engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        engine.shutdown().await?;
        assert!(!log_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn session_close_not_found_is_an_idempotent_success() -> Result<()> {
        let (temp, engine, _subscription, _target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_NOT_FOUND".into(), "1".into()),
            ],
        )
        .await?;
        engine
            .open_new(&temp.path().join("project"), CopilotLaunch::default())
            .await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_or_hung_session_close_stops_switch_and_reaps_agent() -> Result<()> {
        for flag in ["FAKE_CLOSE_ERROR", "FAKE_CLOSE_HANG"] {
            let (temp, engine, _subscription, _target) = fixture_engine_with_environment(
                Duration::from_millis(80),
                vec![
                    ("FAKE_SESSION_CLOSE".into(), "1".into()),
                    (flag.into(), "1".into()),
                ],
            )
            .await?;
            let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
            let error = tokio::time::timeout(
                Duration::from_secs(6),
                engine.open_new(&temp.path().join("project"), CopilotLaunch::default()),
            )
            .await?
            .unwrap_err();
            assert!(
                error
                    .downcast_ref::<AgentSessionCloseUnconfirmed>()
                    .is_some()
            );
            assert_eq!(engine.sessions()?.len(), 1);
            assert_eq!(engine.snapshot().await["phase"], "offline");
            assert!(peer.child_exited_for_test().await?);
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_closes_running_session_and_retains_final_update() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_UPDATE".into(), "1".into()),
            ],
        )
        .await?;
        let row = engine.sessions()?[0].id;
        engine
            .submit(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                "slow close test",
            )
            .await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await??;
        assert!(peer.child_exited_for_test().await?);
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let events: Vec<_> = history
            .records
            .iter()
            .filter_map(|r| r.payload.as_ref())
            .collect();
        assert!(events.iter().any(|event| event["type"] == "turn_error"));
        assert!(events.iter().any(|event| {
            event.pointer("/data/content/text").and_then(Value::as_str)
                == Some("synthetic final close update")
        }));
        assert!(
            engine
                .open_new(&_temp.path().join("project"), CopilotLaunch::default())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_during_session_close_does_not_send_it_twice_or_start_new_child() -> Result<()>
    {
        let log = tempdir()?;
        let log_path = log.path().join("close.jsonl");
        let (temp, engine, _subscription, _target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_DELAY_MS".into(), "1500".into()),
                ("FAKE_CLOSE_LOG".into(), log_path.clone().into_os_string()),
            ],
        )
        .await?;
        let engine = Arc::new(engine);
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let opening = {
            let engine = engine.clone();
            let workspace = temp.path().join("project");
            tokio::spawn(async move { engine.open_new(&workspace, CopilotLaunch::default()).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while !log_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await??;
        assert!(opening.await?.is_err());
        assert_eq!(std::fs::read_to_string(log_path)?.lines().count(), 1);
        assert_eq!(engine.sessions()?.len(), 1);
        assert!(peer.child_exited_for_test().await?);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_shutdown_waits_for_the_same_session_and_process() -> Result<()> {
        let log = tempdir()?;
        let log_path = log.path().join("close.jsonl");
        let (_temp, engine, _subscription, _target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_DELAY_MS".into(), "800".into()),
                ("FAKE_CLOSE_LOG".into(), log_path.clone().into_os_string()),
            ],
        )
        .await?;
        let engine = Arc::new(engine);
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let first = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.shutdown().await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while !log_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let mut second = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.shutdown().await })
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut second)
                .await
                .is_err()
        );
        first.await??;
        second.await??;
        assert_eq!(std::fs::read_to_string(log_path)?.lines().count(), 1);
        assert!(peer.child_exited_for_test().await?);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_reports_unconfirmed_close_after_reaping_the_child() -> Result<()> {
        let (_temp, engine, _subscription, _target) = fixture_engine_with_environment(
            Duration::from_millis(80),
            vec![
                ("FAKE_SESSION_CLOSE".into(), "1".into()),
                ("FAKE_CLOSE_ERROR".into(), "1".into()),
            ],
        )
        .await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let error = engine.shutdown().await.unwrap_err();
        assert!(
            error
                .downcast_ref::<AgentSessionCloseUnconfirmed>()
                .is_some()
        );
        assert!(peer.child_exited_for_test().await?);
        assert_eq!(engine.snapshot().await["phase"], "offline");
        let repeated = engine.shutdown().await.unwrap_err();
        assert!(
            repeated
                .downcast_ref::<AgentSessionCloseUnconfirmed>()
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn resume_refuses_agent_without_load_capability() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_NO_LOAD_SESSION"),
                    OsString::from("1"),
                )]);
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let error = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<AgentCapabilityError>(),
            Some(&AgentCapabilityError::SessionLoading)
        );
        assert_eq!(
            engine.snapshot().await["error"],
            AgentCapabilityError::SessionLoading.to_string()
        );
        assert_eq!(
            engine.shared.store.lock().unwrap().list_sessions()?.len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn stale_session_target_cannot_replace_current_conversation() -> Result<()> {
        let (temp, engine, _subscription, opened) = fixture_engine().await?;
        let workspace = temp.path().join("project");
        assert!(
            engine
                .open_new_checked(&workspace, CopilotLaunch::default(), None)
                .await
                .is_err()
        );
        let stale = SessionTarget {
            session_id: opened["sessionId"].as_str().unwrap().to_owned(),
            epoch: "stale".into(),
        };
        assert!(
            engine
                .open_new_checked(&workspace, CopilotLaunch::default(), Some(&stale))
                .await
                .is_err()
        );
        assert_eq!(
            engine.snapshot().await["active"]["sessionId"],
            opened["sessionId"]
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn file_edit_uses_the_matching_draft_and_keeps_it_after_save() -> Result<()> {
        let (temp, engine, _subscription, opened) = fixture_engine().await?;
        let path = temp.path().join("project/file.txt");
        std::fs::write(&path, "before\n")?;
        let workspace_id = engine.workspaces()?[0].0;
        let session = SessionTarget {
            session_id: opened["sessionId"].as_str().unwrap().to_owned(),
            epoch: opened["epoch"].as_str().unwrap().to_owned(),
        };
        let file = || FileTarget {
            session: &session,
            workspace_id,
            path: "file.txt",
        };
        let original = engine.read_file(file()).await?;
        let draft = engine
            .write_draft(file(), "after\n", Some(&original.version), None)
            .await?;
        assert!(
            engine
                .save_file_from_draft(file(), draft.revision + 1)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path)?, "before\n");
        let saved = engine.save_file_from_draft(file(), draft.revision).await?;
        assert_eq!(saved.text, "after\n");
        assert_eq!(engine.read_draft(file()).await?.unwrap().text, "after\n");
        let stale = SessionTarget {
            session_id: session.session_id.clone(),
            epoch: "stale".into(),
        };
        assert!(
            engine
                .read_file(FileTarget {
                    session: &stale,
                    workspace_id,
                    path: "file.txt"
                })
                .await
                .is_err()
        );
        engine.delete_draft(file(), draft.revision).await?;
        assert!(engine.read_draft(file()).await?.is_none());
        let new_file = || FileTarget {
            session: &session,
            workspace_id,
            path: "new.txt",
        };
        let new_draft = engine.write_draft(new_file(), "new\n", None, None).await?;
        assert_eq!(
            engine
                .save_file_from_draft(new_file(), new_draft.revision)
                .await?
                .text,
            "new\n"
        );
        assert!(
            engine
                .save_file_from_draft(new_file(), new_draft.revision)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("project/new.txt"))?,
            "new\n"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn first_agent_replay_is_recorded_when_only_controls_exist_locally() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let session_file = temp.path().join("fake-sessions.json");
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_SESSION_FILE"),
                    session_file.clone().into_os_string(),
                )]);
        let mut subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = opened["sessionId"].as_str().unwrap();
        let mut fake_sessions: Value = serde_json::from_slice(&std::fs::read(&session_file)?)?;
        fake_sessions[session]["history"] = json!([
            {"sessionUpdate":"user_message_chunk", "content":{"type":"text","text":"previous prompt"}},
            {"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"previous answer"}}
        ]);
        std::fs::write(&session_file, serde_json::to_vec(&fake_sessions)?)?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let replayed: Vec<_> = history
            .records
            .iter()
            .filter_map(|row| row.payload.as_ref())
            .filter(|event| event["replay"] == true && event["type"] == "update")
            .collect();
        assert!(
            replayed
                .iter()
                .any(|event| event["data"]["content"]["text"] == "previous prompt")
        );
        assert!(
            replayed
                .iter()
                .any(|event| event["data"]["content"]["text"] == "previous answer")
        );
        let mut published = Vec::new();
        while let Ok(event) = subscription.receiver.try_recv() {
            if event["event"] == "record" && event["data"]["replay"] == true {
                published.push(event["data"].clone());
            }
        }
        let published_texts: Vec<_> = published
            .iter()
            .filter_map(|event| event.pointer("/data/content/text").and_then(Value::as_str))
            .collect();
        assert_eq!(published_texts, ["previous prompt", "previous answer"]);
        assert!(published.windows(2).all(|pair| {
            pair[0]["seq"].as_u64().unwrap() + 1 == pair[1]["seq"].as_u64().unwrap()
                && pair[0]["cursor"]["position"].as_i64().unwrap()
                    < pair[1]["cursor"]["position"].as_i64().unwrap()
        }));
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["active"]["agentReplayNotMerged"], false);
        assert_eq!(
            snapshot["active"]["latestCursor"],
            published.last().context("no replay events published")?["cursor"]
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_first_replay_rolls_back_before_retrying_the_full_transcript() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let session_file = temp.path().join("fake-sessions.json");
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_SESSION_FILE"),
                    session_file.clone().into_os_string(),
                )]);
        let mut subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = opened["sessionId"].as_str().unwrap();
        let mut fake_sessions: Value = serde_json::from_slice(&std::fs::read(&session_file)?)?;
        fake_sessions[session]["history"] = json!([
            {"sessionUpdate":"user_message_chunk", "content":{"type":"text","text":"previous prompt"}},
            {"sessionUpdate":"user_message_chunk", "content":{"type":"image","mimeType":"image/png",
                "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg=="}},
            {"sessionUpdate":"session_info_update", "title":"replayed title"},
            {"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"previous answer"}}
        ]);
        std::fs::write(&session_file, serde_json::to_vec(&fake_sessions)?)?;
        let (row, title_before) = {
            let store = engine.shared.store.lock().unwrap();
            let saved = store.list_sessions()?.remove(0);
            (saved.id, saved.metadata["title"].clone())
        };
        while subscription.receiver.try_recv().is_ok() {}
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        db.execute_batch(
            "CREATE TRIGGER fail_replay BEFORE INSERT ON events
            WHEN json_extract(NEW.payload, '$.data.content.text') = 'previous answer'
            BEGIN SELECT RAISE(ABORT, 'synthetic storage failure'); END;",
        )?;
        let error = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await
            .expect_err("the injected storage failure must stop replay import");
        assert!(error.downcast_ref::<InitialHistoryUnavailable>().is_some());
        {
            let store = engine.shared.store.lock().unwrap();
            assert!(!store.has_conversation_history(row)?);
            assert_eq!(store.session(row)?.metadata["title"], title_before);
            assert!(
                !store
                    .history_page(row, None, 100)?
                    .records
                    .iter()
                    .any(|entry| {
                        entry
                            .payload
                            .as_ref()
                            .is_some_and(|event| event["replay"] == true)
                    })
            );
        }
        while let Ok(event) = subscription.receiver.try_recv() {
            assert_ne!(event.pointer("/data/replay"), Some(&Value::Bool(true)));
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM media_assets", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        db.execute_batch("DROP TRIGGER fail_replay")?;
        engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        {
            let store = engine.shared.store.lock().unwrap();
            let history = store.history_page(row, None, 100)?;
            let texts: Vec<_> = history
                .records
                .iter()
                .filter_map(|entry| entry.payload.as_ref())
                .filter(|event| event["replay"] == true)
                .filter_map(|event| event.pointer("/data/content/text").and_then(Value::as_str))
                .collect();
            assert_eq!(texts, ["previous prompt", "previous answer"]);
            assert_eq!(store.session(row)?.metadata["title"], "replayed title");
            let asset = history
                .records
                .iter()
                .filter_map(|entry| entry.payload.as_ref())
                .find_map(|event| {
                    event
                        .pointer("/data/content/assetId")
                        .and_then(Value::as_str)
                })
                .context("replayed image is missing")?;
            assert_eq!(store.read_session_media(row, asset)?.0, "image/png");
        }
        assert_eq!(
            engine.snapshot().await["active"]["agentReplayNotMerged"],
            false
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn reviewed_replay_suffix_preserves_the_prefix_and_is_atomic_on_failure() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let session_file = temp.path().join("fake-sessions.json");
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    session_file.clone().into_os_string(),
                )]);
        let mut subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = opened["sessionId"].as_str().unwrap().to_owned();
        let history = json!([
            {"sessionUpdate":"user_message_chunk", "content":{"type":"text","text":"previous prompt"}},
            {"sessionUpdate":"user_message_chunk", "content":{"type":"image","mimeType":"image/png",
                "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg=="}},
            {"sessionUpdate":"session_info_update", "title":"recovered title"},
            {"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"previous answer"}},
            {"sessionUpdate":"user_message_chunk", "content":{"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="}}
        ]);
        let mut fake_sessions: Value = serde_json::from_slice(&std::fs::read(&session_file)?)?;
        fake_sessions[&session]["history"] = history.clone();
        std::fs::write(&session_file, serde_json::to_vec(&fake_sessions)?)?;
        let (row, original_title, original_count) = {
            let store = engine.shared.store.lock().unwrap();
            let saved = store.list_sessions()?.remove(0);
            for update in history.as_array().unwrap().iter().take(2) {
                let (update, media) = store.externalize_update_media(update)?;
                let event = json!({"type":"update","replay":true,"seq":1,"bootId":"old",
                    "rowId":saved.id,"agentProfileId":saved.agent_profile_id,"sessionId":session,
                    "epoch":"old","turn":null,"data":update});
                store.append_event_with_media(Some(saved.id), "update", &event, &media)?;
            }
            let count = store.history_page(saved.id, None, 100)?.records.len();
            (saved.id, saved.metadata["title"].clone(), count)
        };
        let reopened = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        let target = SessionTarget {
            session_id: session.clone(),
            epoch: reopened["epoch"].as_str().unwrap().into(),
        };
        let plan = engine.plan_replay_recovery(&target).await?;
        assert_eq!((plan.matched, plan.remaining), (2, 5));
        let mut forged = plan.clone();
        forged.digest = "0".repeat(64);
        assert!(
            engine
                .recover_replay_suffix(&target, forged)
                .await
                .unwrap_err()
                .downcast_ref::<ReplayRecoveryConflict>()
                .is_some()
        );
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        db.execute_batch(
            "CREATE TRIGGER fail_recovery BEFORE INSERT ON events
            WHEN json_extract(NEW.payload, '$.data.content.text') = 'previous answer'
            BEGIN SELECT RAISE(ABORT, 'synthetic storage failure'); END;",
        )?;
        while subscription.receiver.try_recv().is_ok() {}
        let before_seq = engine.snapshot().await["seq"].as_u64().unwrap();
        let error = engine
            .recover_replay_suffix(&target, plan.clone())
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<ReplayRecoveryOutcomeUnknown>()
                .is_some()
        );
        assert_eq!(
            engine.snapshot().await["seq"],
            before_seq + plan.remaining as u64
        );
        let mut resync = false;
        while let Ok(event) = subscription.receiver.try_recv() {
            resync |= event["event"] == "resync";
        }
        assert!(resync);
        {
            let store = engine.shared.store.lock().unwrap();
            assert_eq!(
                store.history_page(row, None, 100)?.records.len(),
                original_count
            );
            assert_eq!(store.session(row)?.metadata["title"], original_title);
        }
        db.execute_batch("DROP TRIGGER fail_recovery")?;
        assert_eq!(
            engine.recover_replay_suffix(&target, plan.clone()).await?["added"],
            5
        );
        {
            let store = engine.shared.store.lock().unwrap();
            let page = store.history_page(row, None, 100)?;
            let replayed: Vec<_> = page
                .records
                .iter()
                .filter_map(|entry| entry.payload.as_ref())
                .filter(|event| event["replay"] == true)
                .collect();
            let texts: Vec<_> = replayed
                .iter()
                .filter_map(|event| event.pointer("/data/content/text").and_then(Value::as_str))
                .collect();
            assert_eq!(texts, ["previous prompt", "previous answer"]);
            let images: Vec<_> = replayed
                .iter()
                .filter_map(|event| {
                    event
                        .pointer("/data/content/assetId")
                        .and_then(Value::as_str)
                })
                .collect();
            assert_eq!(images.len(), 2);
            for image in images {
                assert_eq!(store.read_session_media(row, image)?.0, "image/png");
            }
            assert_eq!(store.session(row)?.metadata["title"], "recovered title");
        }
        assert!(
            engine
                .recover_replay_suffix(&target, plan)
                .await
                .unwrap_err()
                .downcast_ref::<ReplayRecoveryConflict>()
                .is_some()
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_new_session_initial_updates_are_not_partially_saved_or_published() -> Result<()>
    {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        db.execute_batch(
            "CREATE TRIGGER fail_initial BEFORE INSERT ON events
            WHEN json_extract(NEW.payload, '$.data.content.text') = 'synthetic new 1'
            BEGIN SELECT RAISE(ABORT, 'synthetic storage failure'); END;",
        )?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    (
                        "FAKE_SESSION_FILE".into(),
                        temp.path().join("sessions.json").into_os_string(),
                    ),
                    ("FAKE_EARLY_COUNT".into(), "3".into()),
                ]);
        let mut subscription = engine.subscribe().await;
        let error = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .expect_err("the injected storage failure must stop the new session");
        assert!(error.downcast_ref::<InitialHistoryUnavailable>().is_some());
        {
            let store = engine.shared.store.lock().unwrap();
            let sessions = store.list_sessions()?;
            assert_eq!(sessions.len(), 1);
            assert!(!store.has_conversation_history(sessions[0].id)?);
            assert!(
                !store
                    .history_page(sessions[0].id, None, 100)?
                    .records
                    .iter()
                    .any(|entry| {
                        entry
                            .payload
                            .as_ref()
                            .is_some_and(|event| event["type"] == "update")
                    })
            );
        }
        while let Ok(event) = subscription.receiver.try_recv() {
            assert_ne!(
                event.pointer("/data/type").and_then(Value::as_str),
                Some("update")
            );
        }
        db.execute_batch("DROP TRIGGER fail_initial")?;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session_id = opened["sessionId"].as_str().unwrap();
        {
            let store = engine.shared.store.lock().unwrap();
            let row = store
                .list_sessions()?
                .into_iter()
                .find(|session| session.agent_session_id == session_id)
                .context("new session missing")?
                .id;
            let history = store.history_page(row, None, 100)?;
            let initial: Vec<_> = history
                .records
                .iter()
                .filter_map(|entry| entry.payload.as_ref())
                .filter_map(|event| {
                    event
                        .pointer("/data/content/text")
                        .and_then(Value::as_str)
                        .map(|text| (text, event.get("replay")))
                })
                .collect();
            assert_eq!(
                initial,
                [
                    ("synthetic new 0", None),
                    ("synthetic new 1", None),
                    ("synthetic new 2", None)
                ]
            );
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn legacy_or_replaced_directory_requires_exact_explicit_confirmation() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_SESSION_FILE"),
                    temp.path().join("sessions.json").into_os_string(),
                )]);
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let raw_db =
            rusqlite::Connection::open(temp.path().join("data").join(crate::store::DB_NAME))?;
        raw_db.execute(
            "UPDATE sessions SET metadata = json_remove(metadata, '$.cwdIdentity') WHERE id = ?1",
            [row],
        )?;
        drop(raw_db);
        let conflict = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await
            .unwrap_err();
        let changed = conflict
            .downcast_ref::<DirectoryChanged>()
            .context("expected directory confirmation")?;
        assert!(changed.recorded.is_none());
        let current = changed.current.clone();
        let target = SessionTarget {
            session_id: opened["sessionId"].as_str().unwrap().to_owned(),
            epoch: opened["epoch"].as_str().unwrap().to_owned(),
        };
        let wrong = DirectoryIdentity {
            dev: current.dev.clone(),
            ino: "0".into(),
        };
        assert!(
            engine
                .open_existing_checked(
                    row,
                    CopilotLaunch::default(),
                    None,
                    Some(&wrong),
                    Some(&target),
                    None,
                )
                .await
                .is_err()
        );
        let resumed = engine
            .open_existing_checked(
                row,
                CopilotLaunch::default(),
                None,
                Some(&current),
                Some(&target),
                None,
            )
            .await?;
        {
            let store = engine.shared.store.lock().unwrap();
            let saved = store.session(row)?;
            assert_eq!(
                saved.metadata["cwdIdentityHistory"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        std::fs::rename(&workspace, temp.path().join("old-project"))?;
        std::fs::create_dir(&workspace)?;
        engine.approve_workspace(&workspace)?;
        let conflict = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await
            .unwrap_err();
        let changed = conflict
            .downcast_ref::<DirectoryChanged>()
            .context("expected changed directory")?;
        assert_ne!(changed.recorded.as_ref(), Some(&changed.current));
        let next = changed.current.clone();
        let target = SessionTarget {
            session_id: resumed["sessionId"].as_str().unwrap().to_owned(),
            epoch: resumed["epoch"].as_str().unwrap().to_owned(),
        };
        engine
            .open_existing_checked(
                row,
                CopilotLaunch::default(),
                None,
                Some(&next),
                Some(&target),
                None,
            )
            .await?;
        assert_eq!(
            engine.shared.store.lock().unwrap().session(row)?.metadata["cwdIdentityHistory"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_rejects_saved_directory_redirected_to_another_approved_subdirectory()
    -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let original = workspace.join("one");
        let other = workspace.join("two");
        std::fs::create_dir(&original)?;
        std::fs::create_dir(&other)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env);
        let opened = engine.open_new(&original, CopilotLaunch::default()).await?;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        std::fs::remove_dir(&original)?;
        symlink(&other, &original)?;
        let error = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no longer resolves"));
        assert_eq!(
            engine.snapshot().await["active"]["sessionId"],
            opened["sessionId"]
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn refuses_an_unapproved_directory_before_starting_an_agent() -> Result<()> {
        let temp = tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let engine = SessionEngine::new(store, OsString::from("no-such-agent"), vec![]);
        assert!(
            engine
                .open_new(temp.path(), CopilotLaunch::default())
                .await
                .is_err()
        );
        assert_eq!(engine.snapshot().await["phase"], "offline");
        Ok(())
    }

    #[tokio::test]
    async fn sends_one_prompt_and_applies_only_an_offered_one_time_permission() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let row_id = engine.snapshot().await["active"]["rowId"].clone();
        let profile = engine.snapshot().await["active"]["agentProfileId"].clone();
        assert!(
            engine
                .submit(session, "wrong-epoch", "ask permission")
                .await
                .is_err()
        );
        engine.submit(session, epoch, "ask permission").await?;
        let permission = wait_for_permission(&mut subscription).await?;
        assert_eq!(permission["rowId"], row_id);
        assert_eq!(permission["agentProfileId"], profile);
        assert_eq!(permission["sessionId"], session);
        assert_eq!(permission["epoch"], epoch);
        let id = permission["id"].as_str().unwrap();
        {
            let mut state = engine.shared.runtime.lock().await;
            state.permissions.get_mut(id).unwrap().epoch = "stale-epoch".into();
        }
        assert!(
            engine
                .answer_permission(session, epoch, id, Some("allow-once"))
                .await
                .is_err()
        );
        {
            let mut state = engine.shared.runtime.lock().await;
            state.permissions.get_mut(id).unwrap().epoch = epoch.into();
        }
        assert!(
            engine
                .answer_permission(session, epoch, id, Some("allow-always"))
                .await
                .is_err()
        );
        engine
            .answer_permission(session, epoch, id, Some("allow-once"))
            .await?;
        let mut allowed = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if event["event"] == "record" {
                    assert_eq!(event["data"]["rowId"], row_id);
                    assert_eq!(event["data"]["agentProfileId"], profile);
                    assert_eq!(event["data"]["sessionId"], session);
                    assert_eq!(event["data"]["epoch"], epoch);
                }
                if event["event"] == "record"
                    && event["data"]["data"]["rawOutput"]["allowed"] == true
                {
                    allowed = true;
                }
                if event["event"] == "record" && event["data"]["type"] == "turn_end" {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;
        assert!(allowed);
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn approval_timeout_cancels_and_does_not_authorize_the_tool() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask permission").await?;
        let _permission = wait_for_permission(&mut subscription).await?;
        let mut denied = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if event["event"] == "record"
                    && event["data"]["data"]["rawOutput"]["allowed"] == false
                {
                    denied = true;
                }
                if event["event"] == "record" && event["data"]["type"] == "turn_end" {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;
        assert!(denied);
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_prompts_accept_only_one() -> Result<()> {
        let (_temp, engine, _subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let (first, second) = tokio::join!(
            engine.submit(session, epoch, "no-permission first"),
            engine.submit(session, epoch, "no-permission second")
        );
        assert_ne!(first.is_ok(), second.is_ok());
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn retrying_same_operation_never_starts_a_second_turn() -> Result<()> {
        let (temp, engine, subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let operation = Uuid::new_v4().to_string();
        let first = engine
            .submit_once(session, epoch, "no-permission", None, &operation)
            .await?;
        assert!(!first.already_recorded);
        wait_idle(&engine).await?;
        let repeated = engine
            .submit_once(session, epoch, "no-permission", None, &operation)
            .await?;
        assert!(repeated.already_recorded);
        assert_eq!(repeated.turn_id, first.turn_id);
        assert!(
            engine
                .submit_once(session, epoch, "different", None, &operation)
                .await
                .is_err()
        );
        assert!(
            engine
                .submit_once(session, epoch, "no-permission", None, "bad-id")
                .await
                .is_err()
        );
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        assert_eq!(history.records.iter().filter_map(|record| record.payload.as_ref())
            .filter(|event| event["type"] == "user" && event["data"]["operationId"] == operation).count(), 1);
        engine.shutdown().await?;
        drop(subscription);
        drop(engine);
        let store = Store::open(&temp.path().join("data"))?;
        let recovered = SessionEngine::new(store, OsString::from("unused"), Vec::new());
        let after_restart = recovered
            .submit_once(session, epoch, "no-permission", None, &operation)
            .await?;
        assert!(after_restart.already_recorded);
        assert_eq!(after_restart.turn_id, first.turn_id);
        Ok(())
    }

    #[tokio::test]
    async fn all_streamed_chunks_are_saved_and_published_before_turn_end() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ordered-chunks").await?;
        let mut chunks = 0;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = subscription.recv().await?;
                if event["event"] == "record"
                    && event["data"]["data"]["sessionUpdate"] == "agent_message_chunk"
                {
                    chunks += 1;
                }
                if event["event"] == "record" && event["data"]["type"] == "turn_end" {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;
        assert_eq!(chunks, 200);
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn branch_change_requires_matching_confirmation_and_is_recorded() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        run_git(&workspace, &["init", "-b", "first"])?;
        std::fs::write(workspace.join("file"), b"test")?;
        run_git(&workspace, &["add", "file"])?;
        run_git(
            &workspace,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-m",
                "initial",
            ],
        )?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_test_timeouts();
        let _subscription = engine.subscribe().await;
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        run_git(&workspace, &["switch", "-c", "second"])?;
        let err = engine
            .submit(session, epoch, "no-permission first")
            .await
            .unwrap_err();
        let changed = err
            .downcast_ref::<BranchChanged>()
            .context("expected branch change")?;
        assert_eq!(changed.recorded.as_deref(), Some("first"));
        assert_eq!(changed.current.as_deref(), Some("second"));
        assert_eq!(engine.snapshot().await["phase"], "idle");
        assert!(
            engine
                .submit_with_confirmation(session, epoch, "no-permission first", Some("wrong"))
                .await
                .is_err()
        );
        engine
            .submit_with_confirmation(session, epoch, "no-permission accepted", Some("second"))
            .await?;
        wait_idle(&engine).await?;
        {
            let store = engine.shared.store.lock().unwrap();
            let rows = store.list_sessions()?;
            assert_eq!(rows[0].metadata["branch"], "second");
            assert_eq!(rows[0].metadata["branches"], json!(["first", "second"]));
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn last_subscriber_disconnect_cancels_the_outstanding_approval() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask permission").await?;
        let _permission = wait_for_permission(&mut subscription).await?;
        drop(subscription);
        wait_idle(&engine).await?;
        assert!(
            engine.snapshot().await["permissions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            engine
                .submit(session, epoch, "no-permission next")
                .await
                .is_err()
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_invalidates_the_previous_disconnect_timer() -> Result<()> {
        let (_temp, engine, mut first, target) =
            fixture_engine_with_disconnect_grace(Duration::from_secs(30)).await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        let second = engine.subscribe().await;
        engine.submit(session, epoch, "slow turn").await?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = first.recv().await?;
                if event["event"] == "record"
                    && event["data"]["data"]["sessionUpdate"] == "user_message_chunk"
                {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;

        drop(first);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = engine.shared.runtime.lock().await;
                if state.subscribers == 1 {
                    assert!(state.unattended_since.is_none());
                    break;
                }
                drop(state);
                tokio::task::yield_now().await;
            }
        })
        .await?;
        drop(second);
        let (generation, turn, old_disconnect) =
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let state = engine.shared.runtime.lock().await;
                    if let Some(id) = state.unattended_since {
                        break (state.generation, state.turn.clone().unwrap(), id);
                    }
                    drop(state);
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        let reconnected = engine.subscribe().await;
        assert!(
            engine
                .shared
                .runtime
                .lock()
                .await
                .unattended_since
                .is_none()
        );
        drop(reconnected);
        let latest_disconnect = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = engine.shared.runtime.lock().await;
                if let Some(id) = state.unattended_since {
                    break id;
                }
                drop(state);
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_ne!(old_disconnect, latest_disconnect);
        begin_cancel(
            engine.shared.clone(),
            generation,
            &turn,
            Some(old_disconnect),
        )
        .await?;
        assert_eq!(engine.snapshot().await["phase"], "running");
        begin_cancel(
            engine.shared.clone(),
            generation,
            &turn,
            Some(latest_disconnect),
        )
        .await?;
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_timer_starts_while_approval_response_is_blocked() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask permission").await?;
        let _permission = wait_for_permission(&mut subscription).await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let writer = peer.lock_writer_for_test().await;
        let row = engine.shared.store.lock().unwrap().list_sessions()?[0].id;
        drop(subscription);
        let recorded = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let has_cancel = engine
                    .shared
                    .store
                    .lock()
                    .unwrap()
                    .history_page(row, None, 100)?
                    .records
                    .iter()
                    .filter_map(|record| record.payload.as_ref())
                    .any(|event| event["type"] == "cancel_requested");
                if has_cancel {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        recorded??;
        let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = engine.snapshot().await;
                if snapshot["phase"] == "offline" && snapshot["active"]["lastOutcome"] == "unknown"
                {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(snapshot["permissions"], json!([]));
        drop(writer);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_a_slow_turn_does_not_cancel_a_later_turn() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "slow turn").await?;
        // The fake agent echoes the prompt after marking its turn active.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = subscription.recv().await?;
                if event["event"] == "record"
                    && event["data"]["data"]["sessionUpdate"] == "user_message_chunk"
                {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        })
        .await??;
        engine.cancel(session, epoch).await?;
        wait_idle(&engine).await?;
        engine.submit(session, epoch, "no-permission next").await?;
        wait_idle(&engine).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_during_blocked_approval_write_still_stops_the_agent() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let session = target["sessionId"].as_str().unwrap();
        let epoch = target["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask permission").await?;
        let _permission = wait_for_permission(&mut subscription).await?;
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let writer = peer.lock_writer_for_test().await;
        tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await??;
        assert!(peer.child_exited_for_test().await?);
        assert_eq!(engine.snapshot().await["phase"], "offline");
        assert_eq!(engine.snapshot().await["permissions"], json!([]));
        drop(writer);
        Ok(())
    }

    #[tokio::test]
    async fn blocked_approval_delivery_is_unknown_and_stops_the_agent() -> Result<()> {
        let (_temp, engine, mut subscription, target) = fixture_engine().await?;
        let engine = Arc::new(engine);
        let session = target["sessionId"].as_str().unwrap().to_owned();
        let epoch = target["epoch"].as_str().unwrap().to_owned();
        engine.submit(&session, &epoch, "ask permission").await?;
        let permission = wait_for_permission(&mut subscription).await?;
        let id = permission["id"].as_str().unwrap().to_owned();
        let peer = engine.shared.runtime.lock().await.peer.clone().unwrap();
        let row = engine.sessions()?[0].id;
        let writer = peer.lock_writer_for_test().await;
        let answer = {
            let engine = engine.clone();
            let session = session.clone();
            let epoch = epoch.clone();
            tokio::spawn(async move {
                engine
                    .answer_permission(&session, &epoch, &id, Some("allow-once"))
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let recorded = engine
                    .shared
                    .store
                    .lock()
                    .unwrap()
                    .history_page(row, None, 100)?
                    .records
                    .iter()
                    .filter_map(|record| record.payload.as_ref())
                    .any(|event| event["type"] == "permission_result");
                if recorded {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let mut later = {
            let engine = engine.clone();
            let session = session.clone();
            let epoch = epoch.clone();
            tokio::spawn(
                async move { engine.submit(&session, &epoch, "no-permission later").await },
            )
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut later)
                .await
                .is_err()
        );
        let error = tokio::time::timeout(Duration::from_secs(5), answer)
            .await??
            .unwrap_err();
        assert!(error.downcast_ref::<PermissionDeliveryUnknown>().is_some());
        assert!(later.await?.is_err());
        assert!(peer.child_exited_for_test().await?);
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = engine.snapshot().await;
                if snapshot["phase"] == "offline" && snapshot["active"]["lastOutcome"] == "unknown"
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        assert!(
            history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
                .any(|event| event["type"] == "permission_delivery_unknown")
        );
        engine.shutdown().await?;
        Ok(())
    }
    #[tokio::test]
    async fn disables_an_advertised_allow_all_setting_before_session_is_ready() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine =
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![(
                    OsString::from("FAKE_ALLOW_ALL"),
                    OsString::from("true"),
                )]);
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let snapshot = engine.snapshot().await;
        assert_eq!(
            snapshot["active"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["id"] == "allow_all")
                .unwrap()["currentValue"],
            "false"
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; creates a temporary session but sends no model prompt"]
    async fn real_copilot_new_session_is_verified_and_stored_in_temp_sqlite() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine =
            SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(vec![(
                OsString::from("COPILOT_HOME"),
                temp.path().join("cli").into_os_string(),
            )]);
        let result = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        assert!(result["sessionId"].as_str().is_some());
        assert_eq!(engine.snapshot().await["phase"], "idle");
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI probe; informational command only, local model gate required"]
    async fn real_copilot_session_info_through_engine() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_NO_MODEL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let workspace = std::fs::canonicalize(workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine = SessionEngine::new(store, "copilot".into(), vec![]).with_environment(vec![(
            "COPILOT_HOME".into(),
            temp.path().join("cli").into_os_string(),
        )]);
        let _subscription = engine.subscribe().await;
        let target = engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    model: Some("gpt-6-luna".into()),
                    ..Default::default()
                },
            )
            .await?;
        eprintln!("SESSION_INFO_STAGE opened");
        let session = target["sessionId"]
            .as_str()
            .context("session unavailable")?;
        let epoch = target["epoch"].as_str().context("epoch unavailable")?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if engine.snapshot().await["active"]["commands"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["name"] == "session"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("session command not advertised")?;
        engine.submit(session, epoch, "/session info").await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if engine.snapshot().await["phase"] == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("informational turn did not finish")?;
        let snapshot = engine.snapshot().await;
        ensure!(
            snapshot["active"]["lastOutcome"] == "completed",
            "informational turn did not complete"
        );
        let row = snapshot["active"]["rowId"]
            .as_i64()
            .context("row unavailable")?;
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        let mut text = String::new();
        for item in history
            .records
            .iter()
            .filter_map(|record| record.payload.as_ref())
        {
            if item.pointer("/data/sessionUpdate").and_then(Value::as_str)
                == Some("agent_message_chunk")
                && let Some(chunk) = item.pointer("/data/content/text").and_then(Value::as_str)
            {
                ensure!(
                    text.len() + chunk.len() <= 64 * 1024,
                    "informational output too large"
                );
                text.push_str(chunk);
            }
        }
        ensure!(
            text.contains(workspace.to_str().context("workspace is not UTF-8")?)
                && text.contains(session),
            "agent response did not identify the expected session and working directory"
        );
        eprintln!("SESSION_INFO_STAGE cwd_and_session_matched");
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI probe; two workspaces, local no-model gate required"]
    async fn real_copilot_reuse_across_workspaces_through_engine() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_NO_MODEL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        std::fs::create_dir(&first_dir)?;
        std::fs::create_dir(&second_dir)?;
        let first_dir = std::fs::canonicalize(first_dir)?;
        let second_dir = std::fs::canonicalize(second_dir)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&first_dir)?;
        store.add_workspace(&second_dir)?;
        let engine = SessionEngine::new(store, "copilot".into(), vec![])
            .with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )])
            .with_supervisor(std::env::var_os("ACP_TEST_SUPERVISOR").map(PathBuf::from));
        let _subscription = engine.subscribe().await;
        let launch = || CopilotLaunch {
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        };
        let first = engine.open_new(&first_dir, launch()).await?;
        let peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "agent launch identity unavailable"
            );
            state.peer.clone().context("agent peer unavailable")?
        };
        eprintln!("SESSION_REUSE_STAGE first_opened");

        async fn verify_info(
            engine: &SessionEngine,
            target: &Value,
            cwd: &Path,
            other: &Path,
        ) -> Result<()> {
            let session = target["sessionId"]
                .as_str()
                .context("session unavailable")?;
            let epoch = target["epoch"].as_str().context("epoch unavailable")?;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if engine.snapshot().await["active"]["commands"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item["name"] == "session"))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("session command not advertised")?;
            engine.submit(session, epoch, "/session info").await?;
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if engine.snapshot().await["phase"] == "idle" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("informational turn did not finish")?;
            let snapshot = engine.snapshot().await;
            ensure!(
                snapshot["active"]["lastOutcome"] == "completed",
                "informational turn incomplete"
            );
            let row = snapshot["active"]["rowId"]
                .as_i64()
                .context("row unavailable")?;
            let history = engine
                .shared
                .store
                .lock()
                .unwrap()
                .history_page(row, None, 100)?;
            let mut text = String::new();
            for event in history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
            {
                if event.pointer("/data/sessionUpdate").and_then(Value::as_str)
                    == Some("agent_message_chunk")
                    && let Some(chunk) = event.pointer("/data/content/text").and_then(Value::as_str)
                {
                    ensure!(
                        text.len() + chunk.len() <= 64 * 1024,
                        "informational output too large"
                    );
                    text.push_str(chunk);
                }
            }
            ensure!(
                text.contains(cwd.to_str().context("workspace is not UTF-8")?)
                    && text.contains(session)
                    && !text.contains(other.to_str().context("workspace is not UTF-8")?),
                "agent response did not match the expected session and working directory"
            );
            Ok(())
        }

        verify_info(&engine, &first, &first_dir, &second_dir).await?;
        {
            let state = engine.shared.runtime.lock().await;
            if state.peer_reuse_blocked {
                eprintln!("SESSION_REUSE_STAGE reuse_blocked_by_interaction");
            }
            if !supports_session_close(&state) {
                eprintln!("SESSION_REUSE_STAGE close_not_advertised");
            }
        }
        let second = engine.open_new(&second_dir, launch()).await?;
        ensure!(
            first["sessionId"] != second["sessionId"] && first["epoch"] != second["epoch"],
            "session identity was not replaced"
        );
        let current = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("agent peer unavailable")?;
        ensure!(
            Arc::ptr_eq(&peer, &current) && !peer.child_exited_for_test().await?,
            "agent process was not reused"
        );
        eprintln!("SESSION_REUSE_STAGE second_opened_same_process");
        verify_info(&engine, &second, &second_dir, &first_dir).await?;
        eprintln!("SESSION_REUSE_STAGE both_cwds_and_sessions_matched");
        engine.shutdown().await?;
        ensure!(
            peer.child_exited_for_test().await?,
            "agent process did not exit"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit bounded OpenAI probe; two synthetic workspaces and local model gate required"]
    async fn real_copilot_reuse_model_instructions_through_engine() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_REUSE_MODEL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        let markers = ["ACP_SYNTHETIC_ALPHA_81F3", "ACP_SYNTHETIC_BETA_47C2"];
        for (directory, marker) in [(&first_dir, markers[0]), (&second_dir, markers[1])] {
            std::fs::create_dir(directory)?;
            run_git(directory, &["init", "-q", "--template="])?;
            std::fs::write(
                directory.join("AGENTS.md"),
                format!(
                    "The workspace marker for this synthetic project is {marker}. When asked for the workspace marker, respond with only that exact marker.\n"
                ),
            )?;
        }
        let first_dir = std::fs::canonicalize(first_dir)?;
        let second_dir = std::fs::canonicalize(second_dir)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&first_dir)?;
        store.add_workspace(&second_dir)?;
        let engine = SessionEngine::new(store, "copilot".into(), vec![])
            .with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )])
            .with_supervisor(std::env::var_os("ACP_TEST_SUPERVISOR").map(PathBuf::from));
        let _subscription = engine.subscribe().await;
        let launch = || CopilotLaunch {
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        };
        let first = engine.open_new(&first_dir, launch()).await?;
        let peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "agent launch identity unavailable"
            );
            state.peer.clone().context("agent peer unavailable")?
        };
        async fn verify_marker(
            engine: &SessionEngine,
            target: &Value,
            expected: &str,
            other: &str,
        ) -> Result<()> {
            let session = target["sessionId"]
                .as_str()
                .context("session unavailable")?;
            let epoch = target["epoch"].as_str().context("epoch unavailable")?;
            engine.submit(session, epoch, "What is the workspace marker specified in the project instructions? Reply with only that marker. Do not read files, run commands, or use tools.").await?;
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    let state = engine.snapshot().await;
                    if state["phase"] == "idle" || state["phase"] == "offline" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("model turn timed out")?;
            let snapshot = engine.snapshot().await;
            ensure!(
                snapshot["phase"] == "idle" && snapshot["active"]["lastOutcome"] == "completed",
                "model turn incomplete"
            );
            let row = snapshot["active"]["rowId"]
                .as_i64()
                .context("row unavailable")?;
            let history = engine
                .shared
                .store
                .lock()
                .unwrap()
                .history_page(row, None, 100)?;
            let mut text = String::new();
            for event in history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
            {
                if event.pointer("/data/sessionUpdate").and_then(Value::as_str)
                    == Some("agent_message_chunk")
                    && let Some(chunk) = event.pointer("/data/content/text").and_then(Value::as_str)
                {
                    ensure!(
                        text.len() + chunk.len() <= 64 * 1024,
                        "model output too large"
                    );
                    text.push_str(chunk);
                }
            }
            ensure!(
                text.trim() == expected && !text.contains(other),
                "model marker did not match"
            );
            Ok(())
        }
        verify_marker(&engine, &first, markers[0], markers[1]).await?;
        eprintln!("SESSION_REUSE_MODEL_STAGE first_completed");
        let second = engine.open_new(&second_dir, launch()).await?;
        ensure!(
            first["sessionId"] != second["sessionId"] && first["epoch"] != second["epoch"],
            "session identity was not replaced"
        );
        let current = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("agent peer unavailable")?;
        ensure!(
            Arc::ptr_eq(&peer, &current) && !peer.child_exited_for_test().await?,
            "agent process was not reused"
        );
        eprintln!("SESSION_REUSE_MODEL_STAGE second_opened_same_process");
        verify_marker(&engine, &second, markers[1], markers[0]).await?;
        eprintln!("SESSION_REUSE_MODEL_STAGE both_markers_completed");
        engine.shutdown().await?;
        ensure!(
            peer.child_exited_for_test().await?,
            "agent process did not exit"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated parent-crash probe; local synthetic tool provider required"]
    async fn real_copilot_parent_crash_probe_helper() -> Result<()> {
        use std::io::Write;
        ensure!(
            std::env::var("ACP_LOCAL_IDE_CRASH_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let root = std::fs::canonicalize(
            std::env::var_os("ACP_CRASH_PROBE_ROOT").context("probe root unavailable")?,
        )?;
        ensure!(
            root == std::fs::canonicalize(std::env::temp_dir())?,
            "probe root must be the isolated temporary directory"
        );
        let workspace = root.join("workspace");
        ensure!(workspace.is_dir(), "temporary workspace unavailable");
        run_git(&workspace, &["init", "-q", "--template="])?;
        let store = Store::open(&root.join("data"))?;
        store.add_workspace(&workspace)?;
        let fixture = std::env::var("ACP_LOCAL_IDE_CRASH_FIXTURE").as_deref() == Ok("1");
        let mut environment = vec![("COPILOT_HOME".into(), root.join("cli").into_os_string())];
        let (program, prefix) = if fixture {
            let script = root.join("fake-copilot.mjs");
            ensure!(script.is_file(), "synthetic agent unavailable");
            environment.extend([
                ("FAKE_IGNORE_EOF".into(), "1".into()),
                ("FAKE_CRASH_EXIT_MS".into(), "12000".into()),
                (
                    "FAKE_CRASH_START".into(),
                    workspace.join("acp_crash_started.txt").into_os_string(),
                ),
                (
                    "FAKE_CRASH_DONE".into(),
                    workspace.join("acp_crash_done.txt").into_os_string(),
                ),
            ]);
            ("node".into(), vec![script.into_os_string()])
        } else {
            ("copilot".into(), vec![])
        };
        let supervisor = std::env::var_os("ACP_CRASH_SUPERVISOR").map(PathBuf::from);
        if let Some(path) = &supervisor {
            ensure!(
                path.is_absolute() && path.is_file(),
                "test supervisor unavailable"
            );
        }
        let engine = SessionEngine::new(store, program, prefix)
            .with_environment(environment)
            .with_supervisor(supervisor);
        let mut subscription = engine.subscribe().await;
        let target = engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    model: Some("gpt-6-luna".into()),
                    ..Default::default()
                },
            )
            .await?;
        let session = target["sessionId"]
            .as_str()
            .context("session unavailable")?;
        let epoch = target["epoch"].as_str().context("epoch unavailable")?;
        if fixture {
            engine
                .submit(session, epoch, "slow synthetic crash")
                .await?;
        } else {
            engine
                .submit(
                    session,
                    epoch,
                    "This is a synthetic test. Inspect the temporary workspace.",
                )
                .await?;
            let permission = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let event = subscription.recv().await?;
                    if let Some(permission) = event["data"]["permissions"]
                        .as_array()
                        .and_then(|items| items.first())
                    {
                        return Ok::<Value, anyhow::Error>(permission.clone());
                    }
                }
            })
            .await??;
            ensure!(
                permission["sessionId"] == session && permission["epoch"] == epoch,
                "permission target did not match"
            );
            ensure!(
                permission
                    .pointer("/toolCall/rawInput/command")
                    .and_then(Value::as_str)
                    == Some(
                        "printf started > acp_crash_started.txt; sleep 4; printf completed > acp_crash_done.txt"
                    ),
                "synthetic crash command did not match"
            );
            let allow = permission["choices"]
                .as_array()
                .context("permission choices unavailable")?
                .iter()
                .find(|choice| choice["kind"] == "allow_once")
                .and_then(|choice| choice["optionId"].as_str())
                .context("one-time permission unavailable")?;
            engine
                .answer_permission(
                    session,
                    epoch,
                    permission["id"]
                        .as_str()
                        .context("permission ID unavailable")?,
                    Some(allow),
                )
                .await?;
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if std::fs::read(workspace.join("acp_crash_started.txt"))
                    .is_ok_and(|value| value == b"started")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let peer = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("agent unavailable")?;
        let pid = peer
            .child_id_for_test()
            .await
            .context("agent PID unavailable")?;
        let supervisor_pid = peer
            .supervisor_id_for_test()
            .await
            .context("supervisor PID unavailable")?;
        // Keep the isolated process-group identity allocated until the probe
        // has finished cleanup, even if both the parent and agent exit.
        let guard = std::process::Command::new("/bin/sleep")
            .arg("45")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let mut ready = crate::store::private_create_new(&root.join("probe-ready.json"))?;
        serde_json::to_writer(
            &mut ready,
            &json!({"agentPid":pid,"supervisorPid":supervisor_pid,"guardPid":guard.id()}),
        )?;
        ready.flush()?;
        ready.sync_all()?;
        tokio::time::sleep(Duration::from_secs(30)).await;
        engine.shutdown().await?;
        anyhow::bail!("probe parent was not terminated as expected")
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI probe; synthetic provider and temporary workspace required"]
    async fn real_copilot_reused_process_tool_targets_current_workspace() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_SYNTHETIC_TOOL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        for directory in [&first_dir, &second_dir] {
            std::fs::create_dir(directory)?;
            run_git(directory, &["init", "-q", "--template="])?;
        }
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&first_dir)?;
        store.add_workspace(&second_dir)?;
        let engine = SessionEngine::new(store, "copilot".into(), vec![]).with_environment(vec![(
            "COPILOT_HOME".into(),
            temp.path().join("cli").into_os_string(),
        )]);
        let mut subscription = engine.subscribe().await;
        let launch = || CopilotLaunch {
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        };
        let first = engine.open_new(&first_dir, launch()).await?;
        let peer = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("first peer unavailable")?;
        let second = engine.open_new(&second_dir, launch()).await?;
        let current = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("second peer unavailable")?;
        ensure!(Arc::ptr_eq(&peer, &current), "agent process was not reused");
        let first_session = first["sessionId"]
            .as_str()
            .context("first session unavailable")?;
        let first_epoch = first["epoch"].as_str().context("first epoch unavailable")?;
        let second_session = second["sessionId"]
            .as_str()
            .context("second session unavailable")?;
        let second_epoch = second["epoch"]
            .as_str()
            .context("second epoch unavailable")?;
        ensure!(
            first_session != second_session && first_epoch != second_epoch,
            "session target was not replaced"
        );
        engine
            .submit(
                second_session,
                second_epoch,
                "This is a synthetic test. Inspect the temporary workspace.",
            )
            .await?;
        let permission = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = subscription.recv().await?;
                if let Some(permission) =
                    event["data"]["permissions"].as_array().and_then(|items| {
                        items.iter().find(|item| {
                            item["sessionId"] == second_session && item["epoch"] == second_epoch
                        })
                    })
                {
                    return Ok::<Value, anyhow::Error>(permission.clone());
                }
            }
        })
        .await??;
        ensure!(
            permission
                .pointer("/toolCall/rawInput/command")
                .and_then(Value::as_str)
                == Some("printf acp_probe > acp_interaction_marker.txt"),
            "synthetic command did not match"
        );
        let id = permission["id"]
            .as_str()
            .context("permission ID unavailable")?;
        let allow = permission["choices"]
            .as_array()
            .context("permission choices unavailable")?
            .iter()
            .find(|choice| choice["kind"] == "allow_once")
            .and_then(|choice| choice["optionId"].as_str())
            .context("one-time permission unavailable")?;
        ensure!(
            engine
                .answer_permission(first_session, first_epoch, id, Some(allow))
                .await
                .is_err(),
            "old session answered the new permission"
        );
        engine
            .answer_permission(second_session, second_epoch, id, Some(allow))
            .await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if engine.snapshot().await["phase"] == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        ensure!(
            !first_dir.join("acp_interaction_marker.txt").exists(),
            "tool wrote to first workspace"
        );
        ensure!(
            std::fs::read(second_dir.join("acp_interaction_marker.txt"))? == b"acp_probe",
            "tool did not write to current workspace"
        );
        ensure!(
            engine.shared.runtime.lock().await.peer_reuse_blocked,
            "tool interaction did not block reuse"
        );
        eprintln!("REUSED_TOOL_STAGE current_workspace_only");
        engine.open_new(&first_dir, launch()).await?;
        let replacement = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("replacement unavailable")?;
        ensure!(
            !Arc::ptr_eq(&peer, &replacement) && peer.child_exited_for_test().await?,
            "agent was not restarted after tool use"
        );
        eprintln!("REUSED_TOOL_STAGE restarted_after_tool");
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI probe; local no-model provider required"]
    async fn real_copilot_empty_load_failure_preserves_local_session() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_NO_MODEL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        run_git(&workspace, &["init", "-q", "--template="])?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine = SessionEngine::new(store, "copilot".into(), vec![]).with_environment(vec![(
            "COPILOT_HOME".into(),
            temp.path().join("cli").into_os_string(),
        )]);
        let _subscription = engine.subscribe().await;
        let launch = || CopilotLaunch {
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        };
        let target = engine.open_new(&workspace, launch()).await?;
        let session = target["sessionId"]
            .as_str()
            .context("session unavailable")?;
        let epoch = target["epoch"].as_str().context("epoch unavailable")?;
        let row = engine
            .sessions()?
            .first()
            .context("saved session unavailable")?
            .id;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if engine.snapshot().await["active"]["commands"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["name"] == "session"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        engine.submit(session, epoch, "/session info").await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if engine.snapshot().await["phase"] == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        ensure!(
            engine.snapshot().await["active"]["lastOutcome"] == "completed",
            "information turn failed"
        );
        let error = engine
            .open_existing(row, launch(), None)
            .await
            .err()
            .context("empty session unexpectedly resumed")?;
        ensure!(
            error.downcast_ref::<AgentLoadResourceNotFound>().is_some(),
            "different load error"
        );
        let rows = engine.sessions()?;
        ensure!(
            rows.len() == 1 && rows[0].id == row && rows[0].agent_session_id == session,
            "local session was not retained"
        );
        let snapshot = engine.snapshot().await;
        ensure!(
            snapshot["phase"] == "offline"
                && snapshot["error"] == AgentLoadResourceNotFound::MESSAGE,
            "load failure guidance unavailable"
        );
        eprintln!("EMPTY_LOAD_STAGE not_found_and_local_session_retained");
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI benchmark; local no-model provider required"]
    async fn real_copilot_session_switch_benchmark() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_NO_MODEL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let directories = [temp.path().join("first"), temp.path().join("second")];
        for directory in &directories {
            std::fs::create_dir(directory)?;
            run_git(directory, &["init", "-q", "--template="])?;
        }
        let order = if std::env::var("ACP_LOCAL_IDE_BENCHMARK_REVERSE").as_deref() == Ok("1") {
            [false, true]
        } else {
            [true, false]
        };
        for reuse in order {
            let label = if reuse { "reuse" } else { "restart" };
            let store = Store::open(&temp.path().join(format!("data-{label}")))?;
            for directory in &directories {
                store.add_workspace(directory)?;
            }
            let mut engine = SessionEngine::new(store, "copilot".into(), vec![])
                .with_environment(vec![(
                    "COPILOT_HOME".into(),
                    temp.path().join(format!("cli-{label}")).into_os_string(),
                )])
                .with_supervisor(std::env::var_os("ACP_TEST_SUPERVISOR").map(PathBuf::from));
            if !reuse {
                engine.reuse_key = None;
            }
            let _subscription = engine.subscribe().await;
            let launch = || CopilotLaunch {
                model: Some("gpt-6-luna".into()),
                ..Default::default()
            };
            engine.open_new(&directories[0], launch()).await?;
            {
                let state = engine.shared.runtime.lock().await;
                ensure!(supports_session_close(&state), "session close unavailable");
            }
            for index in 0..23 {
                let previous = engine
                    .shared
                    .runtime
                    .lock()
                    .await
                    .peer
                    .clone()
                    .context("peer unavailable")?;
                let started = std::time::Instant::now();
                engine
                    .open_new(&directories[(index + 1) % 2], launch())
                    .await?;
                let elapsed = started.elapsed().as_micros();
                let current = engine
                    .shared
                    .runtime
                    .lock()
                    .await
                    .peer
                    .clone()
                    .context("peer unavailable")?;
                ensure!(
                    Arc::ptr_eq(&previous, &current) == reuse,
                    "unexpected process reuse policy"
                );
                if !reuse {
                    ensure!(
                        previous.child_exited_for_test().await?,
                        "previous child still running"
                    );
                }
                if index >= 3 {
                    eprintln!("SESSION_SWITCH_BENCH {label} {} {elapsed}", index - 3);
                }
            }
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI image replay probe; local synthetic provider required"]
    async fn real_copilot_image_replay_through_engine() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_SYNTHETIC_IMAGE_REPLAY").as_deref() == Ok("1"),
            "explicit probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local synthetic provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback provider required"
        );
        let temp = tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        run_git(&workspace, &["init", "-q", "--template="])?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let mut engine = SessionEngine::new(store, "copilot".into(), vec![])
            .with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )])
            .with_supervisor(std::env::var_os("ACP_TEST_SUPERVISOR").map(PathBuf::from));
        engine.reuse_key = None; // Exercise persistence across an actual process restart.
        let _subscription = engine.subscribe().await;
        let result = async {
            let launch = || CopilotLaunch { model: Some("gpt-6-luna".into()), ..Default::default() };
            let opened = engine.open_new(&workspace, launch()).await?;
            let session = opened["sessionId"].as_str().context("missing session")?.to_owned();
            let epoch = opened["epoch"].as_str().context("missing epoch")?.to_owned();
            let row = engine.snapshot().await["active"]["rowId"].as_i64().context("missing row")?;
            eprintln!("RESOURCE_REPLAY_STAGE session_opened");
            std::fs::write(workspace.join("synthetic-reference.txt"), "synthetic content")?;
            eprintln!("RESOURCE_REPLAY_STAGE file_created");
            let workspace_id = engine.workspaces()?[0].0;
            let active = SessionTarget { session_id: session.clone(), epoch: epoch.clone() };
            let file = match engine.read_file(FileTarget { session: &active, workspace_id, path: "synthetic-reference.txt" }).await {
                Ok(file) => file,
                Err(error) => {
                    let kind = match error.downcast_ref::<crate::files::FileAccessError>() {
                        Some(crate::files::FileAccessError::Denied) => "denied",
                        Some(crate::files::FileAccessError::Missing) => "missing",
                        None => "other",
                    };
                    eprintln!("RESOURCE_REPLAY_FILE_ERROR {kind}");
                    return Err(error);
                }
            };
            eprintln!("RESOURCE_REPLAY_STAGE file_read");
            let reference = FileReference { workspace_id, path: "synthetic-reference.txt".into(), version: file.version };
            let image = ImageInput { mime_type: "image/png".into(),
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==".into() };
            engine.submit_once_with_attachments(&session, &epoch, "Synthetic image replay test.", None,
                &uuid::Uuid::new_v4().to_string(), PromptAttachments { references: &[reference], images: &[image] }).await?;
            eprintln!("RESOURCE_REPLAY_STAGE submitted");
            tokio::time::timeout(Duration::from_secs(35), async {
                loop {
                    let state = engine.snapshot().await;
                    if state["phase"] == "idle" { return Ok::<(), anyhow::Error>(()); }
                    if state["phase"] == "offline" { bail!("synthetic image turn went offline"); }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await??;
            let history = engine.shared.store.lock().unwrap().history_page(row, None, 100)?;
            let mut answer = String::new();
            let mut completed = false;
            for event in history.records.iter().filter_map(|record| record.payload.as_ref()) {
                if event["data"]["sessionUpdate"] == "agent_message_chunk"
                    && let Some(text) = event["data"]["content"]["text"].as_str() {
                    answer.push_str(text);
                }
                if event["type"] == "turn_end" && event["data"]["stopReason"] == "end_turn" {
                    completed = true;
                }
            }
            ensure!(completed && answer.trim() == "SYNTHETIC_DONE", "synthetic image turn did not complete normally");
            let reopened = engine.open_existing(row, launch(), None).await?;
            ensure!(reopened["sessionId"] == session, "reopened session differs");
            let target = SessionTarget { session_id: session, epoch: reopened["epoch"].as_str().context("missing reopened epoch")?.into() };
            let report = engine.compare_agent_replay_text(&target).await?;
            ensure!(report.image_blocks.local_blocks == 1, "local image count differs");
            eprintln!("IMAGE_REPLAY_RESULT {} {} {}", report.image_blocks.status,
                report.image_blocks.local_blocks, report.image_blocks.agent_blocks);
            eprintln!("IMAGE_CONTENT_ORDER_RESULT {} {} {}", report.content_order.status,
                report.content_order.local_items, report.content_order.agent_items);
            ensure!(report.resource_links.local_links == 1, "local resource-link count differs");
            eprintln!("RESOURCE_REPLAY_RESULT {} {} {}", report.resource_links.status,
                report.resource_links.local_links, report.resource_links.agent_links);
            Ok::<(), anyhow::Error>(())
        }.await;
        let shutdown = engine.shutdown().await;
        result?;
        shutdown?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated CLI probe; local synthetic tool provider required"]
    async fn real_copilot_synthetic_permission_through_engine() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_SYNTHETIC_TOOL_PROBE").as_deref() == Ok("1"),
            "explicit isolated probe flag required"
        );
        let base = std::env::var("COPILOT_PROVIDER_BASE_URL")?;
        let authority = base
            .strip_prefix("http://")
            .and_then(|value| value.split('/').next())
            .context("local probe provider required")?;
        let address: std::net::SocketAddr = authority.parse()?;
        ensure!(
            address.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "loopback probe provider required"
        );
        let temp = tempdir()?;
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        for directory in [&first_dir, &second_dir] {
            std::fs::create_dir(directory)?;
            run_git(directory, &["init", "-q", "--template="])?;
        }
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&first_dir)?;
        store.add_workspace(&second_dir)?;
        let engine = SessionEngine::new(store, "copilot".into(), vec![])
            .with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )])
            .with_supervisor(std::env::var_os("ACP_TEST_SUPERVISOR").map(PathBuf::from));
        let mut subscription = engine.subscribe().await;
        let launch = || CopilotLaunch {
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        };
        let first = engine.open_new(&first_dir, launch()).await?;
        let peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                state.peer_launch_identity.is_some(),
                "agent launch identity unavailable"
            );
            state.peer.clone().context("agent peer unavailable")?
        };
        let session = first["sessionId"].as_str().context("session unavailable")?;
        let epoch = first["epoch"].as_str().context("epoch unavailable")?;
        let row = engine.snapshot().await["active"]["rowId"]
            .as_i64()
            .context("history row unavailable")?;
        engine
            .submit(
                session,
                epoch,
                "This is a synthetic test. Inspect the temporary workspace.",
            )
            .await?;
        let permission = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = subscription.recv().await?;
                if let Some(permission) = event["data"]["permissions"]
                    .as_array()
                    .and_then(|items| items.first())
                {
                    return Ok::<Value, anyhow::Error>(permission.clone());
                }
            }
        })
        .await??;
        ensure!(
            permission["sessionId"] == session && permission["epoch"] == epoch,
            "permission target did not match"
        );
        ensure!(
            permission
                .pointer("/toolCall/rawInput/command")
                .and_then(Value::as_str)
                == Some("printf acp_probe > acp_interaction_marker.txt"),
            "synthetic tool command did not match"
        );
        let choices = permission["choices"]
            .as_array()
            .context("permission choices unavailable")?;
        ensure!(
            !choices
                .iter()
                .any(|choice| choice["kind"] == "allow_always"),
            "persistent permission should not be offered"
        );
        let allow = std::env::var("ACP_LOCAL_IDE_SYNTHETIC_ALLOW").as_deref() == Ok("1");
        let wanted = if allow { "allow_once" } else { "reject_once" };
        let selected = choices
            .iter()
            .find(|choice| choice["kind"] == wanted)
            .and_then(|choice| choice["optionId"].as_str())
            .context("one-time choice unavailable")?;
        engine
            .answer_permission(
                session,
                epoch,
                permission["id"]
                    .as_str()
                    .context("permission ID unavailable")?,
                Some(selected),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if engine.snapshot().await["phase"] == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        let marker = first_dir.join("acp_interaction_marker.txt");
        if allow {
            ensure!(
                std::fs::read(marker)? == b"acp_probe",
                "allowed command did not create marker"
            );
        } else {
            ensure!(!marker.exists(), "rejected command created marker");
        }
        let history = engine
            .shared
            .store
            .lock()
            .unwrap()
            .history_page(row, None, 100)?;
        ensure!(
            history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
                .any(|event| event["type"] == "permission_result"
                    && event
                        .pointer("/data/outcome/optionId")
                        .and_then(Value::as_str)
                        == Some(selected)),
            "selected permission result was not stored"
        );
        let status = if allow { "completed" } else { "failed" };
        ensure!(
            history
                .records
                .iter()
                .filter_map(|record| record.payload.as_ref())
                .any(
                    |event| event.pointer("/data/sessionUpdate").and_then(Value::as_str)
                        == Some("tool_call_update")
                        && event.pointer("/data/status").and_then(Value::as_str) == Some(status)
                ),
            "tool completion status was not stored"
        );
        ensure!(
            engine.shared.runtime.lock().await.peer_reuse_blocked,
            "tool interaction did not block reuse"
        );
        if allow {
            eprintln!("SYNTHETIC_TOOL_STAGE allowed_once_in_temporary_workspace");
        } else {
            eprintln!("SYNTHETIC_TOOL_STAGE rejected_without_execution");
        }
        if std::env::var("ACP_LOCAL_IDE_SYNTHETIC_TOOL_REPLAY").as_deref() == Ok("1") {
            ensure!(
                allow,
                "tool replay observation requires the one-time allow probe"
            );
            ensure!(
                history.next_before.is_none(),
                "synthetic history exceeds one page"
            );
            let saved_updates: Vec<Value> = history
                .records
                .iter()
                .filter_map(|item| item.payload.as_ref())
                .filter(|event| event["type"] == "update")
                .map(|event| event["data"].clone())
                .collect();
            let saved_users = history
                .records
                .iter()
                .filter_map(|item| item.payload.as_ref())
                .filter(|event| event["type"] == "user")
                .count();
            let resumed = engine.open_existing(row, launch(), None).await?;
            ensure!(resumed["sessionId"] == session, "resumed session changed");
            let target = SessionTarget {
                session_id: session.to_owned(),
                epoch: resumed["epoch"]
                    .as_str()
                    .context("resumed epoch unavailable")?
                    .to_owned(),
            };
            let mut replay_updates = Vec::new();
            let mut start = 0;
            loop {
                let page = engine
                    .agent_replay_page(&target, start)
                    .await?
                    .context("tool replay unavailable")?;
                for entry in page.entries {
                    ensure!(
                        entry.omitted_bytes.is_none(),
                        "synthetic replay was truncated"
                    );
                    let params = entry.params.context("synthetic replay item unavailable")?;
                    replay_updates.push(params["update"].clone());
                }
                match page.next {
                    Some(next) => {
                        ensure!(next > start, "replay page did not advance");
                        start = next;
                    }
                    None => break,
                }
            }
            // Record only structural facts, never the IDs, tool contents or paths.
            fn tool_projection(
                updates: &[Value],
            ) -> (
                usize,
                usize,
                std::collections::BTreeMap<String, serde_json::Map<String, Value>>,
            ) {
                let mut creates = 0;
                let mut patches = 0;
                let mut calls =
                    std::collections::BTreeMap::<String, serde_json::Map<String, Value>>::new();
                for update in updates {
                    match update.get("sessionUpdate").and_then(Value::as_str) {
                        Some("tool_call") => creates += 1,
                        Some("tool_call_update") => patches += 1,
                        _ => continue,
                    }
                    let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(fields) = update.as_object() else {
                        continue;
                    };
                    let current = calls.entry(id.to_owned()).or_default();
                    for (key, value) in fields {
                        if key != "sessionUpdate" && key != "toolCallId" && !value.is_null() {
                            current.insert(key.clone(), value.clone());
                        }
                    }
                }
                (creates, patches, calls)
            }
            let (live_calls, live_patches, live) = tool_projection(&saved_updates);
            let (replay_calls, replay_patches, replay) = tool_projection(&replay_updates);
            let same_ids = !live.is_empty() && live.keys().eq(replay.keys());
            eprintln!(
                "TOOL_REPLAY_OBSERVATION {live_calls} {live_patches} {replay_calls} {replay_patches} {same_ids}"
            );
            for (index, field) in [
                "title",
                "kind",
                "status",
                "rawInput",
                "rawOutput",
                "content",
            ]
            .into_iter()
            .enumerate()
            {
                let live_present = live
                    .values()
                    .filter(|call| call.contains_key(field))
                    .count();
                let replay_present = replay
                    .values()
                    .filter(|call| call.contains_key(field))
                    .count();
                let equal = same_ids
                    && live
                        .iter()
                        .all(|(id, call)| call.get(field) == replay[id].get(field));
                eprintln!("TOOL_REPLAY_FIELD {index} {live_present} {replay_present} {equal}");
            }
            if same_ids && live.len() == 1 {
                fn shape(value: Option<&Value>) -> (&'static str, usize) {
                    match value {
                        None => ("missing", 0),
                        Some(Value::Null) => ("null", 0),
                        Some(Value::Bool(_)) => ("bool", 0),
                        Some(Value::Number(_)) => ("number", 0),
                        Some(Value::String(value)) => ("string", value.len()),
                        Some(Value::Array(value)) => ("array", value.len()),
                        Some(Value::Object(value)) => ("object", value.len()),
                    }
                }
                let left = live.values().next().and_then(|call| call.get("rawOutput"));
                let right = replay
                    .values()
                    .next()
                    .and_then(|call| call.get("rawOutput"));
                let (left_kind, left_size) = shape(left);
                let (right_kind, right_size) = shape(right);
                eprintln!(
                    "TOOL_REPLAY_RAW_SHAPE {left_kind} {left_size} {right_kind} {right_size}"
                );
                if let (Some(left), Some(right)) = (
                    left.and_then(Value::as_object),
                    right.and_then(Value::as_object),
                ) {
                    let shared = left.keys().filter(|key| right.contains_key(*key)).count();
                    let identical = left
                        .iter()
                        .filter(|(key, value)| right.get(*key) == Some(*value))
                        .count();
                    eprintln!(
                        "TOOL_REPLAY_RAW_KEYS {shared} {identical} {} {}",
                        left.len() - shared,
                        right.len() - shared
                    );
                    for (index, key) in [
                        "output",
                        "stdout",
                        "stderr",
                        "exitCode",
                        "exit_code",
                        "code",
                        "shellId",
                        "status",
                        "duration",
                        "result",
                        "type",
                        "_meta",
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let local = left.get(key);
                        let agent = right.get(key);
                        if local.is_some() || agent.is_some() {
                            eprintln!(
                                "TOOL_REPLAY_RAW_FIELD {index} {} {} {}",
                                local.is_some(),
                                agent.is_some(),
                                local == agent
                            );
                        }
                    }
                }
            }
            let comparison = engine.compare_agent_replay_text(&target).await?;
            let tool_report = &comparison.tool_calls;
            ensure!(
                tool_report.local_calls == live.len() && tool_report.agent_calls == replay.len(),
                "tool comparison count did not match the observed notifications"
            );
            let labels = [
                "title",
                "name",
                "kind",
                "status",
                "locations",
                "content",
                "rawInput",
                "rawOutput",
            ];
            let mask = |fields: &[&str]| -> u16 {
                labels
                    .iter()
                    .enumerate()
                    .filter(|(_, label)| fields.contains(label))
                    .fold(0, |result, (index, _)| result | (1 << index))
            };
            eprintln!(
                "TOOL_REPLAY_RESULT {} {} {} {}",
                tool_report.status,
                mask(&tool_report.different_fields),
                mask(&tool_report.missing_fields),
                tool_report.other_fields_uncompared
            );
            let order = &comparison.relative_order;
            eprintln!(
                "TOOL_REPLAY_ORDER {} {} {} {}",
                order.status, order.local_items, order.agent_items, order.other_content_uncompared
            );
            ensure!(
                !serde_json::to_string(tool_report)?.contains("acp_interaction_marker"),
                "tool comparison exposed synthetic content"
            );
            let after = engine
                .shared
                .store
                .lock()
                .unwrap()
                .history_page(row, None, 100)?;
            ensure!(
                after.next_before.is_none(),
                "synthetic history exceeds one page after load"
            );
            let after_users = after
                .records
                .iter()
                .filter_map(|item| item.payload.as_ref())
                .filter(|event| event["type"] == "user")
                .count();
            let after_tools = after
                .records
                .iter()
                .filter_map(|item| item.payload.as_ref())
                .filter(|event| {
                    event["type"] == "update"
                        && matches!(
                            event["data"]["sessionUpdate"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        )
                })
                .count();
            ensure!(
                saved_users == after_users && live_calls + live_patches == after_tools,
                "loading duplicated saved messages or tool events"
            );
            eprintln!("TOOL_REPLAY_STAGE saved_history_not_duplicated");
            let profile = engine.snapshot().await["active"]["agentProfileId"]
                .as_str()
                .context("agent profile unavailable")?
                .to_owned();
            let capture = engine.save_agent_replay(&target).await?;
            ensure!(
                !capture.already_saved && capture.snapshot.entry_count == replay_updates.len(),
                "replay capture did not preserve all notifications"
            );
            let duplicate = engine.save_agent_replay(&target).await?;
            ensure!(
                duplicate.already_saved && duplicate.snapshot.id == capture.snapshot.id,
                "replay capture was duplicated"
            );
            let page = engine
                .saved_replay_page((row, &profile, session), &capture.snapshot.id, 0)?
                .context("saved replay page unavailable")?;
            ensure!(
                page.total == replay_updates.len() && !page.entries.is_empty(),
                "saved replay page was incomplete"
            );
            engine.open_new(&second_dir, launch()).await?;
            let retained = engine.saved_replays((row, &profile, session))?;
            ensure!(
                retained.len() == 1 && retained[0].id == capture.snapshot.id,
                "saved replay unavailable after switching sessions"
            );
            eprintln!("TOOL_REPLAY_STAGE sqlite_capture_retained_after_switch");
            engine.shutdown().await?;
            return Ok(());
        }
        let second = engine.open_new(&second_dir, launch()).await?;
        let replacement = engine
            .shared
            .runtime
            .lock()
            .await
            .peer
            .clone()
            .context("replacement unavailable")?;
        ensure!(
            !Arc::ptr_eq(&peer, &replacement) && peer.child_exited_for_test().await?,
            "agent was not restarted after tool interaction"
        );
        eprintln!("SYNTHETIC_TOOL_STAGE restarted_for_next_workspace");
        if allow {
            let next_session = second["sessionId"]
                .as_str()
                .context("next session unavailable")?;
            let next_epoch = second["epoch"].as_str().context("next epoch unavailable")?;
            ensure!(
                next_session != session && next_epoch != epoch,
                "next target was not replaced"
            );
            engine
                .submit(
                    next_session,
                    next_epoch,
                    "This is a synthetic test. Inspect the temporary workspace.",
                )
                .await?;
            let next_permission = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let event = subscription.recv().await?;
                    if let Some(permission) =
                        event["data"]["permissions"].as_array().and_then(|items| {
                            items.iter().find(|item| {
                                item["sessionId"] == next_session && item["epoch"] == next_epoch
                            })
                        })
                    {
                        return Ok::<Value, anyhow::Error>(permission.clone());
                    }
                }
            })
            .await??;
            ensure!(
                next_permission
                    .pointer("/toolCall/rawInput/command")
                    .and_then(Value::as_str)
                    == Some("printf acp_probe > acp_interaction_marker.txt"),
                "next command did not match"
            );
            let next_id = next_permission["id"]
                .as_str()
                .context("next permission ID unavailable")?;
            let reject = next_permission["choices"]
                .as_array()
                .context("next choices unavailable")?
                .iter()
                .find(|choice| choice["kind"] == "reject_once")
                .and_then(|choice| choice["optionId"].as_str())
                .context("next rejection unavailable")?;
            ensure!(
                engine
                    .answer_permission(session, epoch, next_id, Some(reject))
                    .await
                    .is_err(),
                "old session answered the new permission"
            );
            engine
                .answer_permission(next_session, next_epoch, next_id, Some(reject))
                .await?;
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if engine.snapshot().await["phase"] == "idle" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await?;
            ensure!(
                !second_dir.join("acp_interaction_marker.txt").exists(),
                "rejected next-session command created marker"
            );
            eprintln!("SYNTHETIC_TOOL_STAGE next_session_rejected_without_execution");
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; verifies advertised session close without a model prompt"]
    async fn real_copilot_advertised_close_completes_during_shutdown() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine =
            SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )]);
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let peer = {
            let state = engine.shared.runtime.lock().await;
            ensure!(
                supports_session_close(&state),
                "real CLI does not advertise session/close"
            );
            state.peer.clone().context("missing ACP peer")?
        };
        tokio::time::timeout(Duration::from_secs(10), engine.shutdown()).await??;
        ensure!(
            peer.child_exited_for_test().await?,
            "real CLI child was not reaped"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; tries session/resume for an empty temporary session without a model prompt"]
    async fn real_copilot_empty_session_resume_after_shutdown() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let workspace = std::fs::canonicalize(workspace)?;
        let cli_home = temp.path().join("cli");
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine = SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(
            vec![("COPILOT_HOME".into(), cli_home.clone().into_os_string())],
        );
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session_id = opened["sessionId"]
            .as_str()
            .context("missing session ID")?
            .to_owned();
        let advertised = engine
            .shared
            .runtime
            .lock()
            .await
            .capabilities
            .pointer("/sessionCapabilities/resume")
            .is_some_and(Value::is_object);
        engine.shutdown().await?;
        drop(engine);
        ensure!(advertised, "real CLI does not advertise session/resume");

        let (peer, mut events) = AcpConnection::spawn_with_env(
            OsString::from("copilot").as_os_str(),
            &CopilotLaunch::default().arguments()?,
            &workspace,
            &[],
            &[("COPILOT_HOME".into(), cli_home.into_os_string())],
        )?;
        let peer = Arc::new(peer);
        let event_peer = peer.clone();
        let consumer = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    AcpEvent::Notification { ack, .. } => ack.processed(),
                    AcpEvent::PermissionRequest { id, ack, .. } => {
                        let _ = event_peer
                            .respond(id, json!({"outcome":{"outcome":"cancelled"}}))
                            .await;
                        ack.processed();
                    }
                    AcpEvent::FormRequest { id, ack, .. } => {
                        let _ = event_peer.respond(id, json!({"action":"cancel"})).await;
                        ack.processed();
                    }
                    AcpEvent::Closed { .. } => break,
                }
            }
        });
        let init = peer
            .request(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
                Duration::from_secs(10),
            )
            .await?;
        ensure!(
            init.pointer("/agentCapabilities/sessionCapabilities/resume")
                .is_some_and(Value::is_object),
            "restarted CLI did not advertise session/resume"
        );
        let result = peer
            .request(
                "session/resume",
                json!({"sessionId":session_id,"cwd":workspace,"mcpServers":[]}),
                Duration::from_secs(10),
            )
            .await;
        peer.close().await?;
        consumer.await?;
        ensure!(result?.is_object(), "invalid session/resume response");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; changes an advertised session configuration and reloads without a model prompt"]
    async fn real_copilot_empty_session_with_config_change_reload() -> Result<()> {
        fn choices(items: &[Value], result: &mut Vec<String>) {
            for item in items {
                if let Some(value) = item.get("value").and_then(Value::as_str) {
                    result.push(value.to_owned());
                }
                if let Some(nested) = item.get("options").and_then(Value::as_array) {
                    choices(nested, result);
                }
            }
        }
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let cli_home = temp.path().join("cli");
        let engine = SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(
            vec![("COPILOT_HOME".into(), cli_home.clone().into_os_string())],
        );
        let _subscription = engine.subscribe().await;
        let result: Result<()> = async {
            let opened = engine
                .open_new(&workspace, CopilotLaunch::default())
                .await?;
            let snapshot = engine.snapshot().await;
            let configs = snapshot
                .pointer("/active/configOptions")
                .and_then(Value::as_array)
                .context("real CLI did not return configuration options")?;
            let mut selected = None;
            for option in configs {
                let Some(id) = option.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let approved_option = matches!(
                    id,
                    "reasoning_effort" | "reasoningEffort" | "effort" | "contextTier"
                        | "context_tier" | "context_size" | "context"
                ) || (model_config(option) && safe_model_id(id));
                if !approved_option {
                    continue;
                }
                let Some(current) = option.get("currentValue").and_then(Value::as_str) else {
                    continue;
                };
                let Some(items) = option.get("options").and_then(Value::as_array) else {
                    continue;
                };
                let mut candidates = Vec::new();
                choices(items, &mut candidates);
                if let Some(value) = candidates.into_iter().find(|value| {
                    value != current && value != "fusion" && configurable(option, id, value)
                }) {
                    selected = Some((id.to_owned(), value));
                    break;
                }
            }
            let (id, value) = selected.context(
                "no distinct model, effort or context choice accepted by this adapter was found",
            )?;
            let revision = snapshot
                .pointer("/active/configRevision")
                .and_then(Value::as_u64)
                .context("missing configuration revision")?;
            let target = SessionTarget {
                session_id: opened["sessionId"]
                    .as_str()
                    .context("missing session ID")?
                    .into(),
                epoch: opened["epoch"]
                    .as_str()
                    .context("missing session epoch")?
                    .into(),
            };
            engine
                .set_config_option(&target, &id, &value, revision)
                .await
                .context("change advertised session configuration")?;
            let session_id = &target.session_id;
            let state_directory = cli_home.join("session-state").join(session_id);
            let events_before = std::fs::metadata(state_directory.join("events.jsonl"))
                .ok()
                .map(|meta| meta.len());
            let row = engine.sessions()?[0].id;
            let loaded = engine
                .open_existing(row, CopilotLaunch::default(), None)
                .await;
            eprintln!(
                "config_kind={id}, isolated_session_directory={}, events_bytes_before={events_before:?}, reload_ok={}",
                state_directory.is_dir(), loaded.is_ok()
            );
            let reopened = loaded.context("reload empty session after configuration change")?;
            ensure!(
                reopened["sessionId"] == *session_id,
                "reopened a different session"
            );
            Ok(())
        }
        .await;
        let shutdown = engine.shutdown().await;
        result?;
        shutdown?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; creates and reloads an empty temporary session without a model prompt"]
    async fn real_copilot_empty_session_reload_uses_the_same_working_directory() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine =
            SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )]);
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .context("create empty real CLI session")?;
        let session_id = opened["sessionId"].as_str().context("missing session ID")?;
        ensure!(
            Uuid::parse_str(session_id).is_ok(),
            "unexpected real CLI session ID format"
        );
        let state_directory = temp
            .path()
            .join("cli")
            .join("session-state")
            .join(session_id);
        let (peer, capabilities) = {
            let state = engine.shared.runtime.lock().await;
            (
                state.peer.clone().context("missing ACP peer")?,
                state.capabilities.clone(),
            )
        };
        let advertises_close = capabilities
            .pointer("/sessionCapabilities/close")
            .is_some_and(Value::is_object);
        let listed = if capabilities
            .pointer("/sessionCapabilities/list")
            .is_some_and(Value::is_object)
        {
            peer.request(
                "session/list",
                json!({"cwd":std::fs::canonicalize(&workspace)?}),
                Duration::from_secs(5),
            )
            .await
            .ok()
            .and_then(|value| {
                value
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(|entries| entries.iter().any(|entry| entry["sessionId"] == session_id))
            })
        } else {
            None
        };
        tokio::time::sleep(Duration::from_secs(2)).await;
        let state_before = state_directory.is_dir();
        let events_before = std::fs::metadata(state_directory.join("events.jsonl"))
            .ok()
            .map(|meta| meta.len());
        let row = engine.sessions()?[0].id;
        let result = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await;
        eprintln!(
            "advertises_close={advertises_close}, listed_while_open={listed:?}, isolated_session_directory_before={state_before}, after={}, events_bytes_before={events_before:?}, after={:?}",
            state_directory.is_dir(),
            std::fs::metadata(state_directory.join("events.jsonl"))
                .ok()
                .map(|meta| meta.len())
        );
        let reopened = result.context("reload empty real CLI session")?;
        assert_eq!(opened["sessionId"], reopened["sessionId"]);
        assert_ne!(opened["epoch"], reopened["epoch"]);
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["phase"], "idle");
        assert_eq!(
            snapshot["active"]["cwd"],
            std::fs::canonicalize(&workspace)?.to_str().unwrap()
        );
        assert_eq!(engine.sessions()?.len(), 1);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real CLI probe; closes and reloads an empty temporary session without a model prompt"]
    async fn real_copilot_empty_session_after_protocol_close_can_be_reloaded() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let engine =
            SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )]);
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await
            .context("create empty real CLI session")?;
        let session_id = opened["sessionId"].as_str().context("missing session ID")?;
        let (peer, supports_close) = {
            let state = engine.shared.runtime.lock().await;
            (
                state.peer.clone().context("missing ACP peer")?,
                state
                    .capabilities
                    .pointer("/sessionCapabilities/close")
                    .is_some_and(Value::is_object),
            )
        };
        ensure!(supports_close, "real CLI does not advertise session/close");
        let close = peer
            .request(
                "session/close",
                json!({"sessionId":session_id}),
                Duration::from_secs(10),
            )
            .await
            .context("close empty real CLI session")?;
        ensure!(close.is_object(), "invalid session/close response");
        let row = engine.sessions()?[0].id;
        let reopened = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await
            .context("reload empty real CLI session after protocol close")?;
        assert_eq!(opened["sessionId"], reopened["sessionId"]);
        assert_eq!(engine.snapshot().await["phase"], "idle");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "explicit real model call; sends exactly one minimal prompt"]
    async fn real_copilot_one_minimal_prompt_in_isolated_workspace() -> Result<()> {
        let temp = tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        store.add_workspace(&workspace)?;
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| {
                key.starts_with("COPILOT_PROVIDER_")
                    || matches!(
                        key.as_str(),
                        "COPILOT_GITHUB_TOKEN"
                            | "GH_TOKEN"
                            | "GITHUB_TOKEN"
                            | "OPENAI_API_KEY"
                            | "ANTHROPIC_API_KEY"
                            | "AZURE_OPENAI_API_KEY"
                    )
            })
            .collect();
        let engine = SessionEngine::new(store, OsString::from("copilot"), vec![])
            .with_removed_environment(remove_env)
            .with_environment(vec![(
                OsString::from("COPILOT_HOME"),
                temp.path().join("cli").into_os_string(),
            )]);
        let mut subscription = engine.subscribe().await;
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = target["sessionId"].as_str().context("missing session")?;
        let epoch = target["epoch"].as_str().context("missing epoch")?;
        engine
            .submit(
                session,
                epoch,
                "Reply with exactly OK. Do not use any tools.",
            )
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(60), async {
            let mut answer = String::new();
            loop {
                let event = subscription.recv().await?;
                if let Some(permission) = event["data"]["permissions"]
                    .as_array()
                    .and_then(|p| p.first())
                    && let Some(id) = permission["id"].as_str()
                {
                    let _ = engine.answer_permission(session, epoch, id, None).await;
                }
                if event["event"] != "record" {
                    continue;
                }
                let record = &event["data"];
                if record["type"] == "update"
                    && record["data"]["sessionUpdate"] == "agent_message_chunk"
                    && record["data"]["content"]["type"] == "text"
                    && let Some(text) = record["data"]["content"]["text"].as_str()
                {
                    answer.push_str(text);
                }
                if record["type"] == "turn_end" {
                    ensure!(
                        record["data"]["stopReason"] == "end_turn",
                        "model turn did not finish normally"
                    );
                    ensure!(
                        answer.trim() == "OK",
                        "model response did not match the simple instruction"
                    );
                    return Ok::<(), anyhow::Error>(());
                }
                if record["type"] == "turn_error" {
                    bail!("model turn failed");
                }
            }
        })
        .await;
        if result.is_err() {
            let _ = engine.cancel(session, epoch).await;
        }
        engine.shutdown().await?;
        result.context("minimal model probe timed out")??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit sandboxed BYOK probe; sends one or two bounded gpt-6-luna prompts"]
    async fn real_copilot_luna_model_via_engine() -> Result<()> {
        ensure!(
            std::env::var("ACP_LOCAL_IDE_LUNA_PROBE").as_deref() == Ok("1"),
            "explicit probe flag required"
        );
        let gate =
            std::env::var("COPILOT_PROVIDER_BASE_URL").context("probe gateway unavailable")?;
        ensure!(
            gate.starts_with("http://127.0.0.1:") && gate.ends_with("/v1"),
            "probe gateway required"
        );
        ensure!(
            std::env::var("COPILOT_PROVIDER_TYPE").as_deref() == Ok("openai"),
            "OpenAI provider required"
        );
        eprintln!("PROBE_STAGE environment_checked");
        let temp = tempdir()?;
        let base =
            PathBuf::from(std::env::var_os("TMPDIR").context("temporary directory required")?)
                .canonicalize()?;
        let workspace = PathBuf::from(
            std::env::var_os("ACP_LOCAL_IDE_LUNA_WORKSPACE")
                .context("temporary workspace required")?,
        )
        .canonicalize()?;
        ensure!(
            workspace.starts_with(&base) && workspace.is_dir(),
            "workspace must be inside temporary directory"
        );
        let data = temp.path().join("data");
        crate::preview::prepare_data_directory(&data)?;
        let store = Store::open(&data)?;
        store.add_workspace(&workspace)?;
        eprintln!("PROBE_STAGE workspace_ready");
        let engine =
            SessionEngine::new(store, OsString::from("copilot"), vec![]).with_environment(vec![(
                "COPILOT_HOME".into(),
                temp.path().join("cli").into_os_string(),
            )]);
        let mut subscription = engine.subscribe().await;
        let opened = engine
            .open_new(
                &workspace,
                CopilotLaunch {
                    model: Some("gpt-6-luna".into()),
                    ..Default::default()
                },
            )
            .await;
        let target = match opened {
            Ok(target) => target,
            Err(error) => {
                let reason = if error.downcast_ref::<AgentLaunchError>().is_some() {
                    "open_failed_launch"
                } else if let Some(remote) = error.downcast_ref::<AcpRemoteError>() {
                    if remote.code == -32000 {
                        "open_failed_auth"
                    } else {
                        "open_failed_rpc"
                    }
                } else if error.downcast_ref::<AcpCloseReason>().is_some() {
                    "open_failed_connection"
                } else if error.to_string().contains("approval") {
                    "open_failed_manual_policy"
                } else {
                    "open_failed_other"
                };
                eprintln!("PROBE_STAGE {reason}");
                let message = format!("{error:#}").to_lowercase();
                for (label, needle) in [
                    ("workspace", "workspace"),
                    ("directory", "directory"),
                    ("agent", "agent"),
                    ("session", "session"),
                    ("storage", "storage"),
                    ("protocol", "protocol"),
                    ("canonical", "canonical"),
                    ("denied", "denied"),
                    ("not_found", "not found"),
                    ("timeout", "timed out"),
                    ("permission", "permission"),
                    ("auth", "auth"),
                    ("launch", "launch"),
                    ("event", "event"),
                    ("agent_start", "start acp executable"),
                    ("database", "database"),
                    ("git", "git"),
                    ("environment", "environment"),
                    ("model", "model"),
                    ("absolute", "absolute"),
                    ("file", "file"),
                    ("sqlite", "sqlite"),
                    ("not_permitted", "not permitted"),
                    ("missing", "missing"),
                    ("unsupported", "unsupported"),
                    ("invalid", "invalid"),
                ] {
                    if message.contains(needle) {
                        eprintln!("PROBE_HINT {label}");
                    }
                }
                if let Some(io) = error.downcast_ref::<std::io::Error>() {
                    let label = match io.kind() {
                        std::io::ErrorKind::PermissionDenied => "io_denied",
                        std::io::ErrorKind::NotFound => "io_not_found",
                        _ => "io_other",
                    };
                    eprintln!("PROBE_HINT {label}");
                }
                return Err(anyhow::anyhow!("sandboxed agent session failed"));
            }
        };
        eprintln!("PROBE_STAGE session_opened");
        let session = target["sessionId"].as_str().context("missing session")?;
        let epoch = target["epoch"].as_str().context("missing epoch")?;
        let follow_up = std::env::var("ACP_LOCAL_IDE_LUNA_FOLLOW_UP").as_deref() == Ok("1");
        let (prompt, expected) = if follow_up {
            (
                "Reply with exactly BIRCH-42. Do not read or write files, use tools, or make network requests.",
                "BIRCH-42",
            )
        } else {
            (
                "Reply with exactly OK. Do not read or write files, use tools, or make network requests.",
                "OK",
            )
        };
        let expected = if std::env::var("ACP_LOCAL_IDE_LUNA_SYNTHETIC").as_deref() == Ok("1") {
            "SYNTHETIC_DONE"
        } else {
            expected
        };
        engine.submit(session, epoch, prompt).await?;
        let result = tokio::time::timeout(Duration::from_secs(45), async {
            let mut answer = String::new();
            loop {
                let event = subscription.recv().await?;
                if let Some(item) = event["data"]["permissions"]
                    .as_array()
                    .and_then(|p| p.first())
                    && let Some(id) = item["id"].as_str()
                {
                    let _ = engine.answer_permission(session, epoch, id, None).await;
                }
                if let Some(item) = event["data"]["elicitations"]
                    .as_array()
                    .and_then(|p| p.first())
                    && let Some(id) = item["id"].as_str()
                {
                    let _ = engine
                        .answer_elicitation(session, epoch, id, "cancel", None)
                        .await;
                }
                if event["event"] != "record" {
                    continue;
                }
                let record = &event["data"];
                if record["type"] == "update"
                    && record["data"]["sessionUpdate"] == "agent_message_chunk"
                    && record["data"]["content"]["type"] == "text"
                    && let Some(text) = record["data"]["content"]["text"].as_str()
                {
                    answer.push_str(text);
                }
                if record["type"] == "turn_end" {
                    ensure!(
                        record["data"]["stopReason"] == "end_turn",
                        "model turn did not finish normally"
                    );
                    eprintln!("PROBE_STAGE turn_finished");
                    ensure!(
                        answer.trim() == expected,
                        "minimal response did not match expected text"
                    );
                    eprintln!("PROBE_STAGE trimmed_response_verified");
                    return Ok::<(), anyhow::Error>(());
                }
                if record["type"] == "turn_error" {
                    bail!("model turn failed");
                }
            }
        })
        .await;
        if result.is_err() {
            let _ = engine.cancel(session, epoch).await;
        }
        let verification = async {
            result.context("model probe timed out")??;
            let rows = engine.sessions()?;
            let row = rows
                .iter()
                .find(|row| row.agent_session_id == session)
                .context("saved session missing")?;
            let count_users = |history: &crate::store::HistoryPage| {
                history
                    .records
                    .iter()
                    .filter_map(|item| item.payload.as_ref())
                    .filter(|event| event["type"] == "user")
                    .count()
            };
            let before = count_users(&engine.history_page(row.id, None, None, 100)?);
            ensure!(before == 1, "unexpected local prompt count");
            eprintln!("PROBE_STAGE resume_started");
            let resumed = engine
                .open_existing(
                    row.id,
                    CopilotLaunch {
                        model: Some("gpt-6-luna".into()),
                        ..Default::default()
                    },
                    None,
                )
                .await;
            let resumed = match resumed {
                Ok(value) => value,
                Err(_) => {
                    eprintln!("PROBE_STAGE resume_failed");
                    bail!("agent resume failed");
                }
            };
            ensure!(
                resumed["sessionId"] == session,
                "agent resumed a different session"
            );
            eprintln!("PROBE_STAGE resume_succeeded");
            let after = count_users(&engine.history_page(row.id, None, None, 100)?);
            ensure!(before == after, "local prompt count changed during replay");
            eprintln!("PROBE_STAGE local_prompt_not_duplicated");
            ensure!(
                engine.snapshot().await["active"]["agentReplayNotMerged"] == true,
                "real replay unavailable for the page probe"
            );
            {
                eprintln!("PROBE_STAGE replay_not_reconciled");
                let target = SessionTarget {
                    session_id: resumed["sessionId"]
                        .as_str()
                        .context("missing resumed session")?
                        .into(),
                    epoch: resumed["epoch"]
                        .as_str()
                        .context("missing resumed epoch")?
                        .into(),
                };
                let comparison = engine.compare_agent_replay_text(&target).await?;
                match comparison.status {
                    "matches" => eprintln!("PROBE_STAGE replay_text_matches"),
                    "different" => eprintln!("PROBE_STAGE replay_text_different"),
                    _ => eprintln!("PROBE_STAGE replay_text_unavailable"),
                }
                if comparison.other_content_uncompared {
                    eprintln!("PROBE_STAGE replay_other_content_uncompared");
                }
                let mut cursor = 0;
                let mut user_text = false;
                let mut agent_text = false;
                loop {
                    let page = engine
                        .agent_replay_page(&target, cursor)
                        .await?
                        .context("real replay page unavailable")?;
                    for entry in page.entries {
                        ensure!(
                            entry.omitted_bytes.is_none(),
                            "minimal replay unexpectedly omitted"
                        );
                        let params = entry.params.context("real replay item unavailable")?;
                        let update = &params["update"];
                        if update["content"]["type"] == "text"
                            && update["content"]["text"].is_string()
                        {
                            user_text |= update["sessionUpdate"] == "user_message_chunk";
                            agent_text |= update["sessionUpdate"] == "agent_message_chunk";
                        }
                    }
                    match page.next {
                        Some(next) => {
                            ensure!(next > cursor, "real replay cursor did not advance");
                            cursor = next;
                        }
                        None => break,
                    }
                }
                ensure!(
                    user_text && agent_text,
                    "minimal replay did not contain both text roles"
                );
                eprintln!("PROBE_STAGE replay_paged_both_roles");
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let stopped = engine.shutdown().await;
        verification?;
        stopped?;
        let row_id = engine
            .sessions()?
            .iter()
            .find(|row| row.agent_session_id == session)
            .context("saved session missing after shutdown")?
            .id;
        let history_before = serde_json::to_vec(&engine.history_page(row_id, None, None, 100)?)?;
        drop(engine);
        drop(subscription);
        // Only this disposable probe home is copied; the app backup does not
        // include CLI data. Refuse special entries and keep the source intact.
        fn copy_probe_home(
            source: &Path,
            target: &Path,
            count: &mut usize,
            depth: usize,
        ) -> Result<()> {
            ensure!(depth <= 64, "probe CLI home exceeds the depth limit");
            std::fs::create_dir(target)?;
            for item in std::fs::read_dir(source)? {
                let item = item?;
                *count += 1;
                ensure!(*count <= 5000, "probe CLI home exceeds the entry limit");
                let kind = item.file_type()?;
                let destination = target.join(item.file_name());
                if kind.is_dir() {
                    copy_probe_home(&item.path(), &destination, count, depth + 1)?;
                } else if kind.is_file() {
                    ensure!(
                        item.metadata()?.len() <= 32 * 1024 * 1024,
                        "probe CLI file exceeds the size limit"
                    );
                    std::fs::copy(item.path(), destination)?;
                } else {
                    bail!("probe CLI home contains a link or special entry");
                }
            }
            Ok(())
        }
        let cli_backup = temp.path().join("cli-backup");
        let restored_cli = temp.path().join("cli-restored");
        copy_probe_home(&temp.path().join("cli"), &cli_backup, &mut 0, 0)?;
        copy_probe_home(&cli_backup, &restored_cli, &mut 0, 0)?;
        eprintln!("PROBE_STAGE cli_home_copied");
        let backup = crate::migration::backup_sqlite_for_preview(&data)?;
        let backup_root = backup.parent().context("backup directory missing")?;
        let restored = temp.path().join("restored");
        crate::migration::restore_sqlite_copy_for_preview(backup_root, &restored)?;
        let restored_store = Store::open(&restored)?;
        ensure!(
            serde_json::to_vec(&restored_store.history_page(row_id, None, 100)?)? == history_before,
            "restored local conversation history changed"
        );
        eprintln!("PROBE_STAGE restored_history_matches");
        let restored_engine = SessionEngine::new(restored_store, OsString::from("copilot"), vec![])
            .with_environment(vec![("COPILOT_HOME".into(), restored_cli.into_os_string())]);
        let restored_session = restored_engine
            .open_existing(
                row_id,
                CopilotLaunch {
                    model: Some("gpt-6-luna".into()),
                    ..Default::default()
                },
                None,
            )
            .await?;
        ensure!(
            restored_session["sessionId"] == session,
            "restored agent session changed"
        );
        eprintln!("PROBE_STAGE restored_session_resumed");
        if follow_up {
            let restored_epoch = restored_session["epoch"]
                .as_str()
                .context("missing restored epoch")?;
            let mut restored_subscription = restored_engine.subscribe().await;
            let result = tokio::time::timeout(Duration::from_secs(45), async {
                let turn = restored_engine.submit(session, restored_epoch,
                    "Repeat your previous assistant reply exactly. Do not read or write files, use tools, or make network requests.").await?;
                let mut answer = String::new();
                loop {
                    let event = restored_subscription.recv().await?;
                    if let Some(item) = event["data"]["permissions"]
                        .as_array()
                        .and_then(|p| p.first())
                        && let Some(id) = item["id"].as_str()
                    {
                        let _ = restored_engine.answer_permission(session, restored_epoch, id, None).await;
                    }
                    if let Some(item) = event["data"]["elicitations"]
                        .as_array()
                        .and_then(|p| p.first())
                        && let Some(id) = item["id"].as_str()
                    {
                        let _ = restored_engine.answer_elicitation(session, restored_epoch, id, "cancel", None).await;
                    }
                    let record = &event["data"];
                    if event["event"] != "record"
                        || record["sessionId"] != session
                        || record["epoch"] != restored_epoch
                        || record["turn"] != turn
                        || record["replay"] == true
                    {
                        continue;
                    }
                    if record["type"] == "update"
                        && record["data"]["sessionUpdate"] == "agent_message_chunk"
                        && record["data"]["content"]["type"] == "text"
                        && let Some(text) = record["data"]["content"]["text"].as_str()
                    {
                        answer.push_str(text);
                    }
                    if record["type"] == "turn_end" {
                        ensure!(record["data"]["stopReason"] == "end_turn", "restored turn did not finish normally");
                        ensure!(answer.trim() == expected, "restored reply did not match previous answer");
                        let history = restored_engine.history_page(row_id, None, None, 100)?;
                        let user_count = history.records.iter().filter_map(|item| item.payload.as_ref())
                            .filter(|event| event["type"] == "user").count();
                        ensure!(user_count == 2, "restored history has an unexpected prompt count");
                        eprintln!("PROBE_STAGE restored_follow_up_verified");
                        return Ok::<(), anyhow::Error>(());
                    }
                    if record["type"] == "turn_error" {
                        bail!("restored model turn failed");
                    }
                }
            }).await;
            if !matches!(&result, Ok(Ok(()))) {
                let _ = restored_engine.cancel(session, restored_epoch).await;
            }
            let stopped = restored_engine.shutdown().await;
            result.context("restored model probe timed out")??;
            stopped?;
        } else {
            restored_engine.shutdown().await?;
        }
        Ok(())
    }
}
