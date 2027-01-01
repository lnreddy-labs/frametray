//! Bounded in-memory caches for raw decoded frames and encoded image variants,
//! plus post-capture region cropping and coordinate transformation helpers.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use image::DynamicImage;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::{
    ChromaSubsampling, FrameFormat, RegionRect, ResolvedEncoding, TransformMetadata,
};

/// Default byte budget for [`RawFrameCache`] (32 MiB).
pub const DEFAULT_RAW_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Default time-to-live for raw cached frames (10 seconds).
pub const DEFAULT_RAW_CACHE_TTL: Duration = Duration::from_secs(10);
/// Default byte budget for [`VariantCache`] (16 MiB).
pub const DEFAULT_VARIANT_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Runtime metrics reported by [`RawFrameCache`] and [`VariantCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheStats {
    pub entries: usize,
    pub total_bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub expirations: u64,
}

/// Decoded source frame held briefly in [`RawFrameCache`] for fast post-capture
/// region cropping or profile re-rendering without re-invoking FFmpeg.
#[derive(Clone)]
pub struct CachedRawFrame {
    pub capture_id: Uuid,
    pub captured_at: DateTime<Utc>,
    pub target_key: String,
    pub dhash: String,
    pub source_width: u32,
    pub source_height: u32,
    pub dpi_scale: f32,
    pub source_display_id: Option<String>,
    pub source_space: String,
    pub image: Arc<DynamicImage>,
    pub approx_bytes: usize,
}

impl CachedRawFrame {
    /// Estimate the raw pixel buffer size in bytes for a [`DynamicImage`].
    pub fn estimate_image_bytes(img: &DynamicImage) -> usize {
        img.as_bytes().len()
    }
}

impl fmt::Debug for CachedRawFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedRawFrame")
            .field("capture_id", &self.capture_id)
            .field("captured_at", &self.captured_at)
            .field("target_key", &self.target_key)
            .field("dhash", &self.dhash)
            .field("source_width", &self.source_width)
            .field("source_height", &self.source_height)
            .field("dpi_scale", &self.dpi_scale)
            .field("source_display_id", &self.source_display_id)
            .field("source_space", &self.source_space)
            .field("approx_bytes", &self.approx_bytes)
            .finish()
    }
}

struct RawCacheEntry {
    frame: CachedRawFrame,
    inserted_at: Instant,
}

impl RawCacheEntry {
    /// Effective age of the frame, combining monotonic elapsed time with wall-clock age
    /// so neither NTP jumps nor pre-aged timestamps can defeat TTL freshness bounds.
    fn effective_age(&self, now_instant: Instant, now_utc: DateTime<Utc>) -> Duration {
        let monotonic_age = now_instant.saturating_duration_since(self.inserted_at);
        let wall_age = (now_utc - self.frame.captured_at)
            .to_std()
            .unwrap_or(Duration::ZERO);
        monotonic_age.max(wall_age)
    }
}

struct RawCacheInner {
    entries: HashMap<Uuid, RawCacheEntry>,
    /// Front = least recently used (oldest), Back = most recently used.
    order: VecDeque<Uuid>,
    total_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    expirations: u64,
}

/// Bounded LRU + short-TTL cache of recently captured raw [`DynamicImage`] frames.
///
/// Strictly enforces `max_bytes` and `default_ttl` so expired frames are never returned
/// and RSS stays strictly bounded.
pub struct RawFrameCache {
    max_bytes: usize,
    default_ttl: Duration,
    inner: Mutex<RawCacheInner>,
}

impl Default for RawFrameCache {
    fn default() -> Self {
        Self::new(DEFAULT_RAW_CACHE_MAX_BYTES, DEFAULT_RAW_CACHE_TTL)
    }
}

impl fmt::Debug for RawFrameCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawFrameCache")
            .field("max_bytes", &self.max_bytes)
            .field("default_ttl", &self.default_ttl)
            .field("stats", &self.stats())
            .finish()
    }
}

impl RawFrameCache {
    /// Create a new bounded raw frame cache with the given byte budget and default TTL.
    pub fn new(max_bytes: usize, default_ttl: Duration) -> Self {
        Self {
            max_bytes,
            default_ttl,
            inner: Mutex::new(RawCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                total_bytes: 0,
                hits: 0,
                misses: 0,
                evictions: 0,
                expirations: 0,
            }),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// Insert a raw frame, evicting expired entries first and then least-recently-used entries
    /// until `total_bytes + frame_bytes <= max_bytes`.
    ///
    /// Returns `false` (without exceeding `max_bytes`) if the single frame exceeds `max_bytes`,
    /// `max_bytes == 0`, or the frame is already expired past `default_ttl`.
    pub fn insert(&self, mut frame: CachedRawFrame) -> bool {
        let now_instant = Instant::now();
        let now_utc = Utc::now();

        if frame.approx_bytes == 0 {
            frame.approx_bytes = CachedRawFrame::estimate_image_bytes(&frame.image);
        }
        let entry_bytes = frame.approx_bytes;

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.purge_expired_locked(&mut inner, now_instant, now_utc);

        // Always remove any previous entry with the same capture_id before re-evaluating budget.
        if let Some(prev) = inner.entries.remove(&frame.capture_id) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.frame.approx_bytes);
            remove_from_order(&mut inner.order, &frame.capture_id);
        }

        if self.max_bytes == 0 || self.default_ttl.is_zero() || entry_bytes > self.max_bytes {
            return false;
        }

        let candidate = RawCacheEntry {
            frame,
            inserted_at: now_instant,
        };
        if candidate.effective_age(now_instant, now_utc) > self.default_ttl {
            inner.expirations += 1;
            return false;
        }

        while inner.total_bytes.saturating_add(entry_bytes) > self.max_bytes {
            let Some(oldest_id) = inner.order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.entries.remove(&oldest_id) {
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.frame.approx_bytes);
                inner.evictions += 1;
            }
        }

        let id = candidate.frame.capture_id;
        inner.total_bytes = inner.total_bytes.saturating_add(entry_bytes);
        inner.entries.insert(id, candidate);
        inner.order.push_back(id);
        true
    }

    /// Retrieve a cached frame by `capture_id`, honoring both the cache's `default_ttl`
    /// and an optional stricter `max_age`. Never returns expired frames.
    pub fn get_by_id(&self, capture_id: Uuid, max_age: Option<Duration>) -> Option<CachedRawFrame> {
        let now_instant = Instant::now();
        let now_utc = Utc::now();

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.purge_expired_locked(&mut inner, now_instant, now_utc);

        let effective_limit = match max_age {
            Some(d) if d.is_zero() => {
                inner.misses += 1;
                return None;
            }
            Some(d) => d.min(self.default_ttl),
            None => self.default_ttl,
        };

        let frame = match inner.entries.get(&capture_id) {
            Some(entry) if entry.effective_age(now_instant, now_utc) <= effective_limit => {
                entry.frame.clone()
            }
            _ => {
                inner.misses += 1;
                return None;
            }
        };

        touch_order(&mut inner.order, capture_id);
        inner.hits += 1;
        Some(frame)
    }

    /// Retrieve the most recently captured non-expired frame matching `target_key`
    /// whose age is within `max_age` (capped by `default_ttl`).
    pub fn latest_for_target(&self, target_key: &str, max_age: Duration) -> Option<CachedRawFrame> {
        let now_instant = Instant::now();
        let now_utc = Utc::now();

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.purge_expired_locked(&mut inner, now_instant, now_utc);

        if max_age.is_zero() || self.default_ttl.is_zero() {
            inner.misses += 1;
            return None;
        }
        let effective_limit = max_age.min(self.default_ttl);

        let best_id = inner
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.frame.target_key == target_key
                    && entry.effective_age(now_instant, now_utc) <= effective_limit
            })
            .max_by_key(|(_, entry)| (entry.frame.captured_at, entry.inserted_at))
            .map(|(id, _)| *id);

        if let Some(id) = best_id {
            let frame = inner.entries.get(&id).map(|e| e.frame.clone())?;
            touch_order(&mut inner.order, id);
            inner.hits += 1;
            Some(frame)
        } else {
            inner.misses += 1;
            None
        }
    }

    /// Remove a frame by `capture_id`, returning it if present.
    pub fn remove(&self, capture_id: Uuid) -> Option<CachedRawFrame> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let removed = inner.entries.remove(&capture_id)?;
        inner.total_bytes = inner.total_bytes.saturating_sub(removed.frame.approx_bytes);
        remove_from_order(&mut inner.order, &capture_id);
        Some(removed.frame)
    }

    /// Remove all cached raw frames (retaining cumulative counters).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.order.clear();
        inner.total_bytes = 0;
    }

    /// Return current occupancy and cumulative hit/miss/eviction/expiration stats.
    pub fn stats(&self) -> CacheStats {
        let now_instant = Instant::now();
        let now_utc = Utc::now();

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.purge_expired_locked(&mut inner, now_instant, now_utc);
        CacheStats {
            entries: inner.entries.len(),
            total_bytes: inner.total_bytes,
            max_bytes: self.max_bytes,
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
            expirations: inner.expirations,
        }
    }

    fn purge_expired_locked(
        &self,
        inner: &mut RawCacheInner,
        now_instant: Instant,
        now_utc: DateTime<Utc>,
    ) {
        let mut expired_ids = Vec::new();
        for (&id, entry) in &inner.entries {
            if self.default_ttl.is_zero()
                || entry.effective_age(now_instant, now_utc) > self.default_ttl
            {
                expired_ids.push(id);
            }
        }
        for id in expired_ids {
            if let Some(entry) = inner.entries.remove(&id) {
                inner.total_bytes = inner.total_bytes.saturating_sub(entry.frame.approx_bytes);
                remove_from_order(&mut inner.order, &id);
                inner.expirations += 1;
            }
        }
    }
}

/// Composite key identifying an encoded image variant derived from a source frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VariantCacheKey {
    pub source_id: Uuid,
    pub max_edge: u32,
    pub format: FrameFormat,
    pub quality: u8,
    pub lossless: bool,
    pub chroma: ChromaSubsampling,
    pub crop: Option<RegionRect>,
}

impl VariantCacheKey {
    /// Construct a [`VariantCacheKey`] from a source frame ID, [`ResolvedEncoding`], and optional crop rect.
    pub fn from_encoding(
        source_id: Uuid,
        encoding: ResolvedEncoding,
        crop: Option<RegionRect>,
    ) -> Self {
        Self {
            source_id,
            max_edge: encoding.max_edge,
            format: encoding.format,
            quality: encoding.quality,
            lossless: encoding.lossless,
            chroma: encoding.chroma,
            crop,
        }
    }
}

struct VariantCacheInner {
    entries: HashMap<VariantCacheKey, Arc<[u8]>>,
    /// Front = least recently used (oldest), Back = most recently used.
    order: VecDeque<VariantCacheKey>,
    total_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Bounded LRU cache of encoded image byte buffers (`Arc<[u8]>`), preventing redundant
/// re-encoding across MCP, REST, and MJPEG consumers.
pub struct VariantCache {
    max_bytes: usize,
    inner: Mutex<VariantCacheInner>,
}

impl Default for VariantCache {
    fn default() -> Self {
        Self::new(DEFAULT_VARIANT_CACHE_MAX_BYTES)
    }
}

impl fmt::Debug for VariantCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VariantCache")
            .field("max_bytes", &self.max_bytes)
            .field("stats", &self.stats())
            .finish()
    }
}

impl VariantCache {
    /// Create a new bounded encoded-variant cache with the given byte budget.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            inner: Mutex::new(VariantCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                total_bytes: 0,
                hits: 0,
                misses: 0,
                evictions: 0,
            }),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Look up an encoded variant by key, promoting it to most-recently-used on hit.
    pub fn get(&self, key: &VariantCacheKey) -> Option<Arc<[u8]>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = match inner.entries.get(key) {
            Some(buf) => Arc::clone(buf),
            None => {
                inner.misses += 1;
                return None;
            }
        };
        touch_order(&mut inner.order, *key);
        inner.hits += 1;
        Some(bytes)
    }

    /// Insert an encoded variant, evicting least-recently-used entries to stay within `max_bytes`.
    ///
    /// Returns `false` if the single payload exceeds `max_bytes` or `max_bytes == 0`.
    pub fn insert(&self, key: VariantCacheKey, bytes: Arc<[u8]>) -> bool {
        let entry_bytes = bytes.len();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(prev) = inner.entries.remove(&key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.len());
            remove_from_order(&mut inner.order, &key);
        }

        if self.max_bytes == 0 || entry_bytes > self.max_bytes {
            return false;
        }

        while inner.total_bytes.saturating_add(entry_bytes) > self.max_bytes {
            let Some(oldest_key) = inner.order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.entries.remove(&oldest_key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.len());
                inner.evictions += 1;
            }
        }

        inner.total_bytes = inner.total_bytes.saturating_add(entry_bytes);
        inner.entries.insert(key, bytes);
        inner.order.push_back(key);
        true
    }

    /// Remove all cached variants derived from a given `source_id`.
    pub fn invalidate_source(&self, source_id: Uuid) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<VariantCacheKey> = inner
            .entries
            .keys()
            .copied()
            .filter(|k| k.source_id == source_id)
            .collect();
        let mut removed = 0usize;
        for key in keys {
            if let Some(buf) = inner.entries.remove(&key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(buf.len());
                remove_from_order(&mut inner.order, &key);
                removed += 1;
            }
        }
        removed
    }

    /// Remove all cached variants (retaining cumulative counters).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.order.clear();
        inner.total_bytes = 0;
    }

    /// Return current occupancy and cumulative hit/miss/eviction stats.
    pub fn stats(&self) -> CacheStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        CacheStats {
            entries: inner.entries.len(),
            total_bytes: inner.total_bytes,
            max_bytes: self.max_bytes,
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
            expirations: 0,
        }
    }
}

fn remove_from_order<T: PartialEq>(order: &mut VecDeque<T>, key: &T) {
    if let Some(pos) = order.iter().position(|k| k == key) {
        order.remove(pos);
    }
}

fn touch_order<T: PartialEq>(order: &mut VecDeque<T>, key: T) {
    remove_from_order(order, &key);
    order.push_back(key);
}

/// Clamp a requested crop rectangle to image bounds `(0..img_w, 0..img_h)`.
///
/// Uses 64-bit arithmetic to avoid overflow and fails cleanly if the image or crop
/// has zero area or does not intersect the image bounds.
pub fn clamp_crop_rect(rect: RegionRect, img_w: u32, img_h: u32) -> Result<RegionRect> {
    if img_w == 0 || img_h == 0 {
        bail!("cannot crop an empty image ({img_w}x{img_h})");
    }
    if rect.width == 0 || rect.height == 0 {
        bail!(
            "crop rect dimensions must be positive ({}x{})",
            rect.width,
            rect.height
        );
    }

    let x0 = rect.x as i64;
    let y0 = rect.y as i64;
    let x1 = x0 + rect.width as i64;
    let y1 = y0 + rect.height as i64;

    let clamped_x0 = x0.clamp(0, img_w as i64);
    let clamped_y0 = y0.clamp(0, img_h as i64);
    let clamped_x1 = x1.clamp(0, img_w as i64);
    let clamped_y1 = y1.clamp(0, img_h as i64);

    if clamped_x1 <= clamped_x0 || clamped_y1 <= clamped_y0 {
        bail!(
            "crop rect ({}, {}, {}x{}) does not intersect image bounds ({}x{})",
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            img_w,
            img_h
        );
    }

    Ok(RegionRect {
        x: clamped_x0 as i32,
        y: clamped_y0 as i32,
        width: (clamped_x1 - clamped_x0) as u32,
        height: (clamped_y1 - clamped_y0) as u32,
    })
}

/// Crop a sub-region out of `img`, clamping coordinates to image bounds and returning
/// both the cropped image and the effective clamped [`RegionRect`].
pub fn crop_image(img: &DynamicImage, rect: RegionRect) -> Result<(DynamicImage, RegionRect)> {
    let clamped = clamp_crop_rect(rect, img.width(), img.height())?;
    let cropped = img.crop_imm(
        clamped.x as u32,
        clamped.y as u32,
        clamped.width,
        clamped.height,
    );
    Ok((cropped, clamped))
}

/// Compute coordinate transformation metadata mapping output pixels back to source space.
///
/// `scale_x` and `scale_y` express `output_dim / reference_dim`, where `reference_dim`
/// is the crop dimensions when cropped, or the full source dimensions otherwise.
#[allow(clippy::too_many_arguments)]
pub fn compute_transform_metadata(
    source_display_id: Option<String>,
    source_space: impl Into<String>,
    dpi_scale: f32,
    source_width: u32,
    source_height: u32,
    crop_rect: Option<RegionRect>,
    output_width: u32,
    output_height: u32,
) -> TransformMetadata {
    let ref_width = crop_rect.map(|r| r.width).unwrap_or(source_width);
    let ref_height = crop_rect.map(|r| r.height).unwrap_or(source_height);

    let scale_x = if ref_width > 0 {
        output_width as f32 / ref_width as f32
    } else {
        1.0
    };
    let scale_y = if ref_height > 0 {
        output_height as f32 / ref_height as f32
    } else {
        1.0
    };

    let normalized_dpi = if dpi_scale.is_finite() && dpi_scale > 0.0 {
        dpi_scale
    } else {
        1.0
    };
    let space = source_space.into();
    let normalized_space = if space.is_empty() {
        "physical_px".to_string()
    } else {
        space
    };

    TransformMetadata {
        source_display_id,
        source_space: normalized_space,
        dpi_scale: normalized_dpi,
        source_width,
        source_height,
        crop_rect,
        output_width,
        output_height,
        scale_x,
        scale_y,
    }
}

/// Convenience helper computing [`TransformMetadata`] directly from a [`CachedRawFrame`].
pub fn compute_transform_for_cached_frame(
    frame: &CachedRawFrame,
    crop_rect: Option<RegionRect>,
    output_width: u32,
    output_height: u32,
) -> TransformMetadata {
    compute_transform_metadata(
        frame.source_display_id.clone(),
        frame.source_space.clone(),
        frame.dpi_scale,
        frame.source_width,
        frame.source_height,
        crop_rect,
        output_width,
        output_height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn make_raw_frame(
        target_key: &str,
        width: u32,
        height: u32,
        approx_bytes: usize,
        captured_at: DateTime<Utc>,
    ) -> CachedRawFrame {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, Rgb([10, 20, 30])));
        CachedRawFrame {
            capture_id: Uuid::new_v4(),
            captured_at,
            target_key: target_key.to_string(),
            dhash: "0000000000000000".to_string(),
            source_width: width,
            source_height: height,
            dpi_scale: 1.5,
            source_display_id: Some("display-0".to_string()),
            source_space: "physical_px".to_string(),
            image: Arc::new(img),
            approx_bytes,
        }
    }

    #[test]
    fn raw_frame_cache_lru_byte_eviction_and_touch_order() {
        let cache = RawFrameCache::new(1000, Duration::from_secs(30));
        let now = Utc::now();

        let f1 = make_raw_frame("primary", 10, 10, 400, now);
        let f2 = make_raw_frame("primary", 10, 10, 400, now);
        let f3 = make_raw_frame("primary", 10, 10, 400, now);

        assert!(cache.insert(f1.clone()));
        assert!(cache.insert(f2.clone()));
        assert_eq!(cache.stats().total_bytes, 800);
        assert_eq!(cache.stats().entries, 2);

        // Touch f1 so f2 becomes least-recently-used.
        assert!(cache.get_by_id(f1.capture_id, None).is_some());
        assert_eq!(cache.stats().hits, 1);

        // Inserting f3 (400B) would exceed 1000B -> must evict f2, keeping f1 and f3.
        assert!(cache.insert(f3.clone()));
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.total_bytes, 800);
        assert_eq!(stats.evictions, 1);

        assert!(cache.get_by_id(f2.capture_id, None).is_none());
        assert!(cache.get_by_id(f1.capture_id, None).is_some());
        assert!(cache.get_by_id(f3.capture_id, None).is_some());
        assert_eq!(cache.stats().hits, 3);
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn raw_frame_cache_rejects_oversized_entry_without_exceeding_budget() {
        let cache = RawFrameCache::new(500, Duration::from_secs(10));
        let now = Utc::now();

        let small = make_raw_frame("primary", 10, 10, 300, now);
        let oversized = make_raw_frame("primary", 10, 10, 501, now);

        assert!(cache.insert(small.clone()));
        assert!(!cache.insert(oversized.clone()));

        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.total_bytes, 300);
        assert!(cache.get_by_id(small.capture_id, None).is_some());
        assert!(cache.get_by_id(oversized.capture_id, None).is_none());
    }

    #[test]
    fn raw_frame_cache_ttl_freshness_expiration() {
        let cache = RawFrameCache::new(10_000, Duration::from_millis(60));
        let now = Utc::now();

        // Pre-aged frame past default_ttl is rejected on insert and counted as expired.
        let stale = make_raw_frame(
            "primary",
            10,
            10,
            300,
            now - chrono::Duration::seconds(5),
        );
        assert!(!cache.insert(stale.clone()));
        assert_eq!(cache.stats().expirations, 1);

        // Fresh frame is retrievable immediately, but NOT with max_age = 0.
        let fresh = make_raw_frame("primary", 10, 10, 300, Utc::now());
        assert!(cache.insert(fresh.clone()));
        assert!(cache.get_by_id(fresh.capture_id, Some(Duration::ZERO)).is_none());
        assert!(cache.latest_for_target("primary", Duration::ZERO).is_none());
        assert!(cache.get_by_id(fresh.capture_id, None).is_some());

        // Wait past default_ttl -> must expire and never be returned.
        std::thread::sleep(Duration::from_millis(80));
        assert!(cache.get_by_id(fresh.capture_id, None).is_none());
        assert!(cache.latest_for_target("primary", Duration::from_secs(5)).is_none());

        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.total_bytes, 0);
        assert_eq!(stats.expirations, 2);
    }

    #[test]
    fn raw_frame_cache_latest_for_target_picks_newest_per_target() {
        let cache = RawFrameCache::new(10_000, Duration::from_secs(30));
        let now = Utc::now();

        let old_primary = make_raw_frame(
            "primary",
            10,
            10,
            300,
            now - chrono::Duration::milliseconds(500),
        );
        let new_primary = make_raw_frame("primary", 10, 10, 300, now);
        let other_display = make_raw_frame("display:2", 10, 10, 300, now);

        assert!(cache.insert(old_primary.clone()));
        assert!(cache.insert(new_primary.clone()));
        assert!(cache.insert(other_display.clone()));

        let latest = cache
            .latest_for_target("primary", Duration::from_secs(5))
            .expect("expected latest primary frame");
        assert_eq!(latest.capture_id, new_primary.capture_id);

        // Stricter max_age filters out old_primary while still allowing new_primary.
        let strict = cache.get_by_id(old_primary.capture_id, Some(Duration::from_millis(100)));
        assert!(strict.is_none());

        let other = cache
            .latest_for_target("display:2", Duration::from_secs(5))
            .expect("expected display:2 frame");
        assert_eq!(other.capture_id, other_display.capture_id);

        assert!(cache.latest_for_target("missing", Duration::from_secs(5)).is_none());
    }

    #[test]
    fn variant_cache_lru_eviction_invalidation_and_stats() {
        let cache = VariantCache::new(10);
        let src_a = Uuid::new_v4();
        let src_b = Uuid::new_v4();

        let k1 = VariantCacheKey {
            source_id: src_a,
            max_edge: 1280,
            format: FrameFormat::Webp,
            quality: 80,
            lossless: false,
            chroma: ChromaSubsampling::Yuv420,
            crop: None,
        };
        let k2 = VariantCacheKey {
            source_id: src_a,
            max_edge: 768,
            format: FrameFormat::Jpeg,
            quality: 75,
            lossless: false,
            chroma: ChromaSubsampling::Yuv420,
            crop: None,
        };
        let k3 = VariantCacheKey {
            source_id: src_b,
            max_edge: 1568,
            format: FrameFormat::Jpeg,
            quality: 85,
            lossless: false,
            chroma: ChromaSubsampling::Yuv444,
            crop: Some(RegionRect {
                x: 10,
                y: 20,
                width: 300,
                height: 200,
            }),
        };

        assert!(cache.insert(k1, Arc::from(vec![1u8; 4])));
        assert!(cache.insert(k2, Arc::from(vec![2u8; 4])));
        assert_eq!(cache.stats().total_bytes, 8);

        // Touch k1 so k2 is evicted when k3 (4 bytes) arrives.
        let hit = cache.get(&k1).expect("k1 hit");
        assert_eq!(&*hit, &[1u8; 4]);

        assert!(cache.insert(k3, Arc::from(vec![3u8; 4])));
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.total_bytes, 8);
        assert_eq!(stats.evictions, 1);

        assert!(cache.get(&k2).is_none());
        assert!(cache.get(&k1).is_some());
        assert!(cache.get(&k3).is_some());
        assert_eq!(cache.stats().hits, 3);
        assert_eq!(cache.stats().misses, 1);

        // Oversized entry rejected cleanly.
        assert!(!cache.insert(k2, Arc::from(vec![9u8; 11])));
        assert_eq!(cache.stats().total_bytes, 8);

        // Invalidate all variants for src_a.
        assert_eq!(cache.invalidate_source(src_a), 1);
        assert!(cache.get(&k1).is_none());
        assert!(cache.get(&k3).is_some());
        assert_eq!(cache.stats().total_bytes, 4);
    }

    #[test]
    fn clamp_crop_rect_handles_bounds_and_errors() {
        // Inside bounds
        assert_eq!(
            clamp_crop_rect(
                RegionRect {
                    x: 100,
                    y: 50,
                    width: 200,
                    height: 100,
                },
                1920,
                1080
            )
            .unwrap(),
            RegionRect {
                x: 100,
                y: 50,
                width: 200,
                height: 100,
            }
        );

        // Right/bottom overhang clamped
        assert_eq!(
            clamp_crop_rect(
                RegionRect {
                    x: 1800,
                    y: 1000,
                    width: 300,
                    height: 200,
                },
                1920,
                1080
            )
            .unwrap(),
            RegionRect {
                x: 1800,
                y: 1000,
                width: 120,
                height: 80,
            }
        );

        // Negative left/top overhang clamped to 0
        assert_eq!(
            clamp_crop_rect(
                RegionRect {
                    x: -50,
                    y: -20,
                    width: 200,
                    height: 100,
                },
                1920,
                1080
            )
            .unwrap(),
            RegionRect {
                x: 0,
                y: 0,
                width: 150,
                height: 80,
            }
        );

        // Completely outside bounds -> error
        assert!(clamp_crop_rect(
            RegionRect {
                x: 2000,
                y: 100,
                width: 100,
                height: 100,
            },
            1920,
            1080
        )
        .is_err());
        assert!(clamp_crop_rect(
            RegionRect {
                x: -200,
                y: 100,
                width: 100,
                height: 100,
            },
            1920,
            1080
        )
        .is_err());

        // Zero dimensions -> error
        assert!(clamp_crop_rect(
            RegionRect {
                x: 0,
                y: 0,
                width: 0,
                height: 100,
            },
            1920,
            1080
        )
        .is_err());
        assert!(clamp_crop_rect(
            RegionRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            0,
            1080
        )
        .is_err());
    }

    #[test]
    fn crop_image_and_multi_region_coordinate_transforms() {
        // Construct a 200x100 image where pixel (x, y) encodes its coordinates in R, G.
        let mut rgb = RgbImage::new(200, 100);
        for y in 0..100 {
            for x in 0..200 {
                rgb.put_pixel(x, y, Rgb([x as u8, y as u8, 42]));
            }
        }
        let source = DynamicImage::ImageRgb8(rgb);

        let regions = [
            RegionRect {
                x: 20,
                y: 10,
                width: 60,
                height: 40,
            },
            RegionRect {
                x: 150,
                y: 70,
                width: 100, // overhangs 200 -> clamped to 50
                height: 50, // overhangs 100 -> clamped to 30
            },
        ];

        // Region 1: exact 1:1 native crop
        let (crop1, rect1) = crop_image(&source, regions[0]).unwrap();
        assert_eq!(rect1, regions[0]);
        assert_eq!((crop1.width(), crop1.height()), (60, 40));
        assert_eq!(crop1.to_rgb8().get_pixel(0, 0).0, [20, 10, 42]);
        assert_eq!(crop1.to_rgb8().get_pixel(59, 39).0, [79, 49, 42]);

        let t1 = compute_transform_metadata(
            Some("\\\\.\\DISPLAY1".into()),
            "physical_px",
            1.5,
            200,
            100,
            Some(rect1),
            crop1.width(),
            crop1.height(),
        );
        assert_eq!(t1.scale_x, 1.0);
        assert_eq!(t1.scale_y, 1.0);
        assert_eq!(t1.map_output_to_source(5.0, 7.0), (25.0, 17.0));

        // Region 2: clamped crop + simulated 0.5x downscale
        let (crop2, rect2) = crop_image(&source, regions[1]).unwrap();
        assert_eq!(
            rect2,
            RegionRect {
                x: 150,
                y: 70,
                width: 50,
                height: 30,
            }
        );
        assert_eq!(crop2.to_rgb8().get_pixel(0, 0).0, [150, 70, 42]);

        let t2 = compute_transform_metadata(
            Some("\\\\.\\DISPLAY1".into()),
            "physical_px",
            1.5,
            200,
            100,
            Some(rect2),
            25,
            15,
        );
        assert!((t2.scale_x - 0.5).abs() < 1e-6);
        assert!((t2.scale_y - 0.5).abs() < 1e-6);
        let (src_x, src_y) = t2.map_output_to_source(10.0, 6.0);
        assert!((src_x - 170.0).abs() < 1e-4);
        assert!((src_y - 82.0).abs() < 1e-4);

        // Full-frame downscale (2560x1440 -> 1280x720)
        let t_full = compute_transform_metadata(
            None,
            "",
            0.0, // invalid dpi falls back to 1.0
            2560,
            1440,
            None,
            1280,
            720,
        );
        assert_eq!(t_full.source_space, "physical_px");
        assert_eq!(t_full.dpi_scale, 1.0);
        assert!((t_full.scale_x - 0.5).abs() < 1e-6);
        assert!((t_full.scale_y - 0.5).abs() < 1e-6);
        assert_eq!(t_full.map_output_to_source(640.0, 360.0), (1280.0, 720.0));
    }
}
