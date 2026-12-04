//! Authentication and bounded event-stream routes for the Rust HTTP server.
//! Other application routes are added as their contracts are ported.

use crate::engine::{
    AgentCapabilityError, AgentDeletionError, AgentDeletionLoadConfirmation, AgentDeletionReview,
    AgentDeletionTarget, AgentEventDrainUnconfirmed, AgentLaunchError, AgentLoadInternalError,
    AgentLoadResourceNotFound, AgentProtocolError, AgentSessionCloseUnconfirmed, BranchChanged,
    CommandError, DirectoryChanged, DirectoryIdentity, DiscoveryError, ElicitationDeliveryUnknown,
    FileReference, FileTarget, FusionUnavailable, InitialHistoryUnavailable,
    PermissionDeliveryUnknown, PromptAttachments, PromptNotReady, QuestionWorkspaceChanged,
    ReferenceChanged, ReplayArchiveUnavailable, ReplayRecoveryOutcomeUnknown,
    ReplaySaveOutcomeUnknown, SavedSessionChanged, SavedSessionSelection, SessionEngine,
    SessionTarget,
};
use crate::folder_picker::{FolderPicker, PickerError};
use crate::media::ImageInput;
use crate::provider::{CopilotLaunch, FusionChange};
use crate::security::{Authentication, LoginError, validate_origin};
use crate::store::{
    ExportLimit, GoalFields, HistoryCursor, HistoryRecordUnavailable, HistorySource,
    NotificationPreferences, NotificationPreferencesConflict, ReplayRecoveryConflict,
    ReplayRecoveryPlan, ReplaySnapshotLimit, SessionDeletionError, SessionDeletionPreview,
    SessionLabelsConflict, WorkspaceAuthorizationError, WorkspacePreview, preview_workspace,
};
use crate::support_log::{CORRELATION_HEADER, SupportLog};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
#[cfg(any(unix, windows))]
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
#[cfg(any(unix, windows))]
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// Canonical, explicitly configured browser-facing HTTPS origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsOrigin {
    authority: axum::http::uri::Authority,
    host: String,
}

impl HttpsOrigin {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let uri: Uri = value.parse()?;
        let authority = uri
            .authority()
            .ok_or_else(|| anyhow::anyhow!("HTTPS host is required"))?;
        let host = authority.host();
        let host_name = host.trim_start_matches('[').trim_end_matches(']');
        let ip = host_name.parse::<std::net::IpAddr>();
        let canonical_host = match ip {
            Ok(std::net::IpAddr::V4(address)) => address.to_string(),
            Ok(std::net::IpAddr::V6(address)) => format!("[{address}]"),
            Err(_)
                if host_name.bytes().any(|byte| byte.is_ascii_alphabetic())
                    && !host_name.ends_with('.') =>
            {
                host_name.to_ascii_lowercase()
            }
            Err(_) => anyhow::bail!("invalid HTTPS host"),
        };
        anyhow::ensure!(
            canonical_host != "localhost"
                && !canonical_host.ends_with(".localhost")
                && (!ip.is_ok_and(|address| address.is_loopback())
                    || canonical_host == "127.0.0.1"),
            "use 127.0.0.1 for loopback HTTPS"
        );
        let port = authority.port_u16().unwrap_or(443);
        let canonical_authority = if port == 443 {
            canonical_host
        } else {
            format!("{canonical_host}:{port}")
        };
        anyhow::ensure!(
            uri.scheme_str() == Some("https")
                && port != 0
                && rustls::pki_types::ServerName::try_from(host_name).is_ok()
                && (value == format!("https://{canonical_authority}")
                    || value == format!("https://{canonical_authority}/")),
            "use a canonical HTTPS origin such as https://ide.example.net:4317"
        );
        Ok(Self {
            authority: authority.clone(),
            host: host_name.to_owned(),
        })
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn origin(&self) -> String {
        format!("https://{}", self.authority)
    }
}

#[derive(Clone)]
struct WebState {
    auth: Arc<Authentication>,
    local_host: Option<String>,
    https_origin: Option<HttpsOrigin>,
    engine: Option<Arc<SessionEngine>>,
    picker: Option<FolderPicker>,
    streams: Arc<Semaphore>,
    history_searches: Arc<Semaphore>,
    exports: Arc<Semaphore>,
    support_log: Arc<SupportLog>,
    images: Arc<Semaphore>,
    #[cfg(any(unix, windows))]
    searches: Arc<Semaphore>,
    #[cfg(any(unix, windows))]
    search_cancellations: SearchRegistry,
    #[cfg(any(unix, windows))]
    reviews: Arc<Semaphore>,
    #[cfg(any(unix, windows))]
    media_audits: Arc<Semaphore>,
}

#[cfg(any(unix, windows))]
type SearchRegistry = Arc<StdMutex<HashMap<uuid::Uuid, (String, String, Arc<AtomicBool>)>>>;

#[cfg(any(unix, windows))]
struct SearchRegistration {
    id: uuid::Uuid,
    registry: SearchRegistry,
    cancelled: Arc<AtomicBool>,
}

#[cfg(any(unix, windows))]
impl Drop for SearchRegistration {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Ok(mut registry) = self.registry.lock() {
            registry.remove(&self.id);
        }
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let value = match values.next() {
        Some(value) => Some(value.to_str().map_err(|_| ())?),
        None => None,
    };
    if values.next().is_some() {
        return Err(());
    }
    Ok(value)
}

fn error(status: StatusCode, message: &'static str) -> Response {
    let kind = match status {
        StatusCode::BAD_REQUEST => "invalid_request",
        StatusCode::UNAUTHORIZED => "authentication_required",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "limit_exceeded",
        StatusCode::TOO_MANY_REQUESTS => "too_many_requests",
        StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
        StatusCode::NOT_IMPLEMENTED => "not_supported",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "request_failed",
    };
    error_with_kind(status, message, kind)
}

#[derive(Clone, Copy)]
struct DiagnosticCode(&'static str);

fn error_with_kind(status: StatusCode, message: &'static str, kind: &'static str) -> Response {
    (
        status,
        axum::Extension(DiagnosticCode(kind)),
        Json(json!({"error": message, "details": {"kind": kind}})),
    )
        .into_response()
}

fn storage_unavailable() -> Response {
    error_with_kind(
        StatusCode::INTERNAL_SERVER_ERROR,
        "保存データにアクセスできません。操作の結果は未確認です。自動再試行せず、バックアップを保持し、保存先の容量・権限と現在の状態を確認してください。",
        "storage_unavailable",
    )
}

async fn route_not_found(uri: Uri) -> Response {
    if uri.path().starts_with("/api/") {
        error(StatusCode::NOT_FOUND, "API route not found.")
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn method_not_allowed(uri: Uri) -> Response {
    if uri.path().starts_with("/api/") {
        error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.")
    } else {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    }
}

fn parse_json<T>(
    body: Result<Json<T>, JsonRejection>,
    invalid_message: &'static str,
) -> Result<T, (StatusCode, &'static str)> {
    match body {
        Ok(Json(body)) => Ok(body),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body exceeds the size limit.",
        )),
        Err(_) => Err((StatusCode::BAD_REQUEST, invalid_message)),
    }
}

// Once an authenticated operation starts, let it settle even when its HTTP
// client disconnects. Dropping it midway could leave the engine in a
// transitional state or a partially written ACP request with an unknown
// result. The engine still applies its normal subscriber and target checks.
async fn complete_started<T: Send + 'static>(
    operation: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::spawn(operation)
        .await
        .map_err(|_| anyhow::anyhow!("operation task failed"))?
}

fn add_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data: blob:; media-src blob:; font-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
    ));
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    response
}

async fn boundary(State(state): State<WebState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let login = path == "/api/auth/login" && request.method() == axum::http::Method::POST;
    let require_origin = !request.method().is_safe();
    let request_host = (|| {
        let headers = request.headers();
        let host = single_header(headers, "host")?.ok_or(())?;
        let origin = single_header(headers, "origin")?;
        let fetch_site = single_header(headers, "sec-fetch-site")?;
        let remote_host = state
            .https_origin
            .as_ref()
            .map(|origin| origin.authority.as_str());
        if state.local_host.as_deref() != Some(host) && remote_host != Some(host) {
            return Err(());
        }
        if request.uri().authority().is_some() {
            return Err(());
        }
        validate_origin(host, Some(host), origin, fetch_site, require_origin).map_err(|_| ())?;
        if login && single_header(headers, "x-acp-login")? != Some("1") {
            return Err(());
        }
        Ok(host)
    })();
    let Ok(host) = request_host else {
        return add_headers(error(
            StatusCode::FORBIDDEN,
            "Invalid request origin or host.",
        ));
    };
    let authenticated_api = path.starts_with("/api/") && path != "/api/auth/login";
    if authenticated_api {
        let token = single_header(request.headers(), "x-copilot-local-token")
            .ok()
            .flatten();
        if token
            .and_then(|value| {
                state
                    .auth
                    .authenticate_at_host(value, host, Instant::now())
                    .ok()
            })
            .is_none()
        {
            return add_headers(error(StatusCode::UNAUTHORIZED, "Authentication required."));
        }
    }
    let mut response = next.run(request).await;
    if authenticated_api {
        let status = response.status();
        if let Some(code) = response.extensions().get::<DiagnosticCode>()
            && let Some(id) = state.support_log.record(code.0, Some(status.as_u16()))
        {
            response.headers_mut().insert(
                CORRELATION_HEADER,
                HeaderValue::from_str(&id.to_string()).expect("UUID is a valid header value"),
            );
        }
    }
    add_headers(response)
}

async fn export_diagnostics(State(state): State<WebState>) -> Response {
    match state.support_log.jsonl() {
        Ok(data) => (
            [
                (header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=acp-local-ide-diagnostics.jsonl",
                ),
            ],
            data,
        )
            .into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Diagnostic log unavailable.",
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginBody {
    id: String,
    password: String,
}

async fn login(
    State(state): State<WebState>,
    headers: HeaderMap,
    body: Result<Json<LoginBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(body, "Invalid login request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    // All validation of the browser destination occurs in the boundary.
    let host = single_header(&headers, "host")
        .ok()
        .flatten()
        .unwrap_or_default();
    match state
        .auth
        .login(host, body.id, zeroize::Zeroizing::new(body.password))
        .await
    {
        Ok(token) => Json(json!({"token": token})).into_response(),
        Err(LoginError::Invalid) => {
            error(StatusCode::UNAUTHORIZED, "IDまたはパスワードが違います。")
        }
        Err(LoginError::Unavailable) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ログインできません。ホストの認証設定を確認してください。",
        ),
        Err(LoginError::Limited) => error(
            StatusCode::TOO_MANY_REQUESTS,
            "ログイン試行が多すぎます。少し待ってからお試しください。",
        ),
    }
}

async fn logout(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let token = single_header(&headers, "x-copilot-local-token")
        .ok()
        .flatten();
    match token.and_then(|token| state.auth.logout(token, Instant::now()).ok()) {
        Some(()) => Json(json!({"ok": true})).into_response(),
        None => error(StatusCode::UNAUTHORIZED, "Invalid or expired session."),
    }
}

async fn renew(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let token = single_header(&headers, "x-copilot-local-token")
        .ok()
        .flatten();
    match token.and_then(|value| state.auth.renew(value, Instant::now()).ok()) {
        Some(token) => Json(json!({"token": token})).into_response(),
        None => error(StatusCode::UNAUTHORIZED, "Invalid or expired session."),
    }
}

fn operation_error(err: anyhow::Error) -> Response {
    if err
        .downcast_ref::<NotificationPreferencesConflict>()
        .is_some()
    {
        return error_with_kind(
            StatusCode::CONFLICT,
            "通知設定が別の画面で変更されました。最新の設定を確認してください。",
            "notification_preferences_conflict",
        );
    }
    if err.downcast_ref::<AgentEventDrainUnconfirmed>().is_some() {
        return error_with_kind(
            StatusCode::SERVICE_UNAVAILABLE,
            "前のエージェントの最終通知を確認できず、会話の切替を中止しました。保存済み履歴と作業場所を確認してください。",
            "agent_event_drain_unconfirmed",
        );
    }
    if err.downcast_ref::<ReplaySnapshotLimit>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "保存した再生履歴が上限に達しました。不要な保存済み再生を確認して削除してください。",
            "replay_snapshot_limit",
        );
    }
    if err.downcast_ref::<ReplayRecoveryConflict>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "ローカル履歴と再生通知の対応を確認できないため、履歴は変更していません。",
            "replay_recovery_conflict",
        );
    }
    if err.downcast_ref::<ReplayRecoveryOutcomeUnknown>().is_some() {
        return error_with_kind(
            StatusCode::SERVICE_UNAVAILABLE,
            ReplayRecoveryOutcomeUnknown::MESSAGE,
            "replay_recovery_unknown",
        );
    }
    if err.downcast_ref::<ReplaySaveOutcomeUnknown>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "元の会話に再生履歴が保存された可能性があります。その会話の保存済み再生一覧を確認してください。",
            "replay_save_unknown",
        );
    }
    if err.downcast_ref::<ReplayArchiveUnavailable>().is_some() {
        return error_with_kind(
            StatusCode::SERVICE_UNAVAILABLE,
            ReplayArchiveUnavailable::MESSAGE,
            "agent_replay_unavailable",
        );
    }
    if err.downcast_ref::<InitialHistoryUnavailable>().is_some() {
        return error_with_kind(
            StatusCode::SERVICE_UNAVAILABLE,
            InitialHistoryUnavailable::MESSAGE,
            "agent_initial_history_unavailable",
        );
    }
    if let Some(rusqlite::Error::SqliteFailure(code, _)) = err.downcast_ref::<rusqlite::Error>()
        && matches!(
            code.code,
            rusqlite::ErrorCode::DiskFull
                | rusqlite::ErrorCode::SystemIoFailure
                | rusqlite::ErrorCode::DatabaseCorrupt
                | rusqlite::ErrorCode::NotADatabase
                | rusqlite::ErrorCode::ReadOnly
                | rusqlite::ErrorCode::CannotOpen
        )
    {
        return storage_unavailable();
    }
    if err
        .downcast_ref::<crate::acp::AcpRequestTimeout>()
        .is_some()
    {
        return error_with_kind(
            StatusCode::GATEWAY_TIMEOUT,
            "エージェントからの応答が期限内に確認できませんでした。自動再試行していません。操作が適用された可能性があるため、状態を確認してください。",
            "agent_timeout",
        );
    }
    if let Some(reason) = err.downcast_ref::<crate::acp::AcpCloseReason>() {
        let (kind, message) = match reason {
            crate::acp::AcpCloseReason::Connection => (
                "agent_connection_lost",
                "エージェントとの通信が切断されました。操作の結果は未確認です。再試行する前に状態を確認してください。",
            ),
            crate::acp::AcpCloseReason::MessageLimit => (
                "agent_message_limit",
                "エージェントのメッセージが受信上限を超えました。操作の結果は未確認です。再試行する前に状態を確認してください。",
            ),
            crate::acp::AcpCloseReason::InvalidMessage => (
                "agent_message_invalid",
                "エージェントからのメッセージが不完全または不正です。操作の結果は未確認です。再試行する前に状態を確認してください。",
            ),
            crate::acp::AcpCloseReason::EventProcessing => (
                "agent_event_failed",
                "エージェントの通知を処理できませんでした。操作の結果は未確認です。再試行する前に状態を確認してください。",
            ),
        };
        return error_with_kind(StatusCode::BAD_GATEWAY, message, kind);
    }
    if err
        .downcast_ref::<crate::history_search::SearchNoProgress>()
        .is_some()
    {
        return error_with_kind(
            StatusCode::SERVICE_UNAVAILABLE,
            "履歴検索を進められませんでした。少し待ってからもう一度お試しください。",
            "history_search_retry",
        );
    }
    if err.downcast_ref::<SavedSessionChanged>().is_some() {
        return (StatusCode::CONFLICT, Json(json!({
            "error":"保存済みの会話が変更または削除されました。一覧を更新して再確認してください。",
            "details":{"kind":"saved_session_changed"}
        }))).into_response();
    }
    if let Some(review) = err.downcast_ref::<AgentDeletionLoadConfirmation>() {
        return (StatusCode::CONFLICT, Json(json!({"error":"エージェント側の削除結果を確認してから再開してください。",
            "details":{"kind":"agent_deletion_review","attemptId":review.attempt_id,"status":review.status}}))).into_response();
    }
    if let Some(reason) = err.downcast_ref::<AgentDeletionError>() {
        let (kind, message) = match reason {
            AgentDeletionError::Unsupported => (
                "agent_delete_unsupported",
                "このエージェントは会話削除への対応を通知していません。",
            ),
            AgentDeletionError::Unknown => (
                "agent_delete_unknown",
                "エージェント側の結果は未確認です。自動再試行していません。エージェント側の一覧を確認してください。",
            ),
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":kind}})),
        )
            .into_response();
    }
    if let Some(reason) = err.downcast_ref::<DiscoveryError>() {
        let (kind, message) = match reason {
            DiscoveryError::Unsupported => (
                "discovery_unsupported",
                "このエージェントは会話一覧への対応を通知していません。",
            ),
            DiscoveryError::Stale => (
                "discovery_stale",
                "会話または候補の有効期限が変わりました。もう一度検索してください。",
            ),
            DiscoveryError::InvalidResponse => (
                "discovery_invalid",
                "エージェントの会話一覧を確認できませんでした。",
            ),
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":kind}})),
        )
            .into_response();
    }
    if let Some(reason) = err.downcast_ref::<SessionDeletionError>() {
        let (kind, message) = match reason {
            SessionDeletionError::Active => (
                "session_active",
                "開いている会話や切替中の会話は削除できません。別の会話を開いてから再度確認してください。",
            ),
            SessionDeletionError::LegacyUnsupported => (
                "legacy_delete_unavailable",
                "旧形式の記録の対象や整合性を確認できないため、削除できません。元データとバックアップは保持されています。",
            ),
            SessionDeletionError::Changed => (
                "session_delete_changed",
                "会話の内容や状態が変わりました。削除範囲をもう一度確認してください。",
            ),
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":kind}})),
        )
            .into_response();
    }
    if let Some(command) = err.downcast_ref::<CommandError>() {
        let message = match command {
            CommandError::ShellEscape => "この画面ではシェルへの直接入力を実行できません。",
            CommandError::Unsupported => {
                "このコマンドはプレビューでは利用できません。会話と設定の操作をご利用ください。"
            }
            CommandError::NotAdvertised => {
                "このエージェントはそのコマンドへの対応を通知していません。"
            }
            CommandError::InvalidForm => {
                "コマンドの書式を確認してください。ファイル参照と複数行には対応していません。"
            }
            CommandError::QuestionInput => {
                "/question の後に確認したい作業を文章で入力してください。長い入力は分けてください。"
            }
            CommandError::QuestionUnavailable => "/question は Copilot CLI の会話で利用できます。",
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":"command_rejected"}})),
        )
            .into_response();
    }
    if err.downcast_ref::<SessionLabelsConflict>().is_some() {
        return (StatusCode::CONFLICT, Json(json!({
            "error":"会話の管理情報が変更されています。最新の状態を確認してください。入力内容は残っています。",
            "details":{"kind":"session_labels_changed"}
        }))).into_response();
    }
    if let Some(launch) = err.downcast_ref::<AgentLaunchError>() {
        let (kind, message) = match launch {
            AgentLaunchError::Missing => (
                "agent_missing",
                if cfg!(windows) {
                    "Copilot CLI の実行ファイル（.exe）が見つかりません。公式手順で導入し、起動環境の PATH を確認してください。"
                } else {
                    "Copilot CLI またはその実行に必要なプログラムが見つかりません。公式手順で導入し、起動環境の PATH を確認してください。"
                },
            ),
            AgentLaunchError::Denied => (
                "agent_denied",
                "Copilot CLI または作業場所への実行権限を確認してください。",
            ),
            AgentLaunchError::UnsupportedWindowsCommand => (
                "agent_unsupported_command",
                "Windows ではローカルの Copilot CLI 実行ファイル（.exe）を指定してください。バッチファイルやシェルは使用できません。",
            ),
            AgentLaunchError::UnsupportedRelativeCommand => (
                "agent_unsupported_command",
                "エージェントには実行ファイルの絶対パスか PATH 内のプログラム名を指定してください。",
            ),
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":kind}})),
        )
            .into_response();
    }
    if let Some(protocol) = err.downcast_ref::<AgentProtocolError>() {
        let (kind, message) = match protocol {
            AgentProtocolError::UnsupportedVersion => (
                "agent_protocol_unsupported",
                "エージェントの ACP プロトコルバージョンに対応していません。エージェントのバージョンと互換性を確認してください。",
            ),
            AgentProtocolError::InvalidInitialize => (
                "agent_initialize_invalid",
                "エージェントの ACP 初期化応答を確認できません。エージェントと互換性を確認してください。",
            ),
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":kind}})),
        )
            .into_response();
    }
    if let Some(reason) = err.downcast_ref::<WorkspaceAuthorizationError>() {
        let (status, kind, message) = match reason {
            WorkspaceAuthorizationError::ApprovalRequired => (
                StatusCode::CONFLICT,
                "workspace_approval_required",
                "作業場所が未承認か、以前と異なります。左下のフォルダー＋から対象フォルダーを追加・確認してから再開してください。会話と履歴は保持されています。",
            ),
            WorkspaceAuthorizationError::Missing => (
                StatusCode::NOT_FOUND,
                "workspace_missing",
                "作業場所のフォルダーが見つかりません。移動・削除されていないか確認してください。会話と履歴は保持されています。",
            ),
            WorkspaceAuthorizationError::Denied => (
                StatusCode::FORBIDDEN,
                "workspace_access_denied",
                "作業場所にアクセスできません。フォルダーの権限を確認してください。会話と履歴は保持されています。",
            ),
        };
        return error_with_kind(status, message, kind);
    }
    if let Some(capability) = err.downcast_ref::<AgentCapabilityError>() {
        let (kind, message) = match capability {
            AgentCapabilityError::SessionLoading => (
                "agent_load_not_advertised",
                "エージェントは会話の再開への対応を通知していません。保存済みの会話は保持されています。対応するエージェントを確認してください。",
            ),
            AgentCapabilityError::PromptImages => (
                "agent_images_not_advertised",
                "エージェントは画像入力への対応を通知していません。画像を外すか、対応するエージェントを確認してください。",
            ),
        };
        return error_with_kind(StatusCode::CONFLICT, message, kind);
    }
    if err.downcast_ref::<AgentLoadResourceNotFound>().is_some() {
        return error_with_kind(
            StatusCode::NOT_FOUND,
            AgentLoadResourceNotFound::MESSAGE,
            "agent_load_resource_not_found",
        );
    }
    if err.downcast_ref::<AgentLoadInternalError>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            AgentLoadInternalError::MESSAGE,
            "agent_load_internal_error",
        );
    }
    if err.downcast_ref::<AgentSessionCloseUnconfirmed>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "エージェント側の会話終了を確認できませんでした。子プロセスは停止を試みました。会話や作業場所の状態を確認してから再操作してください。",
            "agent_session_close_unconfirmed",
        );
    }
    if err
        .downcast_ref::<crate::acp::AcpProcessCleanupUnconfirmed>()
        .is_some()
    {
        return error_with_kind(
            StatusCode::CONFLICT,
            "エージェントの起動または停止を確認できません。重複起動を防ぐため、再起動は停止しています。エージェントと作業場所の状態を確認してください。",
            "agent_process_cleanup_unconfirmed",
        );
    }
    if err.downcast_ref::<FusionUnavailable>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "Fusion の設定を現在の CLI で使用または確認できません。会話は保持されています。履歴の「モデルを指定して再開」から別のモデルを指定できます。",
            "fusion_unavailable",
        );
    }
    if err.downcast_ref::<PermissionDeliveryUnknown>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "承認応答がエージェントに届いたか確認できません。自動再送はしていません。作業場所と履歴を確認してください。",
            "permission_delivery_unknown",
        );
    }
    if err.downcast_ref::<ElicitationDeliveryUnknown>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            "質問への回答がエージェントに届いたか確認できません。自動再送はしていません。会話の状態を確認してください。",
            "elicitation_delivery_unknown",
        );
    }
    if err.downcast_ref::<QuestionWorkspaceChanged>().is_some() {
        return error_with_kind(
            StatusCode::CONFLICT,
            QuestionWorkspaceChanged::MESSAGE,
            "question_workspace_changed",
        );
    }
    if err
        .downcast_ref::<crate::acp::AcpRemoteError>()
        .is_some_and(|error| error.code == -32000)
    {
        return (StatusCode::CONFLICT, Json(json!({"error":"エージェントの認証が必要です。Copilot CLI の公式手順でサインインしてから、もう一度お試しください。",
            "details":{"kind":"agent_auth_required"}}))).into_response();
    }
    if err.downcast_ref::<ExportLimit>().is_some() {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "履歴が大きすぎるため、このプレビューでは書き出せません。",
        );
    }
    if err.downcast_ref::<HistoryRecordUnavailable>().is_some() {
        return error_with_kind(
            StatusCode::NOT_FOUND,
            "記録が見つかりません。履歴を更新して対象を確認してください。",
            "history_record_unavailable",
        );
    }
    if let Some(changed) = err.downcast_ref::<ReferenceChanged>() {
        return (StatusCode::CONFLICT, Json(json!({"error":"選択したファイルが変更されたため送信しませんでした。参照を選び直してください。",
            "details":{"kind":"reference_changed","path":changed.path}}))).into_response();
    }
    #[cfg(any(unix, windows))]
    if err
        .downcast_ref::<crate::files::WorkspacePathChanged>()
        .is_some()
    {
        return error_with_kind(
            StatusCode::CONFLICT,
            "作業場所が移動または変更されたため、差分の取得を中止しました。場所を確認して選び直してください。",
            "workspace_path_changed",
        );
    }
    #[cfg(any(target_os = "macos", windows))]
    if err
        .downcast_ref::<crate::files::FilePublishedUnverified>()
        .is_some()
    {
        return error_with_kind(
            StatusCode::INTERNAL_SERVER_ERROR,
            "ファイルは変更された可能性がありますが、保存後の確認に失敗しました。自動再試行せず、ディスク版と下書きを確認してください。",
            "file_published_unverified",
        );
    }
    #[cfg(any(unix, windows))]
    if let Some(reason) = err.downcast_ref::<crate::files::FileAccessError>() {
        let (status, kind, message) = match reason {
            crate::files::FileAccessError::Missing => (
                StatusCode::NOT_FOUND,
                "file_missing",
                "ファイルまたはディレクトリが見つかりません。一覧を更新して対象を確認してください。",
            ),
            crate::files::FileAccessError::Denied => (
                StatusCode::FORBIDDEN,
                "file_access_denied",
                "ファイルまたはディレクトリにアクセスできません。権限を確認してください。",
            ),
        };
        return error_with_kind(status, message, kind);
    }
    #[cfg(any(unix, windows))]
    if let Some(conflict) = err.downcast_ref::<crate::files::FileConflict>() {
        let (message, kind) = match conflict {
            crate::files::FileConflict::Changed => (
                "ファイルが外部で変更されたため保存を中止しました。下書きは保持されています。",
                "file_changed",
            ),
            crate::files::FileConflict::Exists => (
                "同じ名前のファイルが既にあるため作成を中止しました。下書きは保持されています。",
                "file_exists",
            ),
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":message,"details":{"kind":kind}})),
        )
            .into_response();
    }
    if let Some(directory) = err.downcast_ref::<DirectoryChanged>() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error":"The saved working directory needs confirmation before resuming.",
                "details":{"kind":"directory_changed", "path":directory.path,
                    "recorded":directory.recorded,"current":directory.current}
            })),
        )
            .into_response();
    }
    if let Some(branch) = err.downcast_ref::<BranchChanged>() {
        return (StatusCode::CONFLICT, Json(json!({
            "error":"The working branch changed. Review it before continuing.",
            "details":{"kind":"branch_changed", "recorded":branch.recorded,"current":branch.current}
        }))).into_response();
    }
    let io_storage_full = err
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull);
    #[cfg(unix)]
    let io_storage_full = io_storage_full
        || err
            .downcast_ref::<rustix::io::Errno>()
            .is_some_and(|error| *error == rustix::io::Errno::NOSPC);
    if io_storage_full {
        return storage_unavailable();
    }
    // Underlying process/OS errors can contain paths or provider output; do
    // not expose them until the error types have been classified explicitly.
    error_with_kind(
        StatusCode::CONFLICT,
        "Operation could not be completed; review the current state.",
        "operation_failed",
    )
}

