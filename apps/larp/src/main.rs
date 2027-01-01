//! `larp`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

mod advisor;
mod agility;
mod alone;
mod audit;
mod bench;
mod bench_module;
mod census;
mod copyback;
mod fgtools;
mod hair;
mod header;
mod heap_events;
mod hooks;
mod host_name;
mod hud_virtual;
mod inspect;
mod mips;
mod mods;
#[cfg(windows)]
mod nvprofile;
mod pieces;
mod port_cli;
mod recommend;
mod record_guard;
mod record_room;
mod run;
mod shader;
mod startup_report;
mod subrender;
mod tintfix;
mod translate;
mod warm;
mod ziplogs;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

/// The process's allocator: mimalloc v3 (3.3.2, as the `mimalloc` crate
/// bundles it with its default features), whose per-thread heaps keep the
/// translation workers and the recording threads from queueing on the
/// system heap's locks. It replaces no `malloc`: only what goes through
/// Rust's global allocator comes from mimalloc (ours, and the blocks
/// `XMemAllocDefault` takes with `std::alloc::alloc`), while the title's
/// CRT `malloc`, `XMemVirtualAlloc`, the graphics runtime and the driver
/// keep the system's heaps and `VirtualAlloc`, and no block is freed by an
/// allocator other than its own. Its memory comes from `VirtualAlloc` with
/// no fixed address, only a hint from 2 TiB up that falls back to an
/// address the OS picks when that range is taken, so its blocks normally
/// lie above 2^40 as the system heap's do: the same exposure, not a
/// guarantee. Freed pages are scheduled for decommit once
/// `MIMALLOC_PURGE_DELAY` (tuned to 100 ms via [`configure_mimalloc`], down
/// from mimalloc v3's 1000 ms default) has passed, and that expiry
/// is checked while the allocator runs or collects, so idle time alone
/// does not promise the memory back.
#[cfg(not(feature = "diagnostics"))]
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// In diagnostics builds every block of ours is counted on its way to
/// mimalloc (`larp_gpu` `copystat`'s memory lines). Only this binary's own
/// `diagnostics` feature selects it: other binaries and the tests, and a
/// build that turns on just `larp-gpu/diagnostics` (feature unification
/// included), leave their allocator uncounted and those counters at zero.
#[cfg(feature = "diagnostics")]
#[global_allocator]
static HEAP: larp_gpu::Counting<mimalloc::MiMalloc> = larp_gpu::Counting(mimalloc::MiMalloc);

// The options' numbers are the crate's own; the statistics below are laid out
// by hand, against `mimalloc/include/mimalloc-stats.h` of libmimalloc-sys 3.7.3
// (another version does not build: see the check on `MI_STAT_VERSION`).
use mimalloc::sys::{
    mi_option_arena_purge_immediate_size as MI_OPTION_ARENA_PURGE_IMMEDIATE_SIZE,
    mi_option_arena_purge_mult as MI_OPTION_ARENA_PURGE_MULT,
    mi_option_purge_delay as MI_OPTION_PURGE_DELAY,
    mi_option_remap_threshold as MI_OPTION_REMAP_THRESHOLD,
    mi_option_set_default,
};
#[cfg(test)]
use mimalloc::sys::{
    _mi_option_last, mi_option_get,
    mi_option_purge_decommits as MI_OPTION_PURGE_DECOMMITS,
};

const MI_STAT_VERSION: usize = 7;
const _: () = assert!(mimalloc::sys::MI_STAT_VERSION as usize == MI_STAT_VERSION);
const MI_BIN_HUGE: usize = 73;
const MI_CBIN_COUNT: usize = 6;

#[repr(transparent)]
#[derive(Clone, Copy)]
struct MiSubprocId(*mut std::ffi::c_void);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MiStatCount {
    total: i64,
    peak: i64,
    current: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MiStatCounter {
    total: i64,
}

#[repr(C)]
struct MiStats {
    size: usize,
    version: usize,
    pages: MiStatCount,
    reserved: MiStatCount,
    committed: MiStatCount,
    _rest_fields: [u8; 584],
    _stat_reserved: [MiStatCount; 4],
    _stat_counter_reserved: [MiStatCounter; 4],
    _malloc_bins: [MiStatCount; MI_BIN_HUGE + 1],
    _page_bins: [MiStatCount; MI_BIN_HUGE + 1],
    _chunk_bins: [MiStatCount; MI_CBIN_COUNT],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<MiStats>() == 4496);
    assert!(std::mem::offset_of!(MiStats, reserved) == 40);
    assert!(std::mem::offset_of!(MiStats, committed) == 64);
};

/// Modest 100 ms arena decommit delay (down from mimalloc v3's 1000 ms default):
/// returns idle freed arenas after startup/warmup bursts without thrashing hot
/// 60–120 FPS frame allocations. `mi_option_set_default` preserves explicit
/// `MIMALLOC_PURGE_DELAY` overrides. The remaining options hold mimalloc 3.3.2
/// purge/remap defaults so 3.7.3 does not delay large-block purges or double-remap.
const MIMALLOC_PURGE_DELAY_MS: std::ffi::c_long = 100;
const MIMALLOC_DEFAULTS: [(std::ffi::c_int, std::ffi::c_long); 4] = [
    (MI_OPTION_PURGE_DELAY, MIMALLOC_PURGE_DELAY_MS),
    (MI_OPTION_ARENA_PURGE_MULT, 1),
    (MI_OPTION_ARENA_PURGE_IMMEDIATE_SIZE, std::ffi::c_long::MAX),
    (MI_OPTION_REMAP_THRESHOLD, 0),
];

