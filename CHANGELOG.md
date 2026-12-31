# Changelog

All notable changes to FrameTray are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.1] - 2026-12-31

### Fixed
- **FFmpeg 9.0/9.1 compatibility**: replaced the removed `-vsync vfr` flag with `-fps_mode vfr` (supported since FFmpeg 5.1 through 9.x+) in both frame extraction and dual-branch live recording pipelines (`src/ffmpeg/pipeline.rs`), and modernized `-vcodec mjpeg` to `-c:v mjpeg`.

## [0.1.0] - 2026-12-31

### Added
- **Cross-platform tray-only daemon** (`tray-icon` + `tao` under `--features tray`) with programmatic 32×32 RGBA state badges (Slate = Idle, Crimson = Recording, Amber = Paused, Cyan = Streaming), macOS `ActivationPolicy::Accessory` Dock hiding, **Frame Preset** and **Extraction Mode** quick-switch submenus, and `--headless` mode for servers/CI.
- **Single-capture dual-branch FFmpeg pipeline** writing crash-safe `.mkv` video while streaming `image2pipe` frames with `showinfo` PTS parsing, `hybrid`/`scene`/`fps`/`range` modes, 64-bit `dHash` perceptual deduplication, tiled contact sheets, hardware encoder auto-fallback to `libx264`, and rolling DVR clip buffer (`save_clip_buffer`).
- **Cross-platform capture backends** (`Windows` `ddagrab`/`gdigrab`, `macOS` `avfoundation` + ScreenCaptureKit notes, `Linux` X11 `x11grab` / Wayland portal guidance, plus headless `SyntheticCaptureBackend` using FFmpeg `lavfi` `testsrc`).
- **Bundled SQLite3 + WAL + FTS5 storage** with session/frame/sheet/event/webhook tables, BM25 full-text search, atomic `manifest.json` writes, and `data_dir`-scoped video retention pruning.
- **REST, Live Streaming & Webhooks (`127.0.0.1:4830`)**:
  - Full `/api/v1/*` surface including `GET /api/v1/context/recent` and `GET/PATCH /api/v1/config/extraction`.
  - Real-time `SSE`, `WebSocket`, and `MJPEG` streams.
  - HMAC-SHA256 signed local webhooks with 50-entry delivery log ring buffer.
  - Constant-time Bearer / `?token=` auth, loopback `Origin` guard, secret redaction, and strict canonicalized path-traversal guards.
- **Dual-transport Native MCP Server (`2025-03-26`)**:
  - **19 tools**, **9 resources** (including `frametray://context/recent`), and **3 prompts** over Streamable HTTP (`POST/GET/DELETE /mcp` with `resources/subscribe` SSE notifications) and `stdio` (`frametray mcp` bridge by default, or `--standalone`).
  - Token-saving `only_if_changed` + `last_hash` diffing and bounded inline images (`max_inline` default `6`, hard cap `20`).
- **Optional VoxTray (`:4829`) Companion Bridge**: mirrors recording start/pause/resume/stop, aligns live SSE transcript cues into `events.jsonl`, and combines frames + sheets + events + transcript in `frametray_get_meeting_bundle`.
- **CLI & Release Automation**: `run [--headless] [--auto-record] [--synthetic]`, `mcp [--standalone] [--url] [--api-key]`, `capture`, `extract`, `devices`, `config {init,show}`, GitHub Pages showcase (`docs/`), and cross-platform CI/release workflow (`linux-x64`, `win-x64`, `osx-arm64`, `osx-x64` with `SHA256SUMS.txt`).
