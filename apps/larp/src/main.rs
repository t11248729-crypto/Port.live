//! `larp`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

mod advisor;
mod agility;
mod census;
mod copyback;
mod heap_events;
mod hooks;
mod inspect;
mod mips;
mod mods;
#[cfg(windows)]
mod nvprofile;
mod pieces;
mod run;
mod shader;
mod subrender;
mod translate;
mod ultrawide;
mod ziplogs;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "larp",
    version = option_env!("LARP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Run an Xbox Series title natively on Windows"
)]
struct Cli {
    /// Display language (e.g. en, de, fr, pl, tr, zh-CN, zh-TW, auto).
    #[arg(long, global = true, value_name = "TAG")]
    lang: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the game directory
    /// (`LARP_GAME_DIR`).
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found.
        #[arg(long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`LARP_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// Worker threads (default: every logical core).
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory).
        #[arg(long, value_enum, default_value_t = Console::SeriesX)]
        console: Console,
        /// The title's budget for streamed memory (texture levels and
        /// geometry) in MB (or a VRAM preset: 8gb, 10gb, 12gb, 16gb), in
        /// place of the one it sets for the console it sees. Lower only;
        /// the title drops levels to fit.
        #[arg(long, value_name = "MB|PRESET", value_parser = parse_stream_budget)]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower: for a card other
        /// programs share, or to run as a smaller card.
        #[arg(long, value_name = "MB")]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Show the paths the environment gives (`LARP_GAME_DIR`,
    /// `LARP_CACHE_DIR`, `LARP_DATA_DIR`) and check them.
    Config,
    /// Bundle the latest logs and settings into a `.zip` with the Windows
    /// username stripped out for safe bug reports.
    ZipLogs,
    /// Export a zero-bytecode PSO metadata manifest (`pso-manifest.bin`) from
    /// your local `cache/pipelines` folder for sharing or first-launch seeding.
    ExportPsoManifest {
        /// Path to `cache/pipelines` (defaults to `LARP_PIPELINE_CACHE_DIR` or
        /// `<LARP_CACHE_DIR>/pipelines`).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Output manifest file path.
        #[arg(long, short, default_value = "pso-manifest.bin")]
        out: PathBuf,
        /// Include only records whose keys appear in `drawn`, `dispatched`, or
        /// `quads` (smaller bundle for community sharing).
        #[arg(long)]
        used_only: bool,
    },
    /// Merge multiple players' `pso-manifest.bin` exports into a ranked
    /// community PSO bundle.
    MergePsoManifests {
        /// Input `pso-manifest.bin` files to merge.
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Output merged manifest file path.
        #[arg(long, short, default_value = "pso-manifest.bin")]
        out: PathBuf,
        /// Maximum number of ranked `drawn` graphics PSO keys to retain.
        #[arg(long, default_value_t = 12_000)]
        cap: usize,
    },
    /// Inspect and verify a `pso-manifest.bin` file.
    InspectPsoManifest {
        /// Path to the manifest file.
        file: PathBuf,
    },
    /// Inspect or set NVIDIA's shader heap (driver setting `0x001ABC0F`) to
    /// 1024 or 2048 MiB to prevent `0x887A0005` Device Lost crashes.
    #[cfg(windows)]
    NvProfile {
        /// Set the shader heap to 1024 or 2048 MiB (requires Administrator).
        #[arg(long, value_name = "MB")]
        mb: Option<u32>,
        /// Remove the "Larp (shader heap)" profile (requires Administrator).
        #[arg(long)]
        remove: bool,
        /// Extra executable names to include alongside `larp.exe`.
        #[arg(long = "exe", value_name = "EXE")]
        exes: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

fn main() -> Result<()> {
    larp_core::logging::init();
    larp_tracy::thread_name("larp-main");
    larp_tracy::wait_for_profiler();
    let cli = Cli::parse();
    larp_core::i18n::initialize(cli.lang.as_deref());
    match cli.command {
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
        } => shader::run(paths, verbose || disasm, disasm),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
        } => {
            // `LARP_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            // there, with the end of the title's slots that follows from it.
            if let Some(n) = view_limit_from_env(std::env::var("LARP_VIEW_LIMIT").ok().as_deref()) {
                larp_hle::translate_as_host(n);
            }
            translate::run(paths, validate, pipelines, list, jobs)
        }
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            stream_budget,
            card_budget,
            title_args,
        } => {
            if execute {
                advisor::check();
                mods::load_mfg();
                mods::load_mods();
            }
            run::run(
                &exe,
                unimplemented,
                strict,
                execute,
                console,
                stream_budget,
                card_budget,
                &title_args,
            )
        }
        Command::Config => show_config(),
        Command::ZipLogs => ziplogs::run(),
        Command::ExportPsoManifest {
            cache_dir,
            out,
            used_only,
        } => {
            let dir = match cache_dir {
                Some(d) => d,
                None => std::env::var_os("LARP_PIPELINE_CACHE_DIR")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .map(Ok)
                    .unwrap_or_else(|| larp_core::Config::load()?.cache_subdir("pipelines"))?,
            };
            let stats = larp_hle::modules::d3d12x::export_pso_manifest(&dir, &out, used_only)?;
            print_manifest_stats("exported", &out, stats);
            Ok(())
        }
        Command::MergePsoManifests { inputs, out, cap } => {
            let stats = larp_hle::modules::d3d12x::merge_pso_manifests(&inputs, &out, cap)?;
            print_manifest_stats("merged", &out, stats);
            Ok(())
        }
        Command::InspectPsoManifest { file } => {
            let stats = larp_hle::modules::d3d12x::inspect_pso_manifest(&file)?;
            print_manifest_stats("verified", &file, stats);
            Ok(())
        }
        #[cfg(windows)]
        Command::NvProfile { mb, remove, exes } => {
            let own = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
            let names = nvprofile::exe_names(own.as_deref(), &exes);
            if remove {
                nvprofile::remove()
            } else if let Some(mb) = mb {
                nvprofile::install(mb, &names)
            } else {
                nvprofile::status(&names)
            }
        }
    }
}

