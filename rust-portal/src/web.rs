//! HTTP API, static client and the session WebSocket.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::auth::{self, LoginBan};
use crate::db::{self, ConnectionInput, User, UserFlag};
use crate::files::{self, FsError};
use crate::Config;

const COOKIE: &str = "rp_session";
const SESSION_TTL_SECS: i64 = 12 * 3600;

pub(crate) struct App {
    pool: SqlitePool,
    config: Arc<Config>,
    ban: LoginBan,
    /// Viewer sessions in progress, for the admin page.
    live: Mutex<HashMap<u64, LiveSession>>,
    next_live_id: AtomicU64,
}

#[derive(Serialize, Clone)]
struct LiveSession {
    id: u64,
    user_id: i64,
    username: String,
    connection_id: i64,
    connection: String,
    started: i64,
    #[serde(skip)]
    stop: Arc<Notify>,
}

impl App {
    /// Ends every viewer session of `user_id`, e.g. after disabling the account.
    fn end_sessions_of(&self, user_id: i64) {
        for s in self.live.lock().unwrap().values().filter(|s| s.user_id == user_id) {
            s.stop.notify_one();
        }
    }
}

/// Removes a viewer session from the registry when it ends, however it ends.
struct LiveGuard(Arc<App>, u64);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.live.lock().unwrap().remove(&self.1);
    }
}

type AppState = State<Arc<App>>;

pub async fn serve(config: Config, pool: SqlitePool) -> anyhow::Result<()> {
    let listen = config.listen;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    info!(%listen, "listening");
    axum::serve(listener, router(config, pool).into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

pub(crate) fn router(config: Config, pool: SqlitePool) -> Router {
    let app = Arc::new(App {
        pool,
        config: Arc::new(config),
        ban: LoginBan::new(50, Duration::from_secs(900)),
        live: Mutex::new(HashMap::new()),
        next_live_id: AtomicU64::new(1),
    });
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/password", post(change_password))
        .route("/api/connections", get(connections))
        .route("/api/session", get(session_ws))
        .route("/api/files", get(files_list))
        .route("/api/files/download", get(files_download))
        .route("/api/files/upload", post(files_upload))
        .route("/admin.js", get(admin_js))
        .route("/api/admin/users", get(admin_users).post(admin_create_user))
        .route("/api/admin/users/{id}", post(admin_update_user).delete(admin_delete_user))
        .route("/api/admin/connections", get(admin_connections).post(admin_create_connection))
        .route(
            "/api/admin/connections/{id}",
            post(admin_update_connection).delete(admin_delete_connection),
        )
        .route("/api/admin/sessions", get(admin_sessions))
        .route("/api/admin/traffic", get(admin_traffic))
        .route("/api/admin/sessions/{id}/end", post(admin_end_session))
        .with_state(app)
}

const APP_JS: &str = include_str!("../web/app.js");
const ADMIN_JS: &str = include_str!("../web/admin.js");

/// The page, with each script URL carrying a hash of its contents, so caches
/// in between (Cloudflare keeps .js for hours) never serve an old script.
static INDEX: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let version = |text: &str| {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        format!("{:x}", h.finish())
    };
    include_str!("../web/index.html")
        .replace(r#"src="app.js""#, &format!(r#"src="app.js?v={}""#, version(APP_JS)))
        .replace(r#"src="admin.js""#, &format!(r#"src="admin.js?v={}""#, version(ADMIN_JS)))
});

/// Browsers and proxies must check back before reusing these.
const NO_CACHE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "no-cache");

async fn index() -> impl IntoResponse {
    ([NO_CACHE], Html(INDEX.as_str()))
}

async fn app_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), NO_CACHE], APP_JS)
}

async fn admin_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), NO_CACHE], ADMIN_JS)
}

/// nginx sets X-Real-IP; we only listen on localhost, so it can be trusted.
/// Account name shown in authenticator apps.
const TOTP_ISSUER: &str = "2FA SW";

fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(peer.ip())
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_owned())
}

async fn current_user(app: &App, headers: &HeaderMap) -> Option<User> {
    let token = session_token(headers)?;
    db::user_by_session(&app.pool, &auth::token_hash(&token)).await.ok().flatten()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
    #[serde(default)]
    otp: String,
}

