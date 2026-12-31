# FrameTray

[![Website & Downloads](https://img.shields.io/badge/Website-lnreddy--labs.github.io%2Fframetray-06b6d4?style=flat-square)](https://lnreddy-labs.github.io/frametray/)
[![Latest Release](https://img.shields.io/github/v/release/lnreddy-labs/frametray?style=flat-square&label=Release)](https://github.com/lnreddy-labs/frametray/releases/latest)
[![CI & Release](https://img.shields.io/github/actions/workflow/status/lnreddy-labs/frametray/release.yml?branch=main&style=flat-square&label=CI)](https://github.com/lnreddy-labs/frametray/actions/workflows/release.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-818cf8?style=flat-square)](LICENSE)

**100% local, cross-platform tray-only screen capture, recording, FFmpeg frame-extraction, and live-streaming daemon with native MCP, REST, WebSocket, SSE, MJPEG, and Webhook APIs.**

- **Website & Downloads:** https://lnreddy-labs.github.io/frametray/
- **Releases & Checksums (`SHA256SUMS.txt`):** https://github.com/lnreddy-labs/frametray/releases/latest
- **Changelog:** [CHANGELOG.md](CHANGELOG.md)

| Daemon | Default Address | Role |
| :--- | :--- | :--- |
| **[VoxTray](https://github.com/lnreddy-labs/voxtray)** | `http://127.0.0.1:4829` | **Ears** — local dual-channel audio & TinyASR transcripts |
| **FrameTray** | `http://127.0.0.1:4830` | **Eyes** — screen capture, FFmpeg `dHash` dedup, contact sheets, DVR & live streams |
| **[DeskTray](https://github.com/lnreddy-labs/desktray)** | `http://127.0.0.1:4831` | **Hands** — UIA3 `@e` ref-graph, raw Chrome CDP `@w` ref-graph, `F12` kill switch |
| **Any MCP Client** | stdio / HTTP | **Brain** — Claude Desktop, Cursor, Antigravity, VS Code, or custom agents |

FrameTray pairs natively with **VoxTray** (meeting transcripts merged into `frametray_get_meeting_bundle`) and **DeskTray** (post-action visual verification frames via `:4830`).

- **Local-first & zero cloud**: all recordings, extracted frames, SQLite FTS5 indexes, and streams stay on your machine.
- **Tray-only (or headless)**: native system tray icon with programmatic 32×32 RGBA status badges (Slate = Idle, Crimson = Recording, Amber = Paused, Cyan = Streaming) — zero window clutter, zero external PNG assets.
- **Single-capture dual-branch FFmpeg pipeline**: simultaneously writes a `.mkv` recording (with rolling DVR clip buffer) and streams `image2pipe` frames through `showinfo` scene detection + 64-bit perceptual dHash deduplication.
- **AI-ready MCP server (dual transport)**: exposes **19 tools**, **9 resources**, and **3 prompts** over both **Streamable HTTP** (`POST/GET /mcp`) and **`stdio`** (bridge or standalone).
- **VoxTray pairing**: automatically mirrors recording lifecycle (`start`/`pause`/`resume`/`stop`), ingests live transcript cues over SSE, and merges frames + contact sheets + events + transcripts via `frametray_get_meeting_bundle`.

---

## Architecture

```text
+--------------------------------------------------------------------------+
|                           FrameTray Daemon (:4830)                       |
|                                                                          |
|  +-----------------------+    +---------------------------------------+  |
|  | System Tray (optional)|    | Capture Backends (CaptureBackend)     |  |
|  |  --features tray      |    |  - Windows: ddagrab / gdigrab         |  |
|  |  Idle / Rec / Paused  |    |  - macOS:   avfoundation / SCK notes  |  |
|  |  Streaming badge      |    |  - Linux:   X11 x11grab / Wayland     |  |
|  +----------+------------+    |  - Synthetic: FFmpeg lavfi testsrc    |  |
|             |                 +-------------------+-------------------+  |
|             v                                     |                      |
|  +----------+-------------------------------------+-------------------+  |
|  |                        FrameTrayEngine                             |  |
|  |   Dual-branch FFmpeg  |  dHash Dedup  |  Contact Sheets  |  DVR    |  |
|  +-----+-----------------------------+---------------------------+----+  |
|        |                             |                           |       |
|        v                             v                           v       |
|  +-----------+               +---------------+           +------------+  |
|  | SQLite    |               |   EventBus    |           | VoxTray    |  |
|  | + FTS5    |               |  (broadcast)  |           | Client     |  |
|  +-----+-----+               +-------+-------+           | (:4829)    |  |
|        |                             |                   +------+-----+  |
|        v                             v                          ^        |
|  +--------------------------------------------------------------+-----+  |
|  |  REST (/api/v1/*) | SSE | WS | MJPEG | Webhooks (HMAC) | MCP (/mcp)|  |
|  +--------------------------------------------------------------------+  |
+--------------------------------------------------------------------------+
                                       ^
                                       |  http://127.0.0.1:4830
                                       v
                AI Clients (Claude, Cursor, VS Code, Custom Agents)
                      Streamable HTTP  or  `frametray mcp` stdio
```

---

## VoxTray Pairing (`:4829` + `:4830`)

FrameTray and VoxTray run side by side on loopback with complementary roles:

| Daemon | Default Address | Role |
| :--- | :--- | :--- |
| **VoxTray** | `http://127.0.0.1:4829` | System/mic audio recording, local transcription, speaker cues |
| **FrameTray** | `http://127.0.0.1:4830` | Screen recording, scene-change keyframes, dHash dedup, contact sheets, live frames |

When `[voxtray].enabled = true` and `auto_link_meetings = true` (both default to `true`):

1. Starting a recording in FrameTray calls `POST /api/v1/recording/start` on VoxTray and records the returned `voxtray_session_id`.
2. FrameTray attaches an SSE listener (`GET /api/v1/stream/sse`) to VoxTray, stores incoming transcript cues as `voxtray.transcript` session events, and re-emits `DaemonEvent::TranscriptCue` on FrameTray's bus.
3. Pause, resume, and stop mirror to VoxTray automatically (and if VoxTray is unreachable, FrameTray degrades gracefully without interrupting screen capture).
4. Calling `GET /api/v1/sessions/{id}/bundle` or MCP tool `frametray_get_meeting_bundle` returns a unified bundle combining **frames**, **contact sheets**, **bookmarks/events**, and the **VoxTray transcript**.

```toml
[voxtray]
enabled = true
base_url = "http://127.0.0.1:4829"
# api_key = "optional-voxtray-bearer-token"
auto_link_meetings = true
```

---

## Prerequisites & Installation

### Runtime Requirement: FFmpeg

FrameTray shells out to `ffmpeg` (and `ffprobe`) for capture, recording, frame extraction, and contact sheets. Install FFmpeg and ensure it is on `PATH` (or set `FRAMETRAY_FFMPEG_PATH` / `[capture].ffmpeg_path`):

- **macOS**: `brew install ffmpeg`
- **Ubuntu / Debian**: `sudo apt-get install -y ffmpeg`
- **Windows**: `winget install Gyan.FFmpeg`

### Build from Source

**Headless daemon (default features — zero GTK dependencies):**

```bash
cargo build --release
```

**With native system tray (`--features tray`):**

- **Linux (Ubuntu / Debian)** — install GTK 3 & AppIndicator headers first:
  ```bash
  sudo apt-get install -y libgtk-3-dev libayatana-appindicator3-dev pkg-config
  cargo build --release --features tray
  ```
- **macOS**:
  ```bash
  cargo build --release --features tray
  ```
- **Windows**:
  ```powershell
  cargo build --release --features tray
  ```

> **Note:** Prebuilt Linux release archives include `--features tray` and still support `--headless` for servers/CI.

---

## CLI Usage

| Command | Description |
| :--- | :--- |
| `frametray` | Default entrypoint: launches the system tray if compiled with `--features tray` (and not `--headless`), otherwise starts the headless HTTP/MCP daemon. |
| `frametray run [--headless] [--host 127.0.0.1] [--port 4830] [--synthetic] [--auto-record]` | Run the daemon. `--synthetic` uses FFmpeg's `lavfi` `testsrc` backend; `--auto-record` begins recording immediately. |
| `frametray mcp [--standalone] [--url http://127.0.0.1:4830/mcp] [--api-key ...]` | Run the MCP server over `stdio`. Bridges to the running daemon by default, or serves directly in-process with `--standalone`. |
| `frametray capture [--output path] [--preset balanced] [--format webp] [--region x,y,w,h] [--synthetic]` | Capture a single screenshot immediately. |
| `frametray extract <video> [--title ...] [--mode hybrid\|scene\|fps\|range] [--preset compact\|balanced\|crisp] [--format webp\|jpeg\|png] [--scene-threshold 0.06] [--heartbeat-sec 20] [--fps 0.5] [--start s] [--end s] [--max-frames 240] [--no-dedup] [--contact-sheet 3x3] [--json]` | Extract deduplicated keyframes (+ optional contact sheet storyboard) from any local video file into a session. |
| `frametray devices` | Probe FFmpeg version/encoders/filters, capture targets & OS screen-recording permissions, data directories, and VoxTray reachability. |
| `frametray config init [--force]` | Write a starter `config.toml` at the OS-standard config path. |
| `frametray config show` | Print the resolved configuration (with env overrides applied) as TOML. |

Global flag: `--config <path>` loads an explicit `config.toml`.

### Quick Examples

```bash
# 1. Inspect FFmpeg, capture backends, and VoxTray reachability
frametray devices

# 2. Initialize default config and start headless daemon
frametray config init
frametray run --headless

# 3. Extract meeting slides with a 3x3 contact sheet
frametray extract recording.mkv --title "Weekly Sync" --mode hybrid --preset balanced --contact-sheet 3x3 --json

# 4. Run display-free synthetic capture daemon (great for Linux servers & testing)
frametray run --headless --synthetic --port 4830
```

---

## REST, Stream & Webhook API

Base URL: `http://127.0.0.1:4830`

When `[server].auth_token` (or `FRAMETRAY_API_KEY`) is configured, every endpoint **except** `GET /api/v1/health` requires either:
- `Authorization: Bearer <token>`, or
- `?token=<token>` query parameter (useful for EventSource/SSE, WebSocket, and MJPEG `<img>` tags).

| Method | Path | Description |
| :--- | :--- | :--- |
| `GET` | `/api/v1/health` | Unauthenticated liveness probe. |
| `GET` | `/api/v1/status` | Daemon state, active session, FFmpeg probe, backend, live clients, disk usage, VoxTray status. |
| `GET` | `/api/v1/targets` | List displays, windows, and screen-recording permission notes. |
| `GET` | `/api/v1/config` | Resolved config with `auth_token` and `voxtray.api_key` redacted. |
| `GET` | `/api/v1/voxtray/status` | Current VoxTray companion reachability and active session. |
| `POST` | `/api/v1/capture` | Capture a screenshot (optionally resized/encoded per preset & format, or saved to a session). |
| `POST` | `/api/v1/recording/start` | Start dual-branch recording (`.mkv` + live keyframe stream). |
| `POST` | `/api/v1/recording/stop` | Gracefully stop recording (`q\n` to FFmpeg), finalize manifest & optional contact sheets. |
| `POST` | `/api/v1/recording/pause` | Pause active recording (mirrored to VoxTray when linked). |
| `POST` | `/api/v1/recording/resume` | Resume paused recording. |
| `POST` | `/api/v1/recording/toggle` | Toggle between idle and recording. |
| `POST` | `/api/v1/buffer/save` | Slice the last `N` seconds from the rolling DVR buffer into a new session. |
| `POST` | `/api/v1/extract` | Extract frames via JSON `{ video_path, title?, tags?, extraction? }` **or** `multipart/form-data` video upload (up to 512 MB). |
| `GET` | `/api/v1/sessions` | List sessions (`?q=&tag=&status=&limit=`). |
| `GET` | `/api/v1/sessions/current` | Active recording/paused session (or `null`). |
| `GET` / `PATCH` / `DELETE` | `/api/v1/sessions/{id}` | Fetch, update metadata/tags, or delete a session (DB + FTS + directory). |
| `GET` | `/api/v1/sessions/{id}/frames` | List frame records for a session. |
| `GET` | `/api/v1/sessions/{id}/frames/{file}` | Serve frame image file (strict path-traversal guard). |
| `GET` | `/api/v1/sessions/{id}/sheets/{file}` | Serve contact-sheet image file (strict path-traversal guard). |
| `POST` | `/api/v1/sessions/{id}/bookmarks` | Add a timestamped bookmark/annotation. |
| `GET` | `/api/v1/sessions/{id}/bundle` | Unified meeting bundle (session + frames + sheets + events + VoxTray transcript). |
| `GET` | `/api/v1/search?q=...&limit=...` | Full-text search (SQLite FTS5) across bookmarks, events, and synced transcripts. |
| `GET` / `POST` | `/api/v1/webhooks` | List or register HMAC-SHA256 push webhooks (secrets redacted on read). |
| `DELETE` | `/api/v1/webhooks/{id}` | Delete a registered webhook. |
| `POST` | `/api/v1/webhooks/{id}/test` | Send a signed synthetic test event. |
| `GET` | `/api/v1/webhooks/deliveries` | View the recent 50-entry delivery ring buffer. |
| `GET` | `/api/v1/stream/sse` | Server-Sent Events stream of `DaemonEvent` JSON payloads with keepalive. |
| `GET` | `/api/v1/stream/ws` | WebSocket event stream accepting JSON commands: `ping`, `pause`, `resume`, `bookmark`. |
| `GET` | `/api/v1/stream/mjpeg` | Live `multipart/x-mixed-replace; boundary=frame` JPEG stream (auto-transcodes WebP/PNG). |
| `POST` / `GET` | `/mcp` | Native MCP Streamable HTTP JSON-RPC 2.0 endpoint (`POST`) & resource-update SSE stream (`GET`). |

### Webhook Signing

Each webhook POST includes:
- `X-FrameTray-Event`: event type (e.g. `session_started`, `frame_captured`, `session_ended`, `bookmark_added`, `test`).
- `X-FrameTray-Signature-256`: `sha256=<hex>` HMAC-SHA256 of the raw HTTP body when a webhook `secret` is configured.

---

## MCP Integration

FrameTray speaks native JSON-RPC 2.0 MCP over **Streamable HTTP** (`http://127.0.0.1:4830/mcp`) and **`stdio`**.

### Client Configuration Snippets

**`stdio` bridge to running daemon (recommended):**

```json
{
  "mcpServers": {
    "frametray": {
      "command": "frametray",
      "args": ["mcp", "--url", "http://127.0.0.1:4830/mcp"]
    }
  }
}
```

**`stdio` standalone (no separate daemon process needed):**

```json
{
  "mcpServers": {
    "frametray": {
      "command": "frametray",
      "args": ["mcp", "--standalone"]
    }
  }
}
```

**Streamable HTTP (for clients with native HTTP MCP support):**

```json
{
  "mcpServers": {
    "frametray": {
      "url": "http://127.0.0.1:4830/mcp",
      "headers": {
        "Authorization": "Bearer YOUR_OPTIONAL_TOKEN"
      }
    }
  }
}
```

### MCP Tools (15)

| # | Tool | Description |
| :--- | :--- | :--- |
| 1 | `frametray_status` | Return daemon state, active session, FFmpeg info, backend, disk usage, and VoxTray link status. |
| 2 | `frametray_list_targets` | Enumerate displays, windows, and screen-recording permissions. |
| 3 | `frametray_capture_screenshot` | Capture a screenshot and return an inline base64 `image` block plus metadata. |
| 4 | `frametray_start_recording` | Start a screen recording session (optionally auto-linking VoxTray). |
| 5 | `frametray_stop_recording` | Stop the active recording gracefully and optionally generate contact sheets. |
| 6 | `frametray_pause_recording` | Pause the active recording session. |
| 7 | `frametray_resume_recording` | Resume a paused recording session. |
| 8 | `frametray_save_clip_buffer` | Save and extract frames from the last `N` seconds of the rolling DVR buffer. |
| 9 | `frametray_extract_frames` | Extract deduplicated keyframes (+ optional contact sheets) from a local video file. |
| 10 | `frametray_list_sessions` | Filter and list stored sessions by query, tag, status, and limit. |
| 11 | `frametray_get_session_frames` | Fetch session frames; supports `inline_images` with bounded `max_inline` (default `6`, hard cap `20`). |
| 12 | `frametray_get_live_frame` | Fetch the latest live frame; supports `only_if_changed` + `last_hash` returning `{ "unchanged": true, "dhash": "..." }` to save tokens. |
| 13 | `frametray_get_meeting_bundle` | Retrieve combined session metadata, frames, contact sheets, events, and VoxTray transcript. |
| 14 | `frametray_annotate_session` | Add a timestamped bookmark or note to a session timeline. |
| 15 | `frametray_manage_webhooks` | Manage HMAC-signed push webhooks (`list`, `create`, `delete`, `test`). |
| 16 | `frametray_search_events` | SQLite FTS5 + BM25 search across bookmarks, events, and synced VoxTray transcript cues. |
| 17 | `frametray_get_recent_context` | Read-only frames and events from the last `N` minutes (default `15`), with optional bounded inline images. |
| 18 | `frametray_configure_extraction` | Hot-update default extraction settings (`mode`, `preset`, `format`, `scene_threshold`, `heartbeat_sec`, `dedup`, `fps`, `max_frames`). |
| 19 | `frametray_delete_session` | Delete an inactive session, its FTS5 index rows, and its directory from disk. |

### MCP Resources (9)

- `frametray://status`
- `frametray://frame/latest`
- `frametray://live/stream`
- `frametray://context/recent`
- `frametray://sessions`
- `frametray://sessions/{id}/manifest`
- `frametray://sessions/{id}/frame/{n}`
- `frametray://sessions/{id}/sheet/{n}`
- `frametray://sessions/{id}/events`

Subscribing via `resources/subscribe` streams `notifications/resources/updated` events over `GET /mcp`.

### MCP Prompts (3)

- `summarize_meeting_visual` — summarize key slides, UI states, and discussion points from a session bundle.
- `debug_screen_recording` — inspect frames and error states from a recorded bug reproduction.
- `explain_current_screen` — analyze what is currently visible in the latest live frame.

---

## Privacy & Security Defaults

- **Loopback-only binding**: defaults to `127.0.0.1:4830` — never exposed to your LAN unless you explicitly override `host`.
- **Loopback `Origin` guard**: HTTP requests carrying a non-loopback `Origin` header are rejected with `403 Forbidden` to prevent browser-tab snooping/CSRF against local endpoints.
- **Optional Bearer auth**: set `[server].auth_token` or `FRAMETRAY_API_KEY`; tokens are verified using constant-time byte comparison on every route except `/api/v1/health`.
- **Secret redaction**: `GET /api/v1/config` redacts `server.auth_token` and `voxtray.api_key`, and webhook listing endpoints redact `secret`.
- **Strict path-traversal guards**: frame/sheet file routes and MCP resource handlers reject `..`, `/`, and `\`, and verify resolved canonical paths remain inside the session directory.
- **Bounded AI payloads**: `frametray_get_session_frames` caps inline base64 images at `20` (default `6`), and `frametray_get_live_frame` supports `only_if_changed` dHash gating.
- **One-click kill switch**: the tray menu's **Stop Capture & Stream** action immediately halts active recording and returns the badge to `Idle`.
- **Disk hygiene**: raw `.mkv` recordings older than `prune_videos_after_days` (default `14`) can be pruned automatically while preserving compact keyframes and manifests.

---

## Configuration & Environment Overrides

Default config locations (matching VoxTray conventions):

| OS | Config File |
| :--- | :--- |
| **Linux** | `~/.config/frametray/config.toml` |
| **macOS** | `~/Library/Application Support/io.frametray.frametray/config.toml` |
| **Windows** | `%APPDATA%\frametray\frametray\config\config.toml` |

See [`config.example.toml`](config.example.toml) for every supported section and default value (`[server]`, `[capture]`, `[extraction]`, `[storage]`, `[voxtray]`).

### Environment Variables

| Variable | Overrides | Default |
| :--- | :--- | :--- |
| `FRAMETRAY_HOST` | `server.host` | `127.0.0.1` |
| `FRAMETRAY_PORT` | `server.port` | `4830` |
| `FRAMETRAY_API_KEY` | `server.auth_token` | *(unset)* |
| `FRAMETRAY_DATA_DIR` | `storage.data_dir` | OS data directory (`io.frametray.frametray`) |
| `FRAMETRAY_FFMPEG_PATH` | `capture.ffmpeg_path` | `ffmpeg` on `PATH` |
| `FRAMETRAY_VOXTRAY_URL` | `voxtray.base_url` | `http://127.0.0.1:4829` |
| `FRAMETRAY_VOXTRAY_API_KEY` | `voxtray.api_key` | *(unset)* |
| `FRAMETRAY_BACKEND` | Capture backend (`synthetic`, `linux`, `macos`, `windows`) | Auto-detected (synthetic on headless Linux) |

### Token-Budget Presets

| Preset | Max Edge | FFmpeg MJPEG `-q:v` | WebP Quality | Best For |
| :--- | :--- | :--- | :--- | :--- |
| `compact` | 768 px | 9 | 70 | Long meetings & broad timeline scans |
| `balanced` *(default)* | 1280 px | 5 | 80 | Slides, UI walkthroughs, docs, code |
| `crisp` | 1920 px | 2 | 90 | Dense terminals & small UI text |

---

## Development & Testing

```bash
# Run unit and integration tests (uses synthetic FFmpeg lavfi backend — no X server required)
cargo test

# Lint all targets
cargo clippy --all-targets
```

Releases are built and published automatically via [`.github/workflows/release.yml`](.github/workflows/release.yml) on `v*` tags (`linux-x64` headless, `win-x64`, `osx-arm64`, `osx-x64`) with `SHA256SUMS.txt`.

---

## License

MIT
