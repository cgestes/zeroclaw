//! `/api/spaces`: offline-first clients read and edit the folders declared as
//! `[spaces.<id>]`, backed by git (see the `zeroclaw-spaces` crate).
//!
//! Every route requires the same bearer as the rest of the API. A client
//! keeps its own copy and an outbox: it sends each edit with the commit it
//! started from and a unique `change_id`, and catches up with `changes`.

use std::convert::Infallible;

use axum::{
    Json,
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use zeroclaw_runtime::spaces_sync::{ConfiguredSpace, commit_from_frame};
use zeroclaw_spaces::{Author, CommitRequest, Edit, Error as SpaceError, Space};

use super::AppState;
use super::api::require_auth;
use super::api_config;
use super::principal_gate::{ConfigWriteSet, RequestPrincipal, authorize_config_write};
use zeroclaw_api::grants::Verb;

/// Largest commit body: a handful of documents and attachments.
pub const COMMIT_BODY_CEILING_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct SpaceInfo {
    pub id: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_agent: Option<String>,
    pub title: String,
    pub enabled: bool,
    /// Current commit; `None` when the folder is not in a git repository.
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListSpacesQuery {
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreateSpaceBody {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Agent alias that owns the space (defaults to `id`; created isolated if missing).
    #[serde(default)]
    pub agent: Option<String>,
    /// Read-only review agent alias (defaults to `scribe-<id>`; pass `""` to disable).
    #[serde(default)]
    pub review_agent: Option<String>,
    /// Folder relative to the owning agent's workspace (defaults to `"."`).
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSpaceBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub review_agent: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct FileQuery {
    pub path: String,
    #[serde(default)]
    pub at: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ChangesQuery {
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct HistoryQuery {
    pub path: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct CommitBody {
    pub change_id: String,
    #[serde(default)]
    pub base: Option<String>,
    /// Shown as the git author, e.g. `Margin (MacBook)`.
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    pub changes: Vec<ChangeBody>,
}

#[derive(Debug, Deserialize)]
pub struct ChangeBody {
    pub path: String,
    /// UTF-8 text.
    #[serde(default)]
    pub content: Option<String>,
    /// Bytes, base64 (standard alphabet).
    #[serde(default)]
    pub content_b64: Option<String>,
    #[serde(default)]
    pub delete: bool,
}

fn error_response(e: &SpaceError) -> Response {
    let status = match e {
        SpaceError::InvalidPath(_) | SpaceError::InvalidChangeId(_) | SpaceError::Invalid(_) => {
            StatusCode::BAD_REQUEST
        }
        SpaceError::Absent { .. } => StatusCode::NOT_FOUND,
        // Not "no such file": a client must never take these for a free path.
        SpaceError::UnknownCommit(_) | SpaceError::NotAFile { .. } => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        SpaceError::DiskFull { .. } => StatusCode::INSUFFICIENT_STORAGE,
        SpaceError::Busy(_) => StatusCode::SERVICE_UNAVAILABLE,
        SpaceError::NotARepo(_) => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(json!({"error": e.to_string()})),
            "spaces: request failed"
        );
    }
    let mut response = (status, Json(json!({ "error": e.to_string() }))).into_response();
    if let SpaceError::Absent { commit, .. } = e
        && let Err(e) = insert_commit(&mut response, commit)
    {
        return error_response(&e);
    }
    response
}

fn not_declared(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": format!("no space '{id}'") })),
    )
        .into_response()
}

/// Run blocking engine work off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, SpaceError> + Send + 'static,
) -> Result<T, SpaceError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| SpaceError::Invalid(format!("worker stopped: {e}")))?
}

/// Resolve space `id` from the live config and open it, with its commits
/// announced on the daemon event bus; any failure is the response.
async fn open_space(state: &AppState, id: &str) -> Result<Space, Box<Response>> {
    let configured = ConfiguredSpace::resolve(&state.config.read(), id)
        .ok_or_else(|| Box::new(not_declared(id)))?;
    let events = state.event_tx.clone();
    blocking(move || configured.open(&events))
        .await
        .map_err(|e| Box::new(error_response(&e)))
}

/// Authenticate, then [`open_space`].
async fn open(state: &AppState, headers: &HeaderMap, id: &str) -> Result<Space, Box<Response>> {
    require_auth(state, headers).map_err(|e| Box::new(e.into_response()))?;
    open_space(state, id).await
}

/// Space IDs must be lowercase slugs (1..=64 chars of `[a-z0-9_-]`, starting
/// with ASCII alphanumeric) so they are safe as config keys, URL segments, and
/// directory names across platforms.
fn is_valid_space_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn validate_agent_alias(alias: &str, field: &str) -> Result<(), Box<Response>> {
    if !is_valid_space_id(alias) || alias == "default" {
        return Err(Box::new(bad_request(format!("invalid {field} alias '{alias}'"))));
    }
    Ok(())
}

fn bad_request(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg.into() }))).into_response()
}