async fn login(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response {
    let ip = client_ip(&headers, peer);
    if app.ban.is_banned(ip) {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many failed logins. Try again in 15 minutes.");
    }

    let user = db::user_by_name(&app.pool, req.username.trim()).await.ok().flatten();
    let stored = user
        .as_ref()
        .filter(|u| !u.disabled && !u.locked)
        .map(|u| u.password_hash.clone())
        // Hash anyway for unknown users so timing does not reveal which names exist.
        .unwrap_or_else(|| "argon2id$00000000000000000000000000000000$00".to_owned());
    let password = req.password.clone();
    let ok = tokio::task::spawn_blocking(move || auth::verify_password(&stored, &password))
        .await
        .unwrap_or(false);
    // A locked account (End button) gets exactly the wrong-password answer,
    // so whoever is at the screen cannot tell it was locked.
    let Some(user) = user.filter(|u| ok && !u.disabled && !u.locked) else {
        app.ban.record_failure(ip);
        warn!(%ip, username = %req.username, "login failed");
        return error(StatusCode::UNAUTHORIZED, "Invalid username or password.");
    };

    if !user.totp_disabled && user.totp_secret.is_none() {
        // First sign-in without an authenticator: show a new secret, and accept
        // it once the user types a code from it.
        let pending = match &user.totp_pending {
            Some(p) => p.clone(),
            None => {
                let secret = auth::new_totp_secret();
                if let Err(e) = db::set_totp_pending(&app.pool, user.id, &secret).await {
                    warn!("set totp_pending: {e}");
                    return error(StatusCode::INTERNAL_SERVER_ERROR, "Could not start two-factor setup.");
                }
                secret
            }
        };
        let setup = || {
            // Authenticator apps show this name with the username, not the site's domain.
            let (uri, qr) = auth::totp_enrollment(TOTP_ISSUER, &user.username, &pending);
            json!({ "secret": pending, "uri": uri, "qr": qr })
        };
        if req.otp.trim().is_empty() {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "otp_setup": setup() }))).into_response();
        }
        let confirmed = match auth::verify_totp(&pending, &req.otp) {
            Some(step) => db::confirm_totp(&app.pool, user.id, step).await.unwrap_or(false),
            None => false,
        };
        if !confirmed {
            app.ban.record_failure(ip);
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "otp_setup": setup(), "error": "That code does not match. Check the time on your phone." })),
            )
                .into_response();
        }
        info!(%ip, username = %user.username, "two-factor authentication set up");
    } else if !user.totp_disabled {
        let secret = user.totp_secret.as_deref().unwrap_or_default();
        if req.otp.trim().is_empty() {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "otp_required": true }))).into_response();
        }
        let accepted = match auth::verify_totp(secret, &req.otp) {
            Some(step) => db::claim_totp_step(&app.pool, user.id, step).await.unwrap_or(false),
            None => false,
        };
        if !accepted {
            app.ban.record_failure(ip);
            warn!(%ip, username = %user.username, "TOTP failed");
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "otp_required": true, "error": "Invalid or already used code." })),
            )
                .into_response();
        }
    }

    if auth::needs_rehash(&user.password_hash) {
        let password = req.password.clone();
        if let Ok(Ok(hash)) = tokio::task::spawn_blocking(move || auth::hash_password(&password)).await {
            let _ = db::set_password_hash(&app.pool, user.id, &hash).await;
        }
    }

    let (token, hash) = auth::new_session_token();
    if let Err(e) = db::create_session(&app.pool, &hash, user.id, SESSION_TTL_SECS).await {
        warn!("create session: {e}");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Could not start a session.");
    }
    app.ban.clear(ip);
    info!(%ip, username = %user.username, "login");
    let cookie = format!("{COOKIE}={token}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age={SESSION_TTL_SECS}");
    let mut response = Json(json!({ "username": user.username, "is_admin": user.is_admin })).into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

async fn logout(State(app): AppState, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        let _ = db::delete_session(&app.pool, &auth::token_hash(&token)).await;
    }
    let mut response = Json(json!({})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("rp_session=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0"),
    );
    response
}

async fn me(State(app): AppState, headers: HeaderMap) -> Response {
    match current_user(&app, &headers).await {
        Some(u) => Json(json!({ "username": u.username, "is_admin": u.is_admin })).into_response(),
        None => error(StatusCode::UNAUTHORIZED, "Not signed in."),
    }
}

#[derive(Deserialize)]
struct PasswordChange {
    current: String,
    new: String,
}

/// A signed-in user changes their own password. Resetting two-factor
/// authentication stays with administrators (see `admin_update_user`).
async fn change_password(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<PasswordChange>,
) -> Response {
    if !same_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "Bad origin.");
    }
    let ip = client_ip(&headers, peer);
    if app.ban.is_banned(ip) {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts. Try again in 15 minutes.");
    }
    let (Some(token), Some(user)) = (session_token(&headers), current_user(&app, &headers).await) else {
        return error(StatusCode::UNAUTHORIZED, "Not signed in.");
    };
    if req.new.chars().count() < MIN_PASSWORD {
        return error(StatusCode::BAD_REQUEST, "The new password must be at least 8 characters.");
    }
    if req.new == req.current {
        return error(StatusCode::BAD_REQUEST, "The new password must differ from the current one.");
    }
    let stored = user.password_hash.clone();
    let current = req.current.clone();
    let matches = tokio::task::spawn_blocking(move || auth::verify_password(&stored, &current))
        .await
        .unwrap_or(false);
    if !matches {
        // Counts toward the login ban, so a stolen cookie cannot guess passwords.
        app.ban.record_failure(ip);
        warn!(%ip, username = %user.username, "password change: wrong current password");
        return error(StatusCode::BAD_REQUEST, "The current password is wrong.");
    }
    let hash = match hash(req.new).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Err(e) = db::set_password_hash(&app.pool, user.id, &hash).await {
        return db_error("change password", e);
    }
    // Other browsers signed in as this user must sign in again; this one stays.
    if let Err(e) = db::delete_other_sessions(&app.pool, user.id, &auth::token_hash(&token)).await {
        return db_error("change password: sign out other sessions", e);
    }
    info!(%ip, username = %user.username, "password changed by user");
    ok()
}

async fn connections(State(app): AppState, headers: HeaderMap) -> Response {
    let Some(user) = current_user(&app, &headers).await else {
        return error(StatusCode::UNAUTHORIZED, "Not signed in.");
    };
    match db::connections_for(&app.pool, &user).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => {
            warn!("list connections: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "Could not list computers.")
        }
    }
}

#[derive(Deserialize)]
struct SessionQuery {
    id: i64,
}

/// Same-origin check for the WebSocket (browsers do not apply CORS to it).
fn same_origin(headers: &HeaderMap) -> bool {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    matches!((origin, host), (Some(o), Some(h)) if o == format!("https://{h}"))
}

async fn session_ws(
    State(app): AppState,
    headers: HeaderMap,
    Query(q): Query<SessionQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "Bad origin.");
    }
    let Some(user) = current_user(&app, &headers).await else {
        return error(StatusCode::UNAUTHORIZED, "Not signed in.");
    };
    let conn = match db::connection_for(&app.pool, &user, q.id).await {
        Ok(Some(c)) => c,
        _ => return error(StatusCode::NOT_FOUND, "No such computer."),
    };
    let config = app.config.clone();
    let drive = match drive_dir(&app, &user).await {
        Ok(dir) => dir,
        Err(e) => {
            warn!(username = %user.username, "shared folder unavailable: {e}");
            None
        }
    };
    ws.on_upgrade(move |socket| async move {
        let id = app.next_live_id.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(Notify::new());
        app.live.lock().unwrap().insert(
            id,
            LiveSession {
                id,
                user_id: user.id,
                username: user.username.clone(),
                connection_id: conn.id,
                connection: conn.name.clone(),
                started: db::now_unix(),
                stop: stop.clone(),
            },
        );
        let _guard = LiveGuard(app.clone(), id);
        crate::session::run(socket, conn, config, user.username, user.id, app.pool.clone(), stop, drive).await;
    })
}

