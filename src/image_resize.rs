//! Inbound image downscaling and re-encoding
//!
//! Downscales the base64-encoded images carried in Anthropic protocol ContentBlocks **locally on CPU** to
//! a long side <= `KIRO_RS_IMAGE_MAX_LONG_SIDE` px and a byte size <= `KIRO_RS_IMAGE_MAX_BYTES`,
//! then re-encodes to base64 and writes it back into the KiroImage. Why this step is required:
//!
//! 1. The AWS Q (`q.us-east-1.amazonaws.com`) backend enforces a hard per-field size limit. A ~700 KB
//!    toolResult.content[0].text triggers `CONTENT_LENGTH_EXCEEDS_THRESHOLD`,
//!    and an iPhone screenshot (1206x2622 PNG) whose single base64 string is ~700K chars triggers it too.
//! 2. Anthropic recommends a long side <= 1568 px; this value is the vision encoder's patch
//!    grid boundary. Beyond it the server downscales again, yet tokens are still billed against the original.
//! 3. ChatGPT/OpenAI servers downscale to this size automatically; AWS Q does not. That is the root
//!    cause of the same iPhone screenshots succeeding on GPT models while Kiro Opus returns 400.
//!
//! Design principles:
//! - Small images pass through directly (no decode, no re-encode, zero overhead)
//! - Large images are downscaled to the long-side cap and re-encoded as JPEG (PNG/WebP/JPEG all
//!   emit JPEG; GIF is the exception and keeps its original format because it may be animated)
//! - On decode failure **keep the original image** and log a warning; a bad image must never fail the whole request
//! - Everything is driven by `KIRO_RS_IMAGE_*` env vars, sharing the same contract as the observability env-var family

use std::io::Cursor;
use std::sync::OnceLock;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use image::{ImageFormat, ImageReader, imageops::FilterType};
use tracing::{debug, warn};

mod cache;

use cache::{CacheKey, CachedOutcome, ImageCache, ImageKind};

/// Default long-side threshold (Anthropic's recommended value)
const DEFAULT_MAX_LONG_SIDE: u32 = 1568;
/// Default byte threshold (leaves a safe margin below the AWS Q per-field limit)
const DEFAULT_MAX_BYTES: usize = 400_000;
/// Default JPEG quality
const DEFAULT_JPEG_QUALITY: u8 = 85;

/// Inbound image processor configuration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResizeConfig {
    pub enabled: bool,
    pub max_long_side: u32,
    pub max_bytes: usize,
    pub jpeg_quality: u8,
}

impl ResizeConfig {
    /// Reads from `KIRO_RS_IMAGE_*` env vars, falling back to defaults when unset
    pub fn from_env() -> Self {
        let enabled = !matches!(
            std::env::var("KIRO_RS_IMAGE_RESIZE")
                .unwrap_or_else(|_| "1".to_string())
                .to_ascii_lowercase()
                .as_str(),
            "0" | "false" | "no" | "off"
        );
        let max_long_side = std::env::var("KIRO_RS_IMAGE_MAX_LONG_SIDE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_MAX_LONG_SIDE);
        let max_bytes = std::env::var("KIRO_RS_IMAGE_MAX_BYTES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_MAX_BYTES);
        let jpeg_quality = std::env::var("KIRO_RS_IMAGE_JPEG_QUALITY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_JPEG_QUALITY);
        Self {
            enabled,
            max_long_side,
            max_bytes,
            jpeg_quality,
        }
    }
}

/// Result of processing one image (explicitly distinguishes the "kept as-is" and "re-encoded" states)
///
/// `was_resized` / `original_bytes` / `final_bytes` are consumed only by test assertions and structured logs;
/// non-test runtime paths do not read them, so the whole struct is marked `allow(dead_code)` to keep the diagnostic fields.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ProcessedImage {
    /// Output format ("jpeg" / "png" / "gif" / "webp")
    pub format: String,
    /// Output base64 string
    pub data_base64: String,
    /// Whether re-encoding actually happened (used for logs/metrics)
    pub was_resized: bool,
    /// Input byte count (before decoding)
    pub original_bytes: usize,
    /// Output byte count
    pub final_bytes: usize,
}

/// Main entry: processes a single inbound image with the rule "small enough -> pass / large -> shrink"
///
/// `format` is the last segment of the source media-type ("png" / "jpeg" / "gif" / "webp"),
/// `data_base64` is the base64-encoded raw bytes.
///
/// Never panics and never drops an image. On failure it returns an owned copy of the input and logs a warning.
pub fn maybe_shrink_image(cfg: ResizeConfig, format: &str, data_base64: &str) -> ProcessedImage {
    let format_lc = format.to_ascii_lowercase();
    let original_bytes = data_base64.len();

    // 1) Disabled: return as-is
    if !cfg.enabled {
        return passthrough(format_lc, data_base64);
    }
    // 2) Bytes small enough: return as-is (small images need no work, saves CPU)
    if data_base64.len() <= cfg.max_bytes {
        // Even with small bytes, check whether the dimensions are oversized (rare, e.g. a 7000x100 banner)
        // Use a lightweight probe (header only): image::ImageReader::with_guessed_format
        if let Some((w, h)) = peek_dimensions(&format_lc, data_base64)
            && w.max(h) <= cfg.max_long_side
        {
            return passthrough(format_lc, data_base64);
        }
        // Small bytes but oversized dimensions: still take the re-encode path
    }
    // 3) Animated images (multi-frame GIF) keep their original format unchanged - JPEG would lose the animation
    if format_lc == "gif" {
        debug!(
            target: "kiro_rs::image_resize",
            original_bytes = original_bytes,
            "skip GIF (potential animation)"
        );
        return passthrough(format_lc, data_base64);
    }

    // 4) Actually shrink the image
    match shrink_static_image(cfg, &format_lc, data_base64) {
        Ok(processed) => processed,
        Err(e) => {
            warn!(
                target: "kiro_rs::image_resize",
                error = %e,
                format = %format_lc,
                original_bytes = original_bytes,
                "image resize failed; passing through original"
            );
            passthrough(format_lc, data_base64)
        }
    }
}

/// Default accounting budget of the cross-request shrink cache (64 MiB)
const DEFAULT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Parses `KIRO_RS_IMAGE_CACHE_MAX_BYTES`; missing or invalid values fall back to the default
fn cache_max_bytes_from(raw: Option<&str>) -> usize {
    raw.and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_CACHE_MAX_BYTES)
}

/// Process-wide shrink cache; the budget is read once on first use
fn global_cache() -> &'static ImageCache {
    static CACHE: OnceLock<ImageCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        ImageCache::new(cache_max_bytes_from(
            std::env::var("KIRO_RS_IMAGE_CACHE_MAX_BYTES")
                .ok()
                .as_deref(),
        ))
    })
}

