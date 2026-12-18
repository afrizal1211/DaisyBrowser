//! Browser binary entry point.
//!
//! Parses the minimal CLI surface. In `--headless-dump` mode with a
//! local `--url` (path or `file://` URL) it runs the Fase 3 pipeline
//! (HTML parse -> CSS resolve -> layout) and prints the layout tree
//! dump plus a display-list summary; no window is opened. Without
//! the flag it runs the interactive window loop (`--features window`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use browser_core::{
    DecodedImage, DomTree, NodeId, ResourceId, ResourceIdGenerator, ResourceLimits, Size, Url,
};
use browser_css::{
    CascadeResolver, CssParser, ElementSignature, MediaContext, StandardCssParser, Stylesheet,
};
use browser_dom::{Document, Html5Parser, HtmlParser, NodePayload};
use browser_layout::{LayoutEngine, LayoutInput, TaffyLayoutEngine};
use browser_net::{ImageCrateDecoder, ImageDecoder};
use browser_paint::DisplayList;
use browser_ui::{BackendKind, GpuPreference, UiError, UiState};

const USAGE: &str = "\
Usage: daisy [--url URL] [--backend cpu|gpu] [--gpu low|high-perf] [--headless-dump] [--scroll PX] [--viewport WxH]

Options:
  --url URL          Initial page URL or local file path (headless-dump pipeline)
  --backend KIND     cpu (default, tiny-skia) or gpu (wgpu, requires backend-gpu feature)
  --gpu PREF         low (default, LowPower) or high-perf (HighPerformance); gpu backend only
  --headless-dump    Run local-file pipeline and print layout/display-list dump (no window)
  --scroll PX        Vertical scroll offset in px for headless-dump (default 0)
  --viewport WxH     Viewport size for headless-dump (default 800x600)
  --help             Show this help
";

/// Parsed command-line options.
#[derive(Clone, Debug, PartialEq)]
pub struct CliOptions {
    /// Initial URL, when `--url` was given.
    pub url: Option<Url>,
    /// Requested paint backend.
    pub backend: BackendKind,
    /// Requested GPU power preference.
    pub gpu_preference: GpuPreference,
    /// `--gpu` was explicitly supplied.
    pub gpu_explicit: bool,
    /// Headless dump mode.
    pub headless_dump: bool,
    /// Vertical scroll offset in pixels (headless dump).
    pub scroll_y: f32,
    /// Viewport width in pixels (headless dump).
    pub viewport_width: f32,
    /// Viewport height in pixels (headless dump).
    pub viewport_height: f32,
    /// `--viewport` was explicitly supplied (window mode otherwise
    /// starts at the larger desktop default below).
    pub viewport_explicit: bool,
    /// User asked for `--help`.
    pub help: bool,
}

/// Detects a dark system color scheme without new dependencies:
/// `DAISY_PREFERS_DARK` override, `COLOR_SCHEME`, `GTK_THEME`, then
/// the gtk-3.0/gtk-4.0 `settings.ini` most Linux desktops write
/// (KDE Plasma sets `gtk-application-prefer-dark-theme=true`).
pub(crate) fn system_prefers_dark() -> bool {
    browser_core::system_prefers_dark()
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            url: None,
            backend: BackendKind::Cpu,
            gpu_preference: GpuPreference::LowPower,
            gpu_explicit: false,
            headless_dump: false,
            scroll_y: 0.0,
            viewport_width: 800.0,
            viewport_height: 600.0,
            viewport_explicit: false,
            help: false,
        }
    }
}

/// Validates that the requested paint backend was compiled in.
///
/// # Errors
/// Returns [`UiError::BackendUnavailable`] when `--backend` asks for a
/// feature that is not part of this build.
pub fn validate_backend(options: &CliOptions) -> Result<(), UiError> {
    match options.backend {
        BackendKind::Cpu if !cfg!(feature = "backend-cpu") => Err(UiError::BackendUnavailable(
            "cpu backend was not compiled in; rebuild with --features backend-cpu".to_owned(),
        )),
        BackendKind::Gpu if !cfg!(feature = "backend-gpu") => Err(UiError::BackendUnavailable(
            "gpu backend was not compiled in; rebuild with --features backend-gpu".to_owned(),
        )),
        _ => Ok(()),
    }
}