// ---------- administration ----------

/// The signed-in admin, or the response to send instead. Changes also need a
/// same-origin request (the cookie is SameSite=Strict too).
async fn require_admin(app: &App, headers: &HeaderMap, change: bool) -> Result<User, Response> {
    if change && !same_origin(headers) {
        return Err(error(StatusCode::FORBIDDEN, "Bad origin."));
    }
    match current_user(app, headers).await {
        Some(u) if u.is_admin => Ok(u),
        Some(_) => Err(error(StatusCode::FORBIDDEN, "Administrators only.")),
        None => Err(error(StatusCode::UNAUTHORIZED, "Not signed in.")),
    }
}

fn db_error(what: &str, e: sqlx::Error) -> Response {
    if let sqlx::Error::Database(d) = &e {
        if d.is_unique_violation() {
            return error(StatusCode::CONFLICT, "That name is already taken.");
        }
    }
    warn!("{what}: {e}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "Database error.")
}

fn ok() -> Response {
    Json(json!({ "ok": true })).into_response()
}

async fn admin_users(State(app): AppState, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&app, &headers, false).await {
        return r;
    }
    match db::list_users(&app.pool).await {
        Ok(rows) => {
            let list: Vec<_> = rows
                .into_iter()
                .map(|u| {
                    let connections: Vec<i64> = u
                        .connection_ids
                        .as_deref()
                        .unwrap_or("")
                        .split(',')
                        .filter_map(|s| s.parse().ok())
                        .collect();
                    let mut v = serde_json::to_value(&u).unwrap_or_default();
                    v["connections"] = json!(connections);
                    v
                })
                .collect();
            Json(list).into_response()
        }
        Err(e) => db_error("list users", e),
    }
}

fn valid_username(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

const MIN_PASSWORD: usize = 8;

async fn hash(password: String) -> Result<String, Response> {
    match tokio::task::spawn_blocking(move || auth::hash_password(&password)).await {
        Ok(Ok(h)) => Ok(h),
        _ => Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Could not hash the password.")),
    }
}

#[derive(Deserialize)]
struct NewUser {
    username: String,
    password: String,
    #[serde(default)]
    is_admin: bool,
    #[serde(default)]
    totp_disabled: bool,
    #[serde(default)]
    connections: Vec<i64>,
}

async fn admin_create_user(State(app): AppState, headers: HeaderMap, Json(req): Json<NewUser>) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let username = req.username.trim();
    if !valid_username(username) {
        return error(StatusCode::BAD_REQUEST, "Username must be 1-64 characters, no spaces.");
    }
    if req.password.chars().count() < MIN_PASSWORD {
        return error(StatusCode::BAD_REQUEST, "Password must be at least 8 characters.");
    }
    let hash = match hash(req.password).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let id = match db::create_user(&app.pool, username, &hash, req.is_admin, req.totp_disabled).await {
        Ok(id) => id,
        Err(e) => return db_error("create user", e),
    };
    if let Err(e) = db::set_user_connections(&app.pool, id, &req.connections).await {
        return db_error("set user connections", e);
    }
    info!(admin = %admin.username, user = %username, "user created");
    Json(json!({ "ok": true, "id": id })).into_response()
}

#[derive(Deserialize)]
struct UserUpdate {
    is_admin: Option<bool>,
    disabled: Option<bool>,
    locked: Option<bool>,
    totp_disabled: Option<bool>,
    password: Option<String>,
    #[serde(default)]
    reset_totp: bool,
    connections: Option<Vec<i64>>,
}

async fn admin_update_user(
    State(app): AppState,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(req): Json<UserUpdate>,
) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let Ok(Some(target)) = db::user_by_id(&app.pool, id).await else {
        return error(StatusCode::NOT_FOUND, "No such user.");
    };
    // Keep at least the acting admin able to get back in.
    if id == admin.id && (req.is_admin == Some(false) || req.disabled == Some(true) || req.locked == Some(true)) {
        return error(StatusCode::BAD_REQUEST, "You cannot remove your own admin rights or disable or lock yourself.");
    }
    let hash = match &req.password {
        Some(p) if p.chars().count() < MIN_PASSWORD => {
            return error(StatusCode::BAD_REQUEST, "Password must be at least 8 characters.");
        }
        Some(p) => match hash(p.clone()).await {
            Ok(h) => Some(h),
            Err(r) => return r,
        },
        None => None,
    };

    let result: sqlx::Result<()> = async {
        for (flag, value) in [
            (UserFlag::Admin, req.is_admin),
            (UserFlag::Disabled, req.disabled),
            (UserFlag::Locked, req.locked),
            (UserFlag::TotpDisabled, req.totp_disabled),
        ] {
            if let Some(v) = value {
                db::set_user_flag(&app.pool, id, flag, v).await?;
            }
        }
        if let Some(h) = &hash {
            db::set_password_hash(&app.pool, id, h).await?;
        }
        if req.reset_totp {
            db::reset_totp(&app.pool, id).await?;
        }
        if let Some(ids) = &req.connections {
            db::set_user_connections(&app.pool, id, ids).await?;
        }
        // New password, disabled or locked account: sign them out everywhere
        // (except the admin changing their own password in this browser).
        let shut_out = req.disabled == Some(true) || req.locked == Some(true);
        if shut_out || (hash.is_some() && id != admin.id) {
            db::delete_user_sessions(&app.pool, id).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        return db_error("update user", e);
    }
    if req.disabled == Some(true) || req.locked == Some(true) {
        app.end_sessions_of(id);
    }
    info!(
        admin = %admin.username,
        user = %target.username,
        is_admin = ?req.is_admin,
        disabled = ?req.disabled,
        locked = ?req.locked,
        totp_disabled = ?req.totp_disabled,
        password = hash.is_some(),
        reset_totp = req.reset_totp,
        connections = ?req.connections,
        "user updated"
    );
    ok()
}

