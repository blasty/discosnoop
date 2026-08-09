//! Management API — the registry without a human in Discord.
//!
//! This exists for sl0p.foo's enrollment script: it registers a user at signup and adds
//! their screamer key later, with no admin typing a slash command.
//!
//! Authorization is an API key whose id (`proto::api_id`) an operator put in
//! `--api-allow`. The server never stores or sees a secret — the same capability model
//! as push keys, in its own salt domain so one secret used for both purposes yields two
//! unrelated ids.

use std::{collections::HashSet, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use discosnoop_proto as proto;
use serde::{Deserialize, Serialize};
use serenity::model::id::UserId;

use crate::registry::{Conflict, Entry, Registry};

#[derive(Clone)]
pub struct ApiState {
    pub registry: Arc<Registry>,
    /// Live rooms, for `/api/rooms`. The registry says who *may* scream; only this
    /// knows who currently is.
    pub rooms: crate::web::Rooms,
    /// Allowed API ids from `--api-allow`. Empty means the API is disabled entirely,
    /// which is the safe default for a deployment that never asked for it.
    pub allowed: Arc<HashSet<String>>,
    /// `--id-salt`: must match whatever minted the caller's key, or every id differs.
    pub id_salt: String,
}

pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/api/rooms", get(rooms))
        .route("/api/users", get(list))
        .route(
            "/api/users/{slug}",
            get(fetch).put(upsert).delete(delete_user),
        )
        .with_state(state)
}

/// `Authorization: Bearer <secret>` → the caller's API id, checked against the
/// allow-list. 401 for "you didn't present a credential", 403 for "that one isn't
/// allowed" — the distinction is what makes a misconfigured script diagnosable.
// A Response is a fat Err, but this is an auth path that runs once per request, not per
// frame — boxing it would buy nothing and obscure the return type.
#[allow(clippy::result_large_err)]
fn authorize(state: &ApiState, headers: &HeaderMap) -> Result<(), Response> {
    let secret = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(secret) = secret else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "expected `Authorization: Bearer <key>`",
        )
            .into_response());
    };
    if state.allowed.is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            "the management API is disabled (no --api-allow entries)",
        )
            .into_response());
    }
    if !state
        .allowed
        .contains(&proto::api_id_ext(secret, &state.id_salt))
    {
        return Err((
            StatusCode::FORBIDDEN,
            "key not allow-listed (check --api-allow, and that --id-salt matches)",
        )
            .into_response());
    }
    Ok(())
}

#[derive(Serialize)]
struct UserView {
    slug: String,
    discord_uid: Option<UserId>,
    session_id: Option<String>,
}

fn view(slug: String, e: Entry) -> UserView {
    UserView {
        slug,
        discord_uid: e.discord_uid,
        session_id: e.session_id,
    }
}

/// One live broadcast.
#[derive(Serialize)]
struct RoomView {
    slug: String,
    listeners: usize,
}

/// Who is on air right now, and how many people are hearing them.
///
/// A site that shows a "listen" button next to something else needs this before it
/// mounts a player: without it the only way to ask is to open a socket per slug and see
/// which ones 404, which is a connection per candidate and a race besides. One poll
/// answers for the whole deployment.
///
/// Behind the same bearer key as the rest of the API rather than public, because a
/// deployment that never asked for an API should not start answering questions about
/// its users. A public status page proxies this the same way it proxies anything else.
async fn rooms(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize(&state, &headers) {
        return r;
    }
    let rooms: Vec<RoomView> = state
        .rooms
        .list()
        .into_iter()
        .map(|(slug, listeners)| RoomView { slug, listeners })
        .collect();
    Json(rooms).into_response()
}

async fn list(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize(&state, &headers) {
        return r;
    }
    let users: Vec<_> = state
        .registry
        .list()
        .into_iter()
        .map(|(slug, e)| view(slug, e))
        .collect();
    Json(users).into_response()
}

async fn fetch(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorize(&state, &headers) {
        return r;
    }
    match state.registry.get(&slug) {
        Some(e) => Json(view(slug, e)).into_response(),
        None => (StatusCode::NOT_FOUND, "no such slug").into_response(),
    }
}