unsafe extern "C" {
    fn mi_subproc_main() -> MiSubprocId;
    fn mi_subproc_stats_get_exclusive(subproc_id: MiSubprocId, stats: *mut MiStats) -> bool;
    fn mi_collect(force: bool);
}

/// Opportunistically returns free mimalloc segments without forcing a global purge.
/// Invoked only outside critical locks at startup/warmup and pressure transitions.
pub(crate) fn mimalloc_collect() {
    // SAFETY: `mi_collect(bool)` is verified against bundled libmimalloc-sys v3
    // `mimalloc/include/mimalloc.h` (`mi_decl_export void mi_collect(bool force)`).
    unsafe { mi_collect(false) };
}

/// Tunes mimalloc v3's default purge/remap options before allocations/gameplay begin,
/// without overriding explicit `MIMALLOC_*` environment variables.
fn configure_mimalloc() {
    // SAFETY: option IDs come directly from `mimalloc::sys` (libmimalloc-sys 3.7.3);
    // `mi_option_set_default` does not allocate and preserves explicit env overrides.
    unsafe {
        for (option, value) in MIMALLOC_DEFAULTS {
            mi_option_set_default(option, value);
        }
    }
}

/// Reads mimalloc's subprocess-level committed and reserved bytes (~1 us, no heap walk).
pub(crate) fn mimalloc_commit() -> Option<larp_gpu::AllocatorCommit> {
    // SAFETY: `MiStats` is plain POD data where all-zero is valid; mimalloc validates `size` and `version`.
    let mut stats: MiStats = unsafe { std::mem::zeroed() };
    stats.size = size_of::<MiStats>();
    stats.version = MI_STAT_VERSION;
    // SAFETY: `mi_subproc_main()` returns the main subprocess id and `stats` is writable.
    let ok = unsafe { mi_subproc_stats_get_exclusive(mi_subproc_main(), &mut stats) };
    ok.then_some(larp_gpu::AllocatorCommit {
        committed: stats.committed.current.max(0) as u64,
        reserved: stats.reserved.current.max(0) as u64,
    })
}