async fn admin_delete_user(State(app): AppState, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if id == admin.id {
        return error(StatusCode::BAD_REQUEST, "You cannot delete yourself.");
    }
    let Ok(Some(target)) = db::user_by_id(&app.pool, id).await else {
        return error(StatusCode::NOT_FOUND, "No such user.");
    };
    if let Err(e) = db::delete_user(&app.pool, id).await {
        return db_error("delete user", e);
    }
    app.end_sessions_of(id);
    info!(admin = %admin.username, user = %target.username, "user deleted");
    ok()
}

async fn admin_connections(State(app): AppState, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&app, &headers, false).await {
        return r;
    }
    match db::list_connections(&app.pool).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => db_error("list connections", e),
    }
}

#[derive(Deserialize)]
struct ConnectionForm {
    name: String,
    hostname: String,
    #[serde(default = "default_port")]
    port: i64,
    #[serde(default)]
    username: String,
    #[serde(default)]
    domain: String,
    /// Empty or missing keeps the stored password when editing.
    #[serde(default)]
    password: String,
}

fn default_port() -> i64 {
    3389
}

impl ConnectionForm {
    fn validate(&self) -> Result<ConnectionInput<'_>, Response> {
        let name = self.name.trim();
        let hostname = self.hostname.trim();
        if name.is_empty() || name.len() > 128 {
            return Err(error(StatusCode::BAD_REQUEST, "Name must be 1-128 characters."));
        }
        if hostname.is_empty() || hostname.len() > 253 || hostname.chars().any(|c| c.is_whitespace()) {
            return Err(error(StatusCode::BAD_REQUEST, "Enter a hostname or IP address."));
        }
        if !(1..=65535).contains(&self.port) {
            return Err(error(StatusCode::BAD_REQUEST, "Port must be 1-65535."));
        }
        let domain = self.domain.trim();
        Ok(ConnectionInput {
            name,
            hostname,
            port: self.port,
            username: self.username.trim(),
            domain: (!domain.is_empty()).then_some(domain),
            password: (!self.password.is_empty()).then_some(self.password.as_str()),
        })
    }
}

async fn admin_create_connection(
    State(app): AppState,
    headers: HeaderMap,
    Json(form): Json<ConnectionForm>,
) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let input = match form.validate() {
        Ok(i) => i,
        Err(r) => return r,
    };
    match db::create_connection(&app.pool, &input).await {
        Ok(id) => {
            info!(admin = %admin.username, connection = %input.name, "computer added");
            Json(json!({ "ok": true, "id": id })).into_response()
        }
        Err(e) => db_error("create connection", e),
    }
}

async fn admin_update_connection(
    State(app): AppState,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(form): Json<ConnectionForm>,
) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let input = match form.validate() {
        Ok(i) => i,
        Err(r) => return r,
    };
    match db::update_connection(&app.pool, id, &input).await {
        Ok(true) => {
            info!(admin = %admin.username, connection = %input.name, password = input.password.is_some(), "computer updated");
            ok()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "No such computer."),
        Err(e) => db_error("update connection", e),
    }
}

async fn admin_delete_connection(State(app): AppState, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    match db::delete_connection(&app.pool, id).await {
        Ok(()) => {
            info!(admin = %admin.username, connection = id, "computer deleted");
            ok()
        }
        Err(e) => db_error("delete connection", e),
    }
}

async fn admin_sessions(State(app): AppState, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&app, &headers, false).await {
        return r;
    }
    let mut list: Vec<LiveSession> = app.live.lock().unwrap().values().cloned().collect();
    list.sort_by_key(|s| s.started);
    Json(list).into_response()
}

/// Media traffic per user and computer over the last 24 hours.
async fn admin_traffic(State(app): AppState, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&app, &headers, false).await {
        return r;
    }
    const SLOT: i64 = 1800;
    let since = db::now_unix() - 24 * 3600;
    let (rows, series) = tokio::join!(db::traffic_since(&app.pool, since), db::traffic_series(&app.pool, since, SLOT));
    match (rows, series) {
        (Ok(rows), Ok(series)) => {
            Json(json!({ "since": since, "now": db::now_unix(), "slot": SLOT, "rows": rows, "series": series }))
                .into_response()
        }
        (Err(e), _) | (_, Err(e)) => db_error("traffic", e),
    }
}

