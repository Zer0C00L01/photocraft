use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};

use crate::auth::{AuthError, extract_bearer, mint_session_token, verify_api_secret, verify_session_token};
use crate::config::Config;
use crate::fonts::FontRegistry;
use crate::render::{ExportFormat, ExportRequestParams, GeneratedArtifact, export_artifacts, render_preview_png};
use crate::session::{ArtSession, CreateSessionParams, SessionStore};
use crate::svg_edit::{EditOp, apply_edits, validate_op};

/// Shared application state injected into Axum handlers.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub fonts: Arc<FontRegistry>,
    pub sessions: Arc<SessionStore>,
    pub http_client: reqwest::Client,
}

impl AppState {
    pub fn new(config: Config, fonts: Arc<FontRegistry>) -> Self {
        let sessions = Arc::new(SessionStore::new(config.max_sessions, config.session_ttl));
        let http_client = reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap_or_default();
        Self { config: Arc::new(config), fonts, sessions, http_client }
    }
}

/// Build the complete Axum router with strict CORS allowlist, payload limits, and tracing.
pub fn build_router(state: AppState) -> Router {
    let cors = build_cors(&state.config.allowed_origins);
    let max_body = state.config.max_payload_bytes;

    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/sessions", post(create_session))
        .route("/v1/sessions/{session_id}/ws", get(session_ws))
        .route("/v1/sessions/{session_id}/export", post(export_session))
        .layer(DefaultBodyLimit::max(max_body))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn build_cors(allowed_origins: &[String]) -> CorsLayer {
    let origins: Vec<HeaderValue> = allowed_origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()).collect();

    let allow_origin = if origins.is_empty() { AllowOrigin::list(Vec::<HeaderValue>::new()) } else { AllowOrigin::list(origins) };

    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([axum::http::header::AUTHORIZATION, axum::http::header::CONTENT_TYPE])
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    active_sessions: usize,
    loaded_fonts: usize,
}

async fn healthz(State(state): State<AppState>) -> Json<HealthResponse> {
    let active_sessions = state.sessions.active_count().await;
    Json(HealthResponse { status: "ok", version: env!("CARGO_PKG_VERSION"), active_sessions, loaded_fonts: state.fonts.total_faces() })
}

#[derive(Deserialize)]
pub struct CreateSessionRequest {
    pub design_id: String,
    #[serde(default)]
    pub editable_id: Option<String>,
    pub customer_session_id: String,
    #[serde(default)]
    pub svg_url: Option<String>,
    #[serde(default)]
    pub svg: Option<String>,
    #[serde(default)]
    pub slots: Value,
    #[serde(default)]
    pub initial_ops: Vec<EditOp>,
    #[serde(default = "default_print_width_in")]
    pub print_width_in: f32,
    #[serde(default = "default_print_height_in")]
    pub print_height_in: f32,
}

fn default_print_width_in() -> f32 {
    12.0
}

fn default_print_height_in() -> f32 {
    14.0
}

#[derive(Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub session_id: String,
    pub ws_token: String,
    pub expires_at: String,
    pub revision: u64,
    #[serde(default)]
    pub artwork_layers: Vec<crate::artwork_layers::ArtworkLayer>,
}

async fn create_session(State(state): State<AppState>, headers: HeaderMap, Json(req): Json<CreateSessionRequest>) -> Response {
    let auth_header = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    if let Err(err) = verify_api_secret(auth_header, &state.config.api_secret) {
        return auth_error_response(err);
    }

    if req.design_id.trim().is_empty() || req.customer_session_id.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "design_id and customer_session_id are required");
    }

    for op in &req.initial_ops {
        if let Err(err) = validate_op(op) {
            return json_error(StatusCode::BAD_REQUEST, &err.to_string());
        }
    }

    let base_svg = match resolve_base_svg(&state, req.svg, req.svg_url).await {
        Ok(svg) => svg,
        Err((status, msg)) => return json_error(status, &msg),
    };

    // Older or unusual SVGs can still be edited if artwork layers cannot be listed.
    let artwork_layers = crate::artwork_layers::list_artwork_layers(&base_svg).unwrap_or_default();

    let (session_id, expires_at, revision) = match state
        .sessions
        .create(CreateSessionParams {
            design_id: req.design_id,
            editable_id: req.editable_id,
            customer_session_id: req.customer_session_id.clone(),
            base_svg,
            slots: req.slots,
            initial_ops: req.initial_ops,
            print_width_in: req.print_width_in,
            print_height_in: req.print_height_in,
        })
        .await
    {
        Ok(created) => created,
        Err(msg) => return json_error(StatusCode::SERVICE_UNAVAILABLE, msg),
    };

    let ws_token = match mint_session_token(&state.config.jwt_secret, &session_id, &req.customer_session_id, expires_at) {
        Ok(t) => t,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to mint session token");
        }
    };

    info!(session_id = %session_id, "created art editing session");
    (StatusCode::CREATED, Json(CreateSessionResponse { session_id, ws_token, expires_at: expires_at.to_rfc3339(), revision, artwork_layers })).into_response()
}

