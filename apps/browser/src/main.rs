//! Browser binary entry point (Phase 0 stub).
//!
//! Parses the minimal CLI surface and, in `--headless-dump` mode,
//! prints what a later phase will render. Without the flag it prints
//! a stub notice and exits; the windowing loop arrives in Phase 6.

use std::process::ExitCode;

use browser_core::Url;
use browser_paint::DisplayList;
use browser_ui::{BackendKind, GpuPreference, UiState};

const USAGE: &str = "\
Usage: browser [--url URL] [--backend cpu|gpu] [--gpu low|high-perf] [--headless-dump]

Options:
  --url URL          Initial page URL
  --backend KIND     cpu (default, tiny-skia) or gpu (wgpu, requires backend-gpu feature)
  --gpu PREF         low (default, LowPower) or high-perf (HighPerformance); gpu backend only
  --headless-dump    Print stub frame info and exit (CI smoke mode)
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
    /// Headless dump mode.
    pub headless_dump: bool,
    /// User asked for `--help`.
    pub help: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            url: None,
            backend: BackendKind::Cpu,
            gpu_preference: GpuPreference::LowPower,
            headless_dump: false,
            help: false,
        }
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
                let url = Url::parse(value).map_err(|err| format!("invalid --url value: {err}"))?;
                options.url = Some(url);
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
            other if other.starts_with("--url=") => {
                let value = &other["--url=".len()..];
                let url = Url::parse(value).map_err(|err| format!("invalid --url value: {err}"))?;
                options.url = Some(url);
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
    if options.backend == BackendKind::Gpu && !cfg!(feature = "backend-gpu") {
        return Err(
            "backend 'gpu' was not compiled in; rebuild with --features backend-gpu".to_owned(),
        );
    }
    Ok(options)
}

fn run(options: &CliOptions) -> Result<(), String> {
    let mut state = UiState::new();
    state.set_backend(options.backend);
    state.set_gpu_preference(options.gpu_preference);
    if let Some(url) = &options.url {
        state.open_tab(Some(url.clone()));
    }

    if options.headless_dump {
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

    println!("browser stub: windowing arrives in Phase 6; use --headless-dump for CI");
    Ok(())
}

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
    fn rejects_unknown_and_missing_values() {
        assert!(parse_args(&argv(&["--nope"])).is_err());
        assert!(parse_args(&argv(&["--url"])).is_err());
        assert!(parse_args(&argv(&["--backend", "quantum"])).is_err());
        assert!(parse_args(&argv(&["--url", "not a url"])).is_err());
    }
}
