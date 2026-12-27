//! Headless PhotoCraft HTTP + WebSocket backend for Jam 4 Apparel's customer Art Studio editor.
#![forbid(unsafe_code)]

pub mod artwork_layers;
pub mod auth;
pub mod config;
pub mod fonts;
pub mod render;
pub mod routes;
pub mod session;
pub mod svg_edit;
mod text_effects;

pub use config::Config;
pub use fonts::FontRegistry;
pub use routes::{AppState, build_router};