#[derive(Parser)]
#[command(
    name = "larp",
    version,
    about = "Run an Xbox Series title natively on Windows"
)]
struct Cli {
    /// Display language (e.g. en, de, fr, es, pl, pt-BR, ru, tr, zh-CN, zh-TW, auto).
    #[arg(long, global = true, value_name = "TAG")]
    lang: Option<String>,
    /// Print VIrage #181 v1 port metadata and read-only cache readiness JSON to stdout and exit.
    #[arg(long, global = true, conflicts_with = "port_prepare")]
    port_info: bool,
    /// Run full offline shader and pipeline cache warmup with periodic VIrage #181 v1 JSON progress on stdout.
    #[arg(long, global = true)]
    port_prepare: bool,
    #[command(subcommand)]
    command: Option<Command>,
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
        jobs: Option<std::num::NonZeroUsize>,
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
        /// The console model the title sees (device type, memory). Without
        /// it, the one chosen in the settings menu, else Series X.
        #[arg(long, value_enum)]
        console: Option<Console>,
        /// The title's budget for streamed memory (texture levels and
        /// geometry) in MB, in place of the one it sets for the console it
        /// sees: for a card with less memory than that console. Lower
        /// only; the title drops levels to fit.
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower: for a card other
        /// programs share, or to run as a smaller card.
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Show the paths the environment gives (`LARP_GAME_DIR`,
    /// `LARP_CACHE_DIR`, `LARP_DATA_DIR`) and check them.
    Config,
    /// Show the settings that work best on this PC (card, memory, processor,
    /// display) beside what is set now, each with its reason. Changes nothing
    /// unless `--apply` is given.
    Recommend {
        /// The title's executable or folder (default: `LARP_GAME_DIR`).
        exe: Option<PathBuf>,
        /// Write the recommended lines to `settings.ini` and the menu's file.
        #[arg(long)]
        apply: bool,
    },
    /// Pre-translate cached shaders and pre-compile D3D12 PSO blobs onto disk
    /// before launching the game.
    Warm {
        /// Worker threads (default: matches pipeline preload worker count).
        #[arg(long)]
        jobs: Option<std::num::NonZeroUsize>,
        /// Only translate shaders into the shader cache; skip PSO blob compilation.
        #[arg(long)]
        shaders_only: bool,
        /// Only warm pipelines previously recorded in `drawn-pipelines.txt`.
        #[arg(long)]
        drawn_only: bool,
    },
    /// Offline read-only shader scanner (Wave32 risk, Xe2 perf cliffs, Alchemist spill)
    /// and deterministic Changed-Hash Manifest Gate.
    Audit {
        /// Path to `created-shaders.bin` (required unless `--diff-manifest` is used).
        shaders_bin: Option<PathBuf>,
        /// Target host profile for translation (`xe2`, `alchemist`, `nv`, `amd`, `wine`).
        #[arg(long, value_enum, default_value_t = audit::Profile::Xe2)]
        profile: audit::Profile,
        /// Parallel worker threads.
        #[arg(long, default_value_t = std::num::NonZeroUsize::new(8).unwrap())]
        jobs: std::num::NonZeroUsize,
        /// Top N rows printed per bucket (and changed hashes on stdout).
        #[arg(long, default_value_t = 40)]
        top: usize,
        /// Optional comma-separated container-hash or code-key hex prefixes to filter shaders.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Optional `LARP_CARD_TIMES=1` play.log file(s) (UTF-16 LE BOM or UTF-8) for coverage ledger.
        #[arg(long = "card-times", value_name = "LOG")]
        card_times: Vec<PathBuf>,
        /// Optional path to write full structured report (`.json` for JSON, otherwise TSV).
        #[arg(long, value_name = "PATH")]
        report: Option<PathBuf>,
        /// Optional path to write deterministic Changed-Hash Manifest TSV.
        #[arg(long, value_name = "PATH")]
        manifest: Option<PathBuf>,
        /// Standalone mode: compare two manifest TSV files (`<before.tsv> <after.tsv>`).
        #[arg(long = "diff-manifest", num_args = 2, value_names = ["BEFORE", "AFTER"])]
        diff_manifest: Option<Vec<PathBuf>>,
        /// With `--diff-manifest`: exit non-zero if `changed + added + removed > 0`.
        #[arg(long = "expect-zero-diff")]
        expect_zero_diff: bool,
        /// Optional repository root to read `by_hash/{whole,stripped_gone}.rs` (read-only).
        #[arg(long, value_name = "DIR")]
        repo: Option<PathBuf>,
    },
    /// Bundle the latest logs and settings into a ZIP. Review it for personal information before sharing.
    ZipLogs,
    /// Report startup timings from the latest play.log without starting the game.
    StartupReport {
        /// Use a specific log instead of looking in the usual logs folders.
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
    },
    /// Inspect or set NVIDIA's shader heap (driver setting `0x001ABC0F`) to
    /// 1024 or 2048 MiB to prevent `0x887A0005` Device Lost crashes.
    #[cfg(windows)]
    NvProfile {
        /// Set the shader heap to 1024 or 2048 MiB (requires Administrator).
        #[arg(long, value_name = "MB")]
        mb: Option<u32>,
        /// Remove the "Larp (shader heap)" profile (requires Administrator).
        #[arg(long, conflicts_with_all = ["mb", "exes"])]
        remove: bool,
        /// Extra executables to check by name or full path; --mb installs by basename.
        #[arg(long = "exe", value_name = "EXE")]
        exes: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

const MAX_BUDGET_MB: u64 = 1_048_576;

fn parse_budget_mb(value: &str) -> Result<u64, String> {
    let mb = value
        .parse::<u64>()
        .map_err(|_| format!("budget must be a positive integer in MB (1..={MAX_BUDGET_MB})"))?;
    if (1..=MAX_BUDGET_MB).contains(&mb) {
        Ok(mb)
    } else {
        Err(format!(
            "budget must be a positive integer in MB (1..={MAX_BUDGET_MB})"
        ))
    }
}

enum CliDispatch {
    PortInfo {
        exe: Option<PathBuf>,
        console: Option<Console>,
    },
    PortPrepare {
        exe: Option<PathBuf>,
        jobs: Option<usize>,
    },
    Standard(Command),
}

fn resolve_cli_dispatch(cli: Cli) -> std::result::Result<CliDispatch, String> {
    if cli.port_info {
        return match cli.command {
            None => Ok(CliDispatch::PortInfo {
                exe: None,
                console: None,
            }),
            Some(Command::Run { exe, console, .. }) => Ok(CliDispatch::PortInfo {
                exe: Some(exe),
                console,
            }),
            Some(Command::Warm { .. }) => Ok(CliDispatch::PortInfo {
                exe: None,
                console: None,
            }),
            Some(_) => Err("--port-info is only supported top-level or with `run` / `warm`".to_owned()),
        };
    }
    if cli.port_prepare {
        return match cli.command {
            None => Ok(CliDispatch::PortPrepare {
                exe: None,
                jobs: None,
            }),
            Some(Command::Run { exe, .. }) => Ok(CliDispatch::PortPrepare {
                exe: Some(exe),
                jobs: None,
            }),
            Some(Command::Warm {
                jobs,
                shaders_only,
                drawn_only,
            }) => {
                if shaders_only || drawn_only {
                    return Err(
                        "--port-prepare requires full offline warm (cannot be combined with --shaders-only or --drawn-only)"
                            .to_owned(),
                    );
                }
                Ok(CliDispatch::PortPrepare {
                    exe: None,
                    jobs: jobs.map(std::num::NonZeroUsize::get),
                })
            }
            Some(_) => {
                Err("--port-prepare is only supported top-level or with `run` / `warm`".to_owned())
            }
        };
    }
    match cli.command {
        Some(command) => Ok(CliDispatch::Standard(command)),
        None => Err("a subcommand (or --port-info / --port-prepare) is required".to_owned()),
    }
}

fn main() -> ExitCode {
    configure_mimalloc();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let code = err.exit_code() as u8;
            let _ = err.print();
            return ExitCode::from(code);
        }
    };
    let lang = cli.lang.clone();
    let dispatch = match resolve_cli_dispatch(cli) {
        Ok(d) => d,
        Err(msg) => {
            let err = Cli::command().error(clap::error::ErrorKind::InvalidSubcommand, msg);
            let _ = err.print();
            return ExitCode::from(2);
        }
    };

    match dispatch {
        CliDispatch::PortInfo { exe, console } => {
            agility::choose();
            larp_core::logging::init();
            port_cli::run_port_info(exe.as_deref(), console)
        }
        CliDispatch::PortPrepare { exe, jobs } => {
            agility::choose();
            larp_core::logging::init();
            port_cli::run_port_prepare(exe.as_deref(), jobs)
        }
        CliDispatch::Standard(command) => match run_standard_command(lang.as_deref(), command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                larp_core::out::eprintln!("Error: {err:?}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run_standard_command(lang: Option<&str>, command: Command) -> Result<()> {
    let is_run = matches!(command, Command::Run { .. });
    // Before anything can make a window or ask for a key (Wine X11 UseXIM).
    let input_method = is_run.then(larp_hle::input_method::settle);
    agility::choose();
    larp_core::logging::init();
    if let Some(settled) = input_method {
        settled.log();
    }
    larp_tracy::thread_name("larp-main");
    larp_tracy::wait_for_profiler();
    larp_core::i18n::initialize(lang);
    match command {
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
            translate::run(paths, validate, pipelines, list, jobs.map(std::num::NonZeroUsize::get))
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
            // Acquire process-lifetime single-instance OS lock only for live execution;
            // offline commands (`warm`, `translate`, `zip-logs`, etc.) stay unblocked.
            let _run_lock = if execute {
                let cfg = larp_core::Config::load()?;
                Some(alone::acquire(&cfg.data_dir)?)
            } else {
                None
            };
            // The log's first lines: which larp this is and what it runs on.
            header::print(&run_options(unimplemented, strict, execute, console, stream_budget, card_budget, title_args.len()));
            // Save the real executable path, then apply the mod alias before
            // querying the driver. Loading `nvapi64.dll` can pull in a
            // `winmm.dll` proxy beside larp.exe as its own dependency.
            // A proxy or mod reads the process' name once, in its
            // `DllMain`, so `LARP_HOST_NAME` (see `host_name::apply`) has to
            // be in place by then, or a patch gated on that name stays off.
            let bench_mode = execute && bench_module::asked().is_some();
            if bench_mode {
                #[cfg(windows)]
                bench_module::preload_system_winmm();
            }
            #[cfg(windows)]
            let own = nvprofile::own_path();
            let host = (execute && !bench_mode).then(host_name::apply);
            #[cfg(windows)]
            let read = nvprofile::startup_heap(own);
            #[cfg(not(windows))]
            let read: Option<(Option<u32>, bool)> = None;
            larp_hle::settings::shader_heap_is(read.map(|(mb, _)| mb));
            // The start options chosen in the settings menu, where the
            // environment and the command line leave them.
            let (stream_budget, card_budget) = run::menu_choices(&exe, stream_budget, card_budget);
            if execute {
                larp_gpu::overlay::perf::init_hud(header::commit(), std::time::Instant::now());
                larp_gpu::overlay::start_worker();
            }
            if let Some(host) = host {
                advisor::check(read.and_then(|(mb, same_profile)| same_profile.then_some(mb)));
                mods::load_all(host);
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
        Command::Recommend { exe, apply } => {
            #[cfg(windows)]
            // The effective profile of this larp.exe by its full path, as at start (#4313).
            let heap = nvprofile::startup_heap(nvprofile::own_path()).map(|(mb, _)| mb);
            #[cfg(not(windows))]
            let heap = None;
            recommend::run(exe.as_deref(), apply, heap)
        }
        Command::Config => show_config(),
        Command::Warm {
            jobs,
            shaders_only,
            drawn_only,
        } => warm::run(jobs.map(std::num::NonZeroUsize::get), shaders_only, drawn_only),
        Command::Audit {
            shaders_bin,
            profile,
            jobs,
            top,
            only,
            card_times,
            report,
            manifest,
            diff_manifest,
            expect_zero_diff,
            repo,
        } => {
            let diff_pair = diff_manifest.map(|mut v| {
                let after = v.pop().expect("clap num_args=2");
                let before = v.pop().expect("clap num_args=2");
                (before, after)
            });
            audit::run(audit::AuditArgs {
                shaders_bin,
                profile,
                jobs: jobs.get(),
                top,
                only,
                card_times,
                report,
                manifest,
                diff_manifest: diff_pair,
                expect_zero_diff,
                repo,
            })
        }
        Command::ZipLogs => ziplogs::run(),
        Command::StartupReport { log } => startup_report::run(log),
        #[cfg(windows)]
        Command::NvProfile { mb, remove, exes } => {
            if remove {
                nvprofile::remove()
            } else if let Some(mb) = mb {
                let names = nvprofile::exe_names(Some(&nvprofile::own_name()), &exes);
                nvprofile::install(mb, &names)
            } else {
                nvprofile::status(&exes)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{describe_game_dir, parse_budget_mb, title_profile_paths, Cli};
    use clap::Parser;

    #[test]
    fn budget_parser_accepts_positive_values_without_shift_overflow() {
        assert_eq!(parse_budget_mb("1").unwrap(), 1);
        assert_eq!(parse_budget_mb("1048576").unwrap(), 1_048_576);
        assert!(parse_budget_mb("0").is_err());
        assert!(parse_budget_mb("1048577").is_err());
        assert!(parse_budget_mb("18446744073709551615").is_err());
    }

    #[test]
    fn run_budgets_reject_zero_and_values_above_one_tib() {
        for option in ["--stream-budget", "--card-budget"] {
            for value in ["0", "1048577"] {
                let parsed = Cli::try_parse_from(["larp", "run", "game.exe", option, value]);
                assert!(parsed.is_err(), "{option} {value} should be rejected");
            }
        }
        assert!(Cli::try_parse_from([
            "larp",
            "run",
            "game.exe",
            "--stream-budget",
            "1048576",
            "--card-budget",
            "1"
        ])
        .is_ok());
    }

    #[test]
    fn port_cli_clap_matrix_and_exit_codes() {
        use super::{CliDispatch, Console, resolve_cli_dispatch};

        // Top-level --port-info and --port-prepare.
        let info_top = resolve_cli_dispatch(Cli::try_parse_from(["larp", "--port-info"]).unwrap())
            .expect("top-level --port-info");
        assert!(matches!(
            info_top,
            CliDispatch::PortInfo {
                exe: None,
                console: None
            }
        ));

        let prep_top =
            resolve_cli_dispatch(Cli::try_parse_from(["larp", "--port-prepare"]).unwrap())
                .expect("top-level --port-prepare");
        assert!(matches!(
            prep_top,
            CliDispatch::PortPrepare {
                exe: None,
                jobs: None
            }
        ));

        // Under `run` with exact real-run args/env + trailing title args.
        let info_run = resolve_cli_dispatch(
            Cli::try_parse_from([
                "larp",
                "run",
                "game.exe",
                "--execute",
                "--console",
                "series-s",
                "--port-info",
                "--",
                "-skipToIIS",
            ])
            .unwrap(),
        )
        .expect("run --port-info");
        assert!(matches!(
            info_run,
            CliDispatch::PortInfo {
                exe: Some(ref p),
                console: Some(Console::SeriesS)
            } if p == std::path::Path::new("game.exe")
        ));

        let prep_run = resolve_cli_dispatch(
            Cli::try_parse_from(["larp", "run", "game.exe", "--execute", "--port-prepare"])
                .unwrap(),
        )
        .expect("run --port-prepare");
        assert!(matches!(
            prep_run,
            CliDispatch::PortPrepare {
                exe: Some(ref p),
                jobs: None
            } if p == std::path::Path::new("game.exe")
        ));

        // Under `warm` with explicit --jobs.
        let prep_warm = resolve_cli_dispatch(
            Cli::try_parse_from(["larp", "warm", "--jobs", "16", "--port-prepare"]).unwrap(),
        )
        .expect("warm --jobs 16 --port-prepare");
        assert!(matches!(
            prep_warm,
            CliDispatch::PortPrepare {
                exe: None,
                jobs: Some(16)
            }
        ));

        let info_warm =
            resolve_cli_dispatch(Cli::try_parse_from(["larp", "warm", "--port-info"]).unwrap())
                .expect("warm --port-info");
        assert!(matches!(
            info_warm,
            CliDispatch::PortInfo {
                exe: None,
                console: None
            }
        ));

        // Conflict: --port-info + --port-prepare -> clap exit code 2.
        for args in [
            &["larp", "--port-info", "--port-prepare"][..],
            &["larp", "run", "game.exe", "--port-info", "--port-prepare"][..],
        ] {
            let err = Cli::try_parse_from(args).err().expect("conflict must error");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
            assert_eq!(err.exit_code(), 2);
        }

        // Bare `larp` (neither subcommand nor --port-info/--port-prepare) -> exit 2 path.
        let bare = Cli::try_parse_from(["larp"]).unwrap();
        assert!(resolve_cli_dispatch(bare).is_err());

        // Unsupported partial warm flags with --port-prepare -> exit 2 path.
        for flag in ["--shaders-only", "--drawn-only"] {
            let cli = Cli::try_parse_from(["larp", "warm", flag, "--port-prepare"]).unwrap();
            assert!(
                resolve_cli_dispatch(cli).is_err(),
                "{flag} must be rejected with --port-prepare"
            );
        }

        // Unsupported subcommand with --port-info / --port-prepare -> exit 2 path.
        for flag in ["--port-info", "--port-prepare"] {
            let cli = Cli::try_parse_from(["larp", "config", flag]).unwrap();
            assert!(
                resolve_cli_dispatch(cli).is_err(),
                "config {flag} must be rejected"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn nv_profile_remove_rejects_install_and_executable_arguments() {
        for args in [["--mb", "1024"], ["--exe", "other.exe"]] {
            let parsed = Cli::try_parse_from(["larp", "nv-profile", "--remove", args[0], args[1]]);
            assert_eq!(
                parsed.err().unwrap().kind(),
                clap::error::ErrorKind::ArgumentConflict
            );
        }
        assert!(Cli::try_parse_from(["larp", "nv-profile", "--remove"]).is_ok());
        assert!(
            Cli::try_parse_from(["larp", "nv-profile", "--mb", "1024", "--exe", "other.exe"])
                .is_ok()
        );
    }

    #[test]
    fn config_distinguishes_a_game_file_from_its_directory() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(describe_game_dir(Some(dir)), dir.display().to_string());
        assert!(describe_game_dir(Some(&dir.join("Cargo.toml"))).contains("expected a directory"));
    }

    #[test]
    fn config_resolves_title_specific_save_and_storage_paths() {
        let data_dir = std::path::PathBuf::from("data");
        let manifest = "<Game><TitleId>7952987A</TitleId></Game>";
        let (title_id, profile, saves, storage) =
            title_profile_paths(&data_dir, manifest).expect("manifest has a title id");
        assert_eq!(title_id, 0x7952_987A);
        assert_eq!(profile, data_dir.join("7952987A"));
        assert_eq!(saves, profile.join("saves"));
        assert_eq!(storage, profile.join("storage"));
    }

    #[test]
    fn config_does_not_guess_save_paths_without_a_title_id() {
        assert!(title_profile_paths(std::path::Path::new("data"), "<Game/>").is_none());
    }
}

/// `larp run`'s options in words, for the log's `launch` line: the ones
/// given, without the title's path or its arguments' text.
fn run_options(
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Option<Console>,
    stream_budget: Option<u64>,
    card_budget: Option<u64>,
    title_args: usize,
) -> String {
    let mut options = Vec::new();
    match console {
        Some(Console::SeriesX) => options.push("--console series-x".to_owned()),
        Some(Console::SeriesS) => options.push("--console series-s".to_owned()),
        None => options.push("no --console (the settings menu's choice, else Series X)".to_owned()),
    }
    if execute {
        options.push("--execute".to_owned());
    }
    if strict {
        options.push("--strict".to_owned());
    }
    if matches!(unimplemented, Unimplemented::Zero) {
        options.push("--unimplemented zero".to_owned());
    }
    if let Some(mb) = stream_budget {
        options.push(format!("--stream-budget {mb}"));
    }
    if let Some(mb) = card_budget {
        options.push(format!("--card-budget {mb}"));
    }
    if title_args > 0 {
        options.push(format!("{title_args} arguments for the title"));
    }
    options.join(" ")
}

#[cfg(test)]
#[test]
fn run_options_are_said_without_the_titles_path() {
    assert_eq!(
        run_options(Unimplemented::Trap, false, true, Some(Console::SeriesS), None, Some(6144), 0),
        "--console series-s --execute --card-budget 6144"
    );
    assert_eq!(
        run_options(Unimplemented::Zero, true, false, None, Some(2500), None, 2),
        "no --console (the settings menu's choice, else Series X) --strict --unimplemented zero --stream-budget 2500 2 arguments for the title"
    );
}

fn describe_game_dir(path: Option<&std::path::Path>) -> String {
    match path {
        Some(p) if p.is_dir() => p.display().to_string(),
        Some(p) if p.is_file() => format!("{}  (expected a directory, got a file)", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    }
}

fn title_profile_paths(
    data_dir: &Path,
    manifest: &str,
) -> Option<(u32, PathBuf, PathBuf, PathBuf)> {
    let title_id = larp_hle::runtime::Title::from_manifest(manifest).id;
    (title_id != 0).then(|| {
        let profile = data_dir.join(format!("{title_id:08X}"));
        (
            title_id,
            profile.clone(),
            profile.join("saves"),
            profile.join("storage"),
        )
    })
}

fn show_config() -> Result<()> {
    let cfg = larp_core::Config::load()?;
    let game = describe_game_dir(cfg.game_dir.as_deref());
    let tag = larp_core::i18n::language();
    let lang_name = larp_core::i18n::language_name(tag).unwrap_or(tag);
    larp_core::out::println!("language    : {tag} ({lang_name})");
    larp_core::out::println!("game_dir    : {game}");
    larp_core::out::println!("cache_dir   : {}", cfg.cache_dir.display());
    larp_core::out::println!("data_dir    : {}", cfg.data_dir.display());
    let title_paths = cfg
        .game_dir
        .as_deref()
        .and_then(|dir| std::fs::read_to_string(dir.join("MicrosoftGame.config")).ok())
        .and_then(|manifest| title_profile_paths(&cfg.data_dir, &manifest));
    if let Some((title_id, profile, saves, storage)) = title_paths {
        larp_core::out::println!("title_id    : {title_id:08X}");
        larp_core::out::println!("profile_dir : {}", profile.display());
        larp_core::out::println!("saves_dir   : {}", saves.display());
        larp_core::out::println!("storage_dir : {}", storage.display());
    } else {
        larp_core::out::println!(
            "save_paths  : (unresolved; LARP_GAME_DIR must contain MicrosoftGame.config with Game/TitleId)"
        );
    }
    for p in cfg.game_dir.iter().chain([&cfg.cache_dir, &cfg.data_dir]) {
        if let Err(e) = larp_core::ensure_outside_repo(p) {
            larp_core::out::println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn translate_requires_a_positive_worker_count() {
    let zero = Cli::try_parse_from(["larp", "translate", "--jobs", "0"]);
    assert_eq!(zero.err().unwrap().kind(), clap::error::ErrorKind::ValueValidation);
    assert!(Cli::try_parse_from(["larp", "translate", "--jobs", "1"]).is_ok());
    assert!(Cli::try_parse_from(["larp", "translate"]).is_ok());
}

#[cfg(test)]
#[test]
fn warm_cli_parses_options_and_rejects_zero_jobs() {
    let default = Cli::try_parse_from(["larp", "warm"]).expect("bare `larp warm` should parse");
    assert!(matches!(
        default.command,
        Some(Command::Warm {
            jobs: None,
            shaders_only: false,
            drawn_only: false,
        })
    ));

    let with_jobs =
        Cli::try_parse_from(["larp", "warm", "--jobs", "4"]).expect("--jobs 4 should parse");
    assert!(matches!(
        with_jobs.command,
        Some(Command::Warm {
            jobs: Some(n),
            shaders_only: false,
            drawn_only: false,
        }) if n.get() == 4
    ));

    let shaders_only = Cli::try_parse_from(["larp", "warm", "--shaders-only"])
        .expect("--shaders-only should parse");
    assert!(matches!(
        shaders_only.command,
        Some(Command::Warm {
            jobs: None,
            shaders_only: true,
            drawn_only: false,
        })
    ));

    let drawn_only = Cli::try_parse_from(["larp", "warm", "--drawn-only"])
        .expect("--drawn-only should parse");
    assert!(matches!(
        drawn_only.command,
        Some(Command::Warm {
            jobs: None,
            shaders_only: false,
            drawn_only: true,
        })
    ));

    let zero = Cli::try_parse_from(["larp", "warm", "--jobs", "0"]);
    assert_eq!(
        zero.err().unwrap().kind(),
        clap::error::ErrorKind::ValueValidation
    );
}

#[cfg(test)]
#[test]
fn audit_cli_parses_scan_and_diff_manifest_options() {
    let scan = Cli::try_parse_from([
        "larp",
        "audit",
        "created-shaders.bin",
        "--profile",
        "alchemist",
        "--jobs",
        "4",
        "--top",
        "25",
        "--only",
        "512416d9,888af37a",
        "--card-times",
        "play1.log",
        "--card-times",
        "play2.log",
        "--report",
        "out.json",
        "--manifest",
        "m.tsv",
    ])
    .expect("audit scan args should parse");
    assert!(matches!(
        scan.command,
        Some(Command::Audit {
            shaders_bin: Some(_),
            profile: audit::Profile::Alchemist,
            jobs,
            top: 25,
            ref only,
            ref card_times,
            report: Some(_),
            manifest: Some(_),
            diff_manifest: None,
            expect_zero_diff: false,
            repo: None,
        }) if jobs.get() == 4 && only == &["512416d9", "888af37a"] && card_times.len() == 2
    ));

    let diff = Cli::try_parse_from([
        "larp",
        "audit",
        "--diff-manifest",
        "before.tsv",
        "after.tsv",
        "--expect-zero-diff",
    ])
    .expect("audit diff-manifest args should parse");
    assert!(matches!(
        diff.command,
        Some(Command::Audit {
            shaders_bin: None,
            diff_manifest: Some(ref pair),
            expect_zero_diff: true,
            ..
        }) if pair.len() == 2
    ));

    let zero_jobs = Cli::try_parse_from(["larp", "audit", "created-shaders.bin", "--jobs", "0"]);
    assert_eq!(
        zero_jobs.err().unwrap().kind(),
        clap::error::ErrorKind::ValueValidation
    );
}

/// Paths given on the command line, or the game directory (`LARP_GAME_DIR`).
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    use anyhow::Context;

    let paths = if paths.is_empty() {
        vec![larp_core::Config::load()?.game_dir.context("no paths given and LARP_GAME_DIR is not set")?]
    } else {
        paths
    };
    for root in &paths {
        std::fs::metadata(root).with_context(|| format!("opening scan root {}", root.display()))?;
    }
    Ok(paths)
}

#[cfg(test)]
#[test]
fn scans_report_a_missing_root_even_when_another_exists() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let missing = file.join("missing");
    assert!(default_paths(vec![file.clone()]).is_ok());
    let err = default_paths(vec![file, missing.clone()]).unwrap_err();
    assert!(err.to_string().contains(&*missing.to_string_lossy()));
}

/// Parses the diagnostic null-slot override. Trim shell-added whitespace, as other LARP switches do.
fn view_limit_from_env(value: Option<&str>) -> Option<u32> {
    value.and_then(|value| value.trim().parse().ok())
}

#[cfg(test)]
mod view_limit_tests {
    use super::view_limit_from_env;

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

    #[test]
    fn mimalloc_commit_reports_committed_and_reserved_bytes() {
        let snap = crate::mimalloc_commit().expect("mi_subproc_stats_get_exclusive accepts MiStats v7");
        assert!(snap.committed > 0, "expected non-zero mimalloc committed bytes: {snap:?}");
        assert!(snap.reserved >= snap.committed, "reserved must be >= committed: {snap:?}");
    }

    #[test]
    fn mimalloc_purge_delay_default_is_tuned_and_decommits_enabled() {
        crate::configure_mimalloc();
        // SAFETY: option IDs come from `mimalloc::sys` (libmimalloc-sys 3.7.3).
        let decommits = unsafe { crate::mi_option_get(crate::MI_OPTION_PURGE_DECOMMITS) };
        assert_eq!(decommits, 1, "mimalloc v3 purge_decommits must stay enabled");
        if std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("MIMALLOC_")) {
            return;
        }
        for (option, value) in crate::MIMALLOC_DEFAULTS {
            assert!(option < crate::_mi_option_last);
            assert_eq!(unsafe { crate::mi_option_get(option) }, value, "option {option}");
        }
    }

    fn run_live_workers<P: Send, T: Send>(
        count: usize,
        fail_spawn_at: Option<usize>,
        prepare: impl Fn(usize) -> P + Sync,
        finish: impl Fn(usize, P) -> T + Sync,
    ) -> std::io::Result<Vec<T>> {
        use std::{io, sync::mpsc, thread, time::Duration};

        thread::scope(|scope| {
            let (ready_tx, ready_rx) = mpsc::channel();
            let mut releases = Vec::with_capacity(count);
            let mut workers = Vec::with_capacity(count);
            for n in 0..count {
                if fail_spawn_at == Some(n) {
                    for _ in 0..n {
                        ready_rx.recv().map_err(io::Error::other)?;
                    }
                    return Err(io::Error::other("injected worker spawn failure"));
                }
                let (release_tx, release_rx) = mpsc::channel::<()>();
                let ready_tx = ready_tx.clone();
                let prepare = &prepare;
                let finish = &finish;
                workers.push(thread::Builder::new().spawn_scoped(scope, move || {
                    let prepared = prepare(n);
                    ready_tx.send(()).ok()?;
                    drop(ready_tx);
                    release_rx.recv().ok()?;
                    Some(finish(n, prepared))
                })?);
                releases.push(release_tx);
            }
            drop(ready_tx);
            for _ in 0..count {
                ready_rx
                    .recv_timeout(Duration::from_secs(60))
                    .map_err(io::Error::other)?;
            }
            for release in releases {
                release.send(()).map_err(io::Error::other)?;
            }
            workers
                .into_iter()
                .map(|worker| {
                    worker
                        .join()
                        .expect("allocator test worker panicked")
                        .ok_or_else(|| io::Error::other("worker canceled"))
                })
                .collect()
        })
    }

    #[test]
    fn allocator_worker_group_drains_after_partial_start() {
        let finished = std::sync::atomic::AtomicUsize::new(0);
        let prepared = std::sync::atomic::AtomicUsize::new(0);
        let workers = run_live_workers(
            2,
            Some(1),
            |n| {
                prepared.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                n
            },
            |_, _| {
                finished.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
        );
        assert!(workers.is_err());
        assert_eq!(prepared.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(finished.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(run_live_workers(2, None, |n| n, |_, n| n).unwrap(), [0, 1]);
    }

    #[cfg(windows)]
    fn thread_address() -> usize {
        let at: usize;
        // SAFETY: the TEB's own address, at a fixed place in it.
        unsafe {
            std::arch::asm!(
                "mov {}, gs:[0x30]",
                out(reg) at,
                options(nostack, readonly, preserves_flags)
            );
        }
        at
    }

    #[cfg(windows)]
    #[test]
    fn a_thread_may_get_the_address_of_one_that_ended_before_main() {
        use std::io::{Read, Write};
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::Foundation::{FARPROC, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
            Thread32Next,
        };
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        use windows_sys::Win32::System::Threading::{
            CREATE_SUSPENDED, CreateRemoteThread, LPTHREAD_START_ROUTINE, OpenThread,
            ResumeThread, THREAD_SUSPEND_RESUME, WaitForSingleObject,
        };

        if larp_hle::on_wine() {
            return;
        }
        const ALONE: &str = "TEST_MIMALLOC_THREAD_BEFORE_MAIN";
        if std::env::var_os(ALONE).is_some() {
            let mut told = String::new();
            std::io::stdin().read_to_string(&mut told).unwrap();
            let gone: usize = told.trim().parse().unwrap();
            const THREADS: usize = 320;
            let addresses = run_live_workers(
                THREADS,
                None,
                |n| (1..64).map(|i| vec![n as u8; i * 40]).collect::<Vec<_>>(),
                |n, blocks| {
                    assert!(blocks.iter().flatten().all(|&b| b == n as u8));
                    thread_address()
                },
            )
            .expect("all allocator test workers must start and meet");
            assert!(
                addresses.contains(&gone),
                "no thread got the address {gone:#x}: {addresses:x?}"
            );
            return;
        }

        let name = format!(
            "{}::a_thread_may_get_the_address_of_one_that_ended_before_main",
            module_path!().split_once("::").unwrap().1
        );
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--test-threads=1", "--nocapture"])
            .env(ALONE, "1")
            .creation_flags(CREATE_SUSPENDED)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // SAFETY: plain calls with places of the sizes given; each handle is checked and closed.
        let gone = unsafe {
            let all = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            assert_ne!(all, INVALID_HANDLE_VALUE);
            let all = OwnedHandle::from_raw_handle(all);
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let mut more = Thread32First(all.as_raw_handle(), &mut entry);
            while more != 0 && entry.th32OwnerProcessID != child.id() {
                more = Thread32Next(all.as_raw_handle(), &mut entry);
            }
            assert_ne!(more, 0, "the child has no thread");
            let main = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
            assert!(!main.is_null());
            let main = OwnedHandle::from_raw_handle(main);

            let end = GetProcAddress(
                GetModuleHandleA(c"ntdll.dll".as_ptr().cast()),
                c"RtlExitUserThread".as_ptr().cast(),
            );
            let end = std::mem::transmute::<FARPROC, LPTHREAD_START_ROUTINE>(end);
            assert!(end.is_some());
            let short = CreateRemoteThread(
                child.as_raw_handle(),
                std::ptr::null(),
                0,
                end,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
            );
            assert!(!short.is_null(), "{}", std::io::Error::last_os_error());
            let short = OwnedHandle::from_raw_handle(short);

            type Query = unsafe extern "system" fn(
                *mut std::ffi::c_void,
                i32,
                *mut [usize; 6],
                u32,
                *mut u32,
            ) -> i32;
            let query = GetProcAddress(
                GetModuleHandleA(c"ntdll.dll".as_ptr().cast()),
                c"NtQueryInformationThread".as_ptr().cast(),
            );
            let query = std::mem::transmute::<FARPROC, Option<Query>>(query).unwrap();
            let mut told = [0usize; 6];
            assert_eq!(
                query(
                    short.as_raw_handle(),
                    0,
                    &mut told,
                    size_of_val(&told) as u32,
                    std::ptr::null_mut()
                ),
                0
            );
            assert_ne!(told[1], 0);

            assert_eq!(
                WaitForSingleObject(short.as_raw_handle(), 60_000),
                WAIT_OBJECT_0
            );
            assert_eq!(ResumeThread(main.as_raw_handle()), 1);
            told[1]
        };
        write!(child.stdin.take().unwrap(), "{gone}").unwrap();
        let child = child.wait_with_output().unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        let err = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success() && out.contains("1 passed;"),
            "{}\n{out}\n{err}",
            child.status
        );
    }
}