fn missing_engine() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Application engine unavailable.",
    )
}

async fn app_state(State(state): State<WebState>) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    match engine.app_state().await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored state is unavailable.",
        ),
    }
}

async fn storage_info(State(state): State<WebState>) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    match engine.data_directory() {
        Ok(directory) => Json(storage_info_json(&directory)).into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored state is unavailable.",
        ),
    }
}

fn storage_info_json(directory: &std::path::Path) -> serde_json::Value {
    json!({"startupPath":directory.to_str()})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionLabelsBody {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    revision: u64,
    alias: String,
    archived: bool,
}

async fn update_session_labels(
    State(state): State<WebState>,
    body: Result<Json<SessionLabelsBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if body.row_id <= 0
        || body.agent_profile_id.is_empty()
        || body.agent_session_id.is_empty()
        || body.alias.encode_utf16().count() > 200
        || body.alias.contains(['\r', '\n', '\0'])
        || body.revision >= 9_007_199_254_740_991
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Invalid session label or identity.",
        );
    }
    match engine.update_session_labels(
        body.row_id,
        &body.agent_profile_id,
        &body.agent_session_id,
        body.revision,
        &body.alias,
        body.archived,
    ) {
        Ok(session) => Json(session).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionDeleteTarget {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
}

async fn preview_session_delete(
    State(state): State<WebState>,
    body: Result<Json<SessionDeleteTarget>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .preview_session_deletion(body.row_id, &body.agent_profile_id, &body.agent_session_id)
        .await
    {
        Ok(preview) => Json(preview).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteSessionBody {
    preview: SessionDeletionPreview,
}

async fn delete_session(
    State(state): State<WebState>,
    body: Result<Json<DeleteSessionBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.delete_local_session(&body.preview).await {
        Ok(result) => Json(json!({"deleted":true,"agentDeleted":false,"pendingMediaCleanup":result.pending_media_cleanup})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentDeleteBody {
    target: SessionTarget,
    session: AgentDeletionTarget,
}

async fn delete_agent_session(
    State(state): State<WebState>,
    body: Result<Json<AgentDeleteBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid agent deletion request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .delete_agent_session(&body.target, &body.session)
            .await
    })
    .await
    {
        Ok(_) => {
            Json(json!({"removedFromAgentList":true,"localDataDeleted":false})).into_response()
        }
        Err(err) => operation_error(err),
    }
}

async fn acknowledge_agent_deletion(
    State(state): State<WebState>,
    body: Result<Json<AgentDeletionReview>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid review request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.acknowledge_agent_deletion_unknown(&body).await {
        Ok(()) => Json(json!({"reviewRecorded":true,"agentOutcome":"unknown"})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DiscoveryBody {
    target: SessionTarget,
    workspace_id: i64,
    cursor: Option<String>,
}

async fn discover_agent_sessions(
    State(state): State<WebState>,
    body: Result<Json<DiscoveryBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .discover_sessions(&body.target, body.workspace_id, body.cursor.as_deref())
            .await
    })
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImportDiscoveryBody {
    target: SessionTarget,
    workspace_id: i64,
    token: String,
}

async fn import_agent_session(
    State(state): State<WebState>,
    body: Result<Json<ImportDiscoveryBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .import_discovered_session(&body.target, body.workspace_id, &body.token)
        .await
    {
        Ok(session) => Json(session).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBody {
    path: String,
    confirmation: WorkspacePreview,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspacePreviewBody {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyPickerBody {}

async fn pick_workspace(
    State(state): State<WebState>,
    headers: HeaderMap,
    body: Result<Json<EmptyPickerBody>, JsonRejection>,
) -> Response {
    if state.engine.is_none() {
        return missing_engine();
    }
    if let Err((status, message)) = parse_json(body, "Invalid request body.") {
        return error(status, message);
    }
    let Some(picker) = &state.picker else {
        return error(
            StatusCode::NOT_IMPLEMENTED,
            "Native folder selection is unavailable; enter an absolute path.",
        );
    };
    let result = picker.pick().await;
    let valid = single_header(&headers, "x-copilot-local-token")
        .ok()
        .flatten()
        .and_then(|token| state.auth.authenticate(token, Instant::now()).ok())
        .is_some();
    if !valid {
        return error(StatusCode::UNAUTHORIZED, "Authentication required.");
    }
    match result {
        Ok(path) => Json(json!({"path":path})).into_response(),
        Err(PickerError::Busy) => {
            error(StatusCode::CONFLICT, "A folder selection is already open.")
        }
        Err(PickerError::Unavailable) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Native folder selection failed; enter an absolute path.",
        ),
    }
}

async fn inspect_workspace(
    State(state): State<WebState>,
    body: Result<Json<WorkspacePreviewBody>, JsonRejection>,
) -> Response {
    if state.engine.is_none() {
        return missing_engine();
    }
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match preview_workspace(Path::new(&body.path)) {
        Ok(preview) => Json(preview).into_response(),
        Err(err) => operation_error(err),
    }
}

async fn add_workspace(
    State(state): State<WebState>,
    body: Result<Json<WorkspaceBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.approve_workspace_verified(Path::new(&body.path), &body.confirmation) {
        Ok((id, path, display)) => {
            Json(json!({"id":id,"path":path,"displayPath":display})).into_response()
        }
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenBody {
    target: serde_json::Value,
    cwd: Option<String>,
    session: Option<SavedSessionSelection>,
    context: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    fusion_change: Option<FusionChange>,
    context_restart_revision: Option<u64>,
    confirmed_branch: Option<String>,
    confirmed_directory: Option<DirectoryIdentity>,
    confirmed_agent_deletion_attempt: Option<String>,
    #[serde(default)]
    yolo_requested: bool,
    yolo_consent: Option<String>,
}

async fn open_session(
    State(state): State<WebState>,
    body: Result<Json<OpenBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let expected: Option<SessionTarget> = if body.target.is_null() {
        None
    } else {
        match serde_json::from_value(body.target) {
            Ok(value) => Some(value),
            Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid session target."),
        }
    };
    if body.yolo_requested != (body.yolo_consent.as_deref() == Some("request-cli-yolo"))
        || (!body.yolo_requested && body.yolo_consent.is_some())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Explicit confirmation is required for this launch option.",
        );
    }
    let launch = CopilotLaunch {
        context: body.context,
        model: body.model,
        reasoning: body.reasoning,
        yolo_requested: body.yolo_requested,
        fusion_change: body.fusion_change,
        fusion_tier: None,
        context_restart_revision: body.context_restart_revision,
    };
    if !matches!(
        (&body.cwd, &body.session),
        (Some(_), None) if body.confirmed_branch.is_none() && body.confirmed_directory.is_none() && body.confirmed_agent_deletion_attempt.is_none()
    ) && !matches!((&body.cwd, &body.session), (None, Some(selection)) if selection.valid())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Specify exactly one new directory or saved session.",
        );
    }
    let result = complete_started(async move {
        match (body.cwd, body.session) {
            (Some(cwd), None)
                if body.confirmed_branch.is_none()
                    && body.confirmed_directory.is_none()
                    && body.confirmed_agent_deletion_attempt.is_none() =>
            {
                engine
                    .open_new_checked(Path::new(&cwd), launch, expected.as_ref())
                    .await
            }
            (None, Some(selection)) if selection.valid() => {
                engine
                    .open_existing_selected_checked(
                        &selection,
                        launch,
                        body.confirmed_branch.as_deref(),
                        body.confirmed_directory.as_ref(),
                        expected.as_ref(),
                        body.confirmed_agent_deletion_attempt.as_deref(),
                    )
                    .await
            }
            _ => Err(anyhow::anyhow!("invalid session selection")),
        }
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PromptBody {
    target: SessionTarget,
    operation_id: String,
    text: String,
    confirmed_branch: Option<String>,
    #[serde(default)]
    references: Vec<FileReference>,
    #[serde(default)]
    images: Vec<ImageInput>,
}

async fn prompt(
    State(state): State<WebState>,
    body: Result<Json<PromptBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .submit_once_with_attachments(
                &body.target.session_id,
                &body.target.epoch,
                &body.text,
                body.confirmed_branch.as_deref(),
                &body.operation_id,
                PromptAttachments {
                    references: &body.references,
                    images: &body.images,
                },
            )
            .await
    })
    .await
    {
        Ok(submission) => (StatusCode::ACCEPTED, Json(submission)).into_response(),
        Err(err) if err.is::<PromptNotReady>() => error_with_kind(
            StatusCode::CONFLICT,
            "会話が送信可能な状態になってから送信してください。",
            "prompt_not_ready",
        ),
        Err(err) => operation_error(err),
    }
}

#[cfg(any(unix, windows))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaQuery {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyImageQuery {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    position: i64,
    pointer: String,
    content_hash: String,
}

async fn legacy_image(
    State(state): State<WebState>,
    query: Result<Query<LegacyImageQuery>, QueryRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let Ok(Query(query)) = query else {
        return error(StatusCode::BAD_REQUEST, "Invalid legacy image request.");
    };
    if !valid_history_identity(
        query.row_id,
        &query.agent_profile_id,
        &query.agent_session_id,
    ) {
        return error(StatusCode::BAD_REQUEST, "Invalid legacy image target.");
    }
    let Ok(permit) = state.images.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many image requests.");
    };
    match engine.legacy_image(
        (
            query.row_id,
            &query.agent_profile_id,
            &query.agent_session_id,
        ),
        query.position,
        &query.pointer,
        &query.content_hash,
    ) {
        Ok((mime, bytes)) => image_response(mime, bytes, permit),
        Err(err) if err.downcast_ref::<SavedSessionChanged>().is_some() => operation_error(err),
        Err(_) => error(
            StatusCode::NOT_FOUND,
            "Legacy image is unavailable for this session.",
        ),
    }
}

fn image_response(
    mime: &'static str,
    bytes: Vec<u8>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let length = bytes.len();
    let stream = async_stream::stream! {
        let _permit = permit;
        yield Ok::<_, Infallible>(bytes);
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length);
    if mime == "application/octet-stream" {
        builder = builder.header(header::CONTENT_DISPOSITION, "attachment");
    }
    builder
        .body(axum::body::Body::from_stream(stream))
        .expect("static media response headers")
}

#[cfg(any(unix, windows))]
async fn session_media(
    State(state): State<WebState>,
    query: Result<Query<MediaQuery>, QueryRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let Ok(Query(query)) = query else {
        return error(StatusCode::BAD_REQUEST, "Invalid image request.");
    };
    if !valid_history_identity(
        query.row_id,
        &query.agent_profile_id,
        &query.agent_session_id,
    ) {
        return error(StatusCode::BAD_REQUEST, "Invalid image target.");
    }
    let Ok(permit) = state.images.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many image requests.");
    };
    match engine.session_media(
        (
            query.row_id,
            &query.agent_profile_id,
            &query.agent_session_id,
        ),
        &query.id,
    ) {
        Ok((mime, bytes)) => image_response(mime, bytes, permit),
        Err(err) if err.downcast_ref::<SavedSessionChanged>().is_some() => operation_error(err),
        Err(_) => error(
            StatusCode::NOT_FOUND,
            "Image is unavailable for this session.",
        ),
    }
}

#[cfg(any(unix, windows))]
async fn retry_media_cleanup(State(state): State<WebState>) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    match engine.process_media_deletions() {
        Ok(pending) => Json(json!({"pending":pending})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigBody {
    target: SessionTarget,
    config_id: String,
    value: String,
    revision: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CliFeaturesBody {
    target: SessionTarget,
    revision: u64,
}

async fn cli_features(
    State(state): State<WebState>,
    body: Result<Json<CliFeaturesBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid capability request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.cli_features(&body.target, body.revision).await {
        Ok(features) => Json(features).into_response(),
        Err(_) => error(
            StatusCode::CONFLICT,
            "CLI の Fusion 対応を確認できません。会話の状態を確認してください。",
        ),
    }
}

async fn set_config(
    State(state): State<WebState>,
    body: Result<Json<ConfigBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid configuration request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .set_config_option(&body.target, &body.config_id, &body.value, body.revision)
            .await
    })
    .await
    {
        Ok(()) => Json(json!({"confirmed":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GoalScopeBody {
    target: SessionTarget,
    workspace_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GoalCreateBody {
    target: SessionTarget,
    workspace_id: i64,
    id: String,
    fields: GoalFields,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GoalUpdateBody {
    target: SessionTarget,
    workspace_id: i64,
    id: String,
    revision: i64,
    fields: GoalFields,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GoalDeleteBody {
    target: SessionTarget,
    workspace_id: i64,
    id: String,
    revision: i64,
}

async fn list_goals(
    State(state): State<WebState>,
    body: Result<Json<GoalScopeBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid goal request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.goals(&body.target, body.workspace_id).await {
        Ok(goals) => Json(json!({"goals":goals})).into_response(),
        Err(err) => operation_error(err),
    }
}
async fn create_goal(
    State(state): State<WebState>,
    body: Result<Json<GoalCreateBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid goal request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .create_goal(&body.target, body.workspace_id, &body.id, &body.fields)
        .await
    {
        Ok(goal) => Json(goal).into_response(),
        Err(err) => operation_error(err),
    }
}
async fn update_goal(
    State(state): State<WebState>,
    body: Result<Json<GoalUpdateBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid goal request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .update_goal(
            &body.target,
            body.workspace_id,
            &body.id,
            body.revision,
            &body.fields,
        )
        .await
    {
        Ok(goal) => Json(goal).into_response(),
        Err(err) => operation_error(err),
    }
}
async fn delete_goal(
    State(state): State<WebState>,
    body: Result<Json<GoalDeleteBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid goal request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .delete_goal(&body.target, body.workspace_id, &body.id, body.revision)
        .await
    {
        Ok(()) => Json(json!({"deleted":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NotificationListBody {
    before: Option<i64>,
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationReadBody {
    ids: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NotificationDeleteBody {
    id: String,
    confirm_id: String,
}

async fn list_notifications(
    State(state): State<WebState>,
    body: Result<Json<NotificationListBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid notification request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match (
        engine.notifications(body.before, body.limit.unwrap_or(50)),
        engine.desktop_notifications_enabled(),
        engine.notification_preferences(),
    ) {
        (Ok(page), Ok(enabled), Ok(preferences)) => Json(json!({
            "notifications":page.notifications,"nextBefore":page.next_before,
            "desktopEnabled":enabled,"preferences":preferences
        }))
        .into_response(),
        (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => operation_error(err),
    }
}
async fn read_notifications(
    State(state): State<WebState>,
    body: Result<Json<NotificationReadBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid notification request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.mark_notifications_read(&body.ids) {
        Ok(()) => Json(json!({"updated":true})).into_response(),
        Err(err) => operation_error(err),
    }
}
async fn delete_notification(
    State(state): State<WebState>,
    body: Result<Json<NotificationDeleteBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid notification request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if body.id != body.confirm_id {
        return error(
            StatusCode::BAD_REQUEST,
            "Notification deletion requires confirmation.",
        );
    }
    match engine.delete_notification(&body.id) {
        Ok(()) => Json(json!({"deleted":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DesktopNotificationBody {
    enabled: bool,
}
async fn set_desktop_notifications(
    State(state): State<WebState>,
    body: Result<Json<DesktopNotificationBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid notification preference.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.set_desktop_notifications_enabled(body.enabled) {
        Ok(()) => Json(json!({"enabled":body.enabled})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NotificationPreferenceBody {
    expected_revision: i64,
    values: NotificationPreferences,
}

async fn set_notification_preferences(
    State(state): State<WebState>,
    body: Result<Json<NotificationPreferenceBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid notification preferences.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !(0..9_007_199_254_740_991_i64).contains(&body.expected_revision) {
        return error(
            StatusCode::BAD_REQUEST,
            "Invalid notification preference revision.",
        );
    }
    match engine.set_notification_preferences(body.expected_revision, body.values) {
        Ok(preferences) => Json(json!({"preferences":preferences})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetBody {
    target: SessionTarget,
}

async fn cancel(
    State(state): State<WebState>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .cancel(&body.target.session_id, &body.target.epoch)
            .await
    })
    .await
    {
        Ok(()) => Json(json!({"cancellationRequested":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PermissionBody {
    target: SessionTarget,
    id: String,
    option_id: Option<String>,
}

async fn permission(
    State(state): State<WebState>,
    body: Result<Json<PermissionBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .answer_permission(
                &body.target.session_id,
                &body.target.epoch,
                &body.id,
                body.option_id.as_deref(),
            )
            .await
    })
    .await
    {
        Ok(()) => Json(json!({"resolved":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ElicitationBody {
    target: SessionTarget,
    id: String,
    action: String,
    content: Option<serde_json::Value>,
}

async fn elicitation(
    State(state): State<WebState>,
    body: Result<Json<ElicitationBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .answer_elicitation(
                &body.target.session_id,
                &body.target.epoch,
                &body.id,
                &body.action,
                body.content,
            )
            .await
    })
    .await
    {
        Ok(()) => Json(json!({"resolved":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupElicitationBody {
    id: String,
    action: String,
    content: Option<serde_json::Value>,
}

async fn setup_elicitation(
    State(state): State<WebState>,
    body: Result<Json<SetupElicitationBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match complete_started(async move {
        engine
            .answer_setup_elicitation(&body.id, &body.action, body.content)
            .await
    })
    .await
    {
        Ok(()) => Json(json!({"resolved":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HistoryQuery {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    before_source: Option<HistorySource>,
    before_position: Option<i64>,
    through_source: Option<HistorySource>,
    through_position: Option<i64>,
    limit: Option<usize>,
}

fn valid_history_identity(row_id: i64, profile: &str, session: &str) -> bool {
    row_id > 0 && !profile.trim().is_empty() && !session.trim().is_empty()
}

fn history_cursor(
    source: Option<HistorySource>,
    position: Option<i64>,
) -> Result<Option<HistoryCursor>, ()> {
    match (source, position) {
        (None, None) => Ok(None),
        (Some(source), Some(position)) if position > 0 => {
            Ok(Some(HistoryCursor { source, position }))
        }
        _ => Err(()),
    }
}

async fn history(
    State(state): State<WebState>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let Ok(Query(query)) = query else {
        return error(StatusCode::BAD_REQUEST, "Invalid history query.");
    };
    if !valid_history_identity(
        query.row_id,
        &query.agent_profile_id,
        &query.agent_session_id,
    ) {
        return error(StatusCode::BAD_REQUEST, "Invalid history target.");
    }
    let (Ok(before), Ok(through)) = (
        history_cursor(query.before_source, query.before_position),
        history_cursor(query.through_source, query.through_position),
    ) else {
        return error(StatusCode::BAD_REQUEST, "Invalid history cursor.");
    };
    match engine.history_page_checked(
        (
            query.row_id,
            &query.agent_profile_id,
            &query.agent_session_id,
        ),
        before.as_ref(),
        through.as_ref(),
        query.limit.unwrap_or(50),
    ) {
        Ok(page) => Json(page).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HistorySearchBody {
    query: String,
    #[serde(default)]
    include_body: bool,
    #[serde(default)]
    include_archived: bool,
    before: Option<i64>,
    limit: Option<usize>,
}

async fn search_history(
    State(state): State<WebState>,
    body: Result<Json<HistorySearchBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid history search request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(_permit) = state.history_searches.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "History search is busy; try again.",
        );
    };
    match engine
        .search_history(
            &body.query,
            body.include_body,
            body.include_archived,
            body.before,
            body.limit.unwrap_or(25),
        )
        .await
    {
        Ok(page) => Json(page).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExportBody {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExportRecordBody {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    cursor: HistoryCursor,
}

async fn export_history_record(
    State(state): State<WebState>,
    body: Result<Json<ExportRecordBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid record export request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !valid_history_identity(body.row_id, &body.agent_profile_id, &body.agent_session_id)
        || body.cursor.position <= 0
    {
        return error(StatusCode::BAD_REQUEST, "Invalid record export request.");
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Export is busy; try again.");
    };
    let task = tokio::task::spawn_blocking(move || {
        (
            engine.export_raw_history_record(
                (body.row_id, &body.agent_profile_id, &body.agent_session_id),
                &body.cursor,
            ),
            permit,
        )
    });
    export_response_with_type(
        task,
        "attachment; filename=\"acp-local-ide-record.bin\"",
        "application/octet-stream",
    )
    .await
}

async fn export_history(
    State(state): State<WebState>,
    body: Result<Json<ExportBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid export request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !valid_history_identity(body.row_id, &body.agent_profile_id, &body.agent_session_id) {
        return error(StatusCode::BAD_REQUEST, "Invalid export request.");
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Export is busy; try again.");
    };
    let task = tokio::task::spawn_blocking(move || {
        (
            engine.prepare_history_export(Some((
                body.row_id,
                &body.agent_profile_id,
                &body.agent_session_id,
            ))),
            permit,
        )
    });
    staged_history_export_response(task).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportAllBody {}

async fn export_all_history(
    State(state): State<WebState>,
    body: Result<Json<ExportAllBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    if let Err((status, message)) = parse_json(body, "Invalid export request.") {
        return error(status, message);
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Export is busy; try again.");
    };
    let task = tokio::task::spawn_blocking(move || (engine.prepare_history_export(None), permit));
    staged_history_export_response(task).await
}

async fn staged_history_export_response(
    task: tokio::task::JoinHandle<(
        anyhow::Result<crate::store::PreparedHistoryExport>,
        tokio::sync::OwnedSemaphorePermit,
    )>,
) -> Response {
    use tokio::io::AsyncReadExt;
    match task.await {
        Ok((Ok(prepared), permit)) => {
            let length = prepared.length;
            let stream = async_stream::stream! {
                let _permit = permit;
                let mut file = tokio::fs::File::from_std(prepared.file);
                let mut remaining = length;
                while remaining > 0 {
                    let mut chunk = vec![0_u8; usize::try_from(remaining.min(64 * 1024)).expect("bounded chunk")];
                    let count = match file.read(&mut chunk).await {
                        Ok(count) => count,
                        Err(error) => { yield Err(error); break; }
                    };
                    if count == 0 {
                        yield Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "history export was truncated"));
                        break;
                    }
                    chunk.truncate(count);
                    remaining -= count as u64;
                    yield Ok::<_, std::io::Error>(chunk);
                }
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
                .header(header::CONTENT_LENGTH, length)
                .header(
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"acp-local-ide-history.jsonl\"",
                )
                .body(axum::body::Body::from_stream(stream))
                .expect("static export response headers")
        }
        Ok((Err(err), _permit)) => operation_error(err),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed."),
    }
}

async fn export_agent_replay(
    State(state): State<WebState>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay export request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Export is busy; try again.");
    };
    let archive = match engine.agent_replay_archive(&body.target).await {
        Ok(Some(archive)) => archive,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Agent replay is unavailable."),
        Err(err) => return operation_error(err),
    };
    let task = tokio::task::spawn_blocking(move || (archive.read(), permit));
    export_response(
        task,
        "attachment; filename=\"acp-local-ide-agent-replay.jsonl\"",
    )
    .await
}

async fn compare_agent_replay(
    State(state): State<WebState>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay comparison request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "History comparison is busy; try again.",
        );
    };
    let result = tokio::spawn(async move {
        let _permit = permit;
        engine.compare_agent_replay_text(&body.target).await
    })
    .await;
    match result {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "History comparison failed.",
        ),
    }
}

async fn plan_replay_recovery(
    State(state): State<WebState>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay recovery review request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "History recovery is busy; try again.",
        );
    };
    let result = tokio::spawn(async move {
        let _permit = permit;
        engine.plan_replay_recovery(&body.target).await
    })
    .await;
    match result {
        Ok(Ok(plan)) => Json(plan).into_response(),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "History recovery review failed.",
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverReplayBody {
    target: SessionTarget,
    plan: ReplayRecoveryPlan,
}

async fn recover_replay_suffix(
    State(state): State<WebState>,
    body: Result<Json<RecoverReplayBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay recovery request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "History recovery is busy; try again.",
        );
    };
    let result = tokio::spawn(async move {
        let _permit = permit;
        engine.recover_replay_suffix(&body.target, body.plan).await
    })
    .await;
    match result {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "History recovery result is unknown.",
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayPageBody {
    target: SessionTarget,
    start: usize,
}

async fn agent_replay_page(
    State(state): State<WebState>,
    body: Result<Json<ReplayPageBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay page request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "History reading is busy; try again.",
        );
    };
    let result = tokio::spawn(async move {
        let _permit = permit;
        engine.agent_replay_page(&body.target, body.start).await
    })
    .await;
    match result {
        Ok(Ok(Some(page))) => Json(page).into_response(),
        Ok(Ok(None)) => error(StatusCode::BAD_REQUEST, "Invalid replay page position."),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "History reading failed."),
    }
}

async fn save_agent_replay(
    State(state): State<WebState>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay save request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Replay saving is busy; try again.",
        );
    };
    let result = tokio::spawn(async move {
        let _permit = permit;
        engine.save_agent_replay(&body.target).await
    })
    .await;
    match result {
        Ok(Ok(saved)) => Json(saved).into_response(),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Replay save result is unknown.",
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedReplayBody {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    snapshot_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedReplayPageBody {
    row_id: i64,
    agent_profile_id: String,
    agent_session_id: String,
    snapshot_id: String,
    start: usize,
}

async fn list_saved_replays(
    State(state): State<WebState>,
    body: Result<Json<ExportBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid replay list request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !valid_history_identity(body.row_id, &body.agent_profile_id, &body.agent_session_id) {
        return error(StatusCode::BAD_REQUEST, "Invalid history target.");
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Replay list is busy; try again.",
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine.saved_replays((body.row_id, &body.agent_profile_id, &body.agent_session_id))
    })
    .await;
    match result {
        Ok(Ok(snapshots)) => Json(json!({"snapshots":snapshots})).into_response(),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Replay list failed."),
    }
}

async fn saved_replay_page(
    State(state): State<WebState>,
    body: Result<Json<SavedReplayPageBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid saved replay page request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !valid_history_identity(body.row_id, &body.agent_profile_id, &body.agent_session_id)
        || body.start > 8192
    {
        return error(StatusCode::BAD_REQUEST, "Invalid saved replay target.");
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Replay reading is busy; try again.",
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine.saved_replay_page(
            (body.row_id, &body.agent_profile_id, &body.agent_session_id),
            &body.snapshot_id,
            body.start,
        )
    })
    .await;
    match result {
        Ok(Ok(Some(page))) => Json(page).into_response(),
        Ok(Ok(None)) => error(StatusCode::BAD_REQUEST, "Invalid replay page position."),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Saved replay reading failed.",
        ),
    }
}

async fn delete_saved_replay(
    State(state): State<WebState>,
    body: Result<Json<SavedReplayBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid saved replay deletion request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !valid_history_identity(body.row_id, &body.agent_profile_id, &body.agent_session_id) {
        return error(StatusCode::BAD_REQUEST, "Invalid history target.");
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Replay deletion is busy; try again.",
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine.delete_saved_replay(
            (body.row_id, &body.agent_profile_id, &body.agent_session_id),
            &body.snapshot_id,
        )
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"deleted":true})).into_response(),
        Ok(Err(err)) => operation_error(err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Saved replay deletion result is unknown.",
        ),
    }
}

async fn export_saved_replay(
    State(state): State<WebState>,
    body: Result<Json<SavedReplayBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid saved replay export request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if !valid_history_identity(body.row_id, &body.agent_profile_id, &body.agent_session_id) {
        return error(StatusCode::BAD_REQUEST, "Invalid history target.");
    }
    let Ok(permit) = state.exports.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Replay export is busy; try again.",
        );
    };
    let task = tokio::task::spawn_blocking(move || {
        (
            engine.export_saved_replay(
                (body.row_id, &body.agent_profile_id, &body.agent_session_id),
                &body.snapshot_id,
            ),
            permit,
        )
    });
    export_response(
        task,
        "attachment; filename=\"acp-local-ide-saved-replay.jsonl\"",
    )
    .await
}

async fn export_response(
    task: tokio::task::JoinHandle<(anyhow::Result<Vec<u8>>, tokio::sync::OwnedSemaphorePermit)>,
    disposition: &'static str,
) -> Response {
    export_response_with_type(task, disposition, "application/x-ndjson; charset=utf-8").await
}

async fn export_response_with_type(
    task: tokio::task::JoinHandle<(anyhow::Result<Vec<u8>>, tokio::sync::OwnedSemaphorePermit)>,
    disposition: &'static str,
    content_type: &'static str,
) -> Response {
    match task.await {
        Ok((Ok(bytes), permit)) => {
            let length = bytes.len();
            let stream = async_stream::stream! {
                let _permit = permit;
                yield Ok::<_, Infallible>(bytes);
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, length)
                .header(header::CONTENT_DISPOSITION, disposition)
                .body(axum::body::Body::from_stream(stream))
                .expect("static export response headers")
        }
        Ok((Err(err), _permit)) => operation_error(err),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed."),
    }
}

#[cfg(any(unix, windows))]
async fn inspect_media(State(state): State<WebState>) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let Ok(permit) = state.media_audits.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Image inspection is busy; try again.",
        );
    };
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine.inspect_media()
    });
    match task.await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(_)) | Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Image inspection failed.",
        ),
    }
}

#[cfg(any(unix, windows))]
async fn unconfirmed_media(State(state): State<WebState>) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let Ok(permit) = state.media_audits.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Image inspection is busy; try again.",
        );
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine.unconfirmed_media()
    })
    .await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(_)) | Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Image inspection failed.",
        ),
    }
}

#[cfg(any(unix, windows))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnconfirmedMediaBody {
    id: String,
    confirmation: String,
}

#[cfg(any(unix, windows))]
async fn export_unconfirmed_media(
    State(state): State<WebState>,
    body: Result<Json<UnconfirmedMediaBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid image request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    if body.confirmation != "export-unconfirmed-image" {
        return error(StatusCode::BAD_REQUEST, "Confirm the image export first.");
    }
    let Ok(permit) = state.images.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many image requests.");
    };
    let task =
        tokio::task::spawn_blocking(move || (engine.read_unconfirmed_media(&body.id), permit));
    match task.await {
        Ok((Ok((_mime, bytes)), permit)) => {
            let mut response = image_response("application/octet-stream", bytes, permit);
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                header::HeaderValue::from_static(
                    "attachment; filename=\"acp-local-ide-image.bin\"",
                ),
            );
            response
        }
        Ok((Err(_), _)) | Err(_) => error(
            StatusCode::NOT_FOUND,
            "Image is unavailable or no longer unconfirmed.",
        ),
    }
}

#[cfg(any(unix, windows))]
async fn missing_media(State(state): State<WebState>) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let Ok(permit) = state.media_audits.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Image inspection is busy; try again.",
        );
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine.missing_referenced_media()
    })
    .await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(_)) | Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Image inspection failed.",
        ),
    }
}

#[cfg(any(unix, windows))]
async fn restore_missing_media(State(state): State<WebState>, request: Request) -> Response {
    let Some(engine) = state.engine.clone() else {
        return missing_engine();
    };
    let headers = request.headers();
    let parsed = (|| {
        let id = single_header(headers, "x-acp-image-id").ok()??;
        crate::media::decode_id(id).ok()?;
        if single_header(headers, "x-acp-image-confirm").ok()?? != "restore-missing-image"
            || single_header(headers, "content-type").ok()?? != "application/octet-stream"
        {
            return None;
        }
        let length: usize = single_header(headers, "content-length")
            .ok()??
            .parse()
            .ok()?;
        if length == 0 || length > crate::media::MAX_MEDIA_BYTES as usize {
            return None;
        }
        let token = single_header(headers, "x-copilot-local-token").ok()??;
        Some((id.to_owned(), length, token.to_owned()))
    })();
    let Some((id, length, token)) = parsed else {
        return error(
            StatusCode::BAD_REQUEST,
            "Invalid or unconfirmed image restoration request.",
        );
    };
    let Ok(permit) = state.media_audits.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Image recovery is busy; try again.",
        );
    };
    let body = tokio::time::timeout(
        Duration::from_secs(30),
        axum::body::to_bytes(request.into_body(), crate::media::MAX_MEDIA_BYTES as usize),
    )
    .await;
    let bytes = match body {
        Ok(Ok(bytes)) if bytes.len() == length => bytes,
        Ok(Ok(_)) | Ok(Err(_)) => {
            return error(
                StatusCode::BAD_REQUEST,
                "Image upload was incomplete or too large.",
            );
        }
        Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "Image upload timed out."),
    };
    if state.auth.authenticate(&token, Instant::now()).is_err() {
        return error(
            StatusCode::UNAUTHORIZED,
            "Session expired before image restoration.",
        );
    }
    // Once publication begins, let it settle even if the HTTP client leaves.
    // The permit stays inside the task, so cancelled clients cannot evade the
    // bounded upload and storage concurrency.
    let auth = state.auth.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if auth.authenticate(&token, Instant::now()).is_err() {
            return None;
        }
        Some(engine.restore_missing_referenced_media(&id, bytes.to_vec()))
    });
    match task.await {
        Ok(Some(Ok(()))) => Json(json!({"restored":true})).into_response(),
        Ok(None) => error(
            StatusCode::UNAUTHORIZED,
            "Session expired before image restoration.",
        ),
        Ok(Some(Err(_))) | Err(_) => error(
            StatusCode::CONFLICT,
            "Image restoration was not confirmed. Inspect before retrying.",
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileBody {
    target: SessionTarget,
    workspace_id: i64,
    path: String,
}

impl FileBody {
    fn file_target(&self) -> FileTarget<'_> {
        FileTarget {
            session: &self.target,
            workspace_id: self.workspace_id,
            path: &self.path,
        }
    }
}

#[cfg(any(unix, windows))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileListBody {
    target: SessionTarget,
    workspace_id: i64,
    path: String,
    after: Option<String>,
    limit: Option<usize>,
}

#[cfg(any(unix, windows))]
async fn list_files(
    State(state): State<WebState>,
    body: Result<Json<FileListBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let target = FileTarget {
        session: &body.target,
        workspace_id: body.workspace_id,
        path: &body.path,
    };
    match engine
        .list_files(target, body.after.as_deref(), body.limit.unwrap_or(100))
        .await
    {
        Ok(page) => Json(page).into_response(),
        Err(err) => operation_error(err),
    }
}

#[cfg(any(unix, windows))]
async fn read_file(
    State(state): State<WebState>,
    body: Result<Json<FileBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.read_file(body.file_target()).await {
        Ok(file) => Json(file).into_response(),
        Err(err)
            if err
                .downcast_ref::<crate::file_limits::FileReadTooLarge>()
                .is_some() =>
        {
            error_with_kind(
                StatusCode::CONFLICT,
                "読み取り上限（1 MiB）を超えています。別のテキストファイルを選んでください。",
                "file_size_limit",
            )
        }
        Err(err) => operation_error(err),
    }
}

#[cfg(any(unix, windows))]
async fn file_state(
    State(state): State<WebState>,
    body: Result<Json<FileBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.file_state(body.file_target()).await {
        Ok(state) => {
            let state = match state {
                crate::files::FileState::Missing => "missing",
                crate::files::FileState::Regular => "regular",
                crate::files::FileState::Unsupported => "unsupported",
            };
            Json(json!({"state":state})).into_response()
        }
        Err(err) => operation_error(err),
    }
}

#[cfg(any(unix, windows))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SearchBody {
    target: SessionTarget,
    workspace_id: i64,
    search_id: uuid::Uuid,
    query: String,
    mode: crate::search::SearchMode,
    after: Option<String>,
    limit: Option<usize>,
}

#[cfg(any(unix, windows))]
async fn search_files(
    State(state): State<WebState>,
    body: Result<Json<SearchBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid search request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(permit) = state.searches.clone().try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Search is busy; try again.");
    };
    let workspace = match engine
        .search_workspace(&body.target, body.workspace_id)
        .await
    {
        Ok(workspace) => workspace,
        Err(err) => return operation_error(err),
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut registry) = state.search_cancellations.lock() else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Search is unavailable.");
        };
        if registry.contains_key(&body.search_id) {
            return error(StatusCode::CONFLICT, "Search ID is already in use.");
        }
        registry.insert(
            body.search_id,
            (
                body.target.session_id.clone(),
                body.target.epoch.clone(),
                cancelled.clone(),
            ),
        );
    }
    let _registration = SearchRegistration {
        id: body.search_id,
        registry: state.search_cancellations,
        cancelled: cancelled.clone(),
    };
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::search::search(
            &workspace,
            &body.query,
            body.mode,
            body.after.as_deref(),
            body.limit.unwrap_or(50),
            &cancelled,
        )
    });
    let result = task.await;
    if let Err(err) = engine.check_current_target(&body.target).await {
        return operation_error(err);
    }
    match result {
        Ok(Ok(page)) => Json(page).into_response(),
        Ok(Err(err))
            if err
                .downcast_ref::<crate::search::SearchCursorChanged>()
                .is_some() =>
        {
            error_with_kind(
                StatusCode::CONFLICT,
                "検索対象のファイルが変わりました。検索を最初からやり直してください。",
                "search_cursor_changed",
            )
        }
        Ok(Err(_)) => error(StatusCode::BAD_REQUEST, "Invalid search request."),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Search failed."),
    }
}

#[cfg(any(unix, windows))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelSearchBody {
    target: SessionTarget,
    search_id: uuid::Uuid,
}

