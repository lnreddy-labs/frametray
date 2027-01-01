# Changelog

All notable changes to FrameTray are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2027-01-01

### Added
- **Adaptive image profiles (`ImageProfile`)**: `overview` (`768px`), `standard` (`1280px`), `text_dense` (`1568px`, JPEG 4:4:4), `high_detail` (`1920px`, clean lossless), `region_crop` (native 1:1), and `original`, preserving full backward compatibility with `compact`, `balanced`, and `crisp` presets.
- **Post-capture & multi-region cropping + coordinate transforms**: additive `profile`, `quality`, `crop`, `regions`, `source_capture_id`, `max_age_ms`, `only_if_changed`, `last_hash`, `max_hamming`, and `include_image` parameters across MCP and REST capture APIs, returning `TransformMetadata`, `capture_id`, `captured_at`, and `from_cache`.
- **Freshness-aware bounded caches (`src/cache.rs`)**: 32 MiB LRU `RawFrameCache` (10 s TTL) and 16 MiB LRU `VariantCache` (`Arc<[u8]>`). Fresh capture requests always grab the live desktop unless `source_capture_id` or `max_age_ms` is explicitly requested (with resolution-downgrade protection).
- **Hybrid perceptual deduplication (`src/ffmpeg/change_detect.rs`)**: L1 64-bit `dHash` + L2 8×8 localized block-luma delta detector that catches small high-contrast error banners/toasts while continuing to suppress cursor blinks and taskbar clock ticks.
- **macOS region capture support**: `CaptureTarget::Region` now captures the display via `avfoundation` with FFmpeg `-vf crop=w:h:x:y` (`CaptureBackend::ffmpeg_input_args_with_crop`).
- **Wired storage retention**: `Storage::prune_captures`, `Storage::enforce_max_disk_mb`, and configurable `cache` / `storage` / `capture` limits in `AppConfig`.
- **Reproducible Phase 5 benchmark harness & regression suite**: `examples/pipeline_benchmark.rs` and `tests/optimization_regressions.rs`.

### Changed
- **Single-hop FFmpeg capture & SIMD scaling**: moved screenshot scaling (`flags=area`), cropping, quality-aware `libwebp` encoding (probed via `FfmpegInfo.has_libwebp`), JPEG 4:4:4 (`yuvj444p`), and clean PNG capture directly into FFmpeg, eliminating the intermediate lossy MJPEG hop and pure-Rust `Lanczos3` bottleneck (-80.7% default WebP payload, -39.5% to -63.1% capture latency).
- **Offloaded CPU & async I/O**: moved image decode, resize, hash, and encode to `tokio::task::spawn_blocking`, disk reads/writes to `tokio::fs`, and added a bounded `max_concurrent_captures` semaphore (2.29× concurrent throughput).
- **Streaming extraction & O(N) pipe parsing**: refactored `extract_frames_to_session` to process frames incrementally with early FFmpeg termination at `max_frames` (8.24× faster, -56.7% peak RAM), and eliminated O(N²) rescanning in `JpegPipeSplitter`.
- **Zero-transcode MJPEG fanout & decoupled live recording**: shared `Arc<[u8]>` frames with pre-encoded `jpeg_bytes` on `LiveFrame` (53.2× faster 8-client MJPEG fanout), decoupled FFmpeg stdout drain from preview processing via a bounded `mpsc(4)` channel with `Acquire` pause guards, chunk-streamed multipart video uploads, and zero-DOM JSON forwarding in `run_stdio_bridge`.

### Fixed
- **Windows DPI & multi-monitor coordinates**: upgraded PowerShell target probes with Per-Monitor DPI Awareness v2 (`SetProcessDpiAwarenessContext`), `GetDpiForMonitor`, real window bounds (`DwmGetWindowAttribute`/`GetWindowRect`), and negative multi-monitor `ddagrab` output mapping.
- **Linux negative multi-monitor offsets**: removed `.max(0)` coordinate clamping in `build_x11grab_args`.
- **Tray idle polling storm**: replaced `engine.status().await` on `FrameCaptured` / session events in `src/tray.rs` with `bus().subscriber_count()`.
- **MCP resource metadata**: fixed dynamic `mimeType` on `frametray://frame/latest`.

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