fn conflict(msg: impl Into<String>) -> Response {
    (StatusCode::CONFLICT, Json(json!({ "error": msg.into() }))).into_response()
}

async fn begin_commit(
    state: &AppState,
) -> Result<zeroclaw_runtime::live_config_authority::ConfigCommit, Box<Response>> {
    state.begin_config_commit().await.map_err(|e| {
        Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": format!("config commit unavailable: {e}") })),
            )
                .into_response(),
        )
    })
}

fn space_info_from(
    id: &str,
    space: &zeroclaw_config::schema::SpaceConfig,
    head: Option<String>,
    error: Option<String>,
) -> SpaceInfo {
    SpaceInfo {
        id: id.to_string(),
        agent: space.agent.clone(),
        review_agent: (!space.review_agent.is_empty()).then(|| space.review_agent.clone()),
        title: if space.title.is_empty() {
            id.to_string()
        } else {
            space.title.clone()
        },
        enabled: space.enabled,
        head,
        error,
    }
}

/// Build an isolated agent template inheriting only provider/profile settings
/// from an existing enabled agent (zero channels, zero cron jobs, zero bundles).
fn isolated_agent_template(
    config: &zeroclaw_config::schema::Config,
) -> zeroclaw_config::schema::AliasedAgentConfig {
    let mut cfg = zeroclaw_config::schema::AliasedAgentConfig::default();
    if let Some(donor) = config.agents.values().find(|a| a.enabled) {
        cfg.model_provider = donor.model_provider.clone();
        cfg.runtime_profile = donor.runtime_profile.clone();
        cfg.risk_profile = donor.risk_profile.clone();
    }
    cfg
}

/// `GET /api/spaces?include_archived=false`
pub async fn handle_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListSpacesQuery>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    // Each declared space, with where to read its head once the config
    // read guard is released.
    let mut declared: Vec<(SpaceInfo, Option<ConfiguredSpace>)> = {
        let config = state.config.read();
        config
            .spaces
            .iter()
            .filter(|(_, s)| q.include_archived || s.enabled)
            .map(|(id, s)| {
                let info = space_info_from(id, s, None, None);
                let resolved = s.enabled.then(|| ConfiguredSpace::resolve(&config, id)).flatten();
                (info, resolved)
            })
            .collect()
    };
    declared.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    let mut out = Vec::with_capacity(declared.len());
    for (mut info, configured) in declared {
        if !info.enabled {
            out.push(info);
            continue;
        }
        let head = match configured {
            Some(configured) => {
                let events = state.event_tx.clone();
                blocking(move || configured.open(&events)?.head()).await
            }
            None => Err(SpaceError::Invalid(
                "space needs `agent` and a `path` inside its workspace".into(),
            )),
        };
        match head {
            Ok(h) => info.head = Some(h),
            Err(e) => info.error = Some(e.to_string()),
        }
        out.push(info);
    }
    Json(out).into_response()
}