#[cfg(any(unix, windows))]
async fn cancel_search(
    State(state): State<WebState>,
    body: Result<Json<CancelSearchBody>, JsonRejection>,
) -> Response {
    let body = match parse_json(body, "Invalid search request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(registry) = state.search_cancellations.lock() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Search is unavailable.");
    };
    if let Some((session_id, epoch, cancelled)) = registry.get(&body.search_id) {
        if *session_id != body.target.session_id || *epoch != body.target.epoch {
            return error(StatusCode::CONFLICT, "Search target changed.");
        }
        cancelled.store(true, Ordering::Relaxed);
    }
    Json(json!({"ok":true})).into_response()
}

#[cfg(any(unix, windows))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewBody {
    target: SessionTarget,
    workspace_id: i64,
    scope: crate::review::Scope,
    base: Option<String>,
    path: Option<String>,
    old_path: Option<String>,
    expected_head: Option<String>,
}

#[cfg(any(unix, windows))]
async fn review_git(
    State(state): State<WebState>,
    body: Result<Json<ReviewBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid review request.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let Ok(_permit) = state.reviews.try_acquire_owned() else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Git review is busy; try again.",
        );
    };
    let workspace = match engine
        .search_workspace(&body.target, body.workspace_id)
        .await
    {
        Ok(workspace) => workspace,
        Err(err) => return operation_error(err),
    };
    let result = crate::review::review(
        &workspace,
        body.scope,
        body.base.as_deref(),
        body.path.as_deref(),
        body.old_path.as_deref(),
        body.expected_head.as_deref(),
    )
    .await;
    if let Err(err) = engine.check_current_target(&body.target).await {
        return operation_error(err);
    }
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DraftListBody {
    target: SessionTarget,
    workspace_id: i64,
    after: Option<String>,
    limit: Option<usize>,
}

async fn list_drafts(
    State(state): State<WebState>,
    body: Result<Json<DraftListBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .list_drafts(
            &body.target,
            body.workspace_id,
            body.after.as_deref(),
            body.limit.unwrap_or(100),
        )
        .await
    {
        Ok(page) => Json(page).into_response(),
        Err(err) => operation_error(err),
    }
}

async fn read_draft(
    State(state): State<WebState>,
    body: Result<Json<FileBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.read_draft(body.file_target()).await {
        Ok(draft) => Json(json!({"draft":draft})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DraftBody {
    target: SessionTarget,
    workspace_id: i64,
    path: String,
    text: String,
    base_version: Option<String>,
    expected_revision: Option<i64>,
}

async fn write_draft(
    State(state): State<WebState>,
    body: Result<Json<DraftBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    let target = FileTarget {
        session: &body.target,
        workspace_id: body.workspace_id,
        path: &body.path,
    };
    match engine
        .write_draft(
            target,
            &body.text,
            body.base_version.as_deref(),
            body.expected_revision,
        )
        .await
    {
        Ok(draft) => Json(draft).into_response(),
        Err(err) => operation_error(err),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DraftRevisionBody {
    target: SessionTarget,
    workspace_id: i64,
    path: String,
    revision: i64,
}

impl DraftRevisionBody {
    fn file_target(&self) -> FileTarget<'_> {
        FileTarget {
            session: &self.target,
            workspace_id: self.workspace_id,
            path: &self.path,
        }
    }
}

async fn delete_draft(
    State(state): State<WebState>,
    body: Result<Json<DraftRevisionBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine.delete_draft(body.file_target(), body.revision).await {
        Ok(()) => Json(json!({"deleted":true})).into_response(),
        Err(err) => operation_error(err),
    }
}

#[cfg(any(target_os = "macos", windows))]
async fn save_file(
    State(state): State<WebState>,
    body: Result<Json<DraftRevisionBody>, JsonRejection>,
) -> Response {
    let Some(engine) = state.engine else {
        return missing_engine();
    };
    let body = match parse_json(body, "Invalid request body.") {
        Ok(body) => body,
        Err((status, message)) => return error(status, message),
    };
    match engine
        .save_file_from_draft(body.file_target(), body.revision)
        .await
    {
        Ok(file) => Json(file).into_response(),
        Err(err) => operation_error(err),
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
async fn save_file() -> Response {
    error(
        StatusCode::NOT_IMPLEMENTED,
        "File saving is unavailable on this platform.",
    )
}

async fn events(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(engine) = state.engine else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Event stream unavailable.");
    };
    let Some(token) = single_header(&headers, "x-copilot-local-token")
        .ok()
        .flatten()
        .map(str::to_owned)
    else {
        return error(StatusCode::UNAUTHORIZED, "Authentication required.");
    };
    let Ok(permit) = state.streams.try_acquire_owned() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many event streams.");
    };
    // Subscribe before authenticating, so a concurrent revocation cannot be
    // missed between the check and the first wait on the watch channel.
    let mut changes = state.auth.subscribe_changes();
    if state.auth.authenticate(&token, Instant::now()).is_err() {
        return error(StatusCode::UNAUTHORIZED, "Authentication required.");
    }
    let mut subscription = engine.subscribe().await;
    if state.auth.authenticate(&token, Instant::now()).is_err() {
        return error(StatusCode::UNAUTHORIZED, "Authentication required.");
    }
    let auth = state.auth;
    let mut appearance = crate::appearance::subscribe();
    let stream = async_stream::stream! {
        // Holding the permit and subscription in the stream ensures both
        // are released when the HTTP body is dropped or reaches its end.
        let _permit = permit;
        if auth.authenticate(&token, Instant::now()).is_err() {
            return;
        }
        if let Some(settings) = *appearance.borrow_and_update() {
            subscription.snapshot["appearance"] = json!(settings);
        }
        yield Ok::<_, Infallible>(Event::default().event("snapshot").data(subscription.snapshot.to_string()));
        let mut warned_expiry = None;
        loop {
            let Ok((expires, warn_before_expiry)) = auth.stream_deadline(&token, Instant::now()) else {
                break;
            };
            let now = Instant::now();
            let warning_at = expires.checked_sub(Duration::from_secs(300)).unwrap_or(now);
            if warn_before_expiry && now >= warning_at && warned_expiry != Some(expires) {
                warned_expiry = Some(expires);
                yield Ok(Event::default().event("auth_expiring").data(json!({
                    "expiresInSeconds":expires.saturating_duration_since(now).as_secs()
                }).to_string()));
            }
            let wake_at = if warn_before_expiry && warned_expiry != Some(expires) { warning_at } else { expires };
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() { break; }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {
                    // A renewal can shorten the previous token's lifetime;
                    // checking again also handles expiration without traffic.
                }
                changed = appearance.changed() => {
                    if changed.is_err() || auth.authenticate(&token, Instant::now()).is_err() {
                        break;
                    }
                    let settings = *appearance.borrow_and_update();
                    yield Ok(Event::default().event("appearance").data(json!(settings).to_string()));
                }
                received = subscription.recv() => {
                    if auth.authenticate(&token, Instant::now()).is_err() {
                        break;
                    }
                    match received {
                        Ok(update) => {
                            let kind = update.get("event").and_then(serde_json::Value::as_str);
                            let data = update.get("data");
                            match (kind, data) {
                                (Some("resync"), Some(data)) => {
                                    yield Ok(Event::default().event("resync").data(data.to_string()));
                                    break;
                                }
                                (Some(kind @ ("state" | "record" | "goals_changed" | "notifications_changed" | "sessions_changed")), Some(data)) => {
                                    yield Ok(Event::default().event(kind).data(data.to_string()));
                                }
                                _ => break,
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                            // Consumers must recover from persisted history, not
                            // silently treat an incomplete stream as complete.
                            yield Ok(Event::default().event("resync").data(json!({"missed":missed}).to_string()));
                            break;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

async fn preview_index() -> Html<&'static str> {
    Html(include_str!("../dev-web/index.html"))
}

/// Candidates use the same browser interface with their own version label.
fn existing_index(candidate: bool) -> Result<Html<String>, StatusCode> {
    const HTML: &str = include_str!("../public/index.html");
    const STAGE: &str = "開発プレビュー";
    if candidate && HTML.matches(STAGE).count() != 2 {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok(Html(if candidate {
        HTML.replace(STAGE, "配布候補")
    } else {
        HTML.to_owned()
    }))
}

async fn existing_preview_index() -> Result<Html<String>, StatusCode> {
    existing_index(false)
}

async fn existing_candidate_index() -> Result<Html<String>, StatusCode> {
    existing_index(true)
}

async fn existing_preview_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/app.mjs"),
    )
}

async fn existing_preview_style() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../public/style.css"),
    )
}

async fn activity_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/activity.mjs"),
    )
}

async fn commands_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/commands.mjs"),
    )
}

async fn file_navigation_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/file-navigation.mjs"),
    )
}

async fn form_composition_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/form-composition.mjs"),
    )
}

async fn elicitation_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/elicitation.mjs"),
    )
}

async fn replay_comparison_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/replay-comparison.mjs"),
    )
}

async fn media_recovery_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/media-recovery.mjs"),
    )
}

async fn replay_viewer_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/replay-viewer.mjs"),
    )
}

async fn replay_library_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/replay-library.mjs"),
    )
}

async fn preview_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../dev-web/app.mjs"),
    )
}

async fn mention_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/mentions.mjs"),
    )
}

async fn reconnect_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/reconnect.mjs"),
    )
}

async fn submission_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../dev-web/submission.mjs"),
    )
}

async fn existing_submission_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/submission.mjs"),
    )
}

async fn draft_keys_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../dev-web/draft-keys.mjs"),
    )
}

async fn session_selection_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/session-selection.mjs"),
    )
}

async fn notifications_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/notifications.mjs"),
    )
}

async fn preview_style() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../dev-web/style.css"),
    )
}

async fn timeline_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/model.mjs"),
    )
}

async fn login_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/login.mjs"),
    )
}

async fn history_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/history.mjs"),
    )
}

async fn markdown_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/markdown.mjs"),
    )
}

async fn message_content_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/message-content.mjs"),
    )
}

async fn event_frames_script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../public/event-frames.mjs"),
    )
}