/// Same as [`maybe_shrink_image`], but results are cached across requests.
///
/// `content_digest` is the sha256 of `data_base64` (already computed by the caller). A hit
/// returns a `ProcessedImage` identical field-by-field to what `maybe_shrink_image` would return.
pub fn maybe_shrink_image_cached(
    cfg: ResizeConfig,
    format: &str,
    data_base64: &str,
    content_digest: [u8; 32],
) -> ProcessedImage {
    shrink_with_cache(
        global_cache(),
        cfg,
        format,
        data_base64,
        content_digest,
        maybe_shrink_image,
    )
}

/// Cache lookup around an injectable shrink function. The cache lock is not held while shrinking.
fn shrink_with_cache(
    cache: &ImageCache,
    cfg: ResizeConfig,
    format: &str,
    data_base64: &str,
    content_digest: [u8; 32],
    shrink: impl FnOnce(ResizeConfig, &str, &str) -> ProcessedImage,
) -> ProcessedImage {
    let Some(kind) = ImageKind::parse(format) else {
        return shrink(cfg, format, data_base64);
    };
    if cache.max_bytes() == 0 {
        return shrink(cfg, format, data_base64);
    }
    let key = CacheKey {
        digest: content_digest,
        format: kind,
        cfg,
    };
    if let Some(hit) = cache.get(&key) {
        debug!(
            target: "kiro_rs::image_resize",
            original_bytes = data_base64.len(),
            "image cache hit"
        );
        return hit.to_processed(data_base64);
    }
    let processed = shrink(cfg, format, data_base64);
    if let Some(outcome) = CachedOutcome::from_processed(&processed) {
        cache.insert(key, outcome);
    }
    debug!(
        target: "kiro_rs::image_resize",
        original_bytes = data_base64.len(),
        was_resized = processed.was_resized,
        "image cache miss"
    );
    processed
}

fn passthrough(format: String, data_base64: &str) -> ProcessedImage {
    let n = data_base64.len();
    // Correct the format from the real magic bytes: the host may label it png while the bytes are actually jpeg,
    // and faithful passthrough would trip Bedrock's strict MIME check with IMAGE_MIME_MISMATCH. If detection fails, keep the original label (never drop the image).
    let format = match detect_format_from_bytes(data_base64) {
        Some(real) if real != format => {
            debug!(
                target: "kiro_rs::image_resize",
                declared = %format,
                actual = %real,
                "passthrough format corrected from magic bytes"
            );
            real
        }
        _ => format,
    };
    ProcessedImage {
        format,
        data_base64: data_base64.to_string(),
        was_resized: false,
        original_bytes: n,
        final_bytes: n,
    }
}

/// Detects the format from the real magic bytes, returning "png"/"jpeg"/"gif"/"webp".
/// Decoding only the first ~16 bytes (first 24 base64 chars) is enough to cover every magic number and saves CPU.
/// On detection failure (decode error / unknown format) it returns None, and the caller safely keeps the original label.
fn detect_format_from_bytes(data_base64: &str) -> Option<String> {
    let head: String = data_base64.chars().take(24).collect();
    let bytes = BASE64.decode(head.as_bytes()).ok()?;
    match image::guess_format(&bytes).ok()? {
        ImageFormat::Png => Some("png".to_string()),
        ImageFormat::Jpeg => Some("jpeg".to_string()),
        ImageFormat::Gif => Some("gif".to_string()),
        ImageFormat::WebP => Some("webp".to_string()),
        _ => None,
    }
}