/// `POST /api/spaces`: create a new isolated space, scaffold its git repo and
/// dedicated agent(s), and publish the updated config live.
pub async fn handle_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: RequestPrincipal,
    Json(body): Json<CreateSpaceBody>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let id = body.id.trim().to_string();
    if !is_valid_space_id(&id) {
        return bad_request("invalid space id: use 1-64 lowercase letters, digits, '-' or '_'");
    }
    let title = body
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.clone());
    let agent = body
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.clone());
    if let Err(resp) = validate_agent_alias(&agent, "agent") {
        return *resp;
    }
    let review_agent = match body.review_agent.as_deref() {
        Some(raw) => raw.trim().to_string(),
        None => format!("scribe-{id}"),
    };
    if !review_agent.is_empty()
        && let Err(resp) = validate_agent_alias(&review_agent, "review_agent")
    {
        return *resp;
    }
    let path = body
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".")
        .to_string();

    let cfg_guard = match begin_commit(&state).await {
        Ok(commit) => commit,
        Err(resp) => return *resp,
    };
    let before = state.config.read().clone();
    let mut working = cfg_guard.current_config();
    if working.spaces.contains_key(&id) {
        return conflict(format!("space '{id}' already exists"));
    }

    let mut reservations = Vec::new();
    let mut created_paths = vec![format!("spaces.{id}")];

    if !working.agents.contains_key(&agent) {
        match state.agent_lifecycle.reserve_config_mutation(agent.clone()) {
            Ok(res) => reservations.push(res),
            Err(e) => return conflict(format!("agent '{agent}' busy: {e}")),
        }
        let template = isolated_agent_template(&working);
        working.agents.insert(agent.clone(), template);
        let key = format!("agents.{agent}");
        working.mark_dirty(&key);
        created_paths.push(key);
    }

    if !review_agent.is_empty() && !working.agents.contains_key(&review_agent) {
        match state
            .agent_lifecycle
            .reserve_config_mutation(review_agent.clone())
        {
            Ok(res) => reservations.push(res),
            Err(e) => return conflict(format!("review_agent '{review_agent}' busy: {e}")),
        }
        let mut template = isolated_agent_template(&working);
        template.workspace.path = Some(working.agent_workspace_dir(&agent));
        working.agents.insert(review_agent.clone(), template);
        let key = format!("agents.{review_agent}");
        working.mark_dirty(&key);
        created_paths.push(key);
    }

    let space_cfg = zeroclaw_config::schema::SpaceConfig {
        enabled: true,
        agent: agent.clone(),
        review_agent,
        path,
        title: title.clone(),
    };
    working.spaces.insert(id.clone(), space_cfg.clone());
    working.mark_dirty(&format!("spaces.{id}"));

    let Some(dir) = working.space_dir(&id) else {
        return bad_request("invalid space path: must stay inside the agent workspace");
    };

    let mut write_set = ConfigWriteSet::by_effect(
        &before,
        &working,
        working.dirty_paths.iter().map(String::as_str),
    );
    for created_path in created_paths {
        write_set = write_set.with(created_path, Verb::Create);
    }
    let authorization = match authorize_config_write(&principal, write_set, &cfg_guard) {
        Ok(auth) => auth,
        Err(denied) => return denied.into_response(),
    };

    let init_title = title.clone();
    let init_author = Author::agent(&agent);
    let head = match blocking(move || zeroclaw_spaces::init_space(&dir, &init_title, &init_author))
        .await
    {
        Ok(h) => h,
        Err(e) => return error_response(&e),
    };

    if let Err(resp) = api_config::persist_and_swap_retaining(
        &state,
        authorization,
        working,
        cfg_guard,
        reservations,
        Vec::new(),
    )
    .await
    {
        return resp;
    }

    (
        StatusCode::CREATED,
        Json(space_info_from(&id, &space_cfg, Some(head), None)),
    )
        .into_response()
}

/// `PATCH /api/spaces/{id}`: update title, review_agent, or archive/restore (`enabled`).
pub async fn handle_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: RequestPrincipal,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<UpdateSpaceBody>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let cfg_guard = match begin_commit(&state).await {
        Ok(commit) => commit,
        Err(resp) => return *resp,
    };
    let before = state.config.read().clone();
    let mut working = cfg_guard.current_config();
    let Some(space) = working.spaces.get_mut(&id) else {
        return not_declared(&id);
    };
    if let Some(title) = body.title {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return bad_request("title cannot be empty");
        }
        space.title = trimmed.to_string();
    }
    if let Some(review_agent) = body.review_agent {
        let trimmed = review_agent.trim();
        if !trimmed.is_empty()
            && let Err(resp) = validate_agent_alias(trimmed, "review_agent")
        {
            return *resp;
        }
        space.review_agent = trimmed.to_string();
    }
    if let Some(enabled) = body.enabled {
        space.enabled = enabled;
    }
    let snapshot = space.clone();
    working.mark_dirty(&format!("spaces.{id}"));

    let authorization = match authorize_config_write(
        &principal,
        ConfigWriteSet::by_effect(
            &before,
            &working,
            working.dirty_paths.iter().map(String::as_str),
        )
        .with(format!("spaces.{id}"), Verb::Update),
        &cfg_guard,
    ) {
        Ok(auth) => auth,
        Err(denied) => return denied.into_response(),
    };

    let resolved = snapshot
        .enabled
        .then(|| ConfiguredSpace::resolve(&working, &id))
        .flatten();

    if let Err(resp) = api_config::persist_and_swap(&state, authorization, working, cfg_guard).await
    {
        return resp;
    }

    let (head, error) = match resolved {
        Some(configured) => {
            let events = state.event_tx.clone();
            match blocking(move || configured.open(&events)?.head()).await {
                Ok(h) => (Some(h), None),
                Err(e) => (None, Some(e.to_string())),
            }
        }
        None => (None, None),
    };

    Json(space_info_from(&id, &snapshot, head, error)).into_response()
}

