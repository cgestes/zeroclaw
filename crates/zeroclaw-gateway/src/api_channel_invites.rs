//! One-time invites to a channel (`zeroclaw_channels::invites`).
//!
//! `POST /api/channels/invites` makes one, `GET /api/channels/invites/{id}`
//! says whether someone used it, and `DELETE` stops it. Only Telegram
//! redeems invites: its deep link `https://t.me/<bot>?start=<code>` lets in
//! whoever opens it, by numeric ID. Making an invite needs the grant that
//! `POST /api/channels/bind` needs, since using one writes the same
//! `external_peers` entry.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use zeroclaw_channels::invites;
use zeroclaw_config::api_error::{ConfigApiCode, ConfigApiError};

use crate::AppState;
use crate::api_config::{config_commit_admission_error, error_response};
use crate::principal_gate::{ConfigWriteSet, RequestPrincipal, authorize_config_write};

/// How long an invite works when the request doesn't say.
const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// `POST /api/channels/invites` request body.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ChannelInviteBody {
    pub channel_type: String,
    pub alias: String,
    /// Seconds the invite works, between a minute and a week. A day when
    /// absent.
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// What the bot says to whoever uses it, instead of its own greeting.
    #[serde(default)]
    pub welcome: Option<String>,
}

/// Authorize `principal` for invites to `<channel_type>.<alias>`: the grant
/// to write that channel's `external_peers`, which using an invite writes.
/// The config lock is only the witness `authorize_config_write` needs;
/// nothing is written. Err: the response to send.
async fn authorize(
    state: &AppState,
    principal: &RequestPrincipal,
    channel_type: &str,
    alias: &str,
) -> Result<(), Response> {
    let guard = state
        .begin_config_commit()
        .await
        .map_err(|e| error_response(config_commit_admission_error(e)))?;
    let current = guard.current_config();
    if !zeroclaw_channels::orchestrator::channel_alias_configured(&current, channel_type, alias) {
        return Err(error_response(ConfigApiError::new(
            ConfigApiCode::PathNotFound,
            format!("channel `{channel_type}.{alias}` is not configured"),
        )));
    }
    let group =
        zeroclaw_channels::orchestrator::channel_peer_group_key(&current, channel_type, alias)
            .unwrap_or_else(|| format!("{channel_type}_{alias}"));
    let external_peers = format!("peer_groups.{group}.external_peers");
    authorize_config_write(
        principal,
        ConfigWriteSet::by_effect(&current, &current, [external_peers.as_str()]),
        &guard,
    )
    .map(drop)
    .map_err(IntoResponse::into_response)
}

/// Authorize `principal` for the invite `id`, by the channel it is to.
async fn authorize_invite(
    state: &AppState,
    principal: &RequestPrincipal,
    id: &str,
) -> Result<(), Response> {
    let channel = invites::channel_of(id).ok_or_else(no_such_invite)?;
    let (channel_type, alias) = channel.split_once('.').ok_or_else(no_such_invite)?;
    authorize(state, principal, channel_type, alias).await
}

fn no_such_invite() -> Response {
    error_response(ConfigApiError::new(
        ConfigApiCode::PathNotFound,
        "no such invite: it expired, or the daemon restarted since",
    ))
}

/// POST /api/channels/invites — a one-time invite to `<channel_type>.<alias>`.
/// Answers `{id, code, channel, expires_in_secs}`; the caller builds the link
/// from `code`.
pub async fn handle_create(
    State(state): State<AppState>,
    principal: RequestPrincipal,
    Json(body): Json<ChannelInviteBody>,
) -> Response {
    let channel_type = body.channel_type.trim();
    let alias = body.alias.trim();
    if !invites::redeemable(channel_type) {
        return error_response(ConfigApiError::new(
            ConfigApiCode::ValidationFailed,
            format!(
                "channel type `{channel_type}` has no invites in this build (supported: telegram, with the Telegram channel built in)"
            ),
        ));
    }
    if let Err(denied) = authorize(&state, &principal, channel_type, alias).await {
        return denied;
    }
    let ttl = body.ttl_secs.map_or(DEFAULT_TTL, Duration::from_secs);
    Json(invites::issue(channel_type, alias, ttl, body.welcome)).into_response()
}