async fn resolve_base_svg(state: &AppState, inline_svg: Option<String>, svg_url: Option<String>) -> Result<String, (StatusCode, String)> {
    let svg = match (inline_svg, svg_url) {
        (Some(s), _) if !s.trim().is_empty() => s,
        (_, Some(url)) if !url.trim().is_empty() => fetch_svg_url(state, url.trim()).await?,
        _ => {
            return Err((StatusCode::BAD_REQUEST, "either svg or svg_url must be provided".to_string()));
        }
    };

    if svg.len() > state.config.max_payload_bytes {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "SVG exceeds max payload size".to_string()));
    }
    if !svg.contains("<svg") {
        return Err((StatusCode::BAD_REQUEST, "provided payload does not appear to be an SVG".to_string()));
    }
    Ok(svg)
}

async fn fetch_svg_url(state: &AppState, url: &str) -> Result<String, (StatusCode, String)> {
    let is_https = url.starts_with("https://");
    let is_http = url.starts_with("http://");
    if !is_https && !(state.config.allow_http_svg_url && is_http) {
        return Err((StatusCode::BAD_REQUEST, "svg_url must use https://".to_string()));
    }

    let resp = state.http_client.get(url).send().await.map_err(|e| (StatusCode::BAD_GATEWAY, format!("failed to fetch svg_url: {e}")))?;

    if !resp.status().is_success() {
        return Err((StatusCode::BAD_GATEWAY, format!("svg_url returned HTTP {}", resp.status())));
    }

    let bytes = resp.bytes().await.map_err(|e| (StatusCode::BAD_GATEWAY, format!("failed to read svg_url: {e}")))?;

    if bytes.len() > state.config.max_payload_bytes {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "fetched SVG exceeds max payload size".to_string()));
    }

    String::from_utf8(bytes.to_vec()).map_err(|_| (StatusCode::BAD_REQUEST, "fetched SVG is not valid UTF-8".to_string()))
}

#[derive(Deserialize)]
struct WsQuery {
    #[serde(default)]
    token: Option<String>,
}