/// A field that can be absent, present-and-null, or present-with-a-value.
///
/// The three states are the whole point of the enrollment flow: absent leaves a field
/// alone, `null` clears it, a value sets it. Without this, the call that adds a
/// `session_id` would wipe the `discord_uid` written at signup.
#[derive(Deserialize)]
struct Patch {
    #[serde(default, deserialize_with = "present")]
    discord_uid: Option<Option<UserId>>,
    #[serde(default, deserialize_with = "present")]
    session_id: Option<Option<String>>,
}

fn present<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(de).map(Some)
}

async fn upsert(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    Json(patch): Json<Patch>,
) -> Response {
    if let Err(r) = authorize(&state, &headers) {
        return r;
    }
    // force = false: a script gets told about a collision rather than silently stealing
    // someone else's registration. The Discord commands move it instead, because a human
    // admin can see what happened.
    match state
        .registry
        .upsert(&slug, patch.discord_uid, patch.session_id, false)
    {
        Ok(Ok(())) => match state.registry.get(&slug) {
            Some(e) => Json(view(slug, e)).into_response(),
            // Clearing the last credential deletes the entry — report that honestly
            // rather than inventing an empty one.
            None => StatusCode::NO_CONTENT.into_response(),
        },
        Ok(Err(Conflict::Uid(other))) => (
            StatusCode::CONFLICT,
            format!(
                "that discord_uid is already registered to `{}`",
                proto::neuter(&other)
            ),
        )
            .into_response(),
        Ok(Err(Conflict::Session(other))) => (
            StatusCode::CONFLICT,
            format!(
                "that session_id is already registered to `{}`",
                proto::neuter(&other)
            ),
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    }
}

async fn delete_user(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorize(&state, &headers) {
        return r;
    }
    match state.registry.remove(&slug) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "no such slug").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(allowed: &[&str]) -> ApiState {
        let path = std::env::temp_dir().join("discosnoop-test-api/registry.json");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        ApiState {
            registry: Arc::new(Registry::load(path).unwrap()),
            rooms: crate::web::Rooms::default(),
            allowed: Arc::new(allowed.iter().map(|s| s.to_string()).collect()),
            id_salt: String::new(),
        }
    }

    fn bearer(secret: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {secret}").parse().unwrap(),
        );
        h
    }

    #[test]
    fn missing_key_is_401_and_wrong_key_is_403() {
        let s = state(&[&proto::api_id("good")]);

        // The distinction matters: 401 says "you sent nothing", 403 says "that one isn't
        // allowed" — one is a broken script, the other a missing --api-allow entry.
        let status = |r: Response| r.status();
        assert_eq!(
            status(authorize(&s, &HeaderMap::new()).unwrap_err()),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(authorize(&s, &bearer("wrong")).unwrap_err()),
            StatusCode::FORBIDDEN
        );
        authorize(&s, &bearer("good")).unwrap();
    }

    #[test]
    fn an_empty_allow_list_disables_the_api() {
        // Never fail open: no --api-allow must mean nobody gets in, not everybody.
        let s = state(&[]);
        assert_eq!(
            authorize(&s, &bearer("anything")).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn id_salt_mismatch_rejects() {
        // The most confusing failure this system can have, so pin it: same secret, same
        // allow-list, different --id-salt = no access.
        let mut s = state(&[&proto::api_id("good")]);
        s.id_salt = "other-deployment".into();
        assert_eq!(
            authorize(&s, &bearer("good")).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn patch_distinguishes_absent_from_null() {
        // This is what makes enrollment safe: two writes, neither clobbering the other.
        let p: Patch = serde_json::from_str(r#"{"session_id":"x"}"#).unwrap();
        assert_eq!(p.discord_uid, None, "absent must not touch the field");
        assert_eq!(p.session_id, Some(Some("x".into())));

        let p: Patch = serde_json::from_str(r#"{"discord_uid":null}"#).unwrap();
        assert_eq!(p.discord_uid, Some(None), "explicit null must clear");
        assert_eq!(p.session_id, None);

        let p: Patch = serde_json::from_str("{}").unwrap();
        assert_eq!(p.discord_uid, None);
        assert_eq!(p.session_id, None);
    }
}