/// `DELETE /api/spaces/{id}`: archive (disable) a space without deleting its git repository.
pub async fn handle_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: RequestPrincipal,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let cfg_guard = match begin_commit(&state).await {
        Ok(commit) => commit,
        Err(resp) => return *resp,
    };
    let before = state.config.read().clone();
    let mut working = cfg_guard.current_config();
    let Some(space) = working.spaces.get_mut(&id) else {
        return not_declared(&id);
    };
    space.enabled = false;
    working.mark_dirty(&format!("spaces.{id}"));

    let authorization = match authorize_config_write(
        &principal,
        ConfigWriteSet::by_effect(
            &before,
            &working,
            working.dirty_paths.iter().map(String::as_str),
        )
        .with(format!("spaces.{id}"), Verb::Delete),
        &cfg_guard,
    ) {
        Ok(auth) => auth,
        Err(denied) => return denied.into_response(),
    };

    if let Err(resp) = api_config::persist_and_swap(&state, authorization, working, cfg_guard).await
    {
        return resp;
    }

    Json(json!({ "id": id, "archived": true })).into_response()
}

/// `GET /api/spaces/{id}/tree`
pub async fn handle_tree(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let space = match open(&state, &headers, &id).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match blocking(move || space.tree()).await {
        Ok(tree) => Json(tree).into_response(),
        Err(e) => error_response(&e),
    }
}

/// `GET /api/spaces/{id}/file?path=<rel>&at=<commit>`: raw bytes, with the
/// blob (`ETag`) and the commit they were read at (`X-Commit`; HEAD without
/// `at`). A missing file's 404 carries `X-Commit` too: the commit it is
/// absent at, so a client can send a new file on it.
pub async fn handle_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<FileQuery>,
) -> Response {
    let space = match open(&state, &headers, &id).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let file = match blocking(move || space.read(&q.path, q.at.as_deref())).await {
        Ok(f) => f,
        Err(e) => return error_response(&e),
    };
    let mut response = Response::new(Body::from(file.bytes));
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&file.path)),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}\"", file.blob)) {
        h.insert(header::ETAG, v);
    }
    if let Err(e) = insert_commit(&mut response, &file.commit) {
        return error_response(&e);
    }
    response
}

/// `X-Commit`: the commit a file was read at, or found absent at.
fn insert_commit(response: &mut Response, commit: &str) -> Result<(), SpaceError> {
    let value = HeaderValue::from_str(commit).map_err(|e| {
        SpaceError::Io(std::io::Error::other(format!(
            "commit '{commit}' is not a header value: {e}"
        )))
    })?;
    response.headers_mut().insert("x-commit", value);
    Ok(())
}

fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("md" | "markdown") => "text/markdown; charset=utf-8",
        Some("txt" | "csv" | "tsv" | "yml" | "yaml" | "toml") => "text/plain; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// `GET /api/spaces/{id}/changes?since=<commit>`
pub async fn handle_changes(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ChangesQuery>,
) -> Response {
    let space = match open(&state, &headers, &id).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match blocking(move || space.changes(q.since.as_deref())).await {
        Ok(c) => Json(c).into_response(),
        Err(e) => error_response(&e),
    }
}

/// `GET /api/spaces/{id}/history?path=<rel>&limit=<n>`
pub async fn handle_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<HistoryQuery>,
) -> Response {
    let space = match open(&state, &headers, &id).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let limit = q.limit.unwrap_or(50);
    match blocking(move || space.history(&q.path, limit)).await {
        Ok(h) => Json(h).into_response(),
        Err(e) => error_response(&e),
    }
}