fn print_manifest_stats(action: &str, path: &std::path::Path, stats: larp_hle::modules::d3d12x::ManifestStats) {
    println!(
        "pso-manifest {action}: {} ({} bytes) — drawn={}, dispatched={}, quads={}, records={}",
        path.display(),
        stats.file_bytes,
        stats.drawn,
        stats.dispatched,
        stats.quads,
        stats.records
    );
}

fn show_config() -> Result<()> {
    let cfg = larp_core::Config::load()?;
    let game = match &cfg.game_dir {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    let tag = larp_core::i18n::language();
    let lang_name = larp_core::i18n::language_name(tag).unwrap_or(tag);
    println!("language    : {tag} ({lang_name})");
    println!("game_dir    : {game}");
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    for p in cfg.game_dir.iter().chain([&cfg.cache_dir, &cfg.data_dir]) {
        if let Err(e) = larp_core::ensure_outside_repo(p) {
            println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

/// Paths given on the command line, or the game directory (`LARP_GAME_DIR`).
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let game = larp_core::Config::load()?.game_dir;
    anyhow::ensure!(game.is_some(), "no paths given and LARP_GAME_DIR is not set");
    Ok(game.into_iter().collect())
}

/// Parses `--stream-budget`: numeric MB (`2000`, `2400`, ...) or a card
/// VRAM preset (`8gb`, `10gb`, `12gb`, `16gb` -> `0` for title default).
fn parse_stream_budget(value: &str) -> std::result::Result<u64, String> {
    let normalized = value.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
    match normalized.as_str() {
        "8gb" | "8g" => Ok(2400),
        "10gb" | "10g" => Ok(3200),
        "12gb" | "12g" => Ok(4096),
        "16gb" | "16g" | "default" => Ok(0),
        _ => value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid --stream-budget '{value}' (expected MB such as 2400 or preset 8gb/10gb/12gb/16gb)")),
    }
}

/// Parses the diagnostic null-slot override. Trim shell-added whitespace, as other LARP switches do.
fn view_limit_from_env(value: Option<&str>) -> Option<u32> {
    value.and_then(|value| value.trim().parse().ok())
}

#[cfg(test)]
mod view_limit_tests {
    use super::{parse_stream_budget, view_limit_from_env};

    #[test]
    fn stream_budget_accepts_mb_and_vram_presets() {
        assert_eq!(parse_stream_budget("2400"), Ok(2400));
        assert_eq!(parse_stream_budget(" 2000 "), Ok(2000));
        assert_eq!(parse_stream_budget("8gb"), Ok(2400));
        assert_eq!(parse_stream_budget("8 GB"), Ok(2400));
        assert_eq!(parse_stream_budget("10gb"), Ok(3200));
        assert_eq!(parse_stream_budget("12gb"), Ok(4096));
        assert_eq!(parse_stream_budget("16gb"), Ok(0));
        assert!(parse_stream_budget("abc").is_err());
    }

    #[test]
    fn view_limit_accepts_shell_whitespace() {
        assert_eq!(view_limit_from_env(Some(" 1024 ")), Some(1024));
        assert_eq!(view_limit_from_env(Some("1024 ")), Some(1024));
        assert_eq!(view_limit_from_env(Some("\t1024\n")), Some(1024));
    }

    #[test]
    fn view_limit_ignores_missing_or_invalid_values() {
        for value in [None, Some(""), Some("   "), Some("abc"), Some("4294967296")] {
            assert_eq!(view_limit_from_env(value), None, "{value:?}");
        }
    }
}