async fn session_ws(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let bearer = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    let token = query.token.as_deref().filter(|s| !s.trim().is_empty()).or_else(|| extract_bearer(bearer));

    let Some(token) = token else {
        return auth_error_response(AuthError::Missing);
    };

    if let Err(err) = verify_session_token(token, &state.config.jwt_secret, &session_id) {
        return auth_error_response(err);
    }

    let Some(session) = state.sessions.get(&session_id).await else {
        return json_error(StatusCode::NOT_FOUND, "session not found or expired");
    };

    let ws = match ws {
        Ok(u) => u,
        Err(rej) => return rej.into_response(),
    };
    let state_clone = state.clone();
    ws.max_message_size(state.config.max_payload_bytes).on_upgrade(move |socket| handle_ws_connection(socket, state_clone, session))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WsClientOp {
    SetText {
        slot: String,
        text: String,
    },
    SetFont {
        slot: String,
        font_family: String,
        #[serde(default)]
        font_size: Option<f32>,
        #[serde(default)]
        font_weight: Option<String>,
        #[serde(default)]
        font_style: Option<String>,
    },
    SetColor {
        #[serde(default)]
        color_id: Option<String>,
        #[serde(default)]
        slot: Option<String>,
        hex: String,
        #[serde(default)]
        attr: Option<String>,
    },
    SetVisibility {
        target: String,
        visible: bool,
    },
    SetTransform {
        target: String,
        #[serde(default)]
        dx: f32,
        #[serde(default)]
        dy: f32,
        #[serde(default)]
        scale: Option<f32>,
        #[serde(default)]
        rotation: Option<f32>,
    },
    Undo,
    Redo,
    Reset,
    Ping,
}

async fn handle_ws_connection(socket: WebSocket, state: AppState, session: Arc<Mutex<ArtSession>>) {
    let (mut sender, mut receiver) = socket.split();
    let debounce = Duration::from_millis(state.config.debounce_ms);

    // Send initial state and preview immediately upon connect.
    if send_state_frame(&mut sender, &session).await.is_err() {
        return;
    }
    if send_preview_frame(&mut sender, &state, &session).await.is_err() {
        return;
    }

    let mut pending_render = false;
    let sleep = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            () = &mut sleep, if pending_render => {
                pending_render = false;
                if send_preview_frame(&mut sender, &state, &session).await.is_err() {
                    break;
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match handle_client_text(&text, &state, &session).await {
                            Ok(WsAction::StateChanged) => {
                                if send_state_frame(&mut sender, &session).await.is_err() {
                                    break;
                                }
                                pending_render = true;
                                sleep.as_mut().reset(Instant::now() + debounce);
                            }
                            Ok(WsAction::Pong) => {
                                let pong = json!({ "type": "pong" }).to_string();
                                if sender.send(Message::Text(pong.into())).await.is_err() {
                                    break;
                                }
                            }
                            Ok(WsAction::Noop) => {
                                if send_state_frame(&mut sender, &session).await.is_err() {
                                    break;
                                }
                            }
                            Err(msg) => {
                                let err_frame = json!({ "type": "error", "message": msg }).to_string();
                                if sender.send(Message::Text(err_frame.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        debug!(error = %err, "websocket receive error");
                        break;
                    }
                }
            }
        }
    }
}

enum WsAction {
    StateChanged,
    Noop,
    Pong,
}

async fn handle_client_text(text: &str, state: &AppState, session: &Arc<Mutex<ArtSession>>) -> Result<WsAction, String> {
    let op: WsClientOp = serde_json::from_str(text).map_err(|e| format!("invalid edit message: {e}"))?;

    let mut guard = session.lock().await;
    guard.touch(state.sessions.ttl());

    match op {
        WsClientOp::Ping => Ok(WsAction::Pong),
        WsClientOp::Undo => {
            if guard.edit_state.undo() {
                Ok(WsAction::StateChanged)
            } else {
                Ok(WsAction::Noop)
            }
        }
        WsClientOp::Redo => {
            if guard.edit_state.redo() {
                Ok(WsAction::StateChanged)
            } else {
                Ok(WsAction::Noop)
            }
        }
        WsClientOp::Reset => {
            if guard.edit_state.reset() {
                Ok(WsAction::StateChanged)
            } else {
                Ok(WsAction::Noop)
            }
        }
        other => {
            let edit_op = match other {
                WsClientOp::SetText { slot, text } => EditOp::SetText { slot, text },
                WsClientOp::SetFont { slot, font_family, font_size, font_weight, font_style } => {
                    EditOp::SetFont { slot, font_family, font_size, font_weight, font_style }
                }
                WsClientOp::SetColor { color_id, slot, hex, attr } => EditOp::SetColor { color_id, slot, hex, attr },
                WsClientOp::SetVisibility { target, visible } => EditOp::SetVisibility { target, visible },
                WsClientOp::SetTransform { target, dx, dy, scale, rotation } => EditOp::SetTransform { target, dx, dy, scale, rotation },
                WsClientOp::Undo | WsClientOp::Redo | WsClientOp::Reset | WsClientOp::Ping => {
                    return Ok(WsAction::Noop);
                }
            };
            guard.edit_state.apply(edit_op).map_err(|e| e.to_string())?;
            Ok(WsAction::StateChanged)
        }
    }
}

async fn send_state_frame(sender: &mut futures_util::stream::SplitSink<WebSocket, Message>, session: &Arc<Mutex<ArtSession>>) -> Result<(), ()> {
    let payload = {
        let guard = session.lock().await;
        json!({
            "type": "state",
            "revision": guard.edit_state.revision(),
            "can_undo": guard.edit_state.can_undo(),
            "can_redo": guard.edit_state.can_redo(),
            "ops": guard.edit_state.ops(),
        })
        .to_string()
    };
    sender.send(Message::Text(payload.into())).await.map_err(|_| ())
}

async fn send_preview_frame(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    state: &AppState,
    session: &Arc<Mutex<ArtSession>>,
) -> Result<(), ()> {
    let (base_svg, ops, revision) = {
        let guard = session.lock().await;
        (guard.base_svg.clone(), guard.edit_state.ops().to_vec(), guard.edit_state.revision())
    };

    let fonts = state.fonts.svg_db();
    let max_dim = state.config.preview_max_dim;
    let rendered = tokio::task::spawn_blocking(move || {
        let edited = apply_edits(&base_svg, &ops).map_err(|e| e.to_string())?;
        render_preview_png(&edited, &fonts, max_dim).map_err(|e| e.to_string())
    })
    .await;

    let frame = match rendered {
        Ok(Ok((width, height, bytes))) => json!({
            "type": "preview",
            "revision": revision,
            "width": width,
            "height": height,
            "format": "png",
            "data_base64": STANDARD.encode(&bytes),
        })
        .to_string(),
        Ok(Err(msg)) => json!({ "type": "error", "message": msg }).to_string(),
        Err(err) => json!({ "type": "error", "message": format!("render task failed: {err}") }).to_string(),
    };

    sender.send(Message::Text(frame.into())).await.map_err(|_| ())
}

#[derive(Deserialize, Default)]
pub struct UploadTargets {
    #[serde(default)]
    pub png_300dpi_url: Option<String>,
    #[serde(default)]
    pub dtf_tiff_url: Option<String>,
    #[serde(default)]
    pub proof_png_url: Option<String>,
    #[serde(default)]
    pub svg_print_url: Option<String>,
}

impl UploadTargets {
    fn url_for(&self, format: ExportFormat) -> Option<&str> {
        match format {
            ExportFormat::Png300dpi => self.png_300dpi_url.as_deref(),
            ExportFormat::DtfTiff => self.dtf_tiff_url.as_deref(),
            ExportFormat::ProofPng => self.proof_png_url.as_deref(),
            ExportFormat::SvgPrint => self.svg_print_url.as_deref(),
        }
    }
}

#[derive(Deserialize, Default)]
pub struct ExportRequest {
    #[serde(default)]
    pub formats: Vec<ExportFormat>,
    #[serde(default)]
    pub print_width_in: Option<f32>,
    #[serde(default)]
    pub print_height_in: Option<f32>,
    #[serde(default)]
    pub dtf_contract_px: Option<f32>,
    #[serde(default)]
    pub upload_targets: UploadTargets,
    #[serde(default)]
    pub include_base64: Option<bool>,
}

#[derive(Serialize, Deserialize)]
pub struct ExportArtifactResponse {
    pub uploaded: bool,
    pub bytes: usize,
    pub content_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ExportResponse {
    pub session_id: String,
    pub revision: u64,
    pub artifacts: HashMap<String, ExportArtifactResponse>,
}

async fn export_session(State(state): State<AppState>, Path(session_id): Path<String>, headers: HeaderMap, body: Option<Json<ExportRequest>>) -> Response {
    let auth_header = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());

    if let Err(err) = authorize_export(auth_header, &state.config, &session_id) {
        return auth_error_response(err);
    }

    let Some(session) = state.sessions.get(&session_id).await else {
        return json_error(StatusCode::NOT_FOUND, "session not found or expired");
    };

    let req = body.map(|Json(r)| r).unwrap_or_default();
    let formats = if req.formats.is_empty() { vec![ExportFormat::Png300dpi, ExportFormat::DtfTiff, ExportFormat::ProofPng] } else { req.formats };

    let (base_svg, ops, revision, width_in, height_in) = {
        let mut guard = session.lock().await;
        guard.touch(state.sessions.ttl());
        (
            guard.base_svg.clone(),
            guard.edit_state.ops().to_vec(),
            guard.edit_state.revision(),
            req.print_width_in.unwrap_or(guard.print_width_in),
            req.print_height_in.unwrap_or(guard.print_height_in),
        )
    };

    let params = ExportRequestParams { formats, print_width_in: width_in, print_height_in: height_in, dtf_contract_px: req.dtf_contract_px.unwrap_or(1.0) };
    let fonts = state.fonts.svg_db();

    let generated = tokio::task::spawn_blocking(move || {
        let edited_svg = apply_edits(&base_svg, &ops).map_err(|e| e.to_string())?;
        export_artifacts(&edited_svg, &fonts, &params).map_err(|e| e.to_string())
    })
    .await;

    let artifacts_raw = match generated {
        Ok(Ok(list)) => list,
        Ok(Err(msg)) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
        Err(err) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("export task panicked: {err}"));
        }
    };

    let mut response_map = HashMap::new();
    for artifact in artifacts_raw {
        let key = format_key(artifact.format);
        let entry = match deliver_artifact(&state.http_client, artifact, req.upload_targets.url_for(artifact_format_from_key(key)), req.include_base64).await {
            Ok(item) => item,
            Err(msg) => return json_error(StatusCode::BAD_GATEWAY, &msg),
        };
        response_map.insert(key.to_string(), entry);
    }

    info!(session_id = %session_id, revision, artifacts = response_map.len(), "exported art session");
    (StatusCode::OK, Json(ExportResponse { session_id, revision, artifacts: response_map })).into_response()
}