async fn admin_end_session(State(app): AppState, headers: HeaderMap, Path(id): Path<u64>) -> Response {
    let admin = match require_admin(&app, &headers, true).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let session = app.live.lock().unwrap().get(&id).cloned();
    let Some(s) = session else {
        return error(StatusCode::NOT_FOUND, "That session already ended.");
    };
    // Panic button: sign the user out and lock the account, so nobody at
    // their screen can reconnect or sign in again, even with the password.
    // An admin ending their own session is neither locked nor signed out here.
    let own = s.user_id == admin.id;
    let shut_out: sqlx::Result<()> = async {
        match (own, session_token(&headers)) {
            (true, Some(token)) => db::delete_other_sessions(&app.pool, s.user_id, &auth::token_hash(&token)).await,
            _ => db::delete_user_sessions(&app.pool, s.user_id).await,
        }?;
        if !own {
            db::set_user_flag(&app.pool, s.user_id, UserFlag::Locked, true).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = shut_out {
        return db_error("end session", e);
    }
    // Their other open sessions would still show the desktop.
    app.end_sessions_of(s.user_id);
    info!(admin = %admin.username, user = %s.username, connection = %s.connection, locked = !own, "session ended by admin, user signed out");
    ok()
}

// ---------- shared files ----------

/// One upload request carries at most this much (Cloudflare refuses request
/// bodies over 100 MB, so the page sends big files in parts).
const UPLOAD_PART_MAX: u64 = 64 << 20;
/// Largest file the page may upload.
const UPLOAD_MAX: u64 = 20 << 30;

/// The user's shared folder, created if missing; None if sharing is off.
async fn drive_dir(app: &App, user: &User) -> std::io::Result<Option<PathBuf>> {
    let Some(root) = app.config.drive_root.clone() else { return Ok(None) };
    let (name, id) = (user.username.clone(), user.id);
    tokio::task::spawn_blocking(move || files::user_dir(&root, &name, id).map(Some))
        .await
        .map_err(std::io::Error::other)?
}

/// The signed-in user and their shared folder, or the response to send instead.
async fn files_user(app: &App, headers: &HeaderMap) -> Result<(User, PathBuf), Response> {
    let Some(user) = current_user(app, headers).await else {
        return Err(error(StatusCode::UNAUTHORIZED, "Not signed in."));
    };
    match drive_dir(app, &user).await {
        Ok(Some(dir)) => Ok((user, dir)),
        Ok(None) => Err(error(StatusCode::NOT_FOUND, "File sharing is turned off.")),
        Err(e) => {
            warn!(username = %user.username, "shared folder unavailable: {e}");
            Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Your files are not available right now."))
        }
    }
}

fn fs_error(e: FsError) -> Response {
    match e {
        FsError::BadPath => error(StatusCode::BAD_REQUEST, "Windows cannot use that name."),
        FsError::NotFound => error(StatusCode::NOT_FOUND, "Not found. It may have been moved or deleted."),
        FsError::Io(e) => {
            warn!("shared files: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "Could not read or write the file.")
        }
    }
}

/// Runs blocking file work off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, FsError> + Send + 'static) -> Result<T, Response> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r.map_err(fs_error),
        Err(e) => Err(fs_error(FsError::Io(std::io::Error::other(e)))),
    }
}

#[derive(Deserialize)]
struct FilesQuery {
    #[serde(default)]
    path: String,
    /// Delete the file once it is sent (Download folder only), as Guacamole
    /// does with files Windows saves there.
    #[serde(default)]
    take: bool,
}

async fn files_list(State(app): AppState, headers: HeaderMap, Query(q): Query<FilesQuery>) -> Response {
    let (_, dir) = match files_user(&app, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match blocking(move || files::list(&files::resolve(&dir, &q.path)?)).await {
        Ok(entries) => ([NO_STORE], Json(json!({ "entries": entries }))).into_response(),
        Err(r) => r,
    }
}

const NO_STORE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "no-store");

async fn files_download(State(app): AppState, headers: HeaderMap, Query(q): Query<FilesQuery>) -> Response {
    use tokio::io::AsyncReadExt as _;
    let (user, dir) = match files_user(&app, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if q.take && !files::in_download(&q.path) {
        return error(StatusCode::BAD_REQUEST, "Only files in the Download folder are removed after download.");
    }
    let rel = q.path.clone();
    let (path, file, size, modified) = match blocking(move || {
        let path = files::resolve(&dir, &rel)?;
        let file = std::fs::File::open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(FsError::NotFound);
        }
        Ok((path, file, meta.len(), meta.modified().ok()))
    })
    .await
    {
        Ok(v) => v,
        Err(r) => return r,
    };
    info!(username = %user.username, path = %q.path, size, take = q.take, "file download");
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // Removed once the last byte is sent, unless Windows saved it again
    // meanwhile.
    let take = q.take.then(|| (path.clone(), size, modified, user.username.clone(), q.path.clone()));
    let stream = futures_util::stream::unfold(Some((tokio::fs::File::from_std(file), take)), |state| async move {
        let (mut file, take) = state?;
        let mut buf = vec![0u8; 256 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => {
                drop(file);
                if let Some((path, size, modified, username, rel)) = take {
                    let unchanged = tokio::fs::symlink_metadata(&path)
                        .await
                        .is_ok_and(|m| m.is_file() && m.len() == size && m.modified().ok() == modified);
                    if unchanged && tokio::fs::remove_file(&path).await.is_ok() {
                        info!(%username, path = %rel, "downloaded file removed from Download");
                    }
                }
                None
            }
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(axum::body::Bytes::from(buf)), Some((file, take))))
            }
            Err(e) => Some((Err(e), None)),
        }
    });
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_DISPOSITION, files::content_disposition(&name)),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}

#[derive(Deserialize)]
struct UploadQuery {
    /// Folder to put the file in.
    #[serde(default)]
    path: String,
    name: String,
    /// Chosen by the page for this upload; ties its parts together.
    id: String,
    /// Where this part starts in the file.
    offset: u64,
    /// This is the last part.
    #[serde(default)]
    done: bool,
}

