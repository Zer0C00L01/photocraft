use std::env;
use std::path::PathBuf;
use std::time::Duration;

/// Runtime configuration for `photocraft-art-server`.
#[derive(Debug, Clone)]
pub struct Config {
    /// Socket address to bind (e.g. `0.0.0.0:8088`).
    pub bind_addr: String,
    /// Shared bearer secret for server-to-server calls (`POST /v1/sessions`, `POST /v1/sessions/{id}/export`).
    pub api_secret: String,
    /// Secret for signing/verifying customer-scoped HS256 WebSocket/session JWTs.
    pub jwt_secret: String,
    /// Optional local directory containing private TTF/OTF fonts (strictly server-side).
    pub fonts_dir: Option<PathBuf>,
    /// Maximum concurrent active editing sessions.
    pub max_sessions: usize,
    /// Idle session time-to-live.
    pub session_ttl: Duration,
    /// Maximum allowed HTTP body / SVG size in bytes.
    pub max_payload_bytes: usize,
    /// Strict CORS allowlist of origins (e.g. `https://www.jam4apparel.com`).
    pub allowed_origins: Vec<String>,
    /// Maximum pixel dimension for real-time WebSocket preview PNGs.
    pub preview_max_dim: u32,
    /// Debounce window for rapid WebSocket edits before re-rendering preview.
    pub debounce_ms: u64,
    /// Allow non-HTTPS `svg_url` fetches (only for local integration tests; false in production).
    pub allow_http_svg_url: bool,
}

impl Config {
    /// Load configuration from environment variables.
    pub fn from_env() -> Result<Self, String> {
        let api_secret = env::var("ART_SERVER_API_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| "ART_SERVER_API_SECRET must be set and non-empty".to_string())?;

        let jwt_secret = env::var("ART_SERVER_JWT_SECRET").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| api_secret.clone());

        let bind_addr = env::var("ART_SERVER_BIND").unwrap_or_else(|_| "0.0.0.0:8088".to_string());
        let fonts_dir = env::var("ART_SERVER_FONTS_DIR").ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from);

        let max_sessions = parse_env("MAX_SESSIONS", 32usize)?;
        let session_ttl_secs = parse_env("SESSION_TTL_SECS", 1800u64)?;
        let max_payload_bytes = parse_env("MAX_PAYLOAD_BYTES", 12 * 1024 * 1024usize)?;
        let preview_max_dim = parse_env("PREVIEW_MAX_DIM", 1000u32)?;
        let debounce_ms = parse_env("DEBOUNCE_MS", 80u64)?;

        let allowed_origins =
            env::var("ALLOWED_ORIGINS").unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string).collect();

        Ok(Self {
            bind_addr,
            api_secret,
            jwt_secret,
            fonts_dir,
            max_sessions: max_sessions.max(1),
            session_ttl: Duration::from_secs(session_ttl_secs.max(10)),
            max_payload_bytes: max_payload_bytes.max(64 * 1024),
            allowed_origins,
            preview_max_dim: preview_max_dim.clamp(128, 2400),
            debounce_ms: debounce_ms.clamp(10, 2000),
            allow_http_svg_url: false,
        })
    }

    /// Minimal test configuration with deterministic secrets and short debounce.
    pub fn for_test(api_secret: impl Into<String>) -> Self {
        let secret = api_secret.into();
        Self {
            bind_addr: "127.0.0.1:0".to_string(),
            jwt_secret: format!("{secret}-jwt"),
            api_secret: secret,
            fonts_dir: None,
            max_sessions: 32,
            session_ttl: Duration::from_secs(1800),
            max_payload_bytes: 12 * 1024 * 1024,
            allowed_origins: vec!["https://www.jam4apparel.com".to_string()],
            preview_max_dim: 600,
            debounce_ms: 25,
            allow_http_svg_url: true,
        }
    }
}

fn parse_env<T>(key: &str, default: T) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match env::var(key) {
        Ok(raw) if !raw.trim().is_empty() => raw.trim().parse::<T>().map_err(|e| format!("invalid {key}={raw:?}: {e}")),
        _ => Ok(default),
    }
}