/// Base64 prefix (bytes) whose decoded result is kept for reading dimensions; multiple of 4
const PEEK_PREFIX_BYTES: usize = 64 * 1024;
/// Base64 chunk size (bytes) used to validate the rest of the string; multiple of 4
const VALIDATE_CHUNK_BYTES: usize = 64 * 1024;

/// Reads image dimensions from (possibly truncated) raw image bytes without decoding pixels
fn read_dimensions(format: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    let cursor = Cursor::new(bytes);
    let mut reader = ImageReader::new(cursor);
    if let Some(fmt) = guess_format(format) {
        reader.set_format(fmt);
    } else {
        reader = reader.with_guessed_format().ok()?;
    }
    reader.into_dimensions().ok()
}

/// Decodes the whole base64 string, then reads dimensions (fallback path)
fn peek_dimensions_full_decode(format: &str, data_base64: &str) -> Option<(u32, u32)> {
    let bytes = BASE64.decode(data_base64).ok()?;
    read_dimensions(format, &bytes)
}

/// Reads dimensions without allocating a buffer for the whole decoded image.
///
/// Only the decoded first `PEEK_PREFIX_BYTES` of base64 are kept; the rest is validated in
/// `VALIDATE_CHUNK_BYTES` chunks through a reusable scratch buffer and discarded. Validity of
/// the whole string matches `BASE64.decode(data_base64)` exactly: padding is only accepted in
/// the last chunk, which the decoder checks for canonical padding and trailing bits. Header
/// parsing reads the prefix; when the dimensions are not inside it (e.g. a JPEG with large
/// EXIF / ICC segments before SOF) it falls back to decoding the whole image.
fn peek_dimensions(format: &str, data_base64: &str) -> Option<(u32, u32)> {
    // Split on bytes, never on &str indices: arbitrary UTF-8 input must not panic, and
    // non-ASCII bytes are invalid base64 that the decoder rejects.
    let bytes = data_base64.as_bytes();
    if bytes.len() <= PEEK_PREFIX_BYTES {
        // The whole input is the single (last) chunk.
        return peek_dimensions_full_decode(format, data_base64);
    }

    // The prefix is never the last chunk, so padding there is invalid.
    let prefix = &bytes[..PEEK_PREFIX_BYTES];
    if prefix.contains(&b'=') {
        return None;
    }
    let mut prefix_decoded = vec![0u8; PEEK_PREFIX_BYTES / 4 * 3];
    let n = BASE64.decode_slice(prefix, &mut prefix_decoded).ok()?;
    prefix_decoded.truncate(n);

    let rest = &bytes[PEEK_PREFIX_BYTES..];
    let mut scratch = vec![0u8; VALIDATE_CHUNK_BYTES.div_ceil(4) * 3];
    let mut chunks = rest.chunks(VALIDATE_CHUNK_BYTES).peekable();
    while let Some(chunk) = chunks.next() {
        let is_last = chunks.peek().is_none();
        if !is_last && chunk.contains(&b'=') {
            return None;
        }
        BASE64.decode_slice(chunk, &mut scratch).ok()?;
    }

    read_dimensions(format, &prefix_decoded)
        .or_else(|| peek_dimensions_full_decode(format, data_base64))
}

/// Anthropic 图片 token 公式的长边上限：超过则按比例缩到该长边再计 token，
/// 与上游实际计费一致（大图会被下采样到 ~1568px 长边）。
const IMAGE_TOKEN_MAX_LONG_SIDE: u32 = 1568;
/// 每个图片 token 覆盖的像素数：tokens ≈ (w×h) / 750。
const IMAGE_TOKEN_PIXELS_PER_TOKEN: f64 = 750.0;
/// 头部解析失败时的保底 token 数（避免把图片当 0 token，破坏 cache 口径精度）。
const IMAGE_TOKEN_FALLBACK: u32 = 1_600;

/// 估算单张图片的输入 token，对齐 Anthropic 计费口径 `tokens ≈ (w×h)/750`。
///
/// 只读图片头拿宽高（<1ms，不解码像素）；超过长边上限时按等比缩放后的尺寸计算
/// （与上游对大图下采样后再计费一致）。头部无法解析时退回固定保底值，确保图片
/// 始终贡献非零 token —— 这对 prompt cache 的 creation/read 数值精度至关重要。
///
/// `media_type` 形如 "image/png"；`data_base64` 是原始 base64 数据。
pub fn estimate_image_tokens(media_type: &str, data_base64: &str) -> u32 {
    let format = media_type
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let Some((w, h)) = peek_dimensions(&format, data_base64) else {
        return IMAGE_TOKEN_FALLBACK;
    };
    if w == 0 || h == 0 {
        return IMAGE_TOKEN_FALLBACK;
    }
    // 等比缩放到长边上限内（仅用于计 token，不改变实际图片）。
    let (mut fw, mut fh) = (w as f64, h as f64);
    let long = fw.max(fh);
    let cap = IMAGE_TOKEN_MAX_LONG_SIDE as f64;
    if long > cap {
        let scale = cap / long;
        fw *= scale;
        fh *= scale;
    }
    let tokens = (fw * fh / IMAGE_TOKEN_PIXELS_PER_TOKEN).round() as u32;
    tokens.max(1)
}