/// Parses CLI arguments (excluding the program name).
///
/// # Errors
/// Returns a human-readable message for unknown flags, missing
/// values, invalid URLs, or an uncompiled/unavailable backend choice.
pub fn parse_args(args: &[String]) -> Result<CliOptions, String> {
    let mut options = CliOptions::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => options.help = true,
            "--headless-dump" => options.headless_dump = true,
            "--url" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--url requires a value".to_owned())?;
                options.url = Some(parse_url_arg(value)?);
            }
            "--backend" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--backend requires a value".to_owned())?;
                options.backend = match value.as_str() {
                    "cpu" => BackendKind::Cpu,
                    "gpu" => BackendKind::Gpu,
                    other => {
                        return Err(format!(
                            "invalid --backend value: {other} (expected cpu or gpu)"
                        ));
                    }
                };
            }
            "--gpu" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--gpu requires a value".to_owned())?;
                options.gpu_explicit = true;
                options.gpu_preference = match value.as_str() {
                    "low" => GpuPreference::LowPower,
                    "high-perf" => GpuPreference::HighPerformance,
                    other => {
                        return Err(format!(
                            "invalid --gpu value: {other} (expected low or high-perf)"
                        ));
                    }
                };
            }
            "--scroll" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--scroll requires a value".to_owned())?;
                options.scroll_y = parse_scroll(value)?;
            }
            "--viewport" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--viewport requires a value".to_owned())?;
                let (width, height) = parse_viewport(value)?;
                options.viewport_width = width;
                options.viewport_height = height;
                options.viewport_explicit = true;
            }
            other if other.starts_with("--url=") => {
                let value = &other["--url=".len()..];
                options.url = Some(parse_url_arg(value)?);
            }
            other if other.starts_with("--scroll=") => {
                let value = &other["--scroll=".len()..];
                options.scroll_y = parse_scroll(value)?;
            }
            other if other.starts_with("--viewport=") => {
                let value = &other["--viewport=".len()..];
                let (width, height) = parse_viewport(value)?;
                options.viewport_width = width;
                options.viewport_height = height;
                options.viewport_explicit = true;
            }
            other if other.starts_with("--backend=") => {
                let value = &other["--backend=".len()..];
                options.backend = match value {
                    "cpu" => BackendKind::Cpu,
                    "gpu" => BackendKind::Gpu,
                    _ => {
                        return Err(format!(
                            "invalid --backend value: {value} (expected cpu or gpu)"
                        ));
                    }
                };
            }
            other if other.starts_with("--gpu=") => {
                let value = &other["--gpu=".len()..];
                options.gpu_explicit = true;
                options.gpu_preference = match value {
                    "low" => GpuPreference::LowPower,
                    "high-perf" => GpuPreference::HighPerformance,
                    _ => {
                        return Err(format!(
                            "invalid --gpu value: {value} (expected low or high-perf)"
                        ));
                    }
                };
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(options)
}

fn parse_url_arg(value: &str) -> Result<Url, String> {
    if let Ok(url) = Url::parse(value) {
        return Ok(url);
    }
    // Treat as a local path (relative paths resolve against cwd).
    let path = Path::new(value);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format!("cannot determine current directory: {err}"))?
            .join(path)
    };
    Url::from_file_path(&absolute).map_err(|_| format!("invalid --url value: {value}"))
}

fn parse_scroll(value: &str) -> Result<f32, String> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| format!("invalid --scroll value: {value}"))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(format!(
            "invalid --scroll value: {value} (expected a finite number >= 0)"
        ));
    }
    Ok(parsed)
}

fn parse_viewport(value: &str) -> Result<(f32, f32), String> {
    let invalid = || format!("invalid --viewport value: {value} (expected WxH, e.g. 800x600)");
    let (raw_width, raw_height) = value.split_once('x').ok_or_else(invalid)?;
    let width: f32 = raw_width.trim().parse().map_err(|_| invalid())?;
    let height: f32 = raw_height.trim().parse().map_err(|_| invalid())?;
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(invalid());
    }
    Ok((width, height))
}

