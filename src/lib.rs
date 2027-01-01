//! FrameTray — 100% local, cross-platform tray-only screen capture, recording,
//! FFmpeg frame-extraction, and live-streaming daemon with native MCP & APIs.

pub mod api;
pub mod cache;
pub mod capture;
pub mod config;
pub mod engine;
pub mod events;
pub mod ffmpeg;
pub mod mcp;
pub mod models;
pub mod storage;
pub mod tray;
pub mod voxtray;

pub use config::AppConfig;
pub use engine::FrameTrayEngine;
pub use events::EventBus;
pub use models::*;
pub use storage::Storage;