fn authorize_export(auth_header: Option<&str>, config: &Config, session_id: &str) -> Result<(), AuthError> {
    if verify_api_secret(auth_header, &config.api_secret).is_ok() {
        return Ok(());
    }
    let token = extract_bearer(auth_header).ok_or(AuthError::Missing)?;
    verify_session_token(token, &config.jwt_secret, session_id).map(|_| ())
}

async fn deliver_artifact(
    http_client: &reqwest::Client,
    artifact: GeneratedArtifact,
    upload_url: Option<&str>,
    include_base64: Option<bool>,
) -> Result<ExportArtifactResponse, String> {
    let bytes_len = artifact.bytes.len();
    let uploaded = if let Some(url) = upload_url.filter(|u| !u.trim().is_empty()) {
        let resp = http_client
            .put(url)
            .header(reqwest::header::CONTENT_TYPE, artifact.content_type)
            .body(artifact.bytes.clone())
            .send()
            .await
            .map_err(|e| format!("upload PUT failed: {e}"))?;
        if !resp.status().is_success() {
            warn!(status = %resp.status(), "signed upload URL rejected artifact");
            return Err(format!("upload PUT returned HTTP {}", resp.status()));
        }
        true
    } else {
        false
    };

    let want_b64 = include_base64.unwrap_or(!uploaded);
    let data_base64 = want_b64.then(|| STANDARD.encode(&artifact.bytes));

    Ok(ExportArtifactResponse {
        uploaded,
        bytes: bytes_len,
        content_type: artifact.content_type.to_string(),
        width: artifact.width,
        height: artifact.height,
        data_base64,
    })
}

fn format_key(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Png300dpi => "png_300dpi",
        ExportFormat::DtfTiff => "dtf_tiff",
        ExportFormat::ProofPng => "proof_png",
        ExportFormat::SvgPrint => "svg_print",
    }
}

fn artifact_format_from_key(key: &str) -> ExportFormat {
    match key {
        "dtf_tiff" => ExportFormat::DtfTiff,
        "proof_png" => ExportFormat::ProofPng,
        "svg_print" => ExportFormat::SvgPrint,
        _ => ExportFormat::Png300dpi,
    }
}

fn auth_error_response(err: AuthError) -> Response {
    let status = match err {
        AuthError::Missing | AuthError::Invalid | AuthError::Expired => StatusCode::UNAUTHORIZED,
        AuthError::WrongSession => StatusCode::FORBIDDEN,
    };
    json_error(status, &err.to_string())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