/// Reads a regular file with a hard byte cap (rejects non-regular
/// files such as FIFOs/devices, which would otherwise block or grow
/// without bound).
pub(crate) fn read_bounded_bytes(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;

    // Cheap pre-check avoids blocking forever on a FIFO before open; the
    // handle is checked again below so a swap is still rejected.
    let pre =
        std::fs::metadata(path).map_err(|err| format!("cannot stat {}: {err}", path.display()))?;
    if !pre.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|err| format!("cannot stat {}: {err}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let mut buf: Vec<u8> = Vec::new();
    file.by_ref()
        .take((cap as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if buf.len() > cap {
        return Err(format!(
            "file {} exceeds the {cap} byte cap",
            path.display()
        ));
    }
    Ok(buf)
}

/// Bounded read + strict UTF-8 decode for HTML/CSS text inputs.
pub(crate) fn read_bounded_text(path: &Path, cap: usize) -> Result<String, String> {
    let bytes = read_bounded_bytes(path, cap)?;
    String::from_utf8(bytes).map_err(|err| format!("{} is not valid UTF-8: {err}", path.display()))
}

fn resolve_local_path(url: &Url) -> Result<PathBuf, String> {
    if url.scheme() == "file" {
        return url
            .to_file_path()
            .map_err(|_| format!("invalid file URL: {url}"));
    }
    Err(format!(
        "headless-dump supports local files only (path or file:// URL), got scheme {}",
        url.scheme()
    ))
}

fn signature_of(doc: &Document, id: NodeId) -> Option<ElementSignature> {
    let node = doc.node(id)?;
    let NodePayload::Element(data) = &node.payload else {
        return None;
    };
    let inline_too_large = data
        .get_attribute("style")
        .is_some_and(|style| style.len() > ResourceLimits::default().max_css_bytes);
    let inline_declarations = if inline_too_large {
        Vec::new()
    } else {
        data.get_attribute("style")
            .map(|style| {
                StandardCssParser::new()
                    .parse_declarations(style)
                    .ok()
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    };
    let siblings = doc
        .parent_id(id)
        .map(|parent| doc.child_ids(parent))
        .unwrap_or_default();
    let element_siblings: Vec<NodeId> = siblings
        .into_iter()
        .filter(|candidate| {
            matches!(
                doc.node(*candidate).map(|found| &found.payload),
                Some(NodePayload::Element(_))
            )
        })
        .collect();
    let sibling_index = element_siblings
        .iter()
        .position(|candidate| *candidate == id)
        .unwrap_or(0);
    let sibling_count = element_siblings.len().max(1);
    Some(ElementSignature {
        tag: data.tag.clone(),
        id: data.get_attribute("id").map(ToOwned::to_owned),
        classes: data
            .get_attribute("class")
            .map(|value| value.split_whitespace().map(ToOwned::to_owned).collect())
            .unwrap_or_default(),
        attributes: data.attributes.clone(),
        inline_declarations,
        pseudo: browser_css::PseudoClassState::default(),
        sibling_index,
        sibling_count,
    })
}

/// Fetches one http(s) subresource (stylesheet or image) as raw bytes.
/// Window mode supplies a client-backed implementation; headless mode
/// passes `None` and keeps the legacy file-only behavior.
pub(crate) type ResourceFetcher<'a> = &'a (dyn Fn(&Url) -> Option<Vec<u8>> + Send + Sync);

/// Maximum number of http(s) stylesheets fetched for one document.
const MAX_FETCHED_STYLESHEETS: usize = 16;

/// Maximum number of images fetched/decoded for one document.
const MAX_FETCHED_IMAGES: usize = 64;

/// Decodes standard-alphabet base64 (padding optional on the final
/// quantum, whitespace ignored), rejecting invalid input and any
/// output longer than `cap` bytes. Returns `None` instead of panicking.
fn decode_base64_bounded(input: &str, cap: usize) -> Option<Vec<u8>> {
    const PAD: u8 = 64;
    let mut out: Vec<u8> = Vec::new();
    let mut quantum = [0u8; 4];
    let mut qlen = 0usize;
    let mut saw_padding = false;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let value: u8 = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => PAD,
            _ => return None,
        };
        if saw_padding && value != PAD {
            return None;
        }
        if qlen >= 4 {
            return None;
        }
        quantum[qlen] = value;
        qlen += 1;
        if qlen < 4 {
            continue;
        }
        let [a, b, c, d] = quantum;
        if a == PAD || b == PAD || (c == PAD && d != PAD) {
            return None;
        }
        let pads = usize::from(c == PAD) + usize::from(d == PAD);
        out.push((a << 2) | (b >> 4));
        if out.len() > cap {
            return None;
        }
        if pads < 2 {
            out.push(((b & 0x0f) << 4) | (c >> 2));
            if out.len() > cap {
                return None;
            }
        }
        if pads < 1 {
            out.push(((c & 0x03) << 6) | d);
            if out.len() > cap {
                return None;
            }
        }
        if pads > 0 {
            saw_padding = true;
        }
        quantum = [0u8; 4];
        qlen = 0;
    }
    match qlen {
        0 => Some(out),
        2 | 3 => {
            let [a, b, c, _] = quantum;
            if a == PAD || b == PAD || (qlen == 3 && c == PAD) {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            if out.len() > cap {
                return None;
            }
            if qlen == 3 {
                out.push(((b & 0x0f) << 4) | (c >> 2));
                if out.len() > cap {
                    return None;
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Bytes of a `data:<mediatype>;base64,<payload>` URI, bounded by
/// `cap`. Non-base64 data URIs yield `None`.
fn decode_data_uri_bytes(src: &str, cap: usize) -> Option<Vec<u8>> {
    let trimmed = src.trim();
    let prefix = trimmed.get(..5)?;
    if !prefix.eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = trimmed.get(5..)?;
    let comma = rest.find(',')?;
    let metadata = rest.get(..comma)?;
    if !metadata
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"))
    {
        return None;
    }
    let payload = rest.get(comma + 1..)?;
    decode_base64_bounded(payload, cap)
}

/// Decodes image bytes through the shared image-crate decoder,
/// enforcing the response-size and pixel caps first.
/// Rasterizes SVG bytes to RGBA pixels (bounded size/pixels).
fn render_svg_bytes(bytes: &[u8]) -> Option<DecodedImage> {
    use std::sync::OnceLock;
    static FONTDB: OnceLock<std::sync::Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    let fontdb = FONTDB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        std::sync::Arc::new(db)
    });
    let options = resvg::usvg::Options {
        fontdb: std::sync::Arc::clone(fontdb),
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_data(bytes, &options).ok()?;
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    if !(sw > 0.0 && sh > 0.0) {
        return None;
    }
    let mut scale = (1024.0 / sw).min(1024.0 / sh).min(2.0);
    let pixel_cap_scale = (4_194_304.0 / (sw * sh)).sqrt();
    if scale > pixel_cap_scale {
        scale = pixel_cap_scale;
    }
    if !(scale > 0.0 && scale.is_finite()) {
        return None;
    }
    let width = (sw * scale).ceil().max(1.0) as u32;
    let height = (sh * scale).ceil().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(DecodedImage {
        width,
        height,
        rgba: pixmap.data().to_vec(),
    })
}

/// Restores camelCase for the SVG attributes whose names the HTML
/// parser lowercased (usvg matches attribute names case-sensitively).
fn svg_attr_name(name: &str) -> &str {
    match name {
        "viewbox" => "viewBox",
        "preserveaspectratio" => "preserveAspectRatio",
        "gradientunits" => "gradientUnits",
        "gradienttransform" => "gradientTransform",
        "patternunits" => "patternUnits",
        "patterntransform" => "patternTransform",
        "clippathunits" => "clipPathUnits",
        "maskunits" => "maskUnits",
        "maskcontentunits" => "maskContentUnits",
        other => other,
    }
}

fn escape_svg_text_into(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_svg_attr_into(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

/// Serializes an inline `<svg>` subtree back to SVG markup for
/// rasterization. Bounded in nodes and total length.
/// Resolves an SVG paint value to a presentation-attribute string.
fn svg_paint_attr(paint: browser_css::SvgPaint, current: browser_core::Color) -> String {
    fn hex(color: browser_core::Color) -> String {
        format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
    }
    match paint {
        browser_css::SvgPaint::CurrentColor => hex(current),
        browser_css::SvgPaint::Color(color) => hex(color),
        browser_css::SvgPaint::None => "none".to_owned(),
    }
}

/// Presentation attributes injected on the `<svg>` root so resvg
/// sees the page's computed `color`/`fill`/`stroke`: `color` +
/// inherited `fill`/`stroke` (first declared walking up from the
/// svg element). Without this, `fill="currentColor"` icons and
/// CSS-filled paths rasterize black regardless of page styling.
fn svg_root_paint_attrs(doc: &Document, styles: &browser_css::StyleMap, node: NodeId) -> String {
    let color = styles
        .get(&node)
        .map(|style| style.color)
        .unwrap_or(browser_core::Color::BLACK);
    let mut fill = None;
    let mut stroke = None;
    let mut current = Some(node);
    while let Some(id) = current {
        if let Some(style) = styles.get(&id) {
            if fill.is_none() {
                fill = style.svg_fill;
            }
            if stroke.is_none() {
                stroke = style.svg_stroke;
            }
            if fill.is_some() && stroke.is_some() {
                break;
            }
        }
        current = doc.parent_id(id);
    }
    let mut out = format!(" color=\"#{:02x}{:02x}{:02x}\"", color.r, color.g, color.b);
    if let Some(paint) = fill {
        out.push_str(&format!(" fill=\"{}\"", svg_paint_attr(paint, color)));
    }
    if let Some(paint) = stroke {
        out.push_str(&format!(" stroke=\"{}\"", svg_paint_attr(paint, color)));
    }
    out
}

fn serialize_svg_subtree(doc: &Document, root: NodeId, paint_attrs: &str) -> Option<String> {
    fn write_node(
        doc: &Document,
        id: NodeId,
        root: NodeId,
        paint_attrs: &str,
        out: &mut String,
        depth: usize,
        budget: &mut usize,
    ) -> bool {
        if depth > 256 || *budget == 0 {
            return false;
        }
        *budget -= 1;
        let Some(node) = doc.node(id) else {
            return false;
        };
        match &node.payload {
            NodePayload::Element(data) => {
                out.push('<');
                out.push_str(&data.tag);
                for (name, value) in &data.attributes {
                    out.push(' ');
                    out.push_str(svg_attr_name(name));
                    out.push_str("=\"");
                    escape_svg_attr_into(out, value);
                    out.push('"');
                }
                if id == root {
                    out.push_str(paint_attrs);
                }
                out.push('>');
                for child in doc.child_ids(id) {
                    if !write_node(doc, child, root, paint_attrs, out, depth + 1, budget) {
                        return false;
                    }
                }
                out.push_str("</");
                out.push_str(&data.tag);
                out.push('>');
                out.len() <= 1_048_576
            }
            NodePayload::Text(text) => {
                escape_svg_text_into(out, text);
                out.len() <= 1_048_576
            }
            _ => true,
        }
    }
    let mut out = String::new();
    let mut budget: usize = 4096;
    if write_node(doc, root, root, paint_attrs, &mut out, 0, &mut budget) {
        Some(out)
    } else {
        None
    }
}

fn decode_image_bytes(bytes: &[u8], limits: &ResourceLimits, label: &str) -> Option<DecodedImage> {
    if bytes.len() > limits.max_response_bytes {
        eprintln!(
            "browser: image {label} exceeds the {} byte cap",
            limits.max_response_bytes
        );
        return None;
    }
    // SVG (file or data URI): rasterize with resvg.
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let head_end = bytes.len().min(start.saturating_add(1024));
    if String::from_utf8_lossy(&bytes[start..head_end]).contains("<svg") {
        return match render_svg_bytes(bytes) {
            Some(image) => Some(image),
            None => {
                eprintln!("browser: failed to render svg image {label}");
                None
            }
        };
    }
    match ImageCrateDecoder::new().decode(bytes, limits) {
        Ok(image) => Some(image),
        Err(err) => {
            eprintln!("browser: failed to decode image {label}: {err}");
            None
        }
    }
}

/// Result of [`collect_img_resources_with`]: the node-to-resource map
/// layout needs, plus the decoded pixels (keyed by the same resource
/// ids) for the paint layer to register. Ids are allocated for every
/// `<img src>` in document order, exactly as before; `decoded` only
/// holds entries whose fetch and decode succeeded.
pub(crate) struct CollectedImageResources {
    /// Node id -> resource id for layout/paint commands.
    pub(crate) resources: BTreeMap<NodeId, ResourceId>,
    /// Resource id -> decoded pixels, for renderer registration.
    /// Read by the CPU presenter/export paths; retained for the GPU
    /// presenter when only `backend-gpu` is compiled.
    #[allow(dead_code)]
    pub(crate) decoded: BTreeMap<ResourceId, DecodedImage>,
    /// Node id -> resource id for CSS background images.
    /// Read by the windowed presenter paths; retained for
    /// headless builds that never paint them.
    #[allow(dead_code)]
    pub(crate) backgrounds: BTreeMap<NodeId, ResourceId>,
}

fn collect_img_resources(doc: &Document) -> BTreeMap<NodeId, ResourceId> {
    collect_img_resources_with(doc, &ResourceLimits::default(), None, None).resources
}

fn collect_img_resources_with(
    doc: &Document,
    limits: &ResourceLimits,
    fetcher: Option<ResourceFetcher>,
    styles: Option<&browser_css::StyleMap>,
) -> CollectedImageResources {
    let mut resources: BTreeMap<NodeId, ResourceId> = BTreeMap::new();
    let mut backgrounds: BTreeMap<NodeId, ResourceId> = BTreeMap::new();
    let mut decoded: BTreeMap<ResourceId, DecodedImage> = BTreeMap::new();
    let generator = ResourceIdGenerator::new();
    let base_url = doc.document_url();
    let mut fetched = 0usize;
    let mut cap_logged = false;
    let mut stack: Vec<NodeId> = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let NodePayload::Element(data) = &node.payload {
                let is_img = data.tag.eq_ignore_ascii_case("img");
                let src = data.get_attribute("src").filter(|src| !src.is_empty());
                if is_img {
                    if let Some(src) = src {
                        let resource = generator.next_id();
                        resources.insert(id, resource);
                        if let Some(fetch) = fetcher {
                            if fetched >= MAX_FETCHED_IMAGES {
                                if !cap_logged {
                                    cap_logged = true;
                                    eprintln!(
                                        "browser: image fetch cap ({MAX_FETCHED_IMAGES}) reached; skipping remaining images"
                                    );
                                }
                            } else {
                                fetched += 1;
                                let bytes = fetch_image_bytes(src, &base_url, limits, fetch);
                                if let Some(bytes) = bytes {
                                    if let Some(image) = decode_image_bytes(&bytes, limits, src) {
                                        decoded.insert(resource, image);
                                    }
                                }
                            }
                        }
                    }
                } else if data.tag.eq_ignore_ascii_case("svg") {
                    let resource = generator.next_id();
                    resources.insert(id, resource);
                    if fetcher.is_some() {
                        if fetched >= MAX_FETCHED_IMAGES {
                            if !cap_logged {
                                cap_logged = true;
                                eprintln!(
                                    "browser: image fetch cap ({MAX_FETCHED_IMAGES}) reached; skipping remaining images"
                                );
                            }
                        } else {
                            fetched += 1;
                            let paint_attrs = styles
                                .map(|map| svg_root_paint_attrs(doc, map, id))
                                .unwrap_or_default();
                            match serialize_svg_subtree(doc, id, &paint_attrs)
                                .and_then(|svg| render_svg_bytes(svg.as_bytes()))
                            {
                                Some(image) => {
                                    decoded.insert(resource, image);
                                }
                                None => {
                                    eprintln!("browser: failed to render inline svg");
                                }
                            }
                        }
                    }
                }
                // CSS background image layer (first layer only):
                // fetched/decoded like <img> sources but kept in a
                // separate map so layout img sizing is unaffected.
                if let Some(style_map) = styles {
                    if let Some(image) = style_map
                        .get(&id)
                        .and_then(|style| style.background_image.as_ref())
                    {
                        let url = image.url.clone();
                        let resource = generator.next_id();
                        backgrounds.insert(id, resource);
                        if let Some(fetch) = fetcher {
                            if fetched >= MAX_FETCHED_IMAGES {
                                if !cap_logged {
                                    cap_logged = true;
                                    eprintln!(
                                        "browser: image fetch cap ({MAX_FETCHED_IMAGES}) reached; skipping remaining images"
                                    );
                                }
                            } else {
                                fetched += 1;
                                if let Some(bytes) =
                                    fetch_image_bytes(&url, &base_url, limits, fetch)
                                {
                                    if let Some(decoded_image) =
                                        decode_image_bytes(&bytes, limits, &url)
                                    {
                                        decoded.insert(resource, decoded_image);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    CollectedImageResources {
        resources,
        decoded,
        backgrounds,
    }
}

/// Resolves one `<img src>` to bounded bytes: base64 data URIs decode
/// locally, http(s) goes through `fetch`, and file URLs read locally
/// only for local documents (never for web content).
fn fetch_image_bytes(
    src: &str,
    base_url: &Option<Url>,
    limits: &ResourceLimits,
    fetch: &(dyn Fn(&Url) -> Option<Vec<u8>> + Send + Sync),
) -> Option<Vec<u8>> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        let bytes = decode_data_uri_bytes(trimmed, limits.max_response_bytes);
        if bytes.is_none() {
            eprintln!("browser: skipping image with invalid data URI: {trimmed:.80}");
        }
        return bytes;
    }
    let resolved = match base_url {
        Some(base) => base.join(trimmed).ok(),
        None => Url::parse(trimmed).ok(),
    };
    let Some(url) = resolved else {
        eprintln!("browser: skipping image with invalid src {src:?}");
        return None;
    };
    match url.scheme() {
        "http" | "https" => {
            let bytes = fetch(&url);
            if bytes.is_none() {
                eprintln!("browser: failed to fetch image {url}");
            }
            bytes
        }
        "file" => {
            if base_url
                .as_ref()
                .is_some_and(|base| base.scheme() != "file")
            {
                eprintln!("browser: blocked file image from web content: {url}");
                return None;
            }
            match resolve_local_path(&url) {
                Ok(path) => match read_bounded_bytes(&path, limits.max_response_bytes) {
                    Ok(bytes) => Some(bytes),
                    Err(err) => {
                        eprintln!("browser: skipping image {url}: {err}");
                        None
                    }
                },
                Err(err) => {
                    eprintln!("browser: skipping image {url}: {err}");
                    None
                }
            }
        }
        other => {
            eprintln!("browser: skipping image with unsupported scheme {other}: {url}");
            None
        }
    }
}

fn load_stylesheets(
    doc: &Document,
    base_url: &Url,
    limits: &ResourceLimits,
) -> Result<Vec<Stylesheet>, String> {
    load_stylesheets_with(doc, base_url, limits, None)
}

fn load_stylesheets_with(
    doc: &Document,
    base_url: &Url,
    limits: &ResourceLimits,
    fetcher: Option<ResourceFetcher>,
) -> Result<Vec<Stylesheet>, String> {
    let css_parser = StandardCssParser::new();
    let mut sheets: Vec<Stylesheet> = Vec::new();
    // Fase 3 approximation: external sheets first (link order), then
    // inline style blocks (document order). Interleaving between the
    // two groups is not preserved by the Document accessors.
    let mut fetched = 0usize;
    for href in doc.stylesheet_links() {
        let href_url = match base_url.join(href) {
            Ok(url) => url,
            Err(err) => {
                if fetcher.is_none() {
                    return Err(format!("invalid stylesheet href {href:?}: {err}"));
                }
                eprintln!("browser: skipping stylesheet {href:?}: invalid href: {err}");
                continue;
            }
        };
        let Some(fetch) = fetcher else {
            // Legacy headless behavior: local files only, errors abort.
            if href_url.scheme() == "file" && base_url.scheme() != "file" {
                eprintln!("browser: blocked file stylesheet from web content: {href_url}");
                continue;
            }
            let path = resolve_local_path(&href_url)?;
            let css = read_bounded_text(&path, limits.max_css_bytes)?;
            let sheet = css_parser
                .parse(&css, limits)
                .map_err(|err| format!("stylesheet {} failed to parse: {err}", path.display()))?;
            sheets.push(sheet);
            continue;
        };
        match href_url.scheme() {
            "http" | "https" => {
                if fetched >= MAX_FETCHED_STYLESHEETS {
                    eprintln!(
                        "browser: stylesheet fetch cap ({MAX_FETCHED_STYLESHEETS}) reached; skipping {href_url}"
                    );
                    continue;
                }
                fetched += 1;
                let Some(bytes) = fetch(&href_url) else {
                    eprintln!("browser: failed to fetch stylesheet {href_url}");
                    continue;
                };
                if bytes.len() > limits.max_css_bytes {
                    eprintln!(
                        "browser: stylesheet {href_url} exceeds the {} byte cap",
                        limits.max_css_bytes
                    );
                    continue;
                }
                let css = String::from_utf8_lossy(&bytes).into_owned();
                match css_parser.parse(&css, limits) {
                    Ok(sheet) => sheets.push(sheet),
                    Err(err) => {
                        eprintln!("browser: stylesheet {href_url} failed to parse: {err}")
                    }
                }
            }
            "file" => {
                if base_url.scheme() != "file" {
                    eprintln!("browser: blocked file stylesheet from web content: {href_url}");
                    continue;
                }
                let path = resolve_local_path(&href_url)?;
                let css = read_bounded_text(&path, limits.max_css_bytes)?;
                let sheet = css_parser.parse(&css, limits).map_err(|err| {
                    format!("stylesheet {} failed to parse: {err}", path.display())
                })?;
                sheets.push(sheet);
            }
            other => {
                eprintln!(
                    "browser: skipping stylesheet with unsupported scheme {other}: {href_url}"
                );
            }
        }
    }
    for block in doc.style_blocks() {
        let sheet = css_parser
            .parse(block, limits)
            .map_err(|err| format!("inline style block failed to parse: {err}"))?;
        sheets.push(sheet);
    }
    Ok(sheets)
}

fn run_headless_dump(options: &CliOptions, url: &Url) -> Result<(), String> {
    let path = resolve_local_path(url)?;
    let html = read_bounded_text(&path, ResourceLimits::default().max_response_bytes)?;
    let limits = ResourceLimits::default();
    let doc = Html5Parser::new()
        .parse(&html, Some(url.clone()), &limits)
        .map_err(|err| format!("HTML parse failed for {}: {err}", path.display()))?;
    let sheets = load_stylesheets(&doc, url, &limits)?;
    let mut ctx = MediaContext::new(options.viewport_width, options.viewport_height);
    ctx.prefers_dark = system_prefers_dark();
    let styles =
        CascadeResolver::new().resolve_tree(&doc, &|id| signature_of(&doc, id), &sheets, &ctx);
    let img_resources = Arc::new(collect_img_resources(&doc));
    let engine = TaffyLayoutEngine::new_with_img_resource(
        limits,
        Arc::new(move |id| img_resources.get(&id).copied()),
    );
    let mut input = LayoutInput::new(
        doc.root_id(),
        Size::new(options.viewport_width, options.viewport_height),
        styles,
    );
    input.scroll_y = options.scroll_y;
    let frame = engine
        .layout(&doc, &input)
        .map_err(|err| format!("layout failed: {err}"))?;

    println!(
        "headless-dump url={url} viewport={}x{} scroll_y={}",
        options.viewport_width, options.viewport_height, options.scroll_y
    );
    println!("--- layout-tree ---");
    print!("{}", frame.tree.dump_text());
    println!(
        "--- display-list ({} commands) ---",
        frame.display_list.len()
    );
    for command in frame.display_list.commands() {
        println!("- {command:?}");
    }
    Ok(())
}

fn run(options: &CliOptions) -> Result<(), String> {
    validate_backend(options).map_err(|err| err.to_string())?;
    let mut state = UiState::new();
    state.set_backend(options.backend);
    state.set_gpu_preference(options.gpu_preference);
    if let Some(url) = &options.url {
        state.open_tab(Some(url.clone()));
    }

    if options.headless_dump {
        if let Some(url) = &options.url {
            return run_headless_dump(options, url);
        }
        let display_list = DisplayList::new();
        println!(
            "headless-dump backend={:?} gpu={:?} tabs={} display_commands={}",
            options.backend,
            options.gpu_preference,
            state.tab_count(),
            display_list.len()
        );
        if let Some(url) = &options.url {
            println!("url={url}");
        }
        return Ok(());
    }

    run_dispatch(options)
}

#[cfg(feature = "window")]
fn run_dispatch(options: &CliOptions) -> Result<(), String> {
    window_app::run_window_path(options)
}

#[cfg(not(feature = "window"))]
fn run_dispatch(_options: &CliOptions) -> Result<(), String> {
    println!("browser stub: windowing requires --features window; use --headless-dump for CI");
    Ok(())
}

#[cfg(feature = "window")]
mod window_app;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(options) if options.help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(options) => match run(&options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("browser: {message}");
                ExitCode::FAILURE
            }
        },
        Err(message) => {
            eprintln!("browser: {message}\n\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn parses_defaults_and_flags() {
        let options = parse_args(&argv(&[])).ok();
        assert!(matches!(options, Some(ref o) if o.backend == BackendKind::Cpu));
        let options = parse_args(&argv(&["--backend", "cpu", "--headless-dump"])).ok();
        assert!(matches!(options, Some(ref o) if o.headless_dump));
        let options = parse_args(&argv(&["--gpu=high-perf"])).ok();
        assert!(matches!(
            options,
            Some(ref o) if o.gpu_preference == GpuPreference::HighPerformance
        ));
    }

    #[test]
    fn parses_local_path_scroll_and_viewport() {
        let options = parse_args(&argv(&[
            "--url",
            "fixtures/layout_basic.html",
            "--scroll",
            "120",
            "--viewport",
            "1024x768",
        ]))
        .ok();
        assert!(matches!(
            options,
            Some(ref o)
                if o.url.as_ref().map(|url| url.scheme()) == Some("file")
                    && o.scroll_y == 120.0
                    && o.viewport_width == 1024.0
                    && o.viewport_height == 768.0
        ));
        assert!(parse_args(&argv(&["--scroll", "-1"])).is_err());
        assert!(parse_args(&argv(&["--viewport", "800"])).is_err());
        assert!(parse_args(&argv(&["--viewport", "0x600"])).is_err());
    }

    #[test]
    fn backend_feature_validation() {
        let mut options = CliOptions::default();
        if cfg!(feature = "backend-cpu") {
            assert!(validate_backend(&options).is_ok());
        }
        options.backend = BackendKind::Gpu;
        if !cfg!(feature = "backend-gpu") {
            assert!(matches!(
                validate_backend(&options),
                Err(UiError::BackendUnavailable(_))
            ));
        }
    }

    #[test]
    fn rejects_unknown_and_missing_values() {
        assert!(parse_args(&argv(&["--nope"])).is_err());
        assert!(parse_args(&argv(&["--url"])).is_err());
        assert!(parse_args(&argv(&["--backend", "quantum"])).is_err());
        // A non-URL value is treated as a local file path (Fase 3).
        assert!(parse_args(&argv(&["--url", "not a url"])).is_ok());
    }

    #[test]
    fn svg_bytes_rasterize_to_pixels() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="#ff0000"/></svg>"##;
        let Some(image) = render_svg_bytes(svg) else {
            panic!("svg should rasterize");
        };
        assert_eq!((image.width, image.height), (20, 20));
        assert_eq!(&image.rgba[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn svg_currentcolor_resolves_against_injected_color() {
        // resvg alone: color attr on the root drives currentColor.
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10" color="#00ff00"><path d="M0 0h10v10H0z" fill="currentColor"/></svg>"##;
        let image = render_svg_bytes(svg).expect("svg should rasterize");
        assert_eq!(&image.rgba[..4], &[0, 255, 0, 255]);

        // Page CSS: .icon declares fill:currentColor + green color;
        // collection must inject both onto the serialized root.
        let html = "<html><head><style>.icon{fill:currentColor;color:#00ff00}</style></head><body><svg class=\"icon\" viewBox=\"0 0 10 10\"><path d=\"M0 0h10v10H0z\"/></svg></body></html>";
        let Ok(base) = Url::parse("https://example.com/") else {
            return;
        };
        let Ok(doc) =
            browser_dom::Html5Parser::new().parse(html, Some(base), &ResourceLimits::default())
        else {
            return;
        };
        let limits = ResourceLimits::default();
        let sheets: Vec<_> = doc
            .style_blocks()
            .iter()
            .filter_map(|block| {
                browser_css::StandardCssParser::new()
                    .parse(block, &limits)
                    .ok()
            })
            .collect();
        let styles = browser_css::CascadeResolver::new().resolve_tree(
            &doc,
            &|id| signature_of(&doc, id),
            &sheets,
            &browser_css::MediaContext::new(800.0, 600.0),
        );
        let fetch = |_url: &Url| -> Option<Vec<u8>> { Some(Vec::new()) };
        let collected = collect_img_resources_with(&doc, &limits, Some(&fetch), Some(&styles));
        assert_eq!(collected.decoded.len(), 1);
        let image = collected.decoded.values().next().expect("decoded svg");
        assert_eq!(&image.rgba[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn svg_stroke_only_icon_keeps_fill_none() {
        // Outline icon: fill="none" must survive root injection;
        // interior stays transparent, stroke paints the color.
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10" color="#00ff00"><path d="M2 2h6v6H2z" fill="none" stroke="currentColor" stroke-width="2"/></svg>"##;
        let image = render_svg_bytes(svg).expect("svg should rasterize");
        // Raster is 20x20 (2x of the 10-unit viewBox): (10,10) is
        // the rect interior, (5,5) sits on the stroke band.
        let center = ((10 * image.width + 10) * 4) as usize;
        assert_eq!(&image.rgba[center..center + 4], &[0, 0, 0, 0]);
        let corner = ((5 * image.width + 5) * 4) as usize;
        let corner_px = &image.rgba[corner..corner + 4];
        assert!(
            corner_px[1] > 200 && corner_px[3] > 200,
            "stroke pixel should be opaque green, got {corner_px:?}"
        );
    }

    #[test]
    fn inline_svg_collects_decoded_entry() {
        let html = "<html><body><svg viewBox=\"0 0 10 10\"><rect width=\"10\" height=\"10\" fill=\"#00ff00\"/></svg></body></html>";
        let Ok(base) = Url::parse("https://example.com/") else {
            return;
        };
        let Ok(doc) =
            browser_dom::Html5Parser::new().parse(html, Some(base), &ResourceLimits::default())
        else {
            return;
        };
        let fetch = |_url: &Url| -> Option<Vec<u8>> { Some(Vec::new()) };
        let collected =
            collect_img_resources_with(&doc, &ResourceLimits::default(), Some(&fetch), None);
        assert_eq!(collected.resources.len(), 1);
        assert_eq!(collected.decoded.len(), 1);
        let Some(image) = collected.decoded.values().next() else {
            return;
        };
        assert_eq!(&image.rgba[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn base64_decoder_accepts_valid_and_rejects_invalid_or_oversize() {
        assert_eq!(
            decode_base64_bounded("TWFu", 16).as_deref(),
            Some(b"Man".as_slice())
        );
        assert_eq!(
            decode_base64_bounded("TWE=", 16).as_deref(),
            Some(b"Ma".as_slice())
        );
        assert_eq!(
            decode_base64_bounded("TQ==", 16).as_deref(),
            Some(b"M".as_slice())
        );
        assert_eq!(
            decode_base64_bounded("T W\nE=", 16).as_deref(),
            Some(b"Ma".as_slice())
        );
        assert!(decode_base64_bounded("TW!u", 16).is_none());
        assert!(decode_base64_bounded("T", 16).is_none());
        assert!(decode_base64_bounded("T===", 16).is_none());
        assert!(decode_base64_bounded("TWFu", 2).is_none());
        assert_eq!(
            decode_data_uri_bytes("data:image/png;base64,TWFu", 16).as_deref(),
            Some(b"Man".as_slice())
        );
        assert!(decode_data_uri_bytes("data:image/png,TWFu", 16).is_none());
    }

    #[test]
    fn fetcher_is_consulted_for_http_stylesheet_and_image() {
        use std::sync::Mutex;

        let limits = ResourceLimits::default();
        let base = Url::parse("https://example.com/page/index.html").expect("valid test url");
        let html = "<html><head><link rel=\"stylesheet\" href=\"/a.css\"></head>\
                    <body><img src=\"https://cdn.example.com/a.png\" alt=\"x\"></body></html>";
        let doc = Html5Parser::new()
            .parse(html, Some(base.clone()), &limits)
            .expect("test document parses");
        // Legacy headless path (no fetcher) still rejects http sheets.
        assert!(load_stylesheets(&doc, &base, &limits).is_err());

        let seen: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let fetch = |url: &Url| -> Option<Vec<u8>> {
            if let Ok(mut guard) = seen.lock() {
                guard.push(url.to_string());
            }
            if url.path() == "/a.css" {
                Some(b"p { color: red; }".to_vec())
            } else {
                // Invalid image bytes on purpose: fetch is consulted,
                // decode fails, and no decoded entry is produced.
                Some(vec![0, 1, 2, 3])
            }
        };

        let sheets =
            load_stylesheets_with(&doc, &base, &limits, Some(&fetch)).expect("sheets load");
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].rule_count(), 1);

        let images = collect_img_resources_with(&doc, &limits, Some(&fetch), None);
        assert_eq!(images.resources.len(), 1);
        assert!(images.decoded.is_empty());

        let seen = seen.lock().expect("seen lock");
        assert!(seen.iter().any(|url| url == "https://example.com/a.css"));
        assert!(seen
            .iter()
            .any(|url| url == "https://cdn.example.com/a.png"));
    }
}
