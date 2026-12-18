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

use browser_core::{DomTree, NodeId, ResourceId, ResourceIdGenerator, ResourceLimits, Size, Url};
use browser_css::{
    CascadeResolver, CssParser, ElementSignature, MediaContext, StandardCssParser, Stylesheet,
};
use browser_dom::{Document, Html5Parser, HtmlParser, NodePayload};
use browser_layout::{LayoutEngine, LayoutInput, TaffyLayoutEngine};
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

fn collect_img_resources(doc: &Document) -> BTreeMap<NodeId, ResourceId> {
    let mut resources: BTreeMap<NodeId, ResourceId> = BTreeMap::new();
    let generator = ResourceIdGenerator::new();
    let mut stack: Vec<NodeId> = vec![doc.root_id()];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.node(id) {
            if let NodePayload::Element(data) = &node.payload {
                let is_img = data.tag.eq_ignore_ascii_case("img");
                let has_src = data.get_attribute("src").is_some_and(|src| !src.is_empty());
                if is_img && has_src {
                    resources.insert(id, generator.next_id());
                }
            }
        }
        let mut children = doc.child_ids(id);
        children.reverse();
        stack.extend(children);
    }
    resources
}

fn load_stylesheets(
    doc: &Document,
    base_url: &Url,
    limits: &ResourceLimits,
) -> Result<Vec<Stylesheet>, String> {
    let css_parser = StandardCssParser::new();
    let mut sheets: Vec<Stylesheet> = Vec::new();
    // Fase 3 approximation: external sheets first (link order), then
    // inline style blocks (document order). Interleaving between the
    // two groups is not preserved by the Document accessors.
    for href in doc.stylesheet_links() {
        let href_url = base_url
            .join(href)
            .map_err(|err| format!("invalid stylesheet href {href:?}: {err}"))?;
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
    let ctx = MediaContext::new(options.viewport_width, options.viewport_height);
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
}