/// `POST /api/spaces/{id}/commits`
pub async fn handle_commit(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<CommitBody>,
) -> Response {
    let space = match open(&state, &headers, &id).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let mut edits = Vec::with_capacity(body.changes.len());
    for c in body.changes {
        let content = if c.delete {
            None
        } else if let Some(text) = c.content {
            Some(text.into_bytes())
        } else if let Some(b64) = c.content_b64 {
            match base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    return error_response(&SpaceError::Invalid(format!(
                        "{}: content_b64 is not base64: {e}",
                        c.path
                    )));
                }
            }
        } else {
            return error_response(&SpaceError::Invalid(format!(
                "{}: give `content`, `content_b64` or `delete: true`",
                c.path
            )));
        };
        edits.push(Edit {
            path: c.path,
            content,
        });
    }
    let name = body
        .author
        .filter(|a| !a.trim().is_empty())
        .unwrap_or_else(|| "device".to_string());
    let email = format!("{}@devices.zeroclaw.invalid", slug(&name));
    let req = CommitRequest {
        change_id: body.change_id,
        base: body.base,
        author: Author::new(name, email),
        message: body
            .message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "Edit".to_string()),
        edits,
    };
    match blocking(move || space.commit(&req)).await {
        Ok(result) => {
            if !result.conflicts.is_empty() {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(json!({"space": id, "conflicts": result.conflicts.len()})),
                    "spaces: merged a commit with overlapping edits"
                );
            }
            Json(result).into_response()
        }
        Err(e) => error_response(&e),
    }
}