/// Build the loopback router with the actual HTTPS listener port.
pub fn router(auth: Arc<Authentication>, port: u16) -> Router {
    build_router(
        auth,
        None,
        Some(loopback_host(port)),
        UiMode::Development,
        None,
        None,
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiMode {
    #[default]
    Development,
    ExistingPreview,
    ExistingCandidate,
}

/// Create the currently ported routes around a shared session engine.
pub fn application_router(
    auth: Arc<Authentication>,
    engine: Arc<SessionEngine>,
    port: u16,
) -> Router {
    application_router_with_ui(auth, engine, port, UiMode::Development)
}

pub fn application_router_with_ui(
    auth: Arc<Authentication>,
    engine: Arc<SessionEngine>,
    port: u16,
    ui: UiMode,
) -> Router {
    application_router_with_ui_and_picker(auth, engine, port, ui, None)
}

pub fn application_router_with_ui_and_picker(
    auth: Arc<Authentication>,
    engine: Arc<SessionEngine>,
    port: u16,
    ui: UiMode,
    picker: Option<FolderPicker>,
) -> Router {
    application_router_with_binding(auth, engine, Some(loopback_host(port)), ui, picker, None)
}

pub(crate) fn application_router_with_binding(
    auth: Arc<Authentication>,
    engine: Arc<SessionEngine>,
    local_host: Option<String>,
    ui: UiMode,
    picker: Option<FolderPicker>,
    https_origin: Option<HttpsOrigin>,
) -> Router {
    build_router(auth, Some(engine), local_host, ui, picker, https_origin)
}

fn build_router(
    auth: Arc<Authentication>,
    engine: Option<Arc<SessionEngine>>,
    local_host: Option<String>,
    ui: UiMode,
    picker: Option<FolderPicker>,
    https_origin: Option<HttpsOrigin>,
) -> Router {
    let login_body_limit: usize = auth.login_body_limit();
    let state = WebState {
        auth,
        local_host,
        https_origin,
        support_log: engine
            .as_ref()
            .map(|engine| engine.support_log())
            .unwrap_or_default(),
        engine,
        picker,
        streams: Arc::new(Semaphore::new(32)),
        history_searches: Arc::new(Semaphore::new(2)),
        exports: Arc::new(Semaphore::new(2)),
        images: Arc::new(Semaphore::new(4)),
        #[cfg(any(unix, windows))]
        searches: Arc::new(Semaphore::new(2)),
        #[cfg(any(unix, windows))]
        search_cancellations: Arc::new(StdMutex::new(HashMap::new())),
        #[cfg(any(unix, windows))]
        reviews: Arc::new(Semaphore::new(2)),
        #[cfg(any(unix, windows))]
        media_audits: Arc::new(Semaphore::new(1)),
    };
    let routes = match ui {
        UiMode::Development => Router::new()
            .route("/", get(preview_index))
            .route("/dev-app.mjs", get(preview_script))
            .route("/dev-style.css", get(preview_style))
            .route("/submission.mjs", get(submission_script))
            .route("/draft-keys.mjs", get(draft_keys_script)),
        UiMode::ExistingPreview | UiMode::ExistingCandidate => {
            let router = Router::new();
            let router = match ui {
                UiMode::ExistingCandidate => router.route("/", get(existing_candidate_index)),
                _ => router.route("/", get(existing_preview_index)),
            };
            router
                .route("/app.mjs", get(existing_preview_script))
                .route("/style.css", get(existing_preview_style))
                .route("/activity.mjs", get(activity_script))
                .route("/submission.mjs", get(existing_submission_script))
        }
    };
    let routes = routes
        .route("/commands.mjs", get(commands_script))
        .route("/file-navigation.mjs", get(file_navigation_script))
        .route("/form-composition.mjs", get(form_composition_script))
        .route("/elicitation.mjs", get(elicitation_script))
        .route("/replay-comparison.mjs", get(replay_comparison_script))
        .route("/media-recovery.mjs", get(media_recovery_script))
        .route("/replay-viewer.mjs", get(replay_viewer_script))
        .route("/replay-library.mjs", get(replay_library_script))
        .route("/mentions.mjs", get(mention_script))
        .route("/reconnect.mjs", get(reconnect_script))
        .route("/session-selection.mjs", get(session_selection_script))
        .route("/notifications.mjs", get(notifications_script))
        .route("/model.mjs", get(timeline_script))
        .route("/login.mjs", get(login_script))
        .route("/history.mjs", get(history_script))
        .route("/markdown.mjs", get(markdown_script))
        .route("/message-content.mjs", get(message_content_script))
        .route("/event-frames.mjs", get(event_frames_script))
        .route("/api/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/diagnostics/export", get(export_diagnostics))
        .route(
            "/api/auth/login",
            post(login).layer(DefaultBodyLimit::max(login_body_limit)),
        )
        .route("/api/auth/renew", post(renew))
        .route("/api/auth/logout", post(logout))
        .route("/api/events", get(events))
        .route("/api/state", get(app_state))
        .route("/api/storage/info", get(storage_info))
        .route("/api/sessions/labels", post(update_session_labels))
        .route("/api/sessions/delete/preview", post(preview_session_delete))
        .route("/api/sessions/delete", post(delete_session))
        .route("/api/agent/sessions/delete", post(delete_agent_session))
        .route(
            "/api/agent/sessions/delete/review",
            post(acknowledge_agent_deletion),
        )
        .route("/api/agent/sessions/list", post(discover_agent_sessions))
        .route("/api/agent/sessions/import", post(import_agent_session))
        .route("/api/workspaces", post(add_workspace))
        .route("/api/workspaces/pick", post(pick_workspace))
        .route("/api/workspaces/preview", post(inspect_workspace))
        .route("/api/open", post(open_session))
        .route(
            "/api/prompt",
            post(prompt).layer(DefaultBodyLimit::max(9 * 1024 * 1024)),
        )
        .route("/api/config", post(set_config))
        .route("/api/cli-features", post(cli_features))
        .route("/api/goals/list", post(list_goals))
        .route("/api/goals/create", post(create_goal))
        .route("/api/goals/update", post(update_goal))
        .route("/api/goals/delete", post(delete_goal))
        .route("/api/notifications/list", post(list_notifications))
        .route("/api/notifications/read", post(read_notifications))
        .route("/api/notifications/delete", post(delete_notification))
        .route(
            "/api/notifications/preferences",
            post(set_notification_preferences).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/notifications/desktop",
            post(set_desktop_notifications),
        )
        .route("/api/cancel", post(cancel))
        .route("/api/permission", post(permission))
        .route(
            "/api/elicitation",
            post(elicitation).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route(
            "/api/setup-elicitation",
            post(setup_elicitation).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route("/api/history", get(history))
        .route("/api/history/search", post(search_history))
        .route("/api/history/export-record", post(export_history_record))
        .route("/api/history/export", post(export_history))
        .route("/api/history/export-all", post(export_all_history))
        .route(
            "/api/history/export-agent-replay",
            post(export_agent_replay),
        )
        .route(
            "/api/history/compare-agent-replay",
            post(compare_agent_replay),
        )
        .route(
            "/api/history/plan-replay-recovery",
            post(plan_replay_recovery),
        )
        .route(
            "/api/history/recover-replay-suffix",
            post(recover_replay_suffix),
        )
        .route("/api/history/agent-replay-page", post(agent_replay_page))
        .route("/api/history/save-agent-replay", post(save_agent_replay))
        .route("/api/history/saved-replays", post(list_saved_replays))
        .route("/api/history/saved-replay-page", post(saved_replay_page))
        .route(
            "/api/history/delete-saved-replay",
            post(delete_saved_replay),
        )
        .route(
            "/api/history/export-saved-replay",
            post(export_saved_replay),
        )
        .route("/api/media/legacy", get(legacy_image))
        .route("/api/drafts/list", post(list_drafts))
        .route("/api/drafts/read", post(read_draft))
        .route(
            "/api/drafts/write",
            post(write_draft).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/api/drafts/delete", post(delete_draft))
        .route("/api/files/save", post(save_file));
    #[cfg(any(unix, windows))]
    let routes = routes
        .route("/api/media/inspect", post(inspect_media))
        .route("/api/media/unconfirmed", post(unconfirmed_media))
        .route(
            "/api/media/unconfirmed/export",
            post(export_unconfirmed_media),
        )
        .route("/api/media/missing", post(missing_media))
        .route("/api/media/missing/restore", post(restore_missing_media));
    #[cfg(any(unix, windows))]
    let routes = routes
        .route("/api/media", get(session_media))
        .route("/api/media/cleanup", post(retry_media_cleanup))
        .route("/api/files/list", post(list_files))
        .route("/api/files/read", post(read_file))
        .route("/api/files/state", post(file_state))
        .route("/api/files/search", post(search_files))
        .route("/api/files/search/cancel", post(cancel_search))
        .route("/api/git/review", post(review_git));
    routes
        .fallback(route_not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), boundary))
        .with_state(state)
}

pub(crate) fn loopback_host(port: u16) -> String {
    if port == 443 {
        "127.0.0.1".to_owned()
    } else {
        format!("127.0.0.1:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{provider::CopilotLaunch, store::Store};
    use anyhow::Context;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use std::ffi::OsString;
    use tower::ServiceExt;

    fn request(method: Method, path: &str) -> axum::http::request::Builder {
        let is_write = !method.is_safe();
        let result = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:4317");
        let result = if is_write {
            result.header("origin", "https://127.0.0.1:4317")
        } else {
            result
        };
        if path == "/api/auth/login" {
            result.header("x-acp-login", "1")
        } else {
            result
        }
    }

    #[tokio::test]
    async fn diagnostic_export_rotates_and_excludes_request_data() -> anyhow::Result<()> {
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = router(auth, 4317);
        let path = "/api/diagnostics/export";

        for (origin, credential, expected) in [
            ("https://127.0.0.1:4317", "", StatusCode::UNAUTHORIZED),
            (
                "https://example.invalid",
                token.as_str(),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(Method::GET, path)
                        .header("origin", origin)
                        .header("x-copilot-local-token", credential)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
            assert!(!response.headers().contains_key(CORRELATION_HEADER));
        }

        let mut first = None;
        let mut last = None;
        for index in 0..=crate::support_log::CAPACITY {
            let response = app
                .clone()
                .oneshot(
                    request(Method::POST, "/api/private-path-marker?key=query-marker")
                        .header("x-copilot-local-token", token.as_str())
                        .body(Body::from("prompt-marker"))?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let id = response.headers()[CORRELATION_HEADER].to_str()?.to_owned();
            if index == 0 {
                first = Some(id.clone());
            }
            last = Some(id);
        }

        let response = app
            .oneshot(
                request(Method::GET, path)
                    .header("x-copilot-local-token", token.as_str())
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-ndjson; charset=utf-8"
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let data = response.into_body().collect().await?.to_bytes();
        let data = std::str::from_utf8(&data)?;
        assert!(data.len() < 64 * 1024);
        for secret in [
            "private-path-marker",
            "query-marker",
            "prompt-marker",
            token.as_str(),
            first.as_deref().unwrap(),
        ] {
            assert!(!data.contains(secret));
        }
        let rows: Vec<serde_json::Value> = data
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), crate::support_log::CAPACITY + 1);
        assert_eq!(rows[0]["format"], "acp-local-ide-diagnostics");
        assert_eq!(rows[0]["schemaVersion"], 1);
        let event = rows.last().unwrap();
        assert_eq!(event["correlationId"], last.unwrap());
        assert_eq!(event["code"], "not_found");
        assert_eq!(event["httpStatus"], 404);
        assert_eq!(event.as_object().unwrap().len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn replay_recovery_routes_require_authentication_and_same_origin() -> anyhow::Result<()> {
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = router(auth, 4317);
        for path in [
            "/api/history/plan-replay-recovery",
            "/api/history/recover-replay-suffix",
        ] {
            let unauthenticated = request(Method::POST, path)
                .header("content-type", "application/json")
                .body(Body::from("{}"))?;
            assert_eq!(
                app.clone().oneshot(unauthenticated).await?.status(),
                StatusCode::UNAUTHORIZED
            );
            let cross_origin = request(Method::POST, path)
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .header("origin", "https://attacker.example")
                .body(Body::from("{}"))?;
            assert_eq!(
                app.clone().oneshot(cross_origin).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        let response = operation_error(ReplayRecoveryConflict.into());
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "replay_recovery_conflict");
        let response = operation_error(ReplayRecoveryOutcomeUnknown.into());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "replay_recovery_unknown");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn notification_preferences_require_auth_and_reject_stale_updates() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post =
            |path: &str, body: &serde_json::Value, authenticated: bool, origin: Option<&str>| {
                let mut builder =
                    request(Method::POST, path).header("content-type", "application/json");
                if authenticated {
                    builder = builder.header("x-copilot-local-token", &token);
                }
                if let Some(origin) = origin {
                    builder = builder.header("origin", origin);
                }
                builder.body(Body::from(body.to_string()))
            };
        let list = json!({"before":null,"limit":25});
        let initial = app
            .clone()
            .oneshot(post("/api/notifications/list", &list, true, None)?)
            .await?;
        let initial: serde_json::Value =
            serde_json::from_slice(&initial.into_body().collect().await?.to_bytes())?;
        assert_eq!(initial["preferences"]["revision"], 0);
        assert_eq!(initial["preferences"]["configured"], false);
        let change = json!({"expectedRevision":0,"values":{"complete":false,"approval":true,"error":false,"sound":true}});
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/notifications/preferences",
                    &change,
                    false,
                    None
                )?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/notifications/preferences",
                    &change,
                    true,
                    Some("https://attacker.example")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let saved = app
            .clone()
            .oneshot(post("/api/notifications/preferences", &change, true, None)?)
            .await?;
        assert_eq!(saved.status(), StatusCode::OK);
        let saved: serde_json::Value =
            serde_json::from_slice(&saved.into_body().collect().await?.to_bytes())?;
        assert_eq!(saved["preferences"]["revision"], 1);
        assert_eq!(saved["preferences"]["values"], change["values"]);
        let stale = app
            .clone()
            .oneshot(post("/api/notifications/preferences", &change, true, None)?)
            .await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let stale: serde_json::Value =
            serde_json::from_slice(&stale.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            stale["details"]["kind"],
            "notification_preferences_conflict"
        );
        let invalid = json!({"expectedRevision":1,"values":{"complete":"false","approval":true,"error":true,"sound":false}});
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/notifications/preferences",
                    &invalid,
                    true,
                    None
                )?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let current = app
            .clone()
            .oneshot(post("/api/notifications/list", &list, true, None)?)
            .await?;
        let current: serde_json::Value =
            serde_json::from_slice(&current.into_body().collect().await?.to_bytes())?;
        assert_eq!(current["preferences"], saved["preferences"]);
        let first = json!({"expectedRevision":1,"values":{"complete":true,"approval":true,"error":false,"sound":false}});
        let second = json!({"expectedRevision":1,"values":{"complete":false,"approval":false,"error":true,"sound":true}});
        let first_app = app.clone();
        let second_app = app.clone();
        let first_request = post("/api/notifications/preferences", &first, true, None)?;
        let second_request = post("/api/notifications/preferences", &second, true, None)?;
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let first_barrier = barrier.clone();
        let second_barrier = barrier.clone();
        let first_response = tokio::spawn(async move {
            first_barrier.wait().await;
            first_app.oneshot(first_request).await
        });
        let second_response = tokio::spawn(async move {
            second_barrier.wait().await;
            second_app.oneshot(second_request).await
        });
        barrier.wait().await;
        let statuses = [
            first_response.await??.status(),
            second_response.await??.status(),
        ];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::OK)
                .count(),
            1
        );
        let current = app
            .clone()
            .oneshot(post("/api/notifications/list", &list, true, None)?)
            .await?;
        let current: serde_json::Value =
            serde_json::from_slice(&current.into_body().collect().await?.to_bytes())?;
        assert_eq!(current["preferences"]["revision"], 2);
        assert!(
            current["preferences"]["values"] == first["values"]
                || current["preferences"]["values"] == second["values"]
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::CONFLICT)
                .count(),
            1
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn elicitation_route_requires_auth_origin_and_a_valid_single_answer() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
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
                .with_removed_environment(remove_env),
        );
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = opened["sessionId"].as_str().unwrap();
        let epoch = opened["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "elicitation-test").await?;
        let question = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(item) = engine.snapshot().await["elicitations"]
                    .as_array()
                    .and_then(|items| items.first())
                    .cloned()
                {
                    break item;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let answer = json!({"target":opened,"id":question["id"],"action":"accept",
            "content":{"answer":"private-answer-sentinel","enabled":false}});
        let post = |body: &serde_json::Value, authenticated: bool, origin: Option<&str>| {
            let mut builder = request(Method::POST, "/api/elicitation")
                .header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(Body::from(body.to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, false, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, true, Some("https://attacker.example"))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let mut invalid = answer.clone();
        invalid["content"] = json!({"answer":"missing boolean"});
        assert_eq!(
            app.clone()
                .oneshot(post(&invalid, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, true, None)?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let mut previous_id = question["id"].clone();
        for (prompt, invalid, valid) in [
            (
                "elicitation-test-date-time",
                "2024-02-29T12:30:45",
                "2024-02-29T12:30:45+09:00",
            ),
            (
                "elicitation-test-email",
                "alice..bob@example.com",
                "alice+tag@example.com",
            ),
            (
                "elicitation-test-uri",
                "https://example.com/%GG",
                "https://example.com/a?x=1",
            ),
        ] {
            tokio::time::timeout(Duration::from_secs(3), async {
                while engine.snapshot().await["phase"] != "idle" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            engine.submit(session, epoch, prompt).await?;
            let question = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(item) = engine.snapshot().await["elicitations"]
                        .as_array()
                        .and_then(|items| items.first())
                        .filter(|item| item["id"] != previous_id)
                        .cloned()
                    {
                        break item;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            previous_id = question["id"].clone();
            let mut formatted = json!({"target":opened,"id":question["id"],"action":"accept",
                "content":{"answer":invalid,"enabled":false}});
            assert_eq!(
                app.clone()
                    .oneshot(post(&formatted, true, None)?)
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
            formatted["content"]["answer"] = json!(valid);
            assert_eq!(
                app.clone()
                    .oneshot(post(&formatted, true, None)?)
                    .await?
                    .status(),
                StatusCode::OK
            );
        }
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn setup_elicitation_route_requires_auth_origin_and_one_valid_answer()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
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
            SessionEngine::new(store, "node".into(), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    ("FAKE_REQUEST_SCOPED_FORM".into(), "1".into()),
                    ("FAKE_REQUEST_SCOPED_FIELDS".into(), "1".into()),
                ]),
        );
        let _subscription = engine.subscribe().await;
        let opening = engine.clone();
        let task =
            tokio::spawn(
                async move { opening.open_new(&workspace, CopilotLaunch::default()).await },
            );
        let question = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(item) = engine.snapshot().await["setupElicitations"]
                    .as_array()
                    .and_then(|items| items.first())
                    .cloned()
                {
                    break item;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |body: &serde_json::Value, authenticated: bool, origin: Option<&str>| {
            let mut builder = request(Method::POST, "/api/setup-elicitation")
                .header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(Body::from(body.to_string()))
        };
        let answer =
            json!({"id":question["id"],"action":"accept","content":{"answer":"synthetic"}});
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, false, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, true, Some("https://attacker.example"))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let mut invalid = answer.clone();
        invalid["content"] = json!({});
        assert_eq!(
            app.clone()
                .oneshot(post(&invalid, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, true, None)?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&answer, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_picker_requires_auth_and_does_not_approve_the_workspace() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let project = project.canonicalize()?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let engine = Arc::new(SessionEngine::new(
            Store::open(&temp.path().join("data"))?,
            OsString::from("unused"),
            vec![],
        ));
        let picker = FolderPicker::for_test(
            "/usr/bin/printf".into(),
            vec!["%s".into(), json!({"path":project}).to_string().into()],
            Duration::from_secs(2),
        );
        let app = application_router_with_ui_and_picker(
            auth,
            engine.clone(),
            4317,
            UiMode::ExistingPreview,
            Some(picker),
        );
        let post = |path: &str,
                    value: serde_json::Value,
                    credential: Option<&str>,
                    origin: Option<&str>| {
            let mut builder =
                request(Method::POST, path).header("content-type", "application/json");
            if let Some(credential) = credential {
                builder = builder.header("x-copilot-local-token", credential);
            }
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(Body::from(value.to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(post("/api/workspaces/pick", json!({}), None, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/workspaces/pick",
                    json!({}),
                    Some(&token),
                    Some("https://attacker.example")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/workspaces/pick",
                    json!({"path":"/other"}),
                    Some(&token),
                    None
                )?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let response = app
            .clone()
            .oneshot(post("/api/workspaces/pick", json!({}), Some(&token), None)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let selected: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(selected["path"], project.to_str().unwrap());
        assert!(engine.workspaces()?.is_empty());
        let response = app
            .clone()
            .oneshot(post(
                "/api/workspaces/preview",
                selected.clone(),
                Some(&token),
                None,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let preview: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert!(engine.workspaces()?.is_empty());
        let response = app
            .oneshot(post(
                "/api/workspaces",
                json!({"path":project,"confirmation":preview}),
                Some(&token),
                None,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(engine.workspaces()?.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_picker_does_not_return_a_path_after_authentication_is_revoked()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let ready = temp.path().join("ready");
        let release = temp.path().join("release");
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let engine = Arc::new(SessionEngine::new(
            Store::open(&temp.path().join("data"))?,
            OsString::from("unused"),
            vec![],
        ));
        let picker = FolderPicker::for_test("/bin/sh".into(), vec!["-c".into(), "printf ready > \"$1\"; while [ ! -e \"$2\" ]; do sleep 0.01; done; printf '%s' \"$3\"".into(), "picker-fixture".into(), ready.clone().into_os_string(), release.clone().into_os_string(), r#"{"path":"/tmp/synthetic"}"#.into()], Duration::from_secs(5));
        let app = application_router_with_ui_and_picker(
            auth.clone(),
            engine.clone(),
            4317,
            UiMode::ExistingPreview,
            Some(picker),
        );
        let request = request(Method::POST, "/api/workspaces/pick")
            .header("content-type", "application/json")
            .header("x-copilot-local-token", token)
            .body(Body::from("{}"))?;
        let response = tokio::spawn(async move { app.oneshot(request).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        auth.revoke_all()?;
        std::fs::write(release, b"release")?;
        assert_eq!(response.await??.status(), StatusCode::UNAUTHORIZED);
        assert!(engine.workspaces()?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn candidate_uses_existing_interface_and_keeps_api_authentication() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let app = application_router_with_ui(auth, engine, 4317, UiMode::ExistingCandidate);
        let index = app
            .clone()
            .oneshot(request(Method::GET, "/").body(Body::empty())?)
            .await?;
        assert_eq!(index.status(), StatusCode::OK);
        let html = String::from_utf8(index.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(html.contains("<title>acp-local-ide 配布候補</title>"));
        assert!(!html.contains("id=\"rust-preview-notice\""));
        assert!(html.contains("src=\"/app.mjs\""));
        let api = app
            .oneshot(request(Method::GET, "/api/state").body(Body::empty())?)
            .await?;
        assert_eq!(api.status(), StatusCode::UNAUTHORIZED);
        Ok(())
    }

    #[tokio::test]
    async fn existing_interface_is_opt_in_and_uses_the_same_authentication_boundary()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router_with_ui(auth.clone(), engine, 4317, UiMode::ExistingPreview);
        let index = app
            .clone()
            .oneshot(request(Method::GET, "/").body(Body::empty())?)
            .await?;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(index.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(
            index.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()?
                .contains("script-src 'self'")
        );
        let html = String::from_utf8(index.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(html.contains("<title>acp-local-ide 開発プレビュー</title>"));
        assert!(html.contains("<h1 id=\"session-title\">チャット</h1>"));
        assert!(!html.contains("Copilot Local"));
        assert!(!html.contains("id=\"rust-preview-notice\""));
        assert!(html.contains("src=\"/app.mjs\""));
        for (path, expected) in [
            ("/app.mjs", include_str!("../public/app.mjs")),
            ("/style.css", include_str!("../public/style.css")),
            ("/activity.mjs", include_str!("../public/activity.mjs")),
            ("/commands.mjs", include_str!("../public/commands.mjs")),
            (
                "/form-composition.mjs",
                include_str!("../public/form-composition.mjs"),
            ),
            (
                "/elicitation.mjs",
                include_str!("../public/elicitation.mjs"),
            ),
            (
                "/replay-comparison.mjs",
                include_str!("../public/replay-comparison.mjs"),
            ),
            (
                "/media-recovery.mjs",
                include_str!("../public/media-recovery.mjs"),
            ),
            (
                "/replay-viewer.mjs",
                include_str!("../public/replay-viewer.mjs"),
            ),
            (
                "/replay-library.mjs",
                include_str!("../public/replay-library.mjs"),
            ),
            ("/history.mjs", include_str!("../public/history.mjs")),
            (
                "/file-navigation.mjs",
                include_str!("../public/file-navigation.mjs"),
            ),
            ("/login.mjs", include_str!("../public/login.mjs")),
            ("/model.mjs", include_str!("../public/model.mjs")),
            (
                "/notifications.mjs",
                include_str!("../public/notifications.mjs"),
            ),
            ("/reconnect.mjs", include_str!("../public/reconnect.mjs")),
            (
                "/session-selection.mjs",
                include_str!("../public/session-selection.mjs"),
            ),
            ("/submission.mjs", include_str!("../public/submission.mjs")),
            (
                "/event-frames.mjs",
                include_str!("../public/event-frames.mjs"),
            ),
            ("/markdown.mjs", include_str!("../public/markdown.mjs")),
            ("/mentions.mjs", include_str!("../public/mentions.mjs")),
        ] {
            let response = app
                .clone()
                .oneshot(request(Method::GET, path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let expected_type = if path.ends_with(".css") {
                "text/css"
            } else {
                "application/javascript"
            };
            assert!(
                response.headers()[header::CONTENT_TYPE]
                    .to_str()?
                    .starts_with(expected_type),
                "wrong content type for {path}"
            );
            let bytes = response.into_body().collect().await?.to_bytes();
            assert!(
                bytes.as_ref() == expected.as_bytes(),
                "unexpected asset for {path}"
            );
        }
        let unauthenticated = app
            .clone()
            .oneshot(request(Method::GET, "/api/state").body(Body::empty())?)
            .await?;
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        let authenticated = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/state")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(authenticated.status(), StatusCode::OK);
        let foreign_origin = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/state")
                    .header("origin", "https://attacker.example")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(foreign_origin.status(), StatusCode::FORBIDDEN);
        let bad_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/app.mjs")
                    .header("host", "attacker.example:4317")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            app.oneshot(request(Method::GET, "/dev-app.mjs").body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        let standard = router(auth, 4317);
        let default_index = standard
            .clone()
            .oneshot(request(Method::GET, "/").body(Body::empty())?)
            .await?;
        let default_html = String::from_utf8(
            default_index
                .into_body()
                .collect()
                .await?
                .to_bytes()
                .to_vec(),
        )?;
        assert!(default_html.contains("/dev-app.mjs"));
        let commands = standard
            .clone()
            .oneshot(request(Method::GET, "/commands.mjs").body(Body::empty())?)
            .await?;
        assert_eq!(commands.status(), StatusCode::OK);
        assert_eq!(
            commands.into_body().collect().await?.to_bytes().as_ref(),
            include_str!("../public/commands.mjs").as_bytes()
        );
        assert_eq!(
            standard
                .oneshot(request(Method::GET, "/app.mjs").body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn storage_info_requires_auth_and_preserves_non_utf8_paths() -> anyhow::Result<()> {
        use std::os::unix::ffi::OsStringExt;
        let temp = tempfile::tempdir()?;
        {
            let directory = temp.path().join("保存先");
            let store = Store::open(&directory)?;
            let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
            let auth = Arc::new(Authentication::default());
            let now = Instant::now();
            let token = auth.issue_session("127.0.0.1:4317", now)?;
            let app = application_router(auth, engine, 4317);
            let unauthorized = app
                .clone()
                .oneshot(request(Method::GET, "/api/storage/info").body(Body::empty())?)
                .await?;
            assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
            let response = app
                .oneshot(
                    request(Method::GET, "/api/storage/info")
                        .header("x-copilot-local-token", token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(
                body["startupPath"],
                std::fs::canonicalize(directory)?.to_str().unwrap()
            );
        }
        let non_utf8 = std::path::PathBuf::from(OsString::from_vec(b"/data-\xff".to_vec()));
        assert!(storage_info_json(&non_utf8)["startupPath"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn launch_auth_module_is_served() -> anyhow::Result<()> {
        let app = router(Arc::new(Authentication::default()), 4317);
        for (path, expected) in [
            ("/login.mjs", include_str!("../public/login.mjs")),
            ("/history.mjs", include_str!("../public/history.mjs")),
            (
                "/file-navigation.mjs",
                include_str!("../public/file-navigation.mjs"),
            ),
            ("/markdown.mjs", include_str!("../public/markdown.mjs")),
            (
                "/notifications.mjs",
                include_str!("../public/notifications.mjs"),
            ),
            ("/draft-keys.mjs", include_str!("../dev-web/draft-keys.mjs")),
            (
                "/elicitation.mjs",
                include_str!("../public/elicitation.mjs"),
            ),
            (
                "/replay-comparison.mjs",
                include_str!("../public/replay-comparison.mjs"),
            ),
            (
                "/media-recovery.mjs",
                include_str!("../public/media-recovery.mjs"),
            ),
            (
                "/replay-viewer.mjs",
                include_str!("../public/replay-viewer.mjs"),
            ),
            (
                "/replay-library.mjs",
                include_str!("../public/replay-library.mjs"),
            ),
            (
                "/session-selection.mjs",
                include_str!("../public/session-selection.mjs"),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(request(Method::GET, path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/javascript; charset=utf-8"
            );
            let body = response.into_body().collect().await?.to_bytes();
            assert_eq!(body.as_ref(), expected.as_bytes());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_image_restore_requires_auth_confirmation_and_exact_content()
    -> anyhow::Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic recovery".to_vec();
        let image = store
            .put_images(&validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: STANDARD.encode(&bytes),
            }])?)?
            .remove(0);
        store.append_event_with_media(
            Some(session),
            "user",
            &json!({}),
            std::slice::from_ref(&image),
        )?;
        let path = data.join("media").join(&image.asset_id);
        std::fs::remove_file(&path)?;
        let engine = Arc::new(SessionEngine::new(store, "unused".into(), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        let list = |credential: bool| {
            let mut builder = request(Method::POST, "/api/media/missing");
            if credential {
                builder = builder.header("x-copilot-local-token", &token);
            }
            builder.body(Body::empty())
        };
        assert_eq!(
            app.clone().oneshot(list(false)?).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app.clone().oneshot(list(true)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let listing: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(listing["ids"], json!([image.asset_id]));
        assert_eq!(listing["legacyScanIncomplete"], false);
        let restore = |payload: Vec<u8>, credential: bool, confirm: bool, origin: Option<&str>| {
            let mut builder = request(Method::POST, "/api/media/missing/restore")
                .header("content-type", "application/octet-stream")
                .header("content-length", payload.len())
                .header("x-acp-image-id", &image.asset_id);
            if credential {
                builder = builder.header("x-copilot-local-token", &token);
            }
            if confirm {
                builder = builder.header("x-acp-image-confirm", "restore-missing-image");
            }
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(Body::from(payload))
        };
        assert_eq!(
            app.clone()
                .oneshot(restore(bytes.clone(), false, true, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(restore(
                    bytes.clone(),
                    true,
                    true,
                    Some("https://attacker.example")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(restore(bytes.clone(), true, false, None)?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let invalid_request = |id: &str, length: usize| {
            request(Method::POST, "/api/media/missing/restore")
                .header("x-copilot-local-token", &token)
                .header("x-acp-image-confirm", "restore-missing-image")
                .header("content-type", "application/octet-stream")
                .header("content-length", length)
                .header("x-acp-image-id", id)
        };
        for invalid in [
            invalid_request("../outside.png", bytes.len()).body(Body::from(bytes.clone()))?,
            invalid_request(&image.asset_id, crate::media::MAX_MEDIA_BYTES as usize + 1)
                .body(Body::empty())?,
            invalid_request(&image.asset_id, 1).body(Body::from(bytes.clone()))?,
            invalid_request(&image.asset_id, bytes.len())
                .header("x-acp-image-confirm", "restore-missing-image")
                .body(Body::from(bytes.clone()))?,
        ] {
            assert_eq!(
                app.clone().oneshot(invalid).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
        assert!(!path.exists());
        let mut wrong = bytes.clone();
        *wrong.last_mut().unwrap() ^= 1;
        assert_eq!(
            app.clone()
                .oneshot(restore(wrong, true, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert!(!path.exists());
        let response = app
            .clone()
            .oneshot(restore(bytes.clone(), true, true, None)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &response.into_body().collect().await?.to_bytes()
            )?,
            json!({"restored":true})
        );
        assert_eq!(std::fs::read(&path)?, bytes);
        assert_eq!(
            app.oneshot(restore(bytes.clone(), true, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(std::fs::read(path)?, bytes);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_legacy_image_is_rechecked_before_authenticated_restoration()
    -> anyhow::Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let bytes = b"\x89PNG\r\n\x1a\nlegacy HTTP recovery".to_vec();
        let image = validate_images(&[ImageInput {
            mime_type: "image/png".into(),
            data: STANDARD.encode(&bytes),
        }])?[0]
            .info();
        let raw = serde_json::to_vec(
            &json!({"type":"user","data":{"images":[{"assetId":image.asset_id,"mimeType":"image/png"}]}}),
        )?;
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('old',1,?1)",
            [&raw],
        )?;
        db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('invalid',1,x'ff')",
            [],
        )?;
        let engine = Arc::new(SessionEngine::new(store, "unused".into(), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        let list = || {
            request(Method::POST, "/api/media/missing")
                .header("x-copilot-local-token", &token)
                .body(Body::empty())
        };
        let response = app.clone().oneshot(list()?).await?;
        let listing: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(listing["ids"], json!([image.asset_id]));
        assert_eq!(listing["legacyScanIncomplete"], true);
        let restore = |payload: Vec<u8>| {
            request(Method::POST, "/api/media/missing/restore")
                .header("x-copilot-local-token", &token)
                .header("x-acp-image-id", &image.asset_id)
                .header("x-acp-image-confirm", "restore-missing-image")
                .header("content-type", "application/octet-stream")
                .header("content-length", payload.len())
                .body(Body::from(payload))
        };
        let path = data.join("media").join(&image.asset_id);
        db.execute("DELETE FROM legacy_records WHERE file_name='old'", [])?;
        assert_eq!(
            app.clone().oneshot(restore(bytes.clone())?).await?.status(),
            StatusCode::CONFLICT
        );
        assert!(!path.exists());
        db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('old',1,?1)",
            [&raw],
        )?;
        assert_eq!(
            app.clone()
                .oneshot(restore(b"wrong".to_vec())?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert!(!path.exists());
        assert_eq!(
            app.oneshot(restore(bytes.clone())?).await?.status(),
            StatusCode::OK
        );
        assert_eq!(std::fs::read(path)?, bytes);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn image_restore_rechecks_auth_after_a_delayed_upload() -> anyhow::Result<()> {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic delayed upload".to_vec();
        let image = store
            .put_images(&validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: STANDARD.encode(&bytes),
            }])?)?
            .remove(0);
        store.append_event_with_media(
            Some(session),
            "user",
            &json!({}),
            std::slice::from_ref(&image),
        )?;
        let path = data.join("media").join(&image.asset_id);
        std::fs::remove_file(&path)?;
        let engine = Arc::new(SessionEngine::new(store, "unused".into(), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth.clone(), engine, 4317);
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started_stream = started.clone();
        let release_stream = release.clone();
        let length = bytes.len();
        let body = Body::from_stream(async_stream::stream! {
            started_stream.notify_one(); release_stream.notified().await;
            yield Ok::<_, Infallible>(bytes);
        });
        let req = request(Method::POST, "/api/media/missing/restore")
            .header("content-type", "application/octet-stream")
            .header("content-length", length)
            .header("x-acp-image-id", &image.asset_id)
            .header("x-acp-image-confirm", "restore-missing-image")
            .header("x-copilot-local-token", token)
            .body(body)?;
        let task = tokio::spawn(app.oneshot(req));
        tokio::time::timeout(Duration::from_secs(5), started.notified()).await?;
        auth.revoke_all()?;
        release.notify_one();
        let response = tokio::time::timeout(Duration::from_secs(5), task).await???;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unconfirmed_media_export_requires_auth_and_rechecks_references() -> anyhow::Result<()>
    {
        use crate::media::{ImageInput, validate_images};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use rusqlite::params;
        use serde_json::Value;
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let store = Store::open(&data)?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "peer")?;
        let session = store.add_session("a", "one", workspace, &json!({}))?;
        let existing_bytes = b"\x89PNG\r\n\x1a\nreferenced";
        let orphan_bytes = b"\x89PNG\r\n\x1a\nunconfirmed";
        let existing = store
            .put_images(&validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: STANDARD.encode(existing_bytes),
            }])?)?
            .remove(0);
        let candidate = store
            .put_images(&validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: STANDARD.encode(orphan_bytes),
            }])?)?
            .remove(0);
        store.append_event_with_media(
            Some(session),
            "user",
            &json!({}),
            std::slice::from_ref(&existing),
        )?;
        let engine = Arc::new(SessionEngine::new(store, "unused".into(), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        let post = |path: &str, body: &Value, credential: bool, origin: Option<&str>| {
            let mut request =
                request(Method::POST, path).header("content-type", "application/json");
            if credential {
                request = request.header("x-copilot-local-token", &token);
            }
            if let Some(origin) = origin {
                request = request.header("origin", origin);
            }
            request.body(Body::from(body.to_string()))
        };
        for (path, body) in [
            ("/api/media/unconfirmed", json!({})),
            (
                "/api/media/unconfirmed/export",
                json!({"id":candidate.asset_id,"confirmation":"export-unconfirmed-image"}),
            ),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post(path, &body, false, None)?)
                    .await?
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                app.clone()
                    .oneshot(post(path, &body, true, Some("https://attacker.example"))?)
                    .await?
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let list = app
            .clone()
            .oneshot(post("/api/media/unconfirmed", &json!({}), true, None)?)
            .await?;
        assert_eq!(list.status(), StatusCode::OK);
        let list: Value = serde_json::from_slice(&list.into_body().collect().await?.to_bytes())?;
        assert_eq!(list["ids"], json!([candidate.asset_id]));
        assert_eq!(list["namesTruncated"], false);
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/media/unconfirmed/export",
                    &json!({"id":candidate.asset_id}),
                    true,
                    None
                )?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let export = |id: &str| {
            post(
                "/api/media/unconfirmed/export",
                &json!({"id":id,"confirmation":"export-unconfirmed-image"}),
                true,
                None,
            )
        };
        assert_eq!(
            app.clone()
                .oneshot(export(&existing.asset_id)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone().oneshot(export("../outside")?).await?.status(),
            StatusCode::NOT_FOUND
        );
        let response = app.clone().oneshot(export(&candidate.asset_id)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert!(
            response.headers()[header::CONTENT_DISPOSITION]
                .to_str()?
                .starts_with("attachment;")
        );
        assert_eq!(
            response.into_body().collect().await?.to_bytes().as_ref(),
            orphan_bytes
        );
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        db.execute(
            "INSERT INTO media_assets(id,mime_type,size) VALUES(?1,'image/png',?2)",
            params![candidate.asset_id, orphan_bytes.len() as i64],
        )?;
        db.execute("INSERT INTO media_event_refs(event_cursor,asset_id) SELECT cursor,?1 FROM events WHERE session_id=?2 LIMIT 1",
                   params![candidate.asset_id, session])?;
        drop(db);
        assert_eq!(
            app.oneshot(export(&candidate.asset_id)?).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            std::fs::read(data.join("media").join(candidate.asset_id))?,
            orphan_bytes
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn media_inspection_requires_auth_and_limits_concurrency() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth.clone(), engine.clone(), 4317);
        let make_request = |credential: Option<&str>| {
            let mut builder = request(Method::POST, "/api/media/inspect");
            if let Some(credential) = credential {
                builder = builder.header("x-copilot-local-token", credential);
            }
            builder.body(Body::empty())
        };
        assert_eq!(
            app.clone().oneshot(make_request(None)?).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app.clone().oneshot(make_request(Some(&token))?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let value: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(value["referencedChecked"], 0);
        assert_eq!(value["legacyPresent"], false);
        let db = rusqlite::Connection::open(data.join(crate::store::DB_NAME))?;
        let raw = serde_json::json!({"image":{"assetId":format!("{}.png", "0".repeat(64)),"mimeType":"image/png"}}).to_string();
        db.execute(
            "INSERT INTO legacy_records(file_name,line_number,raw) VALUES('synthetic',1,?1),('synthetic',2,x'ff')",
            [raw.as_bytes()],
        )?;
        drop(db);
        let response = app.oneshot(make_request(Some(&token))?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let value: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(value["legacyPresent"], true);
        assert_eq!(value["legacyRecordsScanned"], 2);
        assert_eq!(value["legacyRecordsInvalid"], 1);
        assert_eq!(value["legacyReferencesChecked"], 1);
        assert_eq!(value["legacyMissing"], 1);
        assert_eq!(value["legacyScanTruncated"], false);
        let permits = Arc::new(Semaphore::new(1));
        let state = WebState {
            auth,
            local_host: Some(loopback_host(4317)),
            https_origin: None,
            engine: Some(engine),
            picker: None,
            streams: Arc::new(Semaphore::new(1)),
            history_searches: Arc::new(Semaphore::new(1)),
            exports: Arc::new(Semaphore::new(1)),
            support_log: Arc::default(),
            images: Arc::new(Semaphore::new(1)),
            searches: Arc::new(Semaphore::new(1)),
            search_cancellations: Arc::new(StdMutex::new(HashMap::new())),
            reviews: Arc::new(Semaphore::new(1)),
            media_audits: permits.clone(),
        };
        let held = permits.acquire_owned().await?;
        assert_eq!(
            inspect_media(State(state.clone())).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(held);
        assert_eq!(inspect_media(State(state)).await.status(), StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn generic_errors_expose_coarse_kind_without_underlying_details() -> anyhow::Result<()> {
        for (status, kind) in [
            (StatusCode::BAD_REQUEST, "invalid_request"),
            (StatusCode::UNAUTHORIZED, "authentication_required"),
            (StatusCode::FORBIDDEN, "forbidden"),
            (StatusCode::NOT_FOUND, "not_found"),
            (StatusCode::CONFLICT, "conflict"),
            (StatusCode::PAYLOAD_TOO_LARGE, "limit_exceeded"),
            (StatusCode::TOO_MANY_REQUESTS, "too_many_requests"),
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            (StatusCode::NOT_IMPLEMENTED, "not_supported"),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        ] {
            let response = error(status, "Safe message.");
            assert_eq!(response.status(), status);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(
                body,
                json!({"error":"Safe message.", "details":{"kind":kind}})
            );
        }
        let response = operation_error(anyhow::anyhow!("secret path /private/example"));
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "operation_failed");
        assert!(!body.to_string().contains("secret path"));
        Ok(())
    }

    #[tokio::test]
    async fn api_routing_errors_are_structured_and_keep_auth_and_allow() -> anyhow::Result<()> {
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = router(auth, 4317);
        for (method, path, status, kind) in [
            (
                Method::GET,
                "/api/unknown-private-path",
                StatusCode::NOT_FOUND,
                "not_found",
            ),
            (
                Method::POST,
                "/api/health",
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(method, path)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            if status == StatusCode::METHOD_NOT_ALLOWED {
                assert!(response.headers()[header::ALLOW].to_str()?.contains("GET"));
            }
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], kind);
            assert!(!body.to_string().contains("unknown-private-path"));
        }
        let unauthenticated = app
            .clone()
            .oneshot(request(Method::GET, "/api/unknown-private-path").body(Body::empty())?)
            .await?;
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        let rejected_origin = app
            .clone()
            .oneshot(
                Request::post("/api/health")
                    .header("host", "127.0.0.1:4317")
                    .header("origin", "https://example.invalid")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(rejected_origin.status(), StatusCode::FORBIDDEN);
        let static_missing = app
            .clone()
            .oneshot(request(Method::GET, "/missing-static").body(Body::empty())?)
            .await?;
        assert_eq!(static_missing.status(), StatusCode::NOT_FOUND);
        assert!(!static_missing.headers().contains_key(header::CONTENT_TYPE));
        let static_wrong_method = app
            .clone()
            .oneshot(request(Method::POST, "/").body(Body::empty())?)
            .await?;
        assert_eq!(static_wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(
            static_wrong_method.headers()[header::ALLOW]
                .to_str()?
                .contains("GET")
        );
        assert!(
            !static_wrong_method
                .headers()
                .contains_key(header::CONTENT_TYPE)
        );
        let exchange_wrong_method = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/auth/login")
                    .header("origin", "https://127.0.0.1:4317")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(
            exchange_wrong_method.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert!(
            exchange_wrong_method.headers()[header::ALLOW]
                .to_str()?
                .contains("POST")
        );
        let exchange_body: serde_json::Value = serde_json::from_slice(
            &exchange_wrong_method
                .into_body()
                .collect()
                .await?
                .to_bytes(),
        )?;
        assert_eq!(exchange_body["details"]["kind"], "method_not_allowed");
        let valid = app
            .oneshot(
                request(Method::GET, "/api/health")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(valid.status(), StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn history_search_no_progress_reports_retry() -> anyhow::Result<()> {
        let response = operation_error(crate::history_search::SearchNoProgress.into());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "history_search_retry");
        assert!(body["error"].as_str().unwrap().contains("もう一度"));
        Ok(())
    }

    #[tokio::test]
    async fn boundary_and_request_errors_include_kind() -> anyhow::Result<()> {
        let auth = Arc::new(Authentication::default());
        let app = router(auth, 4317);
        for (request, status, kind) in [
            (
                request(Method::GET, "/api/health").body(Body::empty())?,
                StatusCode::UNAUTHORIZED,
                "authentication_required",
            ),
            (
                Request::post("/api/auth/login")
                    .header("host", "127.0.0.1:4317")
                    .body(Body::empty())?,
                StatusCode::FORBIDDEN,
                "forbidden",
            ),
            (
                request(Method::POST, "/api/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from("{"))?,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), status);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], kind);
            assert!(body["error"].is_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn oversized_json_requests_report_the_applicable_limit() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        for (path, limit) in [
            ("/api/auth/login", 8192),
            ("/api/sessions/labels", 256 * 1024),
            ("/api/drafts/write", 2 * 1024 * 1024),
            ("/api/prompt", 9 * 1024 * 1024),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(Method::POST, path)
                        .header("x-copilot-local-token", &token)
                        .header("content-type", "application/json")
                        .body(Body::from(vec![b' '; limit + 1]))?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], "limit_exceeded", "{path}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn preview_reconnect_module_is_served_with_javascript_type() -> anyhow::Result<()> {
        let app = router(Arc::new(Authentication::default()), 4317);
        let response = app
            .oneshot(request(Method::GET, "/reconnect.mjs").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        let bytes = response.into_body().collect().await?.to_bytes();
        assert_eq!(bytes.as_ref(), include_bytes!("../public/reconnect.mjs"));
        Ok(())
    }

    #[tokio::test]
    async fn shared_event_frames_module_is_served_with_javascript_type() -> anyhow::Result<()> {
        let app = router(Arc::new(Authentication::default()), 4317);
        let response = app
            .oneshot(request(Method::GET, "/event-frames.mjs").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        let bytes = response.into_body().collect().await?.to_bytes();
        assert_eq!(bytes.as_ref(), include_bytes!("../public/event-frames.mjs"));
        Ok(())
    }

    #[tokio::test]
    async fn submission_module_is_served_with_javascript_type() -> anyhow::Result<()> {
        let app = router(Arc::new(Authentication::default()), 4317);
        let response = app
            .oneshot(request(Method::GET, "/submission.mjs").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        let bytes = response.into_body().collect().await?.to_bytes();
        assert_eq!(bytes.as_ref(), include_bytes!("../dev-web/submission.mjs"));
        Ok(())
    }

    #[tokio::test]
    async fn session_labels_require_auth_and_reject_stale_or_wrong_identity() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let data = temp.path().join("data");
        let store = Store::open(&data)?;
        let workspace_id = store.add_workspace(&workspace)?;
        store.upsert_agent("profile", "copilot", "test-peer")?;
        let row_id = store.add_session(
            "profile",
            "session-one",
            workspace_id,
            &json!({"title":"agent title","branch":"main","custom":42}),
        )?;
        let other = store.add_session("profile", "session-two", workspace_id, &json!({}))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("node"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let body = json!({"rowId":row_id,"agentProfileId":"profile","agentSessionId":"session-one",
            "revision":0,"alias":"作業名","archived":true});
        let post = |value: &serde_json::Value, authenticated: bool| {
            let mut builder = request(Method::POST, "/api/sessions/labels")
                .header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            builder.body(Body::from(value.to_string()))
        };
        assert_eq!(
            app.clone().oneshot(post(&body, false)?).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        let mut stream = response.into_body();
        let initial = stream
            .frame()
            .await
            .context("missing initial snapshot")??
            .into_data()
            .unwrap();
        assert!(std::str::from_utf8(&initial)?.contains("event: snapshot"));
        let response = app.clone().oneshot(post(&body, true)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let changed: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(changed["metadata"]["alias"], "作業名");
        assert_eq!(changed["metadata"]["archived"], true);
        assert_eq!(changed["metadata"]["_acpLocalLabelsRevision"], 1);
        assert_eq!(changed["metadata"]["branch"], "main");
        assert_eq!(changed["metadata"]["custom"], 42);
        let event = tokio::time::timeout(Duration::from_secs(2), stream.frame())
            .await?
            .context("missing labels event")??
            .into_data()
            .unwrap();
        assert!(std::str::from_utf8(&event)?.contains("event: sessions_changed"));
        let stale = app.clone().oneshot(post(&body, true)?).await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let stale: serde_json::Value =
            serde_json::from_slice(&stale.into_body().collect().await?.to_bytes())?;
        assert_eq!(stale["details"]["kind"], "session_labels_changed");
        let mut wrong = body.clone();
        wrong["revision"] = json!(1);
        wrong["rowId"] = json!(other);
        assert_eq!(
            app.clone().oneshot(post(&wrong, true)?).await?.status(),
            StatusCode::CONFLICT
        );
        let mut invalid = body.clone();
        invalid["revision"] = json!(1);
        invalid["alias"] = json!("x".repeat(201));
        assert_eq!(
            app.clone().oneshot(post(&invalid, true)?).await?.status(),
            StatusCode::BAD_REQUEST
        );
        drop(stream);
        drop(app);
        drop(engine);
        let reopened = Store::open(&data)?;
        let saved = reopened.session(row_id)?;
        assert_eq!(saved.metadata["alias"], "作業名");
        assert_eq!(saved.metadata["archived"], true);
        assert_eq!(reopened.session(other)?.metadata, json!({}));
        Ok(())
    }

    #[tokio::test]
    async fn local_session_deletion_is_authenticated_and_snapshot_checked() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace_id = store.add_workspace(&workspace)?;
        store.upsert_agent("profile", "copilot", "test-peer")?;
        let first =
            store.add_session("profile", "first", workspace_id, &json!({"title":"first"}))?;
        let other = store.add_session("profile", "other", workspace_id, &json!({}))?;
        store.append_event(Some(first), "user", &json!({"text":"test"}))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("node"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |path: &str, value: &serde_json::Value, authenticated: bool| {
            let mut builder =
                request(Method::POST, path).header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            builder.body(Body::from(value.to_string()))
        };
        let target = json!({"rowId":first,"agentProfileId":"profile","agentSessionId":"first"});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/sessions/delete/preview", &target, false)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let preview = app
            .clone()
            .oneshot(post("/api/sessions/delete/preview", &target, true)?)
            .await?;
        assert_eq!(preview.status(), StatusCode::OK);
        let preview: serde_json::Value =
            serde_json::from_slice(&preview.into_body().collect().await?.to_bytes())?;
        assert_eq!(preview["eventCount"], 1);
        let changed = json!({"rowId":first,"agentProfileId":"profile","agentSessionId":"first",
            "revision":0,"alias":"changed","archived":false});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/sessions/labels", &changed, true)?)
                .await?
                .status(),
            StatusCode::OK
        );
        let deletion = json!({"preview":preview});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/sessions/delete", &deletion, false)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let stale = app
            .clone()
            .oneshot(post("/api/sessions/delete", &deletion, true)?)
            .await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&stale.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "session_delete_changed");
        let preview = app
            .clone()
            .oneshot(post("/api/sessions/delete/preview", &target, true)?)
            .await?;
        let preview: serde_json::Value =
            serde_json::from_slice(&preview.into_body().collect().await?.to_bytes())?;
        let deleted = app
            .clone()
            .oneshot(post(
                "/api/sessions/delete",
                &json!({"preview":preview}),
                true,
            )?)
            .await?;
        assert_eq!(deleted.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&deleted.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["agentDeleted"], false);
        assert_eq!(
            engine
                .sessions()?
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            vec![other]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn migrated_session_deletion_through_http_preserves_source_and_other_session()
    -> anyhow::Result<()> {
        use sha2::{Digest, Sha256};
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("legacy");
        let project = temp.path().join("project");
        drop(Store::open(&data)?);
        std::fs::create_dir(data.join("records"))?;
        std::fs::create_dir(&project)?;
        let index = json!({"version":1,"workspaces":[project],"sessions":[
            {"sessionId":"old-one","cwd":project}, {"sessionId":"old-two","cwd":project}]});
        let index_bytes = serde_json::to_vec(&index)?;
        std::fs::write(data.join("index.json"), &index_bytes)?;
        let file = format!("{:x}.jsonl", Sha256::digest(b"old-one"));
        let old_record = b"{\"type\":\"user\",\"data\":\"synthetic\"}\n";
        std::fs::write(data.join("records").join(&file), old_record)?;
        crate::migrated_store_fixture::seed(
            &rusqlite::Connection::open(data.join(crate::store::DB_NAME))?,
            &index,
            &[("old-one", std::str::from_utf8(old_record)?)],
        )?;
        let store = Store::open(&data)?;
        let sessions = store.list_sessions()?;
        let first = sessions
            .iter()
            .find(|row| row.agent_session_id == "old-one")
            .unwrap()
            .id;
        let other = sessions
            .iter()
            .find(|row| row.agent_session_id == "old-two")
            .unwrap()
            .id;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("node"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |path: &str, value: &serde_json::Value, authenticated: bool| {
            let mut builder =
                request(Method::POST, path).header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            builder.body(Body::from(value.to_string()))
        };
        let target =
            json!({"rowId":first,"agentProfileId":"legacy-copilot","agentSessionId":"old-one"});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/sessions/delete/preview", &target, false)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app
            .clone()
            .oneshot(post("/api/sessions/delete/preview", &target, true)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let preview: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(preview["legacyRecordCount"], 1);
        assert_eq!(preview["legacyMediaRetained"], true);
        let body = json!({"preview":preview});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/sessions/delete", &body, false)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post("/api/sessions/delete", &body, true)?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            engine
                .sessions()?
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            vec![other]
        );
        assert_eq!(std::fs::read(data.join("index.json"))?, index_bytes);
        assert_eq!(std::fs::read(data.join("records").join(&file))?, old_record);
        Ok(())
    }

    #[tokio::test]
    async fn internal_load_failure_has_its_own_public_kind() -> anyhow::Result<()> {
        let response = operation_error(AgentLoadInternalError.into());
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            body,
            json!({
                "error": AgentLoadInternalError::MESSAGE,
                "details": { "kind": "agent_load_internal_error" }
            })
        );
        let unrelated = operation_error(crate::acp::AcpRemoteError { code: -32603 }.into());
        assert_eq!(unrelated.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&unrelated.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "operation_failed");
        Ok(())
    }

    #[tokio::test]
    async fn setup_errors_distinguish_agent_authentication_and_missing_cli() -> anyhow::Result<()> {
        let auth = operation_error(crate::acp::AcpRemoteError { code: -32000 }.into());
        let body: serde_json::Value =
            serde_json::from_slice(&auth.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_auth_required");
        let missing = operation_error(AgentLaunchError::Missing.into());
        let body: serde_json::Value =
            serde_json::from_slice(&missing.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_missing");
        let unsupported = operation_error(AgentLaunchError::UnsupportedWindowsCommand.into());
        let body: serde_json::Value =
            serde_json::from_slice(&unsupported.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_unsupported_command");
        let unavailable = operation_error(AgentLoadResourceNotFound.into());
        assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value =
            serde_json::from_slice(&unavailable.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_load_resource_not_found");
        assert!(body["error"].as_str().unwrap().contains("履歴"));
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("CLI 側の保存先と会話データ")
        );
        assert!(body["error"].as_str().unwrap().contains("新しい会話"));
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("自動で引き継がれません")
        );
        let close = operation_error(AgentSessionCloseUnconfirmed.into());
        assert_eq!(close.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&close.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_session_close_unconfirmed");
        let process = operation_error(crate::acp::AcpProcessCleanupUnconfirmed.into());
        assert_eq!(process.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&process.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_process_cleanup_unconfirmed");
        for (reason, status, kind, instruction) in [
            (
                WorkspaceAuthorizationError::ApprovalRequired,
                StatusCode::CONFLICT,
                "workspace_approval_required",
                "フォルダー＋",
            ),
            (
                WorkspaceAuthorizationError::Missing,
                StatusCode::NOT_FOUND,
                "workspace_missing",
                "見つかりません",
            ),
            (
                WorkspaceAuthorizationError::Denied,
                StatusCode::FORBIDDEN,
                "workspace_access_denied",
                "権限",
            ),
        ] {
            let response = operation_error(reason.into());
            assert_eq!(response.status(), status);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], kind);
            assert!(body["error"].as_str().unwrap().contains(instruction));
        }
        let fusion = operation_error(FusionUnavailable::TierUnsupported.into());
        let body: serde_json::Value =
            serde_json::from_slice(&fusion.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "fusion_unavailable");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("モデルを指定して再開")
        );
        let process_during_probe = operation_error(
            anyhow::Error::new(crate::acp::AcpProcessCleanupUnconfirmed)
                .context(FusionUnavailable::CheckFailed),
        );
        let body: serde_json::Value =
            serde_json::from_slice(&process_during_probe.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_process_cleanup_unconfirmed");
        let unknown = operation_error(PermissionDeliveryUnknown.into());
        assert_eq!(unknown.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&unknown.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "permission_delivery_unknown");
        for (reason, kind) in [
            (
                AgentProtocolError::UnsupportedVersion,
                "agent_protocol_unsupported",
            ),
            (
                AgentProtocolError::InvalidInitialize,
                "agent_initialize_invalid",
            ),
        ] {
            let response = operation_error(reason.into());
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], kind);
        }
        for (reason, kind) in [
            (
                AgentCapabilityError::SessionLoading,
                "agent_load_not_advertised",
            ),
            (
                AgentCapabilityError::PromptImages,
                "agent_images_not_advertised",
            ),
        ] {
            let response = operation_error(reason.into());
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], kind);
        }
        let timeout = operation_error(crate::acp::AcpRequestTimeout.into());
        assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
        let body: serde_json::Value =
            serde_json::from_slice(&timeout.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_timeout");
        for (reason, kind) in [
            (
                crate::acp::AcpCloseReason::Connection,
                "agent_connection_lost",
            ),
            (
                crate::acp::AcpCloseReason::MessageLimit,
                "agent_message_limit",
            ),
            (
                crate::acp::AcpCloseReason::InvalidMessage,
                "agent_message_invalid",
            ),
            (
                crate::acp::AcpCloseReason::EventProcessing,
                "agent_event_failed",
            ),
        ] {
            let response = operation_error(reason.into());
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], kind);
            assert!(body["error"].as_str().unwrap().contains("未確認"));
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn published_file_error_reports_unknown_confirmation_without_details()
    -> anyhow::Result<()> {
        let err = anyhow::Error::new(crate::files::FileAccessError::Missing)
            .context("secret path /private/example")
            .context(crate::files::FilePublishedUnverified);
        let response = operation_error(err);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "file_published_unverified");
        assert!(body["error"].as_str().unwrap().contains("可能性"));
        assert!(!body.to_string().contains("secret"));
        let err = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "secret",
        ))
        .context(crate::files::FilePublishedUnverified);
        let response = operation_error(err);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "file_published_unverified");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_access_denial_has_its_own_safe_api_error() -> anyhow::Result<()> {
        let err = anyhow::anyhow!("secret path /private/example")
            .context(crate::files::FileAccessError::Denied);
        let response = operation_error(err);
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "file_access_denied");
        assert!(!body.to_string().contains("secret"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replaced_review_workspace_has_an_actionable_api_error() -> anyhow::Result<()> {
        let response = operation_error(crate::files::WorkspacePathChanged.into());
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "workspace_path_changed");
        assert!(body["error"].as_str().unwrap().contains("選び直"));
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_full_is_reported_without_storage_details() -> anyhow::Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE items (data BLOB); PRAGMA max_page_count = 2;")?;
        let err = db.execute("INSERT INTO items VALUES (zeroblob(16384))", []);
        let err = err.expect_err("limited database should report SQLITE_FULL");
        assert!(matches!(
            err,
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::DiskFull
        ));
        let response = operation_error(anyhow::Error::new(err).context("secret storage path"));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "storage_unavailable");
        assert!(body["error"].as_str().unwrap().contains("未確認"));
        assert!(!body.to_string().contains("secret"));
        let err = std::io::Error::new(std::io::ErrorKind::StorageFull, "secret image path");
        let response = operation_error(err.into());
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "storage_unavailable");
        assert!(!body.to_string().contains("secret"));
        #[cfg(unix)]
        {
            let response = operation_error(rustix::io::Errno::NOSPC.into());
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], "storage_unavailable");
        }
        // A full APFS image returned CANTOPEN when SQLite could not create its
        // rollback journal; do not mislabel that observed case as a conflict.
        let err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some("secret journal path".into()),
        );
        let response = operation_error(err.into());
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "storage_unavailable");
        assert!(body["error"].as_str().unwrap().contains("未確認"));
        assert!(!body.to_string().contains("secret"));
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY); INSERT INTO items VALUES (1);",
        )?;
        let err = db.execute("INSERT INTO items VALUES (1)", []).unwrap_err();
        let response = operation_error(err.into());
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "operation_failed");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dropping_search_registration_cancels_and_removes_it() {
        let registry: SearchRegistry = Arc::new(StdMutex::new(HashMap::new()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let id = uuid::Uuid::new_v4();
        registry
            .lock()
            .unwrap()
            .insert(id, ("session".into(), "epoch".into(), cancelled.clone()));
        drop(SearchRegistration {
            id,
            registry: registry.clone(),
            cancelled: cancelled.clone(),
        });
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(registry.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replay_archive_write_failure_is_a_reported_retryable_storage_error()
    -> anyhow::Result<()> {
        let response = operation_error(ReplayArchiveUnavailable.into());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_replay_unavailable");
        assert!(body["error"].as_str().unwrap().contains("ローカル履歴"));
        Ok(())
    }

    #[tokio::test]
    async fn initial_history_failure_reports_the_storage_error() -> anyhow::Result<()> {
        let response = operation_error(InitialHistoryUnavailable.into());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_initial_history_unavailable");
        assert!(body["error"].as_str().unwrap().contains("保存先"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_replay_export_requires_auth_and_the_current_session_epoch() -> anyhow::Result<()>
    {
        use serde_json::Value;
        let temp = tempfile::tempdir()?;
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
                .with_environment(vec![
                    (
                        "FAKE_SESSION_FILE".into(),
                        temp.path().join("fake-sessions.json").into_os_string(),
                    ),
                    ("FAKE_EARLY_COUNT".into(), "1".into()),
                    ("FAKE_LOAD_UNKNOWN".into(), "1".into()),
                    ("FAKE_LOAD_OTHER".into(), "1".into()),
                ]),
        );
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let row = engine.sessions()?[0].id;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |target: &Value, authenticated: bool| {
            let request = request(Method::POST, "/api/history/export-agent-replay")
                .header("content-type", "application/json");
            let request = if authenticated {
                request.header("x-copilot-local-token", &token)
            } else {
                request
            };
            request.body(Body::from(json!({"target":target}).to_string()))
        };
        assert_eq!(
            app.clone().oneshot(post(&opened, false)?).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone().oneshot(post(&opened, true)?).await?.status(),
            StatusCode::NOT_FOUND
        );
        let reopened = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        assert_eq!(
            app.clone().oneshot(post(&opened, true)?).await?.status(),
            StatusCode::CONFLICT
        );
        let response = app.clone().oneshot(post(&reopened, true)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()["content-type"]
                .to_str()?
                .starts_with("application/x-ndjson")
        );
        let body = response.into_body().collect().await?.to_bytes();
        assert!(std::str::from_utf8(&body)?.contains("unknown update retained"));
        assert!(!std::str::from_utf8(&body)?.contains("different session excluded"));
        let values: Vec<Value> = std::str::from_utf8(&body)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(values[0]["format"], "acp-local-ide-agent-replay");
        assert!(values.iter().any(|value| {
            value
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("synthetic_unknown")
        }));
        let page_post =
            |target: &Value, start: usize, authenticated: bool, origin: Option<&str>| {
                let mut builder = request(Method::POST, "/api/history/agent-replay-page")
                    .header("content-type", "application/json");
                if authenticated {
                    builder = builder.header("x-copilot-local-token", &token);
                }
                if let Some(origin) = origin {
                    builder = builder.header("origin", origin);
                }
                builder.body(Body::from(
                    json!({"target":target,"start":start}).to_string(),
                ))
            };
        assert_eq!(
            app.clone()
                .oneshot(page_post(&reopened, 0, false, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(page_post(
                    &reopened,
                    0,
                    true,
                    Some("https://attacker.example")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(page_post(&opened, 0, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(page_post(&reopened, 9999, true, None)?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let page = app
            .clone()
            .oneshot(page_post(&reopened, 0, true, None)?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let page: Value = serde_json::from_slice(&page.into_body().collect().await?.to_bytes())?;
        assert_eq!(page["start"], 0);
        assert!(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["params"]["update"]["sessionUpdate"] == "synthetic_unknown")
        );
        assert!(!page.to_string().contains("different session excluded"));
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replay_text_comparison_requires_auth_origin_and_current_session() -> anyhow::Result<()>
    {
        use serde_json::Value;
        let temp = tempfile::tempdir()?;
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
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    temp.path().join("sessions.json").into_os_string(),
                )]),
        );
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        std::fs::write(
            workspace.join("synthetic-reference.txt"),
            "temporary content",
        )?;
        let target = crate::engine::SessionTarget {
            session_id: opened["sessionId"].as_str().unwrap().into(),
            epoch: opened["epoch"].as_str().unwrap().into(),
        };
        let workspace_id = engine.workspaces()?[0].0;
        let file = engine
            .read_file(crate::engine::FileTarget {
                session: &target,
                workspace_id,
                path: "synthetic-reference.txt",
            })
            .await?;
        let reference = crate::engine::FileReference {
            workspace_id,
            path: "synthetic-reference.txt".into(),
            version: file.version,
        };
        let image = crate::media::ImageInput {
            mime_type: "image/png".into(),
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==".into(),
        };
        engine
            .submit_once_with_attachments(
                opened["sessionId"].as_str().unwrap(),
                opened["epoch"].as_str().unwrap(),
                "no-permission comparison",
                None,
                &uuid::Uuid::new_v4().to_string(),
                crate::engine::PromptAttachments {
                    references: &[reference],
                    images: &[image],
                },
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.snapshot().await["phase"] != "idle" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let row = engine.sessions()?[0].id;
        let reopened = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |target: &Value, authenticated: bool, origin: Option<&str>| {
            let mut builder = request(Method::POST, "/api/history/compare-agent-replay")
                .header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(Body::from(json!({"target":target}).to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(post(&reopened, false, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&reopened, true, Some("https://attacker.example"))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&opened, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let response = app.oneshot(post(&reopened, true, None)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await?.to_bytes();
        let result: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(result["status"], "matches");
        assert_eq!(result["otherContentUncompared"], true);
        assert_eq!(result["toolCalls"]["status"], "matches");
        assert_eq!(result["toolCalls"]["localCalls"], 1);
        assert_eq!(result["toolCalls"]["agentCalls"], 1);
        assert_eq!(result["relativeOrder"]["status"], "partial");
        assert_eq!(result["relativeOrder"]["localItems"], 4);
        assert_eq!(result["relativeOrder"]["agentItems"], 4);
        assert_eq!(result["imageBlocks"]["status"], "matches");
        assert_eq!(result["imageBlocks"]["localBlocks"], 1);
        assert_eq!(result["imageBlocks"]["agentBlocks"], 1);
        assert_eq!(result["contentOrder"]["status"], "partial");
        assert_eq!(result["contentOrder"]["otherContentUncompared"], true);
        assert_eq!(
            result["contentOrder"]["localItems"],
            result["contentOrder"]["agentItems"]
        );
        assert_eq!(result["resourceLinks"]["status"], "matches");
        assert_eq!(result["resourceLinks"]["localLinks"], 1);
        assert_eq!(result["resourceLinks"]["agentLinks"], 1);
        assert_eq!(result["resourceOrder"]["status"], "partial");
        assert_eq!(result["resourceOrder"]["otherContentUncompared"], true);
        assert_eq!(
            result["resourceOrder"]["localItems"],
            result["resourceOrder"]["agentItems"]
        );
        assert!(!std::str::from_utf8(&bytes)?.contains("iVBOR"));
        assert!(!std::str::from_utf8(&bytes)?.contains("no-permission"));
        assert!(!std::str::from_utf8(&bytes)?.contains("synthetic-reference"));
        assert_eq!(
            engine.snapshot().await["active"]["agentReplayNotMerged"],
            true
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saved_replay_http_survives_switch_and_rejects_wrong_identity() -> anyhow::Result<()> {
        use serde_json::Value;
        let temp = tempfile::tempdir()?;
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
                .with_environment(vec![(
                    "FAKE_SESSION_FILE".into(),
                    temp.path().join("sessions.json").into_os_string(),
                )]),
        );
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        engine
            .submit(
                opened["sessionId"].as_str().unwrap(),
                opened["epoch"].as_str().unwrap(),
                "no-permission saved replay",
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.snapshot().await["phase"] != "idle" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let row = engine.sessions()?[0].id;
        let reopened = engine
            .open_existing(row, CopilotLaunch::default(), None)
            .await?;
        let history_before = engine.history_page(row, None, None, 100)?.records.len();
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |path: &str, value: &Value, authenticated: bool, origin: Option<&str>| {
            let mut builder =
                request(Method::POST, path).header("content-type", "application/json");
            if authenticated {
                builder = builder.header("x-copilot-local-token", &token);
            }
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(Body::from(value.to_string()))
        };
        let save = json!({"target":reopened});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/history/save-agent-replay", &save, false, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/history/save-agent-replay",
                    &save,
                    true,
                    Some("https://attacker.example")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let response = app
            .clone()
            .oneshot(post("/api/history/save-agent-replay", &save, true, None)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let saved: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(saved["alreadySaved"], false);
        let id = saved["snapshot"]["id"].as_str().unwrap();
        assert!(!saved.to_string().contains("no-permission"));
        let again = app
            .clone()
            .oneshot(post("/api/history/save-agent-replay", &save, true, None)?)
            .await?;
        let again: Value = serde_json::from_slice(&again.into_body().collect().await?.to_bytes())?;
        assert_eq!(again["alreadySaved"], true);
        assert_eq!(again["snapshot"]["id"], id);
        assert_eq!(
            engine.history_page(row, None, None, 100)?.records.len(),
            history_before
        );
        engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let identity =
            json!({"rowId":row,"agentProfileId":"copilot","agentSessionId":reopened["sessionId"]});
        let list = app
            .clone()
            .oneshot(post("/api/history/saved-replays", &identity, true, None)?)
            .await?;
        assert_eq!(list.status(), StatusCode::OK);
        let list: Value = serde_json::from_slice(&list.into_body().collect().await?.to_bytes())?;
        assert_eq!(list["snapshots"].as_array().unwrap().len(), 1);
        let mut target = identity.clone();
        target["snapshotId"] = json!(id);
        let mut wrong = target.clone();
        wrong["agentSessionId"] = json!("other-session");
        assert_ne!(
            app.clone()
                .oneshot(post(
                    "/api/history/export-saved-replay",
                    &wrong,
                    true,
                    None
                )?)
                .await?
                .status(),
            StatusCode::OK
        );
        target["start"] = json!(0);
        let page = app
            .clone()
            .oneshot(post("/api/history/saved-replay-page", &target, true, None)?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let page: Value = serde_json::from_slice(&page.into_body().collect().await?.to_bytes())?;
        assert_eq!(page["start"], 0);
        assert!(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        );
        target.as_object_mut().unwrap().remove("start");
        let export = app
            .clone()
            .oneshot(post(
                "/api/history/export-saved-replay",
                &target,
                true,
                None,
            )?)
            .await?;
        assert_eq!(export.status(), StatusCode::OK);
        let bytes = export.into_body().collect().await?.to_bytes();
        assert!(std::str::from_utf8(&bytes)?.contains("no-permission saved replay"));
        assert_ne!(
            app.clone()
                .oneshot(post("/api/history/save-agent-replay", &save, true, None)?)
                .await?
                .status(),
            StatusCode::OK
        );
        let deletion = app
            .clone()
            .oneshot(post("/api/sessions/delete/preview", &identity, true, None)?)
            .await?;
        let deletion: Value =
            serde_json::from_slice(&deletion.into_body().collect().await?.to_bytes())?;
        assert_eq!(deletion["replaySnapshotCount"], 1);
        assert_eq!(
            app.clone()
                .oneshot(post(
                    "/api/history/delete-saved-replay",
                    &target,
                    true,
                    Some("https://attacker.example")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let removed = app
            .clone()
            .oneshot(post(
                "/api/history/delete-saved-replay",
                &target,
                true,
                None,
            )?)
            .await?;
        assert_eq!(removed.status(), StatusCode::OK);
        assert_ne!(
            app.oneshot(post(
                "/api/sessions/delete",
                &json!({"preview":deletion}),
                true,
                None
            )?)
            .await?
            .status(),
            StatusCode::OK
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_history_export_streams_bounded_chunks_and_releases_on_disconnect()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        let row = store.add_session("a", "one", workspace, &json!({}))?;
        for value in ["x", "y"] {
            store.append_event(
                Some(row),
                "user",
                &json!({"data":value.repeat(9 * 1024 * 1024)}),
            )?;
        }
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        let body = json!({"rowId":row,"agentProfileId":"a","agentSessionId":"one"});
        let post = || {
            request(Method::POST, "/api/history/export")
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(body.to_string()))
        };
        let first = app.clone().oneshot(post()?).await?;
        let held = app.clone().oneshot(post()?).await?;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(held.status(), StatusCode::OK);
        assert_eq!(
            app.clone().oneshot(post()?).await?.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let expected: usize = first.headers()[header::CONTENT_LENGTH].to_str()?.parse()?;
        assert!(expected > 18 * 1024 * 1024);
        let mut stream = first.into_body();
        let initial = stream
            .frame()
            .await
            .expect("first frame")?
            .into_data()
            .unwrap();
        assert!(initial.len() <= 64 * 1024);
        drop(stream);
        // Dropping a partially consumed response releases its slot and file.
        let response = app.clone().oneshot(post()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let mut length = 0;
        let mut chunks = 0;
        let mut final_byte = 0;
        while let Some(frame) = body.frame().await {
            let data = frame?.into_data().unwrap();
            assert!(data.len() <= 64 * 1024);
            length += data.len();
            chunks += 1;
            final_byte = *data.last().unwrap();
        }
        assert!(chunks >= 3);
        assert_eq!(length, expected);
        assert_eq!(final_byte, b'\n');
        drop(held);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn raw_history_record_export_requires_auth_origin_and_exact_identity()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace = store.add_workspace(&project)?;
        store.upsert_agent("a", "test", "fake")?;
        let row = store.add_session("a", "one", workspace, &json!({}))?;
        let other = store.add_session("a", "two", workspace, &json!({}))?;
        let raw = json!({"type":"user", "data":"synthetic record"});
        let cursor = store.append_event(Some(row), "user", &raw)?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        let body = json!({"rowId":row,"agentProfileId":"a","agentSessionId":"one", "cursor":{"source":"event","position":cursor}});
        let post = |data: &serde_json::Value, authenticated: bool, origin: Option<&str>| {
            let mut request = request(Method::POST, "/api/history/export-record")
                .header("content-type", "application/json");
            if authenticated {
                request = request.header("x-copilot-local-token", &token);
            }
            if let Some(origin) = origin {
                request = request.header("origin", origin);
            }
            request.body(Body::from(data.to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(post(&body, false, None)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&body, true, Some("https://attacker.example"))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let response = app.clone().oneshot(post(&body, true, None)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        let expected = serde_json::to_vec(&raw)?;
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH]
                .to_str()?
                .parse::<usize>()?,
            expected.len()
        );
        assert_eq!(
            response.into_body().collect().await?.to_bytes().as_ref(),
            expected
        );
        let mut wrong = body.clone();
        wrong["agentProfileId"] = json!("wrong");
        assert_eq!(
            app.clone()
                .oneshot(post(&wrong, true, None)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        wrong = body.clone();
        wrong["rowId"] = json!(other);
        wrong["agentSessionId"] = json!("two");
        let unavailable = app.clone().oneshot(post(&wrong, true, None)?).await?;
        assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
        let failure: serde_json::Value =
            serde_json::from_slice(&unavailable.into_body().collect().await?.to_bytes())?;
        assert_eq!(failure["details"]["kind"], "history_record_unavailable");
        wrong = body.clone();
        wrong["cursor"]["position"] = json!(0);
        assert_eq!(
            app.clone()
                .oneshot(post(&wrong, true, None)?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        wrong = body.clone();
        wrong["cursor"]["source"] = json!("unknown");
        assert_eq!(
            app.oneshot(post(&wrong, true, None)?).await?.status(),
            StatusCode::BAD_REQUEST
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_requires_auth_and_the_current_approved_workspace() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        std::fs::write(workspace.join("visible.txt"), "example needle\n")?;
        std::fs::write(workspace.join(".hidden"), "needle\n")?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace_id = store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env),
        );
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let query = json!({"target":opened,"workspaceId":workspace_id,"searchId":uuid::Uuid::new_v4(),
            "query":"needle","mode":"content","after":null,"limit":20});
        let unauthenticated = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/files/search")
                    .header("content-type", "application/json")
                    .body(Body::from(query.to_string()))?,
            )
            .await?;
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        let post = |value: &serde_json::Value| {
            request(Method::POST, "/api/files/search")
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };
        let result = app.clone().oneshot(post(&query)?).await?;
        assert_eq!(result.status(), StatusCode::OK);
        let page: serde_json::Value =
            serde_json::from_slice(&result.into_body().collect().await?.to_bytes())?;
        assert_eq!(page["results"].as_array().unwrap().len(), 1);
        assert_eq!(page["results"][0]["path"], "visible.txt");
        std::fs::write(
            workspace.join("visible.txt"),
            "needle one\nneedle two\nneedle three\n",
        )?;
        let mut paged = query.clone();
        paged["limit"] = json!(1);
        let response = app.clone().oneshot(post(&paged)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let first: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(first["results"][0]["line"], 1);
        let cursor = first["nextAfter"].as_str().expect("more lines");
        paged["after"] = json!(cursor);
        let response = app.clone().oneshot(post(&paged)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let second: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(second["results"][0]["line"], 2);
        let mut other_query = paged.clone();
        other_query["query"] = json!("other");
        assert_eq!(
            app.clone().oneshot(post(&other_query)?).await?.status(),
            StatusCode::BAD_REQUEST
        );
        std::fs::write(workspace.join("visible.txt"), "changed\nneedle two\n")?;
        let changed = app.clone().oneshot(post(&paged)?).await?;
        assert_eq!(changed.status(), StatusCode::CONFLICT);
        let changed: serde_json::Value =
            serde_json::from_slice(&changed.into_body().collect().await?.to_bytes())?;
        assert_eq!(changed["details"]["kind"], "search_cursor_changed");
        let mut stale = query.clone();
        stale["target"]["epoch"] = json!("wrong");
        assert_eq!(
            app.clone().oneshot(post(&stale)?).await?.status(),
            StatusCode::CONFLICT
        );
        let mut outside = query;
        outside["workspaceId"] = json!(workspace_id + 1000);
        assert_eq!(
            app.clone().oneshot(post(&outside)?).await?.status(),
            StatusCode::CONFLICT
        );
        let history_query = json!({"query":"New conversation","includeBody":false,"includeArchived":false,"before":null,"limit":25});
        let unauthed = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/history/search")
                    .header("content-type", "application/json")
                    .body(Body::from(history_query.to_string()))?,
            )
            .await?;
        assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
        let history = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/history/search")
                    .header("content-type", "application/json")
                    .header("x-copilot-local-token", &token)
                    .body(Body::from(history_query.to_string()))?,
            )
            .await?;
        assert_eq!(history.status(), StatusCode::OK);
        let history: serde_json::Value =
            serde_json::from_slice(&history.into_body().collect().await?.to_bytes())?;
        assert_eq!(history["hits"].as_array().unwrap().len(), 1);
        let active = engine.snapshot().await["active"].clone();
        let row_id = active["rowId"].as_i64().unwrap();
        let export_body = json!({"rowId":row_id,"agentProfileId":active["agentProfileId"],"agentSessionId":active["sessionId"]});
        let unauthed = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/history/export")
                    .header("content-type", "application/json")
                    .body(Body::from(export_body.to_string()))?,
            )
            .await?;
        assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
        let export = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/history/export")
                    .header("content-type", "application/json")
                    .header("x-copilot-local-token", &token)
                    .body(Body::from(export_body.to_string()))?,
            )
            .await?;
        assert_eq!(export.status(), StatusCode::OK);
        assert!(
            export.headers()["content-type"]
                .to_str()?
                .starts_with("application/x-ndjson")
        );
        assert!(
            std::str::from_utf8(&export.into_body().collect().await?.to_bytes())?
                .contains("manifest")
        );
        let all_request = |authenticated: bool, body: &'static str| {
            let request = request(Method::POST, "/api/history/export-all")
                .header("content-type", "application/json");
            let request = if authenticated {
                request.header("x-copilot-local-token", &token)
            } else {
                request
            };
            request.body(Body::from(body))
        };
        assert_eq!(
            app.clone()
                .oneshot(all_request(false, "{}")?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.clone()
                .oneshot(all_request(true, "{\"extra\":true}")?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let all = app.clone().oneshot(all_request(true, "{}")?).await?;
        assert_eq!(all.status(), StatusCode::OK);
        let bytes = all.into_body().collect().await?.to_bytes();
        let manifest: serde_json::Value =
            serde_json::from_str(std::str::from_utf8(&bytes)?.lines().next().unwrap())?;
        assert_eq!(manifest["sessions"].as_array().unwrap().len(), 1);
        let export_request = || {
            request(Method::POST, "/api/history/export")
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(export_body.to_string()))
        };
        let held_one = app.clone().oneshot(export_request()?).await?;
        let held_two = app.clone().oneshot(export_request()?).await?;
        assert_eq!(held_one.status(), StatusCode::OK);
        assert_eq!(held_two.status(), StatusCode::OK);
        assert_eq!(
            app.clone()
                .oneshot(all_request(true, "{}")?)
                .await?
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(held_one);
        assert_eq!(
            app.clone().oneshot(export_request()?).await?.status(),
            StatusCode::OK
        );
        drop(held_two);
        let goal_id = uuid::Uuid::new_v4().to_string();
        let goal = json!({"target":opened,"workspaceId":workspace_id,"id":goal_id,
            "fields":{"title":"goal","now":"doing","blocker":"","next":"test"}});
        let unauthed = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/goals/create")
                    .header("content-type", "application/json")
                    .body(Body::from(goal.to_string()))?,
            )
            .await?;
        assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
        let goal_post = |path: &str, value: &serde_json::Value| {
            request(Method::POST, path)
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(goal_post("/api/goals/create", &goal)?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(goal_post("/api/goals/create", &goal)?)
                .await?
                .status(),
            StatusCode::OK
        );
        let mut changed = goal.clone();
        changed["fields"]["title"] = json!("updated");
        changed["revision"] = json!(1);
        assert_eq!(
            app.clone()
                .oneshot(goal_post("/api/goals/update", &changed)?)
                .await?
                .status(),
            StatusCode::OK
        );
        let delete = json!({"target":opened,"workspaceId":workspace_id,"id":goal_id,"revision":1});
        assert_eq!(
            app.clone()
                .oneshot(goal_post("/api/goals/delete", &delete)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let mut delete_current = delete;
        delete_current["revision"] = json!(2);
        assert_eq!(
            app.clone()
                .oneshot(goal_post("/api/goals/delete", &delete_current)?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(goal_post("/api/goals/create", &goal)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let session = opened["sessionId"].as_str().unwrap();
        let epoch = opened["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask permission").await?;
        let permission = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(item) = engine.snapshot().await["permissions"]
                    .as_array()
                    .and_then(|items| items.first())
                    .cloned()
                {
                    break item;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let list = json!({"before":null,"limit":25});
        let unauthed = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/notifications/list")
                    .header("content-type", "application/json")
                    .body(Body::from(list.to_string()))?,
            )
            .await?;
        assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .clone()
            .oneshot(goal_post("/api/notifications/list", &list)?)
            .await?;
        let notices: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(notices["notifications"][0]["kind"], "approval");
        let notice_id = notices["notifications"][0]["id"].as_str().unwrap();
        assert_eq!(
            app.clone()
                .oneshot(goal_post(
                    "/api/notifications/read",
                    &json!({"ids":[notice_id]})
                )?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(goal_post(
                    "/api/notifications/delete",
                    &json!({"id":notice_id,"confirmId":"wrong"})
                )?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            app.clone()
                .oneshot(goal_post(
                    "/api/notifications/desktop",
                    &json!({"enabled":true})
                )?)
                .await?
                .status(),
            StatusCode::OK
        );
        engine
            .answer_permission(
                session,
                epoch,
                permission["id"].as_str().unwrap(),
                Some("reject-once"),
            )
            .await?;
        assert_eq!(
            app.clone()
                .oneshot(goal_post(
                    "/api/notifications/delete",
                    &json!({"id":notice_id,"confirmId":notice_id})
                )?)
                .await?
                .status(),
            StatusCode::OK
        );
        let review = json!({"target":opened,"workspaceId":workspace_id,"scope":"staged",
            "base":null,"path":null,"oldPath":null,"expectedHead":null});
        let unauthorized = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/git/review")
                    .header("content-type", "application/json")
                    .body(Body::from(review.to_string()))?,
            )
            .await?;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .oneshot(
                request(Method::POST, "/api/git/review")
                    .header("content-type", "application/json")
                    .header("x-copilot-local-token", &token)
                    .body(Body::from(review.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let review: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(review["isGit"], false);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn password_login_is_same_origin_and_sessions_are_host_bound() -> anyhow::Result<()> {
        use crate::security::Account;
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let password: &str = "a";
        Account::set(&store, "owner".to_owned(), password)?;
        let auth = Arc::new(Authentication::new(Account::load(&store)?));
        let host = "127.0.0.1:4317";
        let app = build_router(
            auth,
            None,
            Some(host.to_owned()),
            UiMode::ExistingPreview,
            None,
            Some(HttpsOrigin::parse("https://ide.example.net")?),
        );
        let login_request = |origin: Option<&str>, marker: bool, id: &str, password: &str| {
            let mut request = Request::post("/api/auth/login")
                .header("host", host)
                .header("content-type", "application/json");
            if let Some(origin) = origin {
                request = request.header("origin", origin);
            }
            if marker {
                request = request.header("x-acp-login", "1");
            }
            request.body(Body::from(
                json!({"id": id, "password": password}).to_string(),
            ))
        };
        let origin = "https://127.0.0.1:4317";
        for (source, marker) in [
            (None, true),
            (Some("https://127.0.0.1:4318"), true),
            (Some("http://127.0.0.1:4317"), true),
            (Some(origin), false),
        ] {
            let response = app
                .clone()
                .oneshot(login_request(source, marker, "owner", password)?)
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(
                !response
                    .headers()
                    .contains_key("access-control-allow-origin")
            );
        }
        for (id, value) in [("another", password), ("owner", "wrong")] {
            assert_eq!(
                app.clone()
                    .oneshot(login_request(Some(origin), true, id, value)?)
                    .await?
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let response = app
            .clone()
            .oneshot(login_request(Some(origin), true, "owner", password)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("set-cookie"));
        assert_eq!(response.headers()["cache-control"], "no-store");
        let reply: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        let token = reply["token"].as_str().context("missing session token")?;
        let health = || Request::get("/api/health").header("host", host);
        assert_eq!(
            app.clone()
                .oneshot(
                    health()
                        .header("cookie", format!("session={token}"))
                        .body(Body::empty())?
                )
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let remote = Request::get("/api/health")
            .header("host", "ide.example.net")
            .header("x-copilot-local-token", token);
        assert_eq!(
            app.clone()
                .oneshot(remote.body(Body::empty())?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let local = || {
            health()
                .header("x-copilot-local-token", token)
                .body(Body::empty())
        };
        assert_eq!(
            app.clone().oneshot(local()?).await?.status(),
            StatusCode::OK
        );
        let logout =
            request(Method::POST, "/api/auth/logout").header("x-copilot-local-token", token);
        assert_eq!(
            app.clone()
                .oneshot(logout.body(Body::empty())?)
                .await?
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.oneshot(local()?).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        Ok(())
    }

    #[tokio::test]
    async fn password_login_accepts_empty_and_long_escaped_values() -> anyhow::Result<()> {
        use crate::security::Account;

        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let long: String = "\u{1f}密".repeat(1500);
        let login_request = |password: &str| {
            request(Method::POST, "/api/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"id": "admin", "password": password}).to_string(),
                ))
        };

        Account::set(&store, "admin".into(), "")?;
        let app = router(Arc::new(Authentication::new(Account::load(&store)?)), 4317);
        assert_eq!(
            app.clone().oneshot(login_request("")?).await?.status(),
            StatusCode::OK
        );
        assert_eq!(
            app.oneshot(login_request(&long)?).await?.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        Account::set(&store, "admin".into(), &long)?;
        let app = router(Arc::new(Authentication::new(Account::load(&store)?)), 4317);
        assert_eq!(
            app.oneshot(login_request(&long)?).await?.status(),
            StatusCode::OK
        );
        Ok(())
    }

    #[test]
    fn configured_https_origin_requires_the_canonical_loopback_address() -> anyhow::Result<()> {
        assert_eq!(
            HttpsOrigin::parse("https://127.0.0.1:4317/")?.origin(),
            "https://127.0.0.1:4317"
        );
        for origin in [
            "https://localhost:4317",
            "https://ide.localhost:4317",
            "https://127.0.0.2:4317",
            "https://[::1]:4317",
        ] {
            assert!(HttpsOrigin::parse(origin).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejects_missing_token_cross_origin_duplicate_headers_and_wrong_host()
    -> anyhow::Result<()> {
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = router(auth, 4317);
        let missing = app
            .clone()
            .oneshot(request(Method::GET, "/api/health").body(Body::empty())?)
            .await?;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        let cross = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/health")
                    .header("origin", "https://evil.example")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(cross.status(), StatusCode::FORBIDDEN);
        let duplicate = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/health")
                    .header("host", "evil.example")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(duplicate.status(), StatusCode::FORBIDDEN);
        let wrong_host = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/health")
                    .header("host", "evil.example")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(wrong_host.status(), StatusCode::FORBIDDEN);
        Ok(())
    }

    #[tokio::test]
    async fn event_stream_delivers_fake_agent_updates_and_stops_after_revocation()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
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
                .with_removed_environment(remove_env),
        );
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth.clone(), engine.clone(), 4317);
        let rejected = app
            .clone()
            .oneshot(request(Method::GET, "/api/events").body(Body::empty())?)
            .await?;
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
        let rejected = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("origin", "https://evil.example")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        let response = app
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let initial = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing snapshot"))??
            .into_data()
            .map_err(|_| anyhow::anyhow!("missing snapshot data"))?;
        assert!(String::from_utf8(initial.to_vec())?.contains("event: snapshot"));

        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        engine
            .submit(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                "hello no-permission",
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut received = String::new();
            loop {
                let frame = body.frame().await.context("stream ended early")??;
                if let Ok(bytes) = frame.into_data() {
                    received.push_str(std::str::from_utf8(&bytes)?);
                    if received.contains("turn_end") {
                        break;
                    }
                }
            }
            anyhow::ensure!(received.contains("event: record"));
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        auth.revoke_all()?;
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while body.frame().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "revoked stream remained open");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lagged_stream_requires_resync_and_history_remains_available() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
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
                .with_removed_environment(remove_env),
        );
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let connect = || {
            request(Method::GET, "/api/events")
                .header("x-copilot-local-token", &token)
                .body(Body::empty())
        };
        let mut slow = app.clone().oneshot(connect()?).await?.into_body();
        let mut fast = app.clone().oneshot(connect()?).await?.into_body();
        assert!(slow.frame().await.is_some());
        assert!(fast.frame().await.is_some());
        let reader = tokio::spawn(async move {
            let mut chunks = 0;
            while let Some(frame) = fast.frame().await {
                let bytes = frame?
                    .into_data()
                    .map_err(|_| anyhow::anyhow!("expected data"))?;
                let text = std::str::from_utf8(&bytes)?;
                if text.contains("lagged-test") {
                    chunks += 1;
                }
                if text.contains("\"type\":\"turn_end\"") {
                    return Ok::<usize, anyhow::Error>(chunks);
                }
                anyhow::ensure!(!text.contains("event: resync"), "fast stream lagged");
            }
            anyhow::bail!("fast stream ended")
        });
        engine
            .submit(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                "lagged-chunks",
            )
            .await?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(20), reader).await???,
            700
        );
        let lag = tokio::time::timeout(Duration::from_secs(2), slow.frame())
            .await?
            .context("slow stream ended without resync")??
            .into_data()
            .map_err(|_| anyhow::anyhow!("expected resync data"))?;
        assert!(std::str::from_utf8(&lag)?.contains("event: resync"));
        assert!(slow.frame().await.is_none());

        let mut reconnected = app.oneshot(connect()?).await?.into_body();
        let frame = tokio::time::timeout(Duration::from_secs(2), reconnected.frame())
            .await?
            .context("missing replacement snapshot")??
            .into_data()
            .map_err(|_| anyhow::anyhow!("expected snapshot data"))?;
        let snapshot = std::str::from_utf8(&frame)?
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .context("missing snapshot payload")?;
        let snapshot: serde_json::Value = serde_json::from_str(snapshot.trim_start())?;
        let row = snapshot["active"]["rowId"]
            .as_i64()
            .context("missing row")?;
        let through: crate::store::HistoryCursor =
            serde_json::from_value(snapshot["active"]["latestCursor"].clone())?;
        let mut before = None;
        let mut recovered = 0;
        loop {
            let page = engine.history_page(row, before.as_ref(), Some(&through), 100)?;
            recovered += page
                .records
                .iter()
                .filter(|record| {
                    record.payload.as_ref().is_some_and(|payload| {
                        payload["data"]["sessionUpdate"] == "agent_message_chunk"
                            && payload["data"]["messageId"] == "lagged-test"
                    })
                })
                .count();
            before = page.next_before;
            if before.is_none() {
                break;
            }
        }
        assert_eq!(recovered, 700);
        drop(reconnected);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn renewal_warns_each_stream_sharing_the_old_token() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("node"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let old_token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth.clone(), engine.clone(), 4317);
        let connect = || {
            request(Method::GET, "/api/events")
                .header("x-copilot-local-token", &old_token)
                .body(Body::empty())
        };
        let mut first = app.clone().oneshot(connect()?).await?.into_body();
        let mut second = app.oneshot(connect()?).await?.into_body();
        assert!(first.frame().await.is_some());
        assert!(second.frame().await.is_some());
        let first_new = auth.renew(&old_token, Instant::now())?;
        for body in [&mut first, &mut second] {
            let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
                .await?
                .context("stream closed before the renewal warning")??;
            let bytes = frame
                .into_data()
                .map_err(|_| anyhow::anyhow!("expected SSE data"))?;
            assert!(std::str::from_utf8(&bytes)?.contains("event: auth_expiring"));
        }
        assert!(auth.renew(&old_token, Instant::now()).is_err());
        assert!(auth.authenticate(&first_new, Instant::now()).is_ok());
        drop(first);
        drop(second);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn renewed_stream_connects_before_old_stream_expires_without_cancelling_approval()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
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
                .with_removed_environment(remove_env),
        );
        let auth = Arc::new(Authentication::default());
        let past = Instant::now() - (crate::security::SESSION_WINDOW - Duration::from_secs(3));
        let old_token = auth.issue_session("127.0.0.1:4317", past)?;
        let app = application_router(auth.clone(), engine.clone(), 4317);
        let response = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("x-copilot-local-token", &old_token)
                    .body(Body::empty())?,
            )
            .await?;
        let mut old_body = response.into_body();
        assert!(old_body.frame().await.is_some());
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let session = opened["sessionId"].as_str().unwrap();
        let epoch = opened["epoch"].as_str().unwrap();
        engine.submit(session, epoch, "ask permission").await?;
        let permission = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = engine.snapshot().await;
                if let Some(permission) = snapshot["permissions"].as_array().and_then(|p| p.first())
                {
                    break permission["id"].as_str().unwrap().to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let new_token = auth.renew(&old_token, Instant::now())?;
        let response = app
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("x-copilot-local-token", &new_token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut new_body = response.into_body();
        assert!(new_body.frame().await.is_some());
        tokio::time::timeout(Duration::from_secs(5), async {
            while old_body.frame().await.is_some() {}
        })
        .await?;
        // Let the old subscription's asynchronous drop handler run.
        tokio::task::yield_now().await;
        assert_eq!(
            engine.snapshot().await["permissions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        engine
            .answer_permission(session, epoch, &permission, Some("reject-once"))
            .await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn opening_saved_sessions_requires_the_selected_identity() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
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
                .with_environment(vec![(
                    OsString::from("FAKE_SESSION_FILE"),
                    temp.path().join("fake.json").into_os_string(),
                )]),
        );
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |value: serde_json::Value| {
            request(Method::POST, "/api/open")
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };
        let opened = app
            .clone()
            .oneshot(post(json!({"target":null,"cwd":workspace}))?)
            .await?;
        assert_eq!(opened.status(), StatusCode::OK);
        let target: serde_json::Value =
            serde_json::from_slice(&opened.into_body().collect().await?.to_bytes())?;
        let row = engine.sessions()?.remove(0);
        let session = json!({"rowId":row.id,"agentProfileId":row.agent_profile_id,
            "agentSessionId":row.agent_session_id,"workspace":row.workspace});
        let get_history = |row_id: i64, profile: &str, session_id: &str| {
            let url = format!(
                "/api/history?rowId={row_id}&agentProfileId={profile}&agentSessionId={session_id}"
            );
            request(Method::GET, &url)
                .header("x-copilot-local-token", &token)
                .body(Body::empty())
        };
        for url in [
            format!("/api/history?rowId={}", row.id),
            format!(
                "/api/history?rowId={}&agentProfileId=&agentSessionId=x",
                row.id
            ),
            format!(
                "/api/history?rowId={}&agentProfileId=x&agentSessionId=",
                row.id
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(Method::GET, &url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        for (row_id, profile, session_id) in [
            (row.id, "other", row.agent_session_id.as_str()),
            (row.id, row.agent_profile_id.as_str(), "other"),
            (
                row.id + 1000,
                row.agent_profile_id.as_str(),
                row.agent_session_id.as_str(),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(get_history(row_id, profile, session_id)?)
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], "saved_session_changed");
        }
        let response = app
            .clone()
            .oneshot(get_history(
                row.id,
                &row.agent_profile_id,
                &row.agent_session_id,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let page: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert!(page["records"].is_array());
        let export = |value: serde_json::Value| {
            request(Method::POST, "/api/history/export")
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(export(json!({"rowId":row.id}))?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        for (profile, session_id) in [
            ("other", row.agent_session_id.as_str()),
            (row.agent_profile_id.as_str(), "other"),
        ] {
            let response = app
                .clone()
                .oneshot(export(json!({"rowId":row.id,
                "agentProfileId":profile,"agentSessionId":session_id}))?)
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
        }
        for invalid in [
            json!({"target":target,"rowId":row.id}),
            json!({"target":target,"session":{"rowId":row.id}}),
            json!({"target":target,"session":{"rowId":row.id,"agentProfileId":"","agentSessionId":row.agent_session_id,"workspace":row.workspace}}),
            json!({"target":target,"session":session,"cwd":workspace}),
        ] {
            assert_eq!(
                app.clone().oneshot(post(invalid)?).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
        for selection in [
            json!({"rowId":row.id,"agentProfileId":"other","agentSessionId":row.agent_session_id,"workspace":row.workspace}),
            json!({"rowId":row.id,"agentProfileId":row.agent_profile_id,"agentSessionId":"other","workspace":row.workspace}),
            json!({"rowId":row.id,"agentProfileId":row.agent_profile_id,"agentSessionId":row.agent_session_id,"workspace":"/other"}),
            json!({"rowId":row.id + 1000,"agentProfileId":row.agent_profile_id,"agentSessionId":row.agent_session_id,"workspace":row.workspace}),
        ] {
            let response = app
                .clone()
                .oneshot(post(json!({"target":target,"session":selection}))?)
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], "saved_session_changed");
        }
        let db = rusqlite::Connection::open(temp.path().join("data").join(crate::store::DB_NAME))?;
        db.pragma_update(None, "foreign_keys", false)?;
        let workspace_id: Option<i64> = db.query_row(
            "SELECT workspace_id FROM sessions WHERE id=?1",
            [row.id],
            |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO agent_profiles(id,kind,executable) VALUES('replacement','copilot',NULL)",
            [],
        )?;
        db.execute("DELETE FROM sessions WHERE id=?1", [row.id])?;
        db.execute("INSERT INTO sessions(id,agent_profile_id,agent_session_id,workspace_id,metadata) VALUES(?1,'replacement',?2,?3,?4)",
            rusqlite::params![row.id,row.agent_session_id,workspace_id,row.metadata.to_string()])?;
        let response = app
            .clone()
            .oneshot(post(json!({"target":target,"session":session}))?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "saved_session_changed");
        let response = app
            .clone()
            .oneshot(export(json!({"rowId":row.id,
            "agentProfileId":row.agent_profile_id,"agentSessionId":row.agent_session_id}))?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let image_urls = [
            format!(
                "/api/media/legacy?rowId={}&agentProfileId={}&agentSessionId={}&position=1&pointer=%2Fdata&contentHash=invalid",
                row.id, row.agent_profile_id, row.agent_session_id
            ),
            #[cfg(unix)]
            format!(
                "/api/media?rowId={}&agentProfileId={}&agentSessionId={}&id=invalid",
                row.id, row.agent_profile_id, row.agent_session_id
            ),
        ];
        for url in image_urls {
            let response = app
                .clone()
                .oneshot(
                    request(Method::GET, &url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
        }
        let response = app
            .clone()
            .oneshot(get_history(
                row.id,
                &row.agent_profile_id,
                &row.agent_session_id,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "saved_session_changed");
        db.execute(
            "UPDATE sessions SET agent_profile_id=?1 WHERE id=?2",
            rusqlite::params![row.agent_profile_id, row.id],
        )?;
        drop(db);
        let response = app
            .clone()
            .oneshot(post(json!({"target":target,"session":session}))?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_http_operations_bind_target_and_operation_id() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env),
        );
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |path: &str, value: serde_json::Value| {
            request(Method::POST, path)
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };
        let unauthed = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/workspaces")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"path":workspace}).to_string()))?,
            )
            .await?;
        assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
        let preview = app
            .clone()
            .oneshot(post("/api/workspaces/preview", json!({"path":workspace}))?)
            .await?;
        assert_eq!(preview.status(), StatusCode::OK);
        let preview: serde_json::Value =
            serde_json::from_slice(&preview.into_body().collect().await?.to_bytes())?;
        let mut wrong = preview.clone();
        wrong["ino"] = json!("0");
        let refused = app
            .clone()
            .oneshot(post(
                "/api/workspaces",
                json!({"path":workspace,"confirmation":wrong}),
            )?)
            .await?;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        assert!(engine.workspaces()?.is_empty());
        let added = app
            .clone()
            .oneshot(post(
                "/api/workspaces",
                json!({"path":workspace,"confirmation":preview}),
            )?)
            .await?;
        assert_eq!(added.status(), StatusCode::OK);
        let missing_target = app
            .clone()
            .oneshot(post("/api/open", json!({"cwd":workspace}))?)
            .await?;
        assert_eq!(missing_target.status(), StatusCode::BAD_REQUEST);
        let unconfirmed_yolo = app
            .clone()
            .oneshot(post(
                "/api/open",
                json!({
                    "target":null,"cwd":workspace,"yoloRequested":true
                }),
            )?)
            .await?;
        assert_eq!(unconfirmed_yolo.status(), StatusCode::BAD_REQUEST);
        let stream = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(stream.status(), StatusCode::OK);
        let _body = stream.into_body();
        let opened = app
            .clone()
            .oneshot(post("/api/open", json!({"target":null,"cwd":workspace}))?)
            .await?;
        assert_eq!(opened.status(), StatusCode::OK);
        let target: serde_json::Value =
            serde_json::from_slice(&opened.into_body().collect().await?.to_bytes())?;
        let workspace_id = engine.workspaces()?[0].0;
        let discovery = json!({"target":target,"workspaceId":workspace_id,"cursor":null});
        let unauthed_discovery = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/agent/sessions/list")
                    .header("content-type", "application/json")
                    .body(Body::from(discovery.to_string()))?,
            )
            .await?;
        assert_eq!(unauthed_discovery.status(), StatusCode::UNAUTHORIZED);
        let listed = app
            .clone()
            .oneshot(post("/api/agent/sessions/list", discovery)?)
            .await?;
        assert_eq!(listed.status(), StatusCode::OK);
        let page: serde_json::Value =
            serde_json::from_slice(&listed.into_body().collect().await?.to_bytes())?;
        assert_eq!(page["sessions"][0]["imported"], true);
        let forged =
            json!({"target":target,"workspaceId":workspace_id,"token":uuid::Uuid::new_v4()});
        assert_eq!(
            app.clone()
                .oneshot(post("/api/agent/sessions/import", forged)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let stale = app
            .clone()
            .oneshot(post("/api/open", json!({"target":null,"cwd":workspace}))?)
            .await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let revision = engine.snapshot().await["active"]["configRevision"]
            .as_u64()
            .unwrap();
        let config =
            json!({"target":target,"configId":"model","value":"demo-gpt","revision":revision});
        let unauthed = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/config")
                    .header("content-type", "application/json")
                    .body(Body::from(config.to_string()))?,
            )
            .await?;
        assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
        let mut unsafe_config = config.clone();
        unsafe_config["configId"] = json!("allow_all");
        unsafe_config["value"] = json!("true");
        assert_eq!(
            app.clone()
                .oneshot(post("/api/config", unsafe_config)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(post("/api/config", config)?)
                .await?
                .status(),
            StatusCode::OK
        );
        let snapshot = engine.snapshot().await;
        let row_id = snapshot["active"]["rowId"].as_i64().unwrap();
        let watermark = snapshot["active"]["latestCursor"]["position"]
            .as_i64()
            .unwrap();
        let operation = uuid::Uuid::new_v4().to_string();
        let body = json!({"target":target,"text":"no-permission","operationId":operation});
        let first = app
            .clone()
            .oneshot(post("/api/prompt", body.clone())?)
            .await?;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        let first: serde_json::Value =
            serde_json::from_slice(&first.into_body().collect().await?.to_bytes())?;
        assert_eq!(first["alreadyRecorded"], false);
        let again = app.clone().oneshot(post("/api/prompt", body)?).await?;
        assert_eq!(again.status(), StatusCode::ACCEPTED);
        let again: serde_json::Value =
            serde_json::from_slice(&again.into_body().collect().await?.to_bytes())?;
        assert_eq!(again["alreadyRecorded"], true);
        assert_eq!(again["turnId"], first["turnId"]);
        let profile = snapshot["active"]["agentProfileId"].as_str().unwrap();
        let session_id = target["sessionId"].as_str().unwrap();
        let url = format!(
            "/api/history?rowId={row_id}&agentProfileId={profile}&agentSessionId={session_id}&throughSource=event&throughPosition={watermark}"
        );
        let response = app
            .oneshot(
                request(Method::GET, &url)
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let history: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert!(
            history["records"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["payload"]["type"] != "user")
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn disconnected_http_request_does_not_strand_agent_operations() -> anyhow::Result<()> {
        async fn wait_phase(engine: &SessionEngine, phase: &str) -> anyhow::Result<()> {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if engine.snapshot().await["phase"] == phase {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            Ok(())
        }

        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace_id = store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![
                    ("FAKE_INITIALIZE_DELAY_MS".into(), "300".into()),
                    ("FAKE_LIST_DELAY_MS".into(), "300".into()),
                    ("FAKE_CONFIG_DELAY_MS".into(), "300".into()),
                ]),
        );
        let _subscription = engine.subscribe().await;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |path: &str, value: serde_json::Value| {
            request(Method::POST, path)
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };

        let opened = tokio::spawn(
            app.clone()
                .oneshot(post("/api/open", json!({"target":null,"cwd":workspace}))?),
        );
        wait_phase(&engine, "loading").await?;
        opened.abort();
        wait_phase(&engine, "idle").await?;
        let snapshot = engine.snapshot().await;
        let target = json!({"sessionId":snapshot["active"]["sessionId"],"epoch":snapshot["active"]["epoch"]});

        let listing = tokio::spawn(app.clone().oneshot(post(
            "/api/agent/sessions/list",
            json!({"target":target,"workspaceId":workspace_id}),
        )?));
        wait_phase(&engine, "listing").await?;
        listing.abort();
        wait_phase(&engine, "idle").await?;

        let revision = engine.snapshot().await["active"]["configRevision"]
            .as_u64()
            .unwrap();
        let configuring = tokio::spawn(app.clone().oneshot(post(
            "/api/config",
            json!({"target":target,"configId":"model","value":"demo-gpt","revision":revision}),
        )?));
        wait_phase(&engine, "configuring").await?;
        configuring.abort();
        wait_phase(&engine, "idle").await?;
        let snapshot = engine.snapshot().await;
        let model = snapshot["active"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "model")
            .unwrap();
        assert_eq!(model["currentValue"], "demo-gpt");
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn agent_deletion_requires_auth_and_survives_http_disconnect() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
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
                .with_environment(vec![
                    (
                        "FAKE_SESSION_FILE".into(),
                        temp.path().join("fake.json").into_os_string(),
                    ),
                    ("FAKE_DELETE_DELAY_MS".into(), "300".into()),
                ]),
        );
        let _subscription = engine.subscribe().await;
        let first = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let row = engine
            .sessions()?
            .into_iter()
            .find(|row| row.agent_session_id == first["sessionId"].as_str().unwrap())
            .unwrap();
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let body = json!({"target":target,"session":{"rowId":row.id,"agentProfileId":row.agent_profile_id,
            "agentSessionId":row.agent_session_id,"confirmSessionId":row.agent_session_id}});
        let post = |value: serde_json::Value, authenticated: bool| {
            let builder = request(Method::POST, "/api/agent/sessions/delete")
                .header("content-type", "application/json");
            let builder = if authenticated {
                builder.header("x-copilot-local-token", &token)
            } else {
                builder
            };
            builder.body(Body::from(value.to_string()))
        };
        assert_eq!(
            app.clone()
                .oneshot(post(body.clone(), false)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let mut wrong = body.clone();
        wrong["session"]["confirmSessionId"] = json!("different");
        assert_eq!(
            app.clone().oneshot(post(wrong, true)?).await?.status(),
            StatusCode::CONFLICT
        );
        assert!(
            engine
                .sessions()?
                .into_iter()
                .find(|entry| entry.id == row.id)
                .unwrap()
                .metadata
                .get("_acpLocalAgentDeletion")
                .is_none()
        );
        let request = tokio::spawn(app.oneshot(post(body, true)?));
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.snapshot().await["phase"] != "deleting" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        request.abort();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let result = engine
                    .sessions()
                    .unwrap()
                    .into_iter()
                    .find(|entry| entry.id == row.id)
                    .unwrap();
                if result.metadata["_acpLocalAgentDeletion"]["status"] == "removed_from_list" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(engine.snapshot().await["phase"], "idle");
        engine.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn images_are_capability_checked_stored_and_served_only_for_the_session()
    -> anyhow::Result<()> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==";
        let temp = tempfile::tempdir()?;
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
                .with_removed_environment(remove_env),
        );
        let _subscription = engine.subscribe().await;
        let target = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let active = engine.snapshot().await["active"].clone();
        let row = active["rowId"].as_i64().unwrap();
        let profile = active["agentProfileId"].as_str().unwrap();
        let session_id = active["sessionId"].as_str().unwrap();
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let stream = app
            .clone()
            .oneshot(
                request(Method::GET, "/api/events")
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        let mut event_body = stream.into_body();
        assert!(event_body.frame().await.is_some());
        let post = |body: serde_json::Value| {
            request(Method::POST, "/api/prompt")
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(body.to_string()))
        };
        let operation = uuid::Uuid::new_v4().to_string();
        let prompt = json!({"target":target,"operationId":operation,"text":"no-permission",
            "images":[{"mimeType":"image/png","data":PNG}]});
        assert_eq!(
            app.clone().oneshot(post(prompt.clone())?).await?.status(),
            StatusCode::ACCEPTED
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if engine.snapshot().await["phase"] == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let streamed = tokio::time::timeout(Duration::from_secs(5), async {
            let mut output = String::new();
            loop {
                let frame = event_body.frame().await.context("event stream ended")??;
                if let Ok(bytes) = frame.into_data() {
                    output.push_str(std::str::from_utf8(&bytes)?);
                    if output.contains("turn_end") {
                        break;
                    }
                }
            }
            Ok::<_, anyhow::Error>(output)
        })
        .await??;
        assert!(!streamed.contains(PNG));
        let history = app
            .clone()
            .oneshot(
                request(Method::GET, &format!("/api/history?rowId={row}&agentProfileId={profile}&agentSessionId={session_id}"))
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        let history: serde_json::Value =
            serde_json::from_slice(&history.into_body().collect().await?.to_bytes())?;
        assert!(!history.to_string().contains(PNG));
        let entries = history["records"].as_array().unwrap();
        let user = entries
            .iter()
            .find(|entry| entry["payload"]["type"] == "user")
            .unwrap();
        let asset = user["payload"]["data"]["images"][0]["assetId"]
            .as_str()
            .unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry["payload"]["data"]["content"]["assetId"] == asset)
        );
        let media_url = format!(
            "/api/media?rowId={row}&agentProfileId={profile}&agentSessionId={session_id}&id={asset}"
        );
        for (url, status) in [
            (
                format!("/api/media?rowId={row}&id={asset}"),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!(
                    "/api/media?rowId={row}&agentProfileId=other&agentSessionId={session_id}&id={asset}"
                ),
                StatusCode::CONFLICT,
            ),
            (
                format!(
                    "/api/media?rowId={row}&agentProfileId={profile}&agentSessionId=other&id={asset}"
                ),
                StatusCode::CONFLICT,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(Method::GET, &url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
        }
        assert_eq!(
            app.clone()
                .oneshot(request(Method::GET, &media_url).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app
            .clone()
            .oneshot(
                request(Method::GET, &media_url)
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(
            response.into_body().collect().await?.to_bytes().as_ref(),
            STANDARD.decode(PNG)?
        );
        let mut held_images = Vec::new();
        for _ in 0..4 {
            let response = app
                .clone()
                .oneshot(
                    request(Method::GET, &media_url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            held_images.push(response);
        }
        assert_eq!(
            app.clone()
                .oneshot(
                    request(Method::GET, &media_url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?
                )
                .await?
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(held_images);
        let wrong_url = format!(
            "/api/media?rowId={}&agentProfileId={profile}&agentSessionId={session_id}&id={asset}",
            row + 999
        );
        assert_eq!(
            app.clone()
                .oneshot(
                    request(Method::GET, &wrong_url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?
                )
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let again = app.clone().oneshot(post(prompt)?).await?;
        let again: serde_json::Value =
            serde_json::from_slice(&again.into_body().collect().await?.to_bytes())?;
        assert_eq!(again["alreadyRecorded"], true);

        // Exercise the route-specific body limit with a bounded synthetic
        // image block larger than the default JSON limit.
        let mut large = b"\x89PNG\r\n\x1a\n".to_vec();
        large.resize(400 * 1024, 0);
        let large_body = json!({"target":target,"operationId":uuid::Uuid::new_v4(),"text":"no-permission",
            "images":[{"mimeType":"image/png","data":STANDARD.encode(&large)}]});
        assert_eq!(
            app.clone().oneshot(post(large_body)?).await?.status(),
            StatusCode::ACCEPTED
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.snapshot().await["phase"] != "idle" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;

        let image_only = json!({"target":target,"operationId":uuid::Uuid::new_v4(),"text":"",
            "images":[{"mimeType":"image/png","data":PNG}]});
        assert_eq!(
            app.clone().oneshot(post(image_only)?).await?.status(),
            StatusCode::ACCEPTED
        );
        let permission = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = engine.snapshot().await;
                if let Some(id) = state["permissions"][0]["id"].as_str() {
                    break id.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        engine
            .answer_permission(
                target["sessionId"].as_str().unwrap(),
                target["epoch"].as_str().unwrap(),
                &permission,
                None,
            )
            .await?;
        engine.shutdown().await?;

        let store = Store::open(&temp.path().join("without-images"))?;
        store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let unsupported = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env)
                .with_environment(vec![("FAKE_IMAGE_SUPPORT".into(), "0".into())]),
        );
        let _subscription = unsupported.subscribe().await;
        let target = unsupported
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let active = unsupported.snapshot().await["active"].clone();
        let row = active["rowId"].as_i64().unwrap();
        let before = unsupported
            .history_page(row, None, None, 100)?
            .records
            .len();
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, unsupported.clone(), 4317);
        let body = json!({"target":target,"operationId":uuid::Uuid::new_v4(),"text":"text",
            "images":[{"mimeType":"image/png","data":PNG}]});
        let response = app
            .oneshot(
                request(Method::POST, "/api/prompt")
                    .header("content-type", "application/json")
                    .header("x-copilot-local-token", &token)
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "agent_images_not_advertised");
        assert_eq!(unsupported.snapshot().await["phase"], "idle");
        assert_eq!(
            unsupported
                .history_page(row, None, None, 100)?
                .records
                .len(),
            before
        );
        unsupported.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inline_legacy_images_require_auth_and_the_correct_session() -> anyhow::Result<()> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("legacy");
        let project = temp.path().join("project");
        std::fs::create_dir(&project)?;
        let index = json!({"version":1,"workspaces":[project],"sessions":[
            {"sessionId":"one","cwd":project},{"sessionId":"two","cwd":project}]});
        let bytes = b"\x89PNG\r\n\x1a\nlegacy-test";
        let event = json!({"type":"user","data":{"images":[{"mimeType":"image/png","data":STANDARD.encode(bytes)}]}});
        drop(Store::open(&data)?);
        crate::migrated_store_fixture::seed(
            &rusqlite::Connection::open(data.join(crate::store::DB_NAME))?,
            &index,
            &[("one", &format!("{event}\n"))],
        )?;
        let store = Store::open(&data)?;
        let sessions = store.list_sessions()?;
        let one_session = sessions
            .iter()
            .find(|row| row.agent_session_id == "one")
            .unwrap();
        let one = one_session.id;
        let profile = &one_session.agent_profile_id;
        let session_id = &one_session.agent_session_id;
        let two = sessions
            .iter()
            .find(|row| row.agent_session_id == "two")
            .unwrap()
            .id;
        let engine = Arc::new(SessionEngine::new(store, OsString::from("unused"), vec![]));
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine, 4317);
        let history = app
            .clone()
            .oneshot(
                request(Method::GET, &format!("/api/history?rowId={one}&agentProfileId={profile}&agentSessionId={session_id}"))
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        let history: serde_json::Value =
            serde_json::from_slice(&history.into_body().collect().await?.to_bytes())?;
        let reference = &history["records"][0]["payload"]["data"]["images"][0]["legacyImage"];
        let position = reference["position"].as_i64().unwrap();
        let pointer = reference["pointer"].as_str().unwrap();
        let content_hash = reference["contentHash"].as_str().unwrap();
        assert!(!history.to_string().contains(&STANDARD.encode(bytes)));
        let url = format!(
            "/api/media/legacy?rowId={one}&agentProfileId={profile}&agentSessionId={session_id}&position={position}&pointer={pointer}&contentHash={content_hash}"
        );
        for (url, status) in [
            (
                format!(
                    "/api/media/legacy?rowId={one}&position={position}&pointer={pointer}&contentHash={content_hash}"
                ),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!(
                    "/api/media/legacy?rowId={one}&agentProfileId=other&agentSessionId={session_id}&position={position}&pointer={pointer}&contentHash={content_hash}"
                ),
                StatusCode::CONFLICT,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    request(Method::GET, &url)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
        }
        assert_eq!(
            app.clone()
                .oneshot(request(Method::GET, &url).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let wrong = format!(
            "/api/media/legacy?rowId={two}&agentProfileId={profile}&agentSessionId=two&position={position}&pointer={pointer}&contentHash={content_hash}"
        );
        assert_eq!(
            app.clone()
                .oneshot(
                    request(Method::GET, &wrong)
                        .header("x-copilot-local-token", &token)
                        .body(Body::empty())?
                )
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        let response = app
            .oneshot(
                request(Method::GET, &url)
                    .header("x-copilot-local-token", &token)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.into_body().collect().await?.to_bytes().as_ref(),
            bytes
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn file_and_draft_api_is_authenticated_and_revision_checked() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        std::fs::write(workspace.join("file.txt"), "before\n")?;
        let store = Store::open(&temp.path().join("data"))?;
        let workspace_id = store.add_workspace(&workspace)?;
        let script = std::env::current_dir()?.join("test/fake-copilot.mjs");
        let remove_env = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("FAKE_"))
            .collect();
        let engine = Arc::new(
            SessionEngine::new(store, OsString::from("node"), vec![script.into_os_string()])
                .with_removed_environment(remove_env),
        );
        let _subscription = engine.subscribe().await;
        let opened = engine
            .open_new(&workspace, CopilotLaunch::default())
            .await?;
        let auth = Arc::new(Authentication::default());
        let now = Instant::now();
        let token = auth.issue_session("127.0.0.1:4317", now)?;
        let app = application_router(auth, engine.clone(), 4317);
        let post = |path: &str, value: serde_json::Value| {
            request(Method::POST, path)
                .header("content-type", "application/json")
                .header("x-copilot-local-token", &token)
                .body(Body::from(value.to_string()))
        };
        let file = json!({"target":opened,"workspaceId":workspace_id,"path":"file.txt"});
        let listing = json!({"target":opened,"workspaceId":workspace_id,"after":null,"limit":1});
        assert_eq!(
            app.clone()
                .oneshot(
                    request(Method::POST, "/api/drafts/list")
                        .header("content-type", "application/json")
                        .body(Body::from(listing.to_string()))?,
                )
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let unauthorized = app
            .clone()
            .oneshot(
                request(Method::POST, "/api/files/read")
                    .header("content-type", "application/json")
                    .body(Body::from(file.to_string()))?,
            )
            .await?;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            app.clone()
                .oneshot(
                    request(Method::POST, "/api/files/state")
                        .header("content-type", "application/json")
                        .body(Body::from(file.to_string()))?,
                )
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        std::os::unix::fs::symlink("file.txt", workspace.join("link.txt"))?;
        for (path, expected) in [
            ("file.txt", "regular"),
            ("new.txt", "missing"),
            ("link.txt", "unsupported"),
        ] {
            let value = json!({"target":opened,"workspaceId":workspace_id,"path":path});
            let response = app
                .clone()
                .oneshot(post("/api/files/state", value)?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["state"], expected);
        }
        for value in [
            json!({"target":opened,"workspaceId":workspace_id,"path":"../outside"}),
            json!({"target":opened,"workspaceId":workspace_id,"path":"link.txt/child"}),
            json!({"target":opened,"workspaceId":workspace_id + 10000,"path":"new.txt"}),
            json!({"target":{"sessionId":opened["sessionId"],"epoch":"stale"},"workspaceId":workspace_id,"path":"new.txt"}),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post("/api/files/state", value)?)
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
        }
        let response = app
            .clone()
            .oneshot(post("/api/files/read", file.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let read: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(read["text"], "before\n");
        let file_limit = crate::file_limits::MAX_FILE_BYTES as usize;
        for (path, size) in [
            ("at-limit.txt", file_limit),
            ("over-limit.txt", file_limit + 1),
        ] {
            std::fs::write(workspace.join(path), vec![b'a'; size])?;
        }
        let at_limit = app
            .clone()
            .oneshot(post(
                "/api/files/read",
                json!({"target":opened,"workspaceId":workspace_id,"path":"at-limit.txt"}),
            )?)
            .await?;
        assert_eq!(at_limit.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&at_limit.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["bytes"], file_limit);
        let over_limit = app
            .clone()
            .oneshot(post(
                "/api/files/read",
                json!({"target":opened,"workspaceId":workspace_id,"path":"over-limit.txt"}),
            )?)
            .await?;
        assert_eq!(over_limit.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&over_limit.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            body,
            json!({"error":"読み取り上限（1 MiB）を超えています。別のテキストファイルを選んでください。",
                "details":{"kind":"file_size_limit"}})
        );
        std::os::unix::fs::symlink("over-limit.txt", workspace.join("over-limit-link.txt"))?;
        let link = app
            .clone()
            .oneshot(post(
                "/api/files/read",
                json!({"target":opened,"workspaceId":workspace_id,"path":"over-limit-link.txt"}),
            )?)
            .await?;
        let body: serde_json::Value =
            serde_json::from_slice(&link.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["details"]["kind"], "operation_failed");
        for path in ["absent.txt", "absent-dir/file.txt"] {
            let response = app
                .clone()
                .oneshot(post(
                    "/api/files/read",
                    json!({"target":opened,"workspaceId":workspace_id,"path":path}),
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            assert_eq!(body["details"]["kind"], "file_missing");
            assert!(!body.to_string().contains(path));
        }
        {
            use std::os::unix::fs::PermissionsExt;
            let denied_path = workspace.join("denied.txt");
            std::fs::write(&denied_path, "private")?;
            std::fs::set_permissions(&denied_path, std::fs::Permissions::from_mode(0o000))?;
            let denied = std::fs::File::open(&denied_path)
                .err()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
            let response =
                if denied {
                    Some(app.clone().oneshot(post(
                    "/api/files/read",
                    json!({"target":opened,"workspaceId":workspace_id,"path":"denied.txt"}),
                )?).await)
                } else {
                    None
                };
            std::fs::set_permissions(&denied_path, std::fs::Permissions::from_mode(0o600))?;
            if let Some(response) = response {
                let response = response?;
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                let body: serde_json::Value =
                    serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
                assert_eq!(body["details"]["kind"], "file_access_denied");
                assert!(!body.to_string().contains("denied.txt"));
            } else {
                eprintln!(
                    "permission-denial route check skipped: file is readable despite mode 000"
                );
            }
        }
        let version = read["version"].as_str().unwrap();
        let large = json!({"target":opened,"workspaceId":workspace_id,"path":"file.txt",
            "text":"x".repeat(300 * 1024),"baseVersion":version,"expectedRevision":null});
        let response = app
            .clone()
            .oneshot(post("/api/drafts/write", large)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let second = json!({"target":opened,"workspaceId":workspace_id,"path":"file.txt",
            "text":"after\n","baseVersion":version,"expectedRevision":1});
        let response = app
            .clone()
            .oneshot(post("/api/drafts/write", second)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let stale =
            json!({"target":opened,"workspaceId":workspace_id,"path":"file.txt","revision":1});
        let response = app.clone().oneshot(post("/api/files/save", stale)?).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            std::fs::read_to_string(workspace.join("file.txt"))?,
            "before\n"
        );
        let current =
            json!({"target":opened,"workspaceId":workspace_id,"path":"file.txt","revision":2});
        let response = app
            .clone()
            .oneshot(post("/api/files/save", current)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(workspace.join("file.txt"))?,
            "after\n"
        );
        let response = app
            .clone()
            .oneshot(post("/api/drafts/read", file.clone())?)
            .await?;
        let retained: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(retained["draft"]["text"], "after\n");
        let response = app
            .clone()
            .oneshot(post("/api/drafts/list", listing.clone())?)
            .await?;
        let page: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            page,
            json!({"entries":[{"path":"file.txt","revision":2}],"nextAfter":null})
        );
        for invalid in [
            json!({"target":{"sessionId":opened["sessionId"],"epoch":"stale"},"workspaceId":workspace_id,"after":null}),
            json!({"target":opened,"workspaceId":workspace_id + 10000,"after":null}),
            json!({"target":opened,"workspaceId":workspace_id,"after":"../bad"}),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post("/api/drafts/list", invalid)?)
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
        }
        let response = app
            .clone()
            .oneshot(post("/api/files/read", file.clone())?)
            .await?;
        let saved: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        let operation = uuid::Uuid::new_v4();
        let mut prompt = json!({"target":opened,"operationId":operation,"text":"reference-check","confirmedBranch":null,
            "references":[{"workspaceId":workspace_id,"path":"file.txt","version":saved["version"]}]});
        std::fs::write(workspace.join("file.txt"), "changed again\n")?;
        let response = app
            .clone()
            .oneshot(post("/api/prompt", prompt.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let error: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(error["details"]["kind"], "reference_changed");
        let response = app.clone().oneshot(post("/api/files/read", file)?).await?;
        let latest: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        prompt["references"][0]["version"] = latest["version"].clone();

        let removed_name = "removed.txt";
        let removed_path = workspace.join(removed_name);
        std::fs::write(&removed_path, "selected before deletion\n")?;
        let response = app
            .clone()
            .oneshot(post(
                "/api/files/read",
                json!({"target":opened,"workspaceId":workspace_id,"path":removed_name}),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let selected: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        let mut with_removed_reference = prompt.clone();
        with_removed_reference["references"].as_array_mut().unwrap().push(
            json!({"workspaceId":workspace_id,"path":removed_name,"version":selected["version"]}),
        );
        std::fs::remove_file(&removed_path)?;
        let before = engine.snapshot().await["active"]["latestCursor"].clone();
        let response = app
            .clone()
            .oneshot(post("/api/prompt", with_removed_reference)?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let error: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            error["details"],
            json!({"kind":"reference_changed","path":removed_name})
        );
        let state = engine.snapshot().await;
        assert_eq!(state["active"]["latestCursor"], before);
        assert_eq!(state["phase"], "idle");

        let response = app.oneshot(post("/api/prompt", prompt)?).await?;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let sent: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(sent["alreadyRecorded"], false);
        engine.shutdown().await?;
        Ok(())
    }
}
