use axum::{
    Json,
    extract::Extension,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use crate::lib::env::core::{remove_env, upsert_env};
use crate::lib::env::standard::{ENV_PATH, OPENANIME_USER_AGENT};
use crate::lib::http::openanime::core::{DEFAULT_USER_AGENT, user_agent, validate_user_agent};

use super::core::{ApiAuth, require_privileged};

fn settings() -> serde_json::Value {
    json!({ "user_agent": user_agent(), "default_user_agent": DEFAULT_USER_AGENT })
}

// The OpenAnime client settings: the User-Agent its requests go out under and the default it
// falls back to.
pub(super) async fn get_settings(Extension(auth): Extension<ApiAuth>) -> Response {
    if let Err(response) = require_privileged(&auth) {
        return response;
    }
    Json(settings()).into_response()
}

#[derive(Deserialize)]
pub(super) struct SettingsReq {
    user_agent: Option<String>,
}

// Sets `openanime_user_agent`; an empty or null value removes it, going back to the default.
// Clients are built per request, so the next OpenAnime call uses it.
pub(super) async fn set_settings(Extension(auth): Extension<ApiAuth>, Json(req): Json<SettingsReq>) -> Response {
    if let Err(response) = require_privileged(&auth) {
        return response;
    }
    let value = req.user_agent.as_deref().map(str::trim).unwrap_or_default();
    let written = if value.is_empty() {
        remove_env(ENV_PATH, OPENANIME_USER_AGENT).map(|_| ())
    } else if let Err(reason) = validate_user_agent(value) {
        return (StatusCode::BAD_REQUEST, reason).into_response();
    } else {
        upsert_env(ENV_PATH, OPENANIME_USER_AGENT, value).map(|_| ())
    };
    if let Err(error) = written {
        return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response();
    }
    Json(settings()).into_response()
}