/// GET /api/channels/invites/{id} — where the invite stands: `waiting`,
/// `joined` (with who), or `expired`. 404 once it is forgotten, which a
/// daemon restart does to every invite.
pub async fn handle_status(
    State(state): State<AppState>,
    principal: RequestPrincipal,
    Path(id): Path<String>,
) -> Response {
    if let Err(denied) = authorize_invite(&state, &principal, &id).await {
        return denied;
    }
    match invites::status(&id) {
        Some(status) => Json(status).into_response(),
        None => no_such_invite(),
    }
}

/// DELETE /api/channels/invites/{id} — stop the invite from working.
pub async fn handle_cancel(
    State(state): State<AppState>,
    principal: RequestPrincipal,
    Path(id): Path<String>,
) -> Response {
    if let Err(denied) = authorize_invite(&state, &principal, &id).await {
        return denied;
    }
    Json(serde_json::json!({ "cancelled": invites::cancel(&id) })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    async fn body(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn invite(alias: &str) -> Json<ChannelInviteBody> {
        Json(ChannelInviteBody {
            channel_type: "telegram".into(),
            alias: alias.into(),
            ttl_secs: Some(600),
            welcome: None,
        })
    }

    #[tokio::test]
    async fn an_invite_is_made_read_and_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let state = crate::api_config::tests::test_state(
            crate::api_config::tests::config_with_telegram_alias(&tmp, "family"),
        );
        let (status, made) =
            body(handle_create(State(state.clone()), None, invite("family")).await).await;
        assert_eq!(status, StatusCode::OK, "{made}");
        assert_eq!(made["channel"], "telegram.family");
        assert_eq!(made["expires_in_secs"], 600);
        let id = made["id"].as_str().unwrap().to_owned();
        assert_eq!(made["code"].as_str().unwrap().len(), 32);

        let (status, now) =
            body(handle_status(State(state.clone()), None, Path(id.clone())).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(now["status"], "waiting");
        assert_eq!(now["channel"], "telegram.family");

        let (_, cancelled) =
            body(handle_cancel(State(state.clone()), None, Path(id.clone())).await).await;
        assert_eq!(cancelled["cancelled"], true);
        let (status, _) = body(handle_status(State(state), None, Path(id)).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_invite_needs_a_configured_telegram_channel() {
        let tmp = tempfile::tempdir().unwrap();
        let state = crate::api_config::tests::test_state(
            crate::api_config::tests::config_with_telegram_alias(&tmp, "family"),
        );
        let (status, _) =
            body(handle_create(State(state.clone()), None, invite("ghost")).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let slack = Json(ChannelInviteBody {
            channel_type: "slack".into(),
            ..invite("family").0
        });
        let (status, _) = body(handle_create(State(state), None, slack).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_invite_routes_need_authentication() {
        use tower::ServiceExt;
        let tmp = tempfile::tempdir().unwrap();
        let config = crate::api_config::tests::config_with_telegram_alias(&tmp, "family");
        let mut state = crate::api_config::tests::test_state(config.clone());
        state.pairing =
            std::sync::Arc::new(zeroclaw_runtime::security::pairing::PairingGuard::new(
                true,
                &[],
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            ));
        let auth = std::sync::Arc::new(
            crate::principal_gate::GatewayInboundAuth::from_config(
                &config,
                std::sync::Arc::clone(&state.pairing),
            )
            .unwrap(),
        );
        let router = crate::config_admin_router(crate::principal_gate::ConfigRouteAuth::new(
            &auth,
            &state.config,
        ))
        .with_state(state);
        for (method, uri, payload) in [
            (
                "POST",
                "/api/channels/invites",
                r#"{"channel_type":"telegram","alias":"family"}"#,
            ),
            ("GET", "/api/channels/invites/abc", ""),
            ("DELETE", "/api/channels/invites/abc", ""),
        ] {
            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
        }
    }
}