fn guess_format(s: &str) -> Option<ImageFormat> {
    match s {
        "png" => Some(ImageFormat::Png),
        "jpeg" | "jpg" => Some(ImageFormat::Jpeg),
        "webp" => Some(ImageFormat::WebP),
        "gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

fn shrink_static_image(
    cfg: ResizeConfig,
    format: &str,
    data_base64: &str,
) -> Result<ProcessedImage, ResizeError> {
    let original_bytes = data_base64.len();

    let raw = BASE64
        .decode(data_base64)
        .map_err(|e| ResizeError::Base64(e.to_string()))?;

    let cursor = Cursor::new(&raw);
    let mut reader = ImageReader::new(cursor);
    if let Some(fmt) = guess_format(format) {
        reader.set_format(fmt);
    } else {
        reader = reader
            .with_guessed_format()
            .map_err(|e| ResizeError::Decode(e.to_string()))?;
    }
    let img = reader
        .decode()
        .map_err(|e| ResizeError::Decode(e.to_string()))?;

    // Initial proportional scaling to the configured long-side cap (preserves aspect ratio).
    let (w, h) = (img.width(), img.height());
    let long_initial = w.max(h);
    let mut cur_long = long_initial.min(cfg.max_long_side).max(1);

    // Two-level convergence to honor max_bytes: for each long-side cap, encode at the
    // configured quality and progressively lower the quality; if the budget still isn't met
    // at the minimum quality, downscale the long side further and retry. This guarantees the
    // output actually fits max_bytes (down to a small floor) instead of returning oversized data.
    const MIN_JPEG_QUALITY: u8 = 35;
    const MIN_LONG_SIDE: u32 = 256;
    let mut out;
    let mut quality;
    loop {
        let resized = if w.max(h) > cur_long {
            let scale = cur_long as f32 / w.max(h) as f32;
            let new_w = ((w as f32) * scale).round().max(1.0) as u32;
            let new_h = ((h as f32) * scale).round().max(1.0) as u32;
            // FilterType::Lanczos3 gives good visual quality; ~80ms for 1206x2622 -> 1024x~470 on one core.
            img.resize_exact(new_w, new_h, FilterType::Lanczos3)
        } else {
            img.clone()
        };
        // Force RGB8 (JPEG has no alpha; dropping alpha is harmless for screenshots).
        let rgb = resized.to_rgb8();
        quality = cfg.jpeg_quality;
        loop {
            out = Vec::with_capacity(64 * 1024);
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
            rgb.write_with_encoder(encoder)
                .map_err(|e| ResizeError::Encode(e.to_string()))?;
            // base64 inflates by ~4/3; stop once the encoded base64 length fits the budget.
            if out.len().saturating_mul(4) / 3 <= cfg.max_bytes || quality <= MIN_JPEG_QUALITY {
                break;
            }
            quality = quality.saturating_sub(10).max(MIN_JPEG_QUALITY);
        }
        if out.len().saturating_mul(4) / 3 <= cfg.max_bytes || cur_long <= MIN_LONG_SIDE {
            break;
        }
        // Quality floor hit but still oversized: shrink the long side and retry.
        cur_long = ((cur_long as f32 * 0.8) as u32).max(MIN_LONG_SIDE);
    }
    let final_bytes_raw = out.len();
    let data_b64 = BASE64.encode(&out);
    let final_bytes = data_b64.len();

    debug!(
        target: "kiro_rs::image_resize",
        original_bytes = original_bytes,
        final_bytes = final_bytes,
        ratio = format!("{:.2}x", original_bytes as f64 / final_bytes.max(1) as f64),
        decoded_w = w,
        decoded_h = h,
        out_jpeg_bytes = final_bytes_raw,
        "image resized"
    );

    Ok(ProcessedImage {
        format: "jpeg".to_string(),
        data_base64: data_b64,
        was_resized: true,
        original_bytes,
        final_bytes,
    })
}

#[derive(Debug, thiserror::Error)]
enum ResizeError {
    #[error("base64 decode: {0}")]
    Base64(String),
    #[error("image decode: {0}")]
    Decode(String),
    #[error("image encode: {0}")]
    Encode(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png(w: u32, h: u32) -> String {
        use image::{Rgb, RgbImage};
        let mut img = RgbImage::new(w, h);
        // Gradient fill: its compression ratio is closer to real screenshots than a solid color
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
            }
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        BASE64.encode(&buf)
    }

    #[test]
    fn estimate_image_tokens_matches_anthropic_formula() {
        // 750×750 = 562500 像素 / 750 = 750 token。
        let img = make_png(750, 750);
        let tokens = estimate_image_tokens("image/png", &img);
        assert_eq!(tokens, 750, "750x750 应约 750 token，实测 {tokens}");
    }

    #[test]
    fn estimate_image_tokens_caps_oversized() {
        // 超大图（3000×3000）按长边 1568 等比缩放后再计：1568²/750 ≈ 3277。
        let img = make_png(3000, 3000);
        let tokens = estimate_image_tokens("image/png", &img);
        let expected = (1568.0_f64 * 1568.0 / 750.0).round() as u32;
        assert_eq!(tokens, expected, "超大图应缩到长边上限后计 token");
    }

    #[test]
    fn estimate_image_tokens_fallback_on_garbage() {
        // 非法 base64 / 无法解析头 → 保底非零，绝不返回 0。
        let tokens = estimate_image_tokens("image/png", "not-valid-base64!!!");
        assert_eq!(tokens, IMAGE_TOKEN_FALLBACK);
    }

    #[test]
    fn small_image_passes_through() {
        let cfg = ResizeConfig {
            enabled: true,
            max_long_side: 1568,
            max_bytes: 400_000,
            jpeg_quality: 85,
        };
        let small = make_png(64, 64);
        let out = maybe_shrink_image(cfg, "png", &small);
        assert!(!out.was_resized);
        assert_eq!(out.format, "png");
        assert_eq!(out.data_base64, small);
    }

    #[test]
    fn iphone_screenshot_gets_shrunk_below_limit() {
        let cfg = ResizeConfig {
            enabled: true,
            max_long_side: 1568,
            max_bytes: 400_000,
            jpeg_quality: 85,
        };
        // 1206x2622 ~ iPhone Pro Max screenshot ratio
        let big = make_png(1206, 2622);
        let out = maybe_shrink_image(cfg, "png", &big);
        assert!(out.was_resized, "should have been resized");
        assert_eq!(out.format, "jpeg", "should have been re-encoded as JPEG");
        assert!(
            out.final_bytes < cfg.max_bytes,
            "final {} should be < cap {}",
            out.final_bytes,
            cfg.max_bytes
        );
        // The gradient test image compresses worse than a real screenshot (blocky UI elements); we only need it below the threshold
        // Real iPhone screenshots compress far more (15-20x) - see the README "measured data" section
        let _ = out.original_bytes;
    }

    #[test]
    fn within_dimensions_but_oversized_bytes_converges_under_cap() {
        // Dimensions are under max_long_side, so the resize branch is skipped; the only way
        // to honor max_bytes is the progressive quality reduction in the encode loop.
        let cfg = ResizeConfig {
            enabled: true,
            max_long_side: 1568,
            max_bytes: 20_000,
            jpeg_quality: 85,
        };
        let img = make_png(1024, 1024);
        let out = maybe_shrink_image(cfg, "png", &img);
        assert!(out.was_resized, "should have been re-encoded");
        assert!(
            out.final_bytes <= cfg.max_bytes,
            "final {} must be <= cap {} after quality reduction",
            out.final_bytes,
            cfg.max_bytes
        );
    }

    #[test]
    fn gif_passes_through_to_preserve_animation() {
        let cfg = ResizeConfig::from_env();
        // A 1x1 GIF is enough; what matters here is exercising the branch
        let tiny_gif = "R0lGODlhAQABAAAAACw=";
        let out = maybe_shrink_image(cfg, "gif", tiny_gif);
        assert!(!out.was_resized);
        assert_eq!(out.format, "gif");
    }

    #[test]
    fn disabled_config_passes_through_even_huge() {
        let cfg = ResizeConfig {
            enabled: false,
            max_long_side: 1568,
            max_bytes: 400_000,
            jpeg_quality: 85,
        };
        let big = make_png(1206, 2622);
        let out = maybe_shrink_image(cfg, "png", &big);
        assert!(!out.was_resized);
        assert_eq!(out.format, "png");
    }

    #[test]
    fn corrupt_data_passes_through_with_warning() {
        let cfg = ResizeConfig {
            enabled: true,
            max_long_side: 1568,
            max_bytes: 100,
            jpeg_quality: 85,
        };
        // Deliberately feed corrupt data + over-limit bytes to trigger the decode path
        let bogus = "X".repeat(1000);
        let out = maybe_shrink_image(cfg, "png", &bogus);
        assert!(!out.was_resized, "corrupt input should fall through");
        assert_eq!(out.format, "png");
        assert_eq!(out.data_base64, bogus);
    }

    fn make_jpeg(w: u32, h: u32) -> String {
        use image::{Rgb, RgbImage};
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
            }
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        BASE64.encode(&buf)
    }

    use super::cache::ImageCache;
    use sha2::{Digest, Sha256};
    use std::cell::Cell;

    fn digest_of(s: &str) -> [u8; 32] {
        Sha256::digest(s.as_bytes()).into()
    }

    fn counting(n: &Cell<usize>) -> impl FnOnce(ResizeConfig, &str, &str) -> ProcessedImage + '_ {
        move |cfg, format, data| {
            n.set(n.get() + 1);
            maybe_shrink_image(cfg, format, data)
        }
    }

    fn assert_same(a: &ProcessedImage, b: &ProcessedImage) {
        assert_eq!(a.format, b.format);
        assert_eq!(a.data_base64, b.data_base64);
        assert_eq!(a.was_resized, b.was_resized);
        assert_eq!(a.original_bytes, b.original_bytes);
        assert_eq!(a.final_bytes, b.final_bytes);
    }

    const RESIZE_CFG: ResizeConfig = ResizeConfig {
        enabled: true,
        max_long_side: 1568,
        max_bytes: 1_000,
        jpeg_quality: 85,
    };

    #[test]
    fn cached_second_call_hits_and_matches() {
        let cache = ImageCache::new(1 << 24);
        let img = make_png(200, 200);
        let n = Cell::new(0);
        let a = shrink_with_cache(
            &cache,
            RESIZE_CFG,
            "png",
            &img,
            digest_of(&img),
            counting(&n),
        );
        let b = shrink_with_cache(
            &cache,
            RESIZE_CFG,
            "png",
            &img,
            digest_of(&img),
            counting(&n),
        );
        assert_eq!(n.get(), 1);
        assert!(a.was_resized);
        assert_same(&a, &b);
        assert_same(&a, &maybe_shrink_image(RESIZE_CFG, "png", &img));
    }

    #[test]
    fn different_config_does_not_share_entry() {
        let cache = ImageCache::new(1 << 24);
        let img = make_png(200, 200);
        let d = digest_of(&img);
        let n = Cell::new(0);
        let variants = [
            RESIZE_CFG,
            ResizeConfig {
                enabled: false,
                ..RESIZE_CFG
            },
            ResizeConfig {
                max_long_side: 100,
                ..RESIZE_CFG
            },
            ResizeConfig {
                max_bytes: 2_000,
                ..RESIZE_CFG
            },
            ResizeConfig {
                jpeg_quality: 60,
                ..RESIZE_CFG
            },
        ];
        for cfg in variants {
            let out = shrink_with_cache(&cache, cfg, "png", &img, d, counting(&n));
            assert_same(&out, &maybe_shrink_image(cfg, "png", &img));
        }
        assert_eq!(n.get(), 5);
        let again = shrink_with_cache(&cache, RESIZE_CFG, "png", &img, d, counting(&n));
        assert_eq!(n.get(), 5);
        assert_same(&again, &maybe_shrink_image(RESIZE_CFG, "png", &img));
    }

    #[test]
    fn passthrough_hit_keeps_corrected_format() {
        let cache = ImageCache::new(1 << 24);
        let cfg = ResizeConfig {
            max_bytes: 400_000,
            ..RESIZE_CFG
        };
        let jpeg = make_jpeg(64, 64);
        let d = digest_of(&jpeg);
        let n = Cell::new(0);
        let a = shrink_with_cache(&cache, cfg, "png", &jpeg, d, counting(&n));
        let b = shrink_with_cache(&cache, cfg, "png", &jpeg, d, counting(&n));
        assert_eq!(n.get(), 1);
        assert_same(&a, &b);
        assert_eq!(b.format, "jpeg");
        assert_eq!(b.data_base64, jpeg);
        assert!(!b.was_resized);
    }

    #[test]
    fn failed_resize_cached_as_passthrough() {
        let cache = ImageCache::new(1 << 24);
        let cfg = ResizeConfig {
            max_bytes: 100,
            ..RESIZE_CFG
        };
        let bogus = "X".repeat(1000);
        let d = digest_of(&bogus);
        let n = Cell::new(0);
        let a = shrink_with_cache(&cache, cfg, "png", &bogus, d, counting(&n));
        let b = shrink_with_cache(&cache, cfg, "png", &bogus, d, counting(&n));
        assert_eq!(n.get(), 1);
        assert_same(&a, &b);
        assert!(!b.was_resized);
        assert_eq!(b.format, "png");
        assert_eq!(b.data_base64, bogus);
    }

    #[test]
    fn zero_capacity_cache_always_shrinks() {
        let cache = ImageCache::new(0);
        let img = make_png(200, 200);
        let d = digest_of(&img);
        let n = Cell::new(0);
        let a = shrink_with_cache(&cache, RESIZE_CFG, "png", &img, d, counting(&n));
        let b = shrink_with_cache(&cache, RESIZE_CFG, "png", &img, d, counting(&n));
        assert_eq!(n.get(), 2);
        assert_same(&a, &b);
    }

    #[test]
    fn unknown_format_bypasses_cache() {
        let cache = ImageCache::new(1 << 24);
        let img = make_png(200, 200);
        let d = digest_of(&img);
        let n = Cell::new(0);
        let a = shrink_with_cache(&cache, RESIZE_CFG, "bmp", &img, d, counting(&n));
        let b = shrink_with_cache(&cache, RESIZE_CFG, "bmp", &img, d, counting(&n));
        assert_eq!(n.get(), 2);
        assert_same(&a, &b);
        assert_eq!(cache.stats(), (0, 0, 0));
    }

    #[test]
    fn same_bytes_different_declared_format_not_shared() {
        let cache = ImageCache::new(1 << 24);
        let img = make_png(200, 200);
        let d = digest_of(&img);
        let n = Cell::new(0);
        for fmt in ["png", "jpeg"] {
            let out = shrink_with_cache(&cache, RESIZE_CFG, fmt, &img, d, counting(&n));
            assert_same(&out, &maybe_shrink_image(RESIZE_CFG, fmt, &img));
        }
        assert_eq!(n.get(), 2);
    }

    #[test]
    fn uppercase_format_shares_entry_with_lowercase() {
        let cache = ImageCache::new(1 << 24);
        let img = make_png(200, 200);
        let d = digest_of(&img);
        let n = Cell::new(0);
        let expected = maybe_shrink_image(RESIZE_CFG, "PNG", &img);
        let a = shrink_with_cache(&cache, RESIZE_CFG, "PNG", &img, d, counting(&n));
        let b = shrink_with_cache(&cache, RESIZE_CFG, "png", &img, d, counting(&n));
        assert_eq!(n.get(), 1);
        assert_same(&a, &expected);
        assert_same(&b, &expected);
    }

    #[test]
    fn cache_max_bytes_env_parsing() {
        assert_eq!(cache_max_bytes_from(None), DEFAULT_CACHE_MAX_BYTES);
        assert_eq!(cache_max_bytes_from(Some("abc")), DEFAULT_CACHE_MAX_BYTES);
        assert_eq!(cache_max_bytes_from(Some("-1")), DEFAULT_CACHE_MAX_BYTES);
        assert_eq!(cache_max_bytes_from(Some("")), DEFAULT_CACHE_MAX_BYTES);
        assert_eq!(cache_max_bytes_from(Some("0")), 0);
        assert_eq!(cache_max_bytes_from(Some("1048576")), 1_048_576);
        assert_eq!(DEFAULT_CACHE_MAX_BYTES, 67_108_864);
    }

    fn assert_peek_matches_full(s: &str) {
        assert_eq!(
            peek_dimensions("png", s),
            peek_dimensions_full_decode("png", s),
            "len={}",
            s.len()
        );
    }

    /// 1206x2622 PNG filled with pseudo-random noise: the gradient from `make_png` compresses to
    /// ~70KB of base64, too small to span several validation chunks.
    fn big_png() -> String {
        use image::{Rgb, RgbImage};
        let (w, h) = (1206, 2622);
        let mut img = RgbImage::new(w, h);
        let mut state: u32 = 0x1234_5678;
        for y in 0..h {
            for x in 0..w {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let [a, b, c, _] = state.to_le_bytes();
                img.put_pixel(x, y, Rgb([a, b, c]));
            }
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        let s = BASE64.encode(&buf);
        assert!(
            s.len() > PEEK_PREFIX_BYTES + 2 * VALIDATE_CHUNK_BYTES,
            "len={}",
            s.len()
        );
        s
    }

    fn jpeg_with_big_app_segment(w: u32, h: u32) -> String {
        let raw = BASE64.decode(make_jpeg(w, h)).unwrap();
        assert_eq!(&raw[..2], &[0xFF, 0xD8]);
        let mut out = Vec::with_capacity(raw.len() + 60_004);
        out.extend_from_slice(&raw[..2]);
        out.extend_from_slice(&[0xFF, 0xEF]);
        out.extend_from_slice(&60002u16.to_be_bytes());
        out.extend(std::iter::repeat_n(0u8, 60_000));
        out.extend_from_slice(&raw[2..]);
        BASE64.encode(&out)
    }

    fn make_webp(w: u32, h: u32) -> String {
        use image::{Rgb, RgbImage};
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
            }
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::WebP)
            .unwrap();
        BASE64.encode(&buf)
    }

    #[test]
    fn peek_prefix_matches_full_decode_for_formats() {
        let cases = [
            ("png", big_png(), (1206, 2622)),
            ("jpeg", make_jpeg(1500, 900), (1500, 900)),
            ("png", make_png(64, 48), (64, 48)),
            ("jpeg", make_jpeg(64, 48), (64, 48)),
            ("webp", make_webp(1000, 700), (1000, 700)),
            ("webp", make_webp(32, 16), (32, 16)),
        ];
        for (fmt, s, dims) in cases {
            assert_eq!(
                peek_dimensions(fmt, &s),
                Some(dims),
                "{fmt} len={}",
                s.len()
            );
            assert_eq!(
                peek_dimensions(fmt, &s),
                peek_dimensions_full_decode(fmt, &s)
            );
        }
    }

    #[test]
    fn peek_falls_back_when_jpeg_sof_beyond_prefix() {
        let s = jpeg_with_big_app_segment(300, 200);
        assert!(s.len() > PEEK_PREFIX_BYTES);
        let prefix = BASE64.decode(&s.as_bytes()[..PEEK_PREFIX_BYTES]).unwrap();
        assert_eq!(read_dimensions("jpeg", &prefix), None); // proves the fallback path ran
        assert_eq!(peek_dimensions("jpeg", &s), Some((300, 200)));
    }

    #[test]
    fn peek_rejects_valid_prefix_with_invalid_tail() {
        let mut s = big_png();
        s.push_str("!!!!");
        assert!(BASE64.decode(&s).is_err());
        assert_eq!(peek_dimensions("png", &s), None);
        assert_eq!(estimate_image_tokens("image/png", &s), IMAGE_TOKEN_FALLBACK);
    }

    #[test]
    fn peek_rejects_padding_at_non_last_chunk_end() {
        for end in [PEEK_PREFIX_BYTES, PEEK_PREFIX_BYTES + VALIDATE_CHUNK_BYTES] {
            let mut s = big_png();
            s.replace_range(end - 2..end, "==");
            assert!(BASE64.decode(&s).is_err(), "end={end}");
            assert_eq!(peek_dimensions("png", &s), None, "end={end}");
        }
    }

    #[test]
    fn peek_matches_full_on_bad_final_padding() {
        let mut raw = BASE64.decode(big_png()).unwrap();
        while raw.len() % 3 == 0 {
            raw.push(0);
        }
        let good = BASE64.encode(&raw);
        assert!(good.ends_with('='));
        assert!(peek_dimensions("png", &good).is_some());
        assert_peek_matches_full(&good);

        let mut a = good.clone();
        a.pop();
        let first_pad = good.find('=').unwrap();
        let mut b = good.clone();
        b.replace_range(first_pad - 1..first_pad, "B");
        for v in [a, b] {
            assert!(BASE64.decode(&v).is_err());
            assert_eq!(peek_dimensions("png", &v), None);
            assert_peek_matches_full(&v);
        }
    }

    #[test]
    fn peek_does_not_panic_on_multibyte_at_prefix_boundary() {
        let s = format!("{}é{}", "A".repeat(PEEK_PREFIX_BYTES - 1), "A".repeat(1000));
        assert_eq!(peek_dimensions("png", &s), None);
    }

    #[test]
    fn peek_matches_full_around_prefix_boundary() {
        let s = big_png();
        for len in [
            65535,
            65536,
            65537,
            65540,
            PEEK_PREFIX_BYTES + VALIDATE_CHUNK_BYTES + 1,
        ] {
            assert_peek_matches_full(&s[..len]);
        }
        assert_peek_matches_full(&s);
    }

    #[test]
    fn mislabeled_png_header_jpeg_bytes_corrected_to_jpeg() {
        let cfg = ResizeConfig {
            enabled: true,
            max_long_side: 1568,
            max_bytes: 400_000,
            jpeg_quality: 85,
        };
        // Real JPEG bytes, but the caller mislabels format="png" (host-side header/body mismatch, faithfully passed through).
        // Small images take the passthrough path. The outbound format must be corrected to jpeg per the real bytes, otherwise Bedrock returns IMAGE_MIME_MISMATCH.
        let jpeg = make_jpeg(64, 64);
        let out = maybe_shrink_image(cfg, "png", &jpeg);
        assert_eq!(out.data_base64, jpeg, "must not mutate image bytes");
        assert_eq!(
            out.format, "jpeg",
            "format must be corrected to match actual JPEG bytes"
        );
    }

    #[test]
    fn matching_png_kept_as_png() {
        let cfg = ResizeConfig::from_env();
        let png = make_png(64, 64);
        let out = maybe_shrink_image(cfg, "png", &png);
        assert_eq!(out.format, "png", "real png must stay png");
        assert_eq!(out.data_base64, png);
    }

    #[test]
    fn matching_jpeg_kept_as_jpeg() {
        let cfg = ResizeConfig::from_env();
        let jpeg = make_jpeg(64, 64);
        let out = maybe_shrink_image(cfg, "jpeg", &jpeg);
        assert_eq!(out.format, "jpeg", "real jpeg must stay jpeg");
        assert_eq!(out.data_base64, jpeg);
    }

    #[test]
    fn undetectable_bytes_keep_declared_format() {
        // Detection fails on corrupt data -> keep the incoming format, never drop the image.
        let cfg = ResizeConfig {
            enabled: false,
            max_long_side: 1568,
            max_bytes: 400_000,
            jpeg_quality: 85,
        };
        let bogus = "X".repeat(40);
        let out = maybe_shrink_image(cfg, "png", &bogus);
        assert_eq!(out.format, "png", "undetectable bytes keep declared format");
        assert_eq!(out.data_base64, bogus);
    }
}