/// `GET /api/spaces/{id}/events`: SSE, one `commit` event per commit that
/// touched the space, with space-relative paths. The first event carries the
/// current head so a client can tell whether it missed anything. The stream
/// ends when the subscriber falls behind (it reconnects and catches up with
/// `changes`) and, like `/api/events`, with the dashboard session that
/// opened it.
pub async fn handle_events(
    State(state): State<AppState>,
    dashboard: Option<axum::Extension<std::sync::Arc<crate::dashboard_session::DashboardAuth>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let operator = match crate::sse::authorize_operator_stream(
        &state,
        dashboard.as_ref().map(|axum::Extension(auth)| auth),
        &headers,
    ) {
        Ok(operator) => operator,
        Err(denied) => return *denied,
    };
    let space = match open_space(&state, &id).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    // Subscribe before reading the head, so nothing falls in between.
    let rx = state.event_tx.subscribe();
    let first = {
        let space = space.clone();
        match blocking(move || space.head()).await {
            Ok(head) => json!({ "head": head, "paths": [], "author": "" }),
            Err(e) => return error_response(&e),
        }
    };
    let top = space.repo().top().to_path_buf();
    let hello = tokio_stream::once(Ok::<_, Infallible>(
        SseEvent::default().event("head").data(first.to_string()),
    ));
    // A lagged subscriber missed commits: end the stream rather than skip.
    let commits = BroadcastStream::new(rx)
        .take_while(Result::is_ok)
        .filter_map(move |item| {
            let event = commit_from_frame(&item.ok()?)?;
            if event.repo != top {
                return None;
            }
            let paths: Vec<&str> = event
                .paths
                .iter()
                .filter_map(|p| space.relative(p))
                .collect();
            if paths.is_empty() {
                return None;
            }
            let data = json!({ "head": event.head, "paths": paths, "author": event.author });
            Some(Ok::<_, Infallible>(
                SseEvent::default().event("commit").data(data.to_string()),
            ))
        });
    Sse::new(operator.bound(&state, hello.chain(commits)))
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "device".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(
            content_type("car/README.md"),
            "text/markdown; charset=utf-8"
        );
        assert_eq!(content_type("x.JSON"), "application/json");
        assert_eq!(content_type("Makefile"), "application/octet-stream");
    }

    #[test]
    fn device_emails_are_slugs() {
        assert_eq!(slug("Margin (MacBook)"), "margin-macbook");
        assert_eq!(slug("!!"), "device");
    }

    use axum::body::to_bytes;
    use axum::http::Request;
    use axum::routing::{get, patch, post};
    use tower::ServiceExt;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A git repo holding luc's workspace, with `procedures/` declared as
    /// space `home`.
    fn fixture(
        require_pairing: bool,
    ) -> (
        tempfile::TempDir,
        axum::Router,
        String,
        tokio::sync::broadcast::Sender<serde_json::Value>,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(ws.join("procedures/car")).expect("mkdir");
        std::fs::write(ws.join("procedures/car/README.md"), "# Car\n").expect("write");
        git(&ws, &["init", "-q"]);
        git(&ws, &["add", "-A"]);
        git(&ws, &["commit", "-qm", "init"]);
        let head = git(&ws, &["rev-parse", "HEAD"]);
        let mut config = zeroclaw_config::schema::Config::default();
        config.config_path = tmp.path().join("config.toml");
        config.data_dir = tmp.path().to_path_buf();
        std::fs::write(&config.config_path, "").expect("seed config.toml");
        config.gateway.require_pairing = require_pairing;
        let mut agent = zeroclaw_config::schema::AliasedAgentConfig::default();
        agent.workspace.path = Some(ws.clone());
        config.agents.insert("luc".into(), agent);
        config.spaces.insert(
            "home".into(),
            zeroclaw_config::schema::SpaceConfig {
                agent: "luc".into(),
                path: "procedures".into(),
                title: "Home".into(),
                ..Default::default()
            },
        );
        let mut state = crate::api::tests::test_state(config);
        state.pairing =
            std::sync::Arc::new(zeroclaw_runtime::security::pairing::PairingGuard::new(
                require_pairing,
                &["zc_space_test".to_string()],
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            ));
        let app = axum::Router::new()
            .route("/api/spaces", get(handle_list).post(handle_create))
            .route("/api/spaces/{id}", patch(handle_update).delete(handle_delete))
            .route("/api/spaces/{id}/tree", get(handle_tree))
            .route("/api/spaces/{id}/file", get(handle_file))
            .route("/api/spaces/{id}/changes", get(handle_changes))
            .route("/api/spaces/{id}/commits", post(handle_commit))
            .route("/api/spaces/{id}/events", get(handle_events))
            .with_state(state.clone());
        (tmp, app, head, state.event_tx)
    }

    async fn call(app: &axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let headers = res.headers().clone();
        let body = to_bytes(res.into_body(), usize::MAX).await.expect("body");
        (status, headers, body.to_vec())
    }

    fn get_req(uri: &str) -> Request<Body> {
        Request::get(uri).body(Body::empty()).expect("request")
    }

    fn json_of(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).expect("json")
    }

    #[tokio::test]
    async fn a_client_reads_commits_and_catches_up() {
        let (_tmp, app, head, _) = fixture(false);

        let (s, _, b) = call(&app, get_req("/api/spaces")).await;
        assert_eq!(s, StatusCode::OK);
        let list = json_of(&b);
        assert_eq!(list[0]["id"], "home");
        assert_eq!(list[0]["title"], "Home");
        assert_eq!(list[0]["head"], head.as_str());

        let (s, _, b) = call(&app, get_req("/api/spaces/home/tree")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(json_of(&b)["files"][0]["path"], "car/README.md");

        let commit = json!({
            "change_id": "test-change-1",
            "base": head,
            "author": "Margin (MacBook)",
            "message": "Add the plate",
            "changes": [
                {"path": "car/README.md", "content": "# Car\n\nPlate: AB-123\n"},
                {"path": "car/photo.bin", "content_b64": "AAEC"}
            ]
        });
        let req = Request::post("/api/spaces/home/commits")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(commit.to_string()))
            .expect("request");
        let (s, _, b) = call(&app, req).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let result = json_of(&b);
        let new_head = result["head"].as_str().expect("head").to_string();
        assert_ne!(new_head, head);

        let (s, h, b) = call(&app, get_req("/api/spaces/home/file?path=car/README.md")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"# Car\n\nPlate: AB-123\n");
        assert_eq!(h[header::CONTENT_TYPE], "text/markdown; charset=utf-8");
        assert!(h.contains_key(header::ETAG));
        assert_eq!(h["x-commit"], new_head.as_str());

        let (s, _, b) = call(&app, get_req("/api/spaces/home/file?path=car/photo.bin")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, vec![0u8, 1, 2]);

        // A missing file names the commit it is absent at, to base a new file
        // on, whether or not the commit was asked for. An unknown commit or a
        // folder is not "missing": no commit, and not a 404.
        let (s, h, _) = call(&app, get_req("/api/spaces/home/file?path=car/missing.md")).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(h["x-commit"], new_head.as_str());
        let (s, h, _) = call(
            &app,
            get_req(&format!(
                "/api/spaces/home/file?path=car/missing.md&at={head}"
            )),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(h["x-commit"], head.as_str());
        let (s, h, _) = call(
            &app,
            get_req("/api/spaces/home/file?path=car/README.md&at=0123456789abcdef0123456789abcdef01234567"),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!h.contains_key("x-commit"));
        let (s, h, _) = call(&app, get_req("/api/spaces/home/file?path=car")).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!h.contains_key("x-commit"));

        let (s, _, b) = call(
            &app,
            get_req(&format!("/api/spaces/home/changes?since={head}")),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let changes = json_of(&b);
        assert_eq!(changes["head"], new_head.as_str());
        assert_eq!(changes["changes"].as_array().map(Vec::len), Some(2));

        let (s, _, _) = call(&app, get_req("/api/spaces/home/file?path=../../etc/passwd")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _, _) = call(&app, get_req("/api/spaces/nope/tree")).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn spaces_require_the_bearer_when_pairing_is_on() {
        let (_tmp, app, _, _) = fixture(true);
        for uri in [
            "/api/spaces",
            "/api/spaces/home/tree",
            "/api/spaces/home/file?path=car/README.md",
        ] {
            let (s, _, _) = call(&app, get_req(uri)).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{uri}");
            let authed = Request::get(uri)
                .header(header::AUTHORIZATION, "Bearer zc_space_test")
                .body(Body::empty())
                .expect("request");
            let (s, _, _) = call(&app, authed).await;
            assert_eq!(s, StatusCode::OK, "{uri} with the bearer");
        }
    }

    /// The next SSE frame of `body`, or `None` once the stream has ended.
    async fn next_sse(body: &mut Body) -> Option<String> {
        use http_body_util::BodyExt;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
            .await
            .expect("an SSE frame in time")?
            .expect("body frame");
        let data = frame.into_data().expect("data frame");
        Some(String::from_utf8_lossy(&data).into_owned())
    }

    #[tokio::test]
    async fn the_event_stream_announces_commits_from_the_daemon_bus() {
        let (_tmp, app, head, _) = fixture(false);
        let res = app
            .clone()
            .oneshot(get_req("/api/spaces/home/events"))
            .await
            .expect("response");
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        let hello = next_sse(&mut body).await.expect("hello");
        assert!(hello.starts_with("event: head"), "{hello}");
        assert!(hello.contains(&head), "{hello}");

        let commit = json!({
            "change_id": "test-change-events",
            "base": head,
            "author": "Margin (MacBook)",
            "changes": [{"path": "car/README.md", "content": "# Car\n\nPlate: AB-123\n"}]
        });
        let req = Request::post("/api/spaces/home/commits")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(commit.to_string()))
            .expect("request");
        let (s, _, b) = call(&app, req).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let new_head = json_of(&b)["head"].as_str().expect("head").to_string();

        let announced = next_sse(&mut body).await.expect("commit event");
        assert!(announced.starts_with("event: commit"), "{announced}");
        assert!(announced.contains(&new_head), "{announced}");
        assert!(
            announced.contains("\"paths\":[\"car/README.md\"]"),
            "paths are space-relative: {announced}"
        );
    }

    #[tokio::test]
    async fn a_lagged_event_stream_ends_so_the_client_catches_up() {
        let (_tmp, app, _, event_tx) = fixture(false);
        let res = app
            .clone()
            .oneshot(get_req("/api/spaces/home/events"))
            .await
            .expect("response");
        let mut body = res.into_body();
        next_sse(&mut body).await.expect("hello");
        // More frames than the bus holds, before the stream reads any.
        for n in 0..64 {
            let _ = event_tx.send(json!({"type": "noise", "n": n}));
        }
        assert_eq!(next_sse(&mut body).await, None, "the stream ends");
    }

    #[tokio::test]
    async fn the_event_stream_requires_the_bearer_when_pairing_is_on() {
        let (_tmp, app, _, _) = fixture(true);
        let (s, _, _) = call(&app, get_req("/api/spaces/home/events")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let authed = Request::get("/api/spaces/home/events")
            .header(header::AUTHORIZATION, "Bearer zc_space_test")
            .body(Body::empty())
            .expect("request");
        let res = app.clone().oneshot(authed).await.expect("response");
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn create_update_archive_and_restore_space_lifecycle() {
        let (_tmp, app, _, _) = fixture(false);

        // Create a new isolated space `climbing`.
        let create_req = Request::post("/api/spaces")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "id": "climbing", "title": "Climbing" }).to_string(),
            ))
            .expect("request");
        let (s, _, b) = call(&app, create_req).await;
        assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
        let created = json_of(&b);
        assert_eq!(created["id"], "climbing");
        assert_eq!(created["title"], "Climbing");
        assert_eq!(created["agent"], "climbing");
        assert_eq!(created["review_agent"], "scribe-climbing");
        assert_eq!(created["enabled"], true);
        assert!(created["head"].as_str().is_some_and(|h| !h.is_empty()));

        // Immediately readable via /api/spaces/climbing/tree with seeded files.
        let (s, _, b) = call(&app, get_req("/api/spaces/climbing/tree")).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let files = json_of(&b)["files"].as_array().cloned().unwrap_or_default();
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(paths, vec!["README.md", "reminders.md"]);

        // Rename via PATCH /api/spaces/climbing.
        let patch_req = Request::builder()
            .method("PATCH")
            .uri("/api/spaces/climbing")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "title": "Climbing & Crags" }).to_string(),
            ))
            .expect("request");
        let (s, _, b) = call(&app, patch_req).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(json_of(&b)["title"], "Climbing & Crags");

        // Archive via DELETE /api/spaces/climbing (non-destructive).
        let del_req = Request::delete("/api/spaces/climbing")
            .body(Body::empty())
            .expect("request");
        let (s, _, b) = call(&app, del_req).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(json_of(&b)["archived"], true);

        // Hidden from default GET /api/spaces, visible with ?include_archived=true.
        let (s, _, b) = call(&app, get_req("/api/spaces")).await;
        assert_eq!(s, StatusCode::OK);
        let active_ids: Vec<String> = json_of(&b)
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        assert_eq!(active_ids, vec!["home"]);

        let (s, _, b) = call(&app, get_req("/api/spaces?include_archived=true")).await;
        assert_eq!(s, StatusCode::OK);
        let all_ids: Vec<String> = json_of(&b)
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        assert_eq!(all_ids, vec!["climbing", "home"]);

        // Restore via PATCH enabled=true and verify git history stayed intact.
        let restore_req = Request::builder()
            .method("PATCH")
            .uri("/api/spaces/climbing")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "enabled": true }).to_string()))
            .expect("request");
        let (s, _, b) = call(&app, restore_req).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(json_of(&b)["enabled"], true);
        let (s, _, _) = call(&app, get_req("/api/spaces/climbing/tree")).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn create_space_validates_id_duplicates_and_auth() {
        let (_tmp, app, _, _) = fixture(true);

        // Unauthenticated POST is rejected with 401.
        let unauth = Request::post("/api/spaces")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "id": "climbing" }).to_string()))
            .expect("request");
        let (s, _, _) = call(&app, unauth).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // Invalid ids, reserved agent, and traversal paths -> 400.
        for payload in [
            json!({ "id": "../escape" }),
            json!({ "id": "Bad Upper" }),
            json!({ "id": "default" }),
            json!({ "id": "ok", "path": "../escape" }),
        ] {
            let req = Request::post("/api/spaces")
                .header(header::AUTHORIZATION, "Bearer zc_space_test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .expect("request");
            let (s, _, b) = call(&app, req).await;
            assert_eq!(
                s,
                StatusCode::BAD_REQUEST,
                "payload={payload} body={}",
                String::from_utf8_lossy(&b)
            );
        }

        // Duplicate space id -> 409.
        let dup = Request::post("/api/spaces")
            .header(header::AUTHORIZATION, "Bearer zc_space_test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "id": "home" }).to_string()))
            .expect("request");
        let (s, _, _) = call(&app, dup).await;
        assert_eq!(s, StatusCode::CONFLICT);
    }

    #[test]
    fn engine_errors_map_to_http_statuses() {
        let status = |e: SpaceError| error_response(&e).status();
        assert_eq!(
            status(SpaceError::InvalidPath("../x".into())),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(SpaceError::UnknownCommit("a".into())),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(SpaceError::Absent {
                path: "a".into(),
                commit: "c".into()
            }),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(SpaceError::NotAFile {
                path: "a".into(),
                why: "it is a folder".into()
            }),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(SpaceError::DiskFull {
                available: 1,
                needed: 2
            }),
            StatusCode::INSUFFICIENT_STORAGE
        );
        assert_eq!(
            status(SpaceError::Busy("x".into())),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