/// Receives one part of a file. Parts collect outside the user's folder and
/// the finished file is moved in, so Windows never sees half a file. An
/// existing file of the same name is replaced.
async fn files_upload(
    State(app): AppState,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: axum::body::Body,
) -> Response {
    use futures_util::StreamExt as _;
    use tokio::io::AsyncWriteExt as _;
    if !same_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "Bad origin.");
    }
    let (user, dir) = match files_user(&app, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !files::valid_name(&q.name) {
        return error(StatusCode::BAD_REQUEST, "Windows cannot use that file name.");
    }
    let Some(root) = app.config.drive_root.clone() else {
        return error(StatusCode::NOT_FOUND, "File sharing is turned off.");
    };
    let folder = files::folder_name(&user.username, user.id);
    let (rel, id, offset) = (q.path.clone(), q.id.clone(), q.offset);
    let (target_dir, temp) = match blocking(move || {
        let target = files::resolve(&dir, &rel)?;
        if !target.is_dir() {
            return Err(FsError::NotFound);
        }
        if offset == 0 {
            files::clean_stale_uploads(&root);
        }
        Ok((target, files::upload_temp(&root, &folder, &id)?))
    })
    .await
    {
        Ok(v) => v,
        Err(r) => return r,
    };
    let opened = if offset == 0 {
        tokio::fs::File::create(&temp).await
    } else {
        tokio::fs::OpenOptions::new().append(true).open(&temp).await
    };
    let mut file = match opened {
        Ok(f) => f,
        Err(_) => return error(StatusCode::CONFLICT, "The upload was interrupted. Please upload the file again."),
    };
    match file.metadata().await {
        Ok(m) if m.len() == offset => {}
        _ => return error(StatusCode::CONFLICT, "The upload was interrupted. Please upload the file again."),
    }
    let mut got = 0u64;
    let mut stream = body.into_data_stream();
    let failed = |status, message: &str| {
        let temp = temp.clone();
        let r = error(status, message);
        async move {
            let _ = tokio::fs::remove_file(&temp).await;
            r
        }
    };
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return failed(StatusCode::BAD_REQUEST, "The upload was interrupted. Please upload the file again.").await;
        };
        got += chunk.len() as u64;
        if got > UPLOAD_PART_MAX || offset + got > UPLOAD_MAX {
            return failed(StatusCode::PAYLOAD_TOO_LARGE, "The file is too large (20 GB at most).").await;
        }
        if let Err(e) = file.write_all(&chunk).await {
            warn!(username = %user.username, "upload write failed: {e}");
            return failed(StatusCode::INSUFFICIENT_STORAGE, "Could not save the file on the server.").await;
        }
    }
    if let Err(e) = file.flush().await {
        warn!(username = %user.username, "upload write failed: {e}");
        return failed(StatusCode::INSUFFICIENT_STORAGE, "Could not save the file on the server.").await;
    }
    drop(file);
    let size = offset + got;
    if q.done {
        let dest = target_dir.join(&q.name);
        if tokio::fs::symlink_metadata(&dest).await.is_ok_and(|m| !m.is_file()) {
            return failed(StatusCode::CONFLICT, "A folder with that name is already there.").await;
        }
        if let Err(e) = tokio::fs::rename(&temp, &dest).await {
            warn!(username = %user.username, "upload rename failed: {e}");
            return failed(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the file on the server.").await;
        }
        info!(username = %user.username, path = %q.path, name = %q.name, size, "file upload");
    }
    Json(json!({ "size": size })).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt as _;

    use super::*;

    const HOST: &str = "portal.test";

    struct T {
        router: Router,
        pool: SqlitePool,
        _dir: TempDb,
    }

    struct TempDb(std::path::PathBuf);
    impl Drop for TempDb {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.0.display()));
            }
            let _ = std::fs::remove_dir_all(self.0.with_extension("drive"));
        }
    }

    async fn setup() -> T {
        let path = std::env::temp_dir().join(format!("rp-test-{}.db", auth::new_session_token().0));
        let pool = db::open(&format!("sqlite://{}", path.display())).await.unwrap();
        let config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            public_ip: "127.0.0.1".parse().unwrap(),
            udp_ports: (50000, 50001),
            db_url: String::new(),
            max_bitrate: 1_000_000,
            drive_root: Some(path.with_extension("drive")),
        };
        let router = router(config, pool.clone()).layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))));
        T { router, pool, _dir: TempDb(path) }
    }

    async fn add_user(pool: &SqlitePool, name: &str, pw: &str, admin: bool, totp: Option<&str>) -> i64 {
        let id = db::create_user(pool, name, &auth::hash_password(pw).unwrap(), admin, totp.is_none())
            .await
            .unwrap();
        if let Some(secret) = totp {
            sqlx::query("UPDATE users SET totp_secret = ? WHERE id = ?").bind(secret).bind(id).execute(pool).await.unwrap();
        }
        id
    }

    fn code(secret: &str) -> String {
        totp_rs::Builder::new()
            .with_secret(totp_rs::Secret::try_from_base32(secret).unwrap())
            .build_noncompliant()
            .generate_current()
            .to_string()
    }

    async fn call(t: &T, method: &str, path: &str, cookie: Option<&str>, origin: bool, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value, Option<String>) {
        let mut req = Request::builder().method(method).uri(path).header(header::HOST, HOST);
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, c);
        }
        if origin {
            req = req.header(header::ORIGIN, format!("https://{HOST}"));
        }
        let req = match body {
            Some(b) => req.header(header::CONTENT_TYPE, "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let res = t.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let cookie = res
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default(), cookie)
    }

    async fn login(t: &T, user: &str, pw: &str, otp: &str) -> (StatusCode, serde_json::Value, Option<String>) {
        call(t, "POST", "/api/login", None, true, Some(json!({ "username": user, "password": pw, "otp": otp }))).await
    }

    #[tokio::test]
    async fn admin_console() {
        let t = setup().await;
        let flame_secret = auth::new_totp_secret();
        let biker = add_user(&t.pool, "biker", "biker-pass", true, None).await;
        add_user(&t.pool, "flame", "flame-pass", true, Some(&flame_secret)).await;
        let worker = add_user(&t.pool, "worker", "worker-pass", false, None).await;

        // Admin without 2FA.
        let (s, me, cookie) = login(&t, "biker", "biker-pass", "").await;
        assert_eq!(s, StatusCode::OK, "{me}");
        assert_eq!(me["is_admin"], true);
        let biker_cookie = cookie.unwrap();

        // Admin with 2FA: code required, then accepted; the same code is not reusable.
        let (s, body, _) = login(&t, "flame", "flame-pass", "").await;
        assert_eq!((s, body["otp_required"].clone()), (StatusCode::UNAUTHORIZED, json!(true)));
        let c = code(&flame_secret);
        let (s, me, cookie) = login(&t, "flame", "flame-pass", &c).await;
        assert_eq!(s, StatusCode::OK, "{me}");
        assert_eq!(me["is_admin"], true);
        let flame_cookie = cookie.unwrap();
        let (s, _, _) = login(&t, "flame", "flame-pass", &c).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // Both admins see the console; a plain user does not.
        for ck in [&biker_cookie, &flame_cookie] {
            let (s, users, _) = call(&t, "GET", "/api/admin/users", Some(ck), false, None).await;
            assert_eq!(s, StatusCode::OK);
            assert_eq!(users.as_array().unwrap().len(), 3);
        }
        let (_, _, worker_cookie) = login(&t, "worker", "worker-pass", "").await;
        let worker_cookie = worker_cookie.unwrap();
        let (s, _, _) = call(&t, "GET", "/api/admin/users", Some(&worker_cookie), false, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = call(&t, "GET", "/api/admin/users", None, false, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // Computers: create, edit (password kept when empty), list.
        let new = json!({ "name": "VM-X", "hostname": "10.0.0.5", "port": 3389, "username": "u", "password": "p" });
        let (s, _, _) = call(&t, "POST", "/api/admin/connections", Some(&biker_cookie), false, Some(new.clone())).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "changes need a same-origin request");
        let (s, r, _) = call(&t, "POST", "/api/admin/connections", Some(&biker_cookie), true, Some(new)).await;
        assert_eq!(s, StatusCode::OK, "{r}");
        let cid = r["id"].as_i64().unwrap();
        let edit = json!({ "name": "VM-Y", "hostname": "10.0.0.6", "port": 3390, "username": "u2", "password": "" });
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/connections/{cid}"), Some(&flame_cookie), true, Some(edit)).await;
        assert_eq!(s, StatusCode::OK);
        let stored = db::connection_by_id(&t.pool, cid).await.unwrap().unwrap();
        assert_eq!((stored.name.as_str(), stored.port, stored.password.as_str()), ("VM-Y", 3390, "p"));

        // Users: create with a computer; it shows up in that user's list.
        let (s, r, _) = call(
            &t,
            "POST",
            "/api/admin/users",
            Some(&biker_cookie),
            true,
            Some(json!({ "username": "newbie", "password": "newbie-pass", "connections": [cid] })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{r}");
        let newbie = r["id"].as_i64().unwrap();
        let (s, body, _) = login(&t, "newbie", "newbie-pass", "").await;
        // 2FA is on by default: the first sign-in sets it up.
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let secret = body["otp_setup"]["secret"].as_str().unwrap().to_owned();
        assert!(body["otp_setup"]["qr"].as_str().unwrap().contains("<svg"));
        let (s, r, cookie) = login(&t, "newbie", "newbie-pass", &code(&secret)).await;
        assert_eq!(s, StatusCode::OK, "{r}");
        let (_, list, _) = call(&t, "GET", "/api/connections", cookie.as_deref(), false, None).await;
        assert_eq!(list, json!([{ "id": cid, "name": "VM-Y" }]));
        let (_, users, _) = call(&t, "GET", "/api/admin/users", Some(&biker_cookie), false, None).await;
        let row = users.as_array().unwrap().iter().find(|u| u["username"] == "newbie").unwrap();
        assert_eq!((row["totp_enrolled"].clone(), row["connections"].clone()), (json!(true), json!([cid])));

        // Duplicate name, self-lockout, disable.
        let (s, _, _) = call(&t, "POST", "/api/admin/users", Some(&biker_cookie), true,
            Some(json!({ "username": "flame", "password": "whatever1" }))).await;
        assert_eq!(s, StatusCode::CONFLICT);
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/users/{biker}"), Some(&biker_cookie), true,
            Some(json!({ "is_admin": false }))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/users/{newbie}"), Some(&flame_cookie), true,
            Some(json!({ "disabled": true }))).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = call(&t, "GET", "/api/connections", cookie.as_deref(), false, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "disabling signs the user out");

        // Locked: the right password gets the wrong-password answer, until unlocked.
        let (_, wrong, _) = login(&t, "worker", "not-the-pass", "").await;
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/users/{worker}"), Some(&biker_cookie), true,
            Some(json!({ "locked": true }))).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = call(&t, "GET", "/api/connections", Some(&worker_cookie), false, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "locking signs the user out");
        let (s, body, cookie) = login(&t, "worker", "worker-pass", "").await;
        assert_eq!((s, &body, cookie), (StatusCode::UNAUTHORIZED, &wrong, None));
        let (_, users, _) = call(&t, "GET", "/api/admin/users", Some(&biker_cookie), false, None).await;
        assert!(users.as_array().unwrap().iter().any(|u| u["username"] == "worker" && u["locked"] == true));
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/users/{biker}"), Some(&biker_cookie), true,
            Some(json!({ "locked": true }))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "an admin cannot lock themselves");
        call(&t, "POST", &format!("/api/admin/users/{worker}"), Some(&biker_cookie), true,
            Some(json!({ "locked": false }))).await;
        let (s, _, cookie) = login(&t, "worker", "worker-pass", "").await;
        assert_eq!(s, StatusCode::OK);
        let worker_cookie = cookie.unwrap();

        // Reset 2FA, change password, delete.
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/users/{newbie}"), Some(&biker_cookie), true,
            Some(json!({ "disabled": false, "reset_totp": true, "password": "another-pass" }))).await;
        assert_eq!(s, StatusCode::OK);
        let (s, body, _) = login(&t, "newbie", "another-pass", "").await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(body["otp_setup"]["secret"].as_str().unwrap() != secret);
        let (s, _, _) = call(&t, "DELETE", &format!("/api/admin/users/{newbie}"), Some(&biker_cookie), true, None).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = call(&t, "DELETE", &format!("/api/admin/connections/{cid}"), Some(&biker_cookie), true, None).await;
        assert_eq!(s, StatusCode::OK);
        let (_, sessions, _) = call(&t, "GET", "/api/admin/sessions", Some(&biker_cookie), false, None).await;
        assert_eq!(sessions, json!([]));

        // Traffic: two writes in the same bucket add up.
        db::add_traffic(&t.pool, biker, 7, 1000, 10, 30).await.unwrap();
        db::add_traffic(&t.pool, biker, 7, 500, 5, 30).await.unwrap();
        let (s, traffic, _) = call(&t, "GET", "/api/admin/traffic", Some(&biker_cookie), false, None).await;
        assert_eq!(s, StatusCode::OK);
        let row = &traffic["rows"][0];
        assert_eq!((row["username"].as_str(), row["bytes_out"].as_i64(), row["bytes_in"].as_i64(), row["seconds"].as_i64()),
            (Some("biker"), Some(1500), Some(15), Some(60)));
        assert_eq!(traffic["series"][0]["bytes"].as_i64(), Some(1515));
        let (s, _, _) = call(&t, "GET", "/api/admin/traffic", Some(&worker_cookie), false, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn own_password_change() {
        let t = setup().await;
        let id = add_user(&t.pool, "worker", "worker-pass", false, None).await;
        let (_, _, a) = login(&t, "worker", "worker-pass", "").await;
        let (_, _, b) = login(&t, "worker", "worker-pass", "").await;
        let (a, b) = (a.unwrap(), b.unwrap());
        let change = |cur: &str, new: &str| json!({ "current": cur, "new": new });

        let (s, _, _) = call(&t, "POST", "/api/password", Some(&a), false, Some(change("worker-pass", "fresh-pass"))).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "needs a same-origin request");
        let (s, _, _) = call(&t, "POST", "/api/password", None, true, Some(change("worker-pass", "fresh-pass"))).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, r, _) = call(&t, "POST", "/api/password", Some(&a), true, Some(change("wrong-pass", "fresh-pass"))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{r}");
        let (s, _, _) = call(&t, "POST", "/api/password", Some(&a), true, Some(change("worker-pass", "short"))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (s, r, _) = call(&t, "POST", "/api/password", Some(&a), true, Some(change("worker-pass", "fresh-pass"))).await;
        assert_eq!(s, StatusCode::OK, "{r}");
        // This browser stays signed in, the other one is signed out.
        let (s, _, _) = call(&t, "GET", "/api/me", Some(&a), false, None).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = call(&t, "GET", "/api/me", Some(&b), false, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _, _) = login(&t, "worker", "worker-pass", "").await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _, _) = login(&t, "worker", "fresh-pass", "").await;
        assert_eq!(s, StatusCode::OK);

        // No way for a user to touch their own 2FA.
        let (s, _, _) = call(&t, "POST", &format!("/api/admin/users/{id}"), Some(&a), true, Some(json!({ "reset_totp": true }))).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    async fn raw(t: &T, method: &str, path: &str, cookie: &str, body: &'static [u8]) -> (StatusCode, HeaderMap, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, format!("https://{HOST}"))
            .header(header::COOKIE, cookie)
            .body(Body::from(body))
            .unwrap();
        let res = t.router.clone().oneshot(req).await.unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        (status, headers, axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap().to_vec())
    }

    #[tokio::test]
    async fn shared_files() {
        let t = setup().await;
        let worker = add_user(&t.pool, "worker", "worker-pass", false, None).await;
        add_user(&t.pool, "other", "other-pass", false, None).await;
        let (_, _, a) = login(&t, "worker", "worker-pass", "").await;
        let (_, _, b) = login(&t, "other", "other-pass", "").await;
        let (a, b) = (a.unwrap(), b.unwrap());
        let id = "0123456789abcdef";

        let (s, r, _) = call(&t, "GET", "/api/files", None, false, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{r}");
        // A new folder holds only the Download folder.
        let names = |r: &serde_json::Value| -> Vec<String> {
            r["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_owned()).collect()
        };
        let (s, r, _) = call(&t, "GET", "/api/files", Some(&a), false, None).await;
        assert_eq!((s, names(&r)), (StatusCode::OK, vec!["Download".to_owned()]));

        // In two parts; the file appears only after the last one.
        let up = |name: &str, offset: u64, done: bool| {
            format!("/api/files/upload?path=&name={name}&id={id}&offset={offset}&done={done}")
        };
        let (s, _, _) = raw(&t, "POST", &up("r%C3%A9sum%C3%A9.txt", 0, false), &a, b"hello ").await;
        assert_eq!(s, StatusCode::OK);
        let (_, r, _) = call(&t, "GET", "/api/files", Some(&a), false, None).await;
        assert_eq!(names(&r), ["Download"]);
        let (s, _, _) = raw(&t, "POST", &up("r%C3%A9sum%C3%A9.txt", 3, true), &a, b"x").await;
        assert_eq!(s, StatusCode::CONFLICT, "a part out of step is refused");
        let (s, _, _) = raw(&t, "POST", &up("r%C3%A9sum%C3%A9.txt", 0, false), &a, b"hello ").await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = raw(&t, "POST", &up("r%C3%A9sum%C3%A9.txt", 6, true), &a, b"world").await;
        assert_eq!(s, StatusCode::OK);

        let (_, r, _) = call(&t, "GET", "/api/files", Some(&a), false, None).await;
        assert_eq!(names(&r), ["Download", "résumé.txt"]);
        assert_eq!(r["entries"][1]["size"], 11);
        let (s, h, body) = raw(&t, "GET", "/api/files/download?path=r%C3%A9sum%C3%A9.txt", &a, b"").await;
        assert_eq!((s, body.as_slice()), (StatusCode::OK, b"hello world".as_slice()));
        assert!(h[header::CONTENT_DISPOSITION].to_str().unwrap().contains("filename*=UTF-8''r%C3%A9sum%C3%A9.txt"));

        // A file taken from Download is gone once sent; take works only there.
        std::fs::write(t._dir.0.with_extension("drive").join("worker/Download/out.txt"), b"saved").unwrap();
        let (s, _, _) = raw(&t, "GET", "/api/files/download?path=r%C3%A9sum%C3%A9.txt&take=true", &a, b"").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _, body) = raw(&t, "GET", "/api/files/download?path=Download%2Fout.txt&take=true", &a, b"").await;
        assert_eq!((s, body.as_slice()), (StatusCode::OK, b"saved".as_slice()));
        assert!(!t._dir.0.with_extension("drive").join("worker/Download/out.txt").exists());

        // Each user sees only their own folder.
        let (_, r, _) = call(&t, "GET", "/api/files", Some(&b), false, None).await;
        assert_eq!(names(&r), ["Download"]);
        let (s, _, _) = raw(&t, "GET", "/api/files/download?path=..%2Fworker%2Fr%C3%A9sum%C3%A9.txt", &b, b"").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _, _) = raw(&t, "POST", &up("a%2Fb", 0, true), &a, b"x").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _, _) = raw(&t, "POST", &up("..", 0, true), &a, b"x").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
}
