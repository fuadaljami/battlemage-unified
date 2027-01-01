//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`), and compiles the replacement shaders.
//!
//! The replacement shaders (`shaders/replace/`, its `README.md`) are loaded
//! by the layer from `target/shader-replace/`, compiled. They are compiled
//! here so that no build of the program leaves them out or behind their
//! sources: each `<16 hex>.<stage>.hlsl` into `<16 hex>.<stage>.dxil` when
//! that is missing or older than the source, any include (`*.hlsli`, `*.h`
//! under `shaders/`, with `matmul.hlsli` private to its three users), or
//! the compiler; and a `.views` or `.interface` file
//! beside a source of the same name is copied beside the output. A file that fails,
//! is misnamed, or names no source, and a subdirectory under
//! `shaders/replace`, fails the build.
//!
//! The compiler is dxc: the one `DXC` names, else on a Windows host the
//! newest of the Windows Kits, else `dxc` on the path: the file `PATH` (with
//! `PATHEXT` on Windows) gives for it, as for a bare name in `DXC`
//! (`build_support/dxc_path.rs`). Flags: `-O3` (dxc's
//! default, stated); `-enable-16bit-types` only for the audited MatMul trio;
//! validation on, which also writes the container's hash
//! (native D3D12 refuses a container without one outside developer mode);
//! `-Qstrip_reflect` drops the reflection part, which no runtime reads;
//! `-Qstrip_debug` defensively ensures no debug container section is emitted
//! (without `-Zi`/`-Zs`, current SDK 10.0.26100 emits none, keeping `.dxil`
//! outputs byte-for-byte identical).
//!
//! The script runs again when anything under `shaders/` changes, when the
//! resolved dxc.exe does (with `DXC`, and `PATH` and `PATHEXT` when the
//! compiler is found by them; one that is no file cannot be watched, and the
//! build warns), and when the output folder does: a compiled file
//! taken out of it (to see a fault go with a replacement) is put back by the
//! next build. A build that wrote into that folder is therefore followed by
//! one more run of the script, which writes nothing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// The commit the program is built from, for the first line of its log
/// (`src/header.rs`): `LARP_COMMIT` where the build sets it (a source
/// archive has no repository), else what git says of the checkout, with
/// `-dirty` when tracked files differ from it. "unknown" without either.
fn source_commit() {
    println!("cargo:rerun-if-env-changed=LARP_COMMIT");
    println!("cargo:rerun-if-env-changed=LARP_BUILD");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).output().ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        (out.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
    };
    // A commit or a checkout moves HEAD's log (a linked worktree has its own).
    for file in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let commit = std::env::var("LARP_COMMIT").ok().filter(|c| !c.trim().is_empty()).or_else(|| {
        let commit = git(&["rev-parse", "--short=12", "HEAD"])?;
        let dirty = Command::new("git").args(["diff", "--quiet", "HEAD"]).status().is_ok_and(|s| !s.success());
        Some(if dirty { format!("{commit}-dirty") } else { commit })
    });
    let commit = commit.unwrap_or_else(|| "unknown".to_owned());
    let commit: String = commit.trim().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')).collect();
    println!("cargo:rustc-env=LARP_COMMIT_BUILT={commit}");
}

#[path = "build_support/shader_sources.rs"]
mod shader_sources;
#[path = "build_support/dxc_path.rs"]
mod dxc_path;
#[path = "build_support/hit_lint.rs"]
mod hit_lint;
use shader_sources::source_files;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support/hit_lint.rs");
    source_commit();
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        // A `winmm.dll` proxy beside the program is loaded by `mods::load_all`,
        // not while Windows starts the process: mods that read the host's
        // name then see `LARP_HOST_NAME` (`src/host_name.rs`).
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winmm.dll");
        // Windows reads `D3D12SDKVersion` when `d3d12.dll` is loaded: on
        // its first use, after `agility::choose` set it in `main`.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        // Under Wine this one brings in `wined3d.dll`, whose start loads Wine's
        // X11 driver, and that reads its settings at once: it has to wait for
        // `larp_hle::input_method::settle` in `main`.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3dcompiler_47.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    replacements();
}

/// A replacement's stage names and dxc's target profiles.
const STAGES: [(&str, &str); 4] = [("compute", "cs_6_6"), ("pixel", "ps_6_6"), ("vertex", "vs_6_6"), ("mesh", "ms_6_6")];

/// The target profile of a file named `<16 hex>.<stage>` (without its
/// extension); `None` for any other name.
fn profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Walks `dir` for the shaders' inputs: a rerun line for every file the
/// compile reads (sources, includes, and the `.views`/`.interface` copies),
/// and the newest shared include's modification time.
fn shader_inputs(dir: &Path, newest: &mut Option<SystemTime>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            shader_inputs(&path, newest);
            continue;
        }
        let Some(kind) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !matches!(kind, "hlsl" | "hlsli" | "h" | "views" | "interface") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        // This private include is tracked only for its own users below.
        if matches!(kind, "hlsli" | "h") && !path.ends_with("replace/matmul.hlsli") {
            *newest = (*newest).max(modified(&path));
        }
    }
}

fn native_matmul(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some(
            "e4576c6eca0f8ce3.compute.hlsl"
                | "0709e8356abd9082.compute.hlsl"
                | "f8425d3c03df62a0.compute.hlsl"
                | "7de0f9db96ddd295.compute.hlsl"
        )
    )
}

/// Replacements compiled solely into `intel-hpg/` (and `intel-hpg/heap-2097152/`) so
/// portable and generic `intel/` DXIL outputs remain unchanged and only native Windows
/// Xe-HPG (`0x56xx`) hosts with `table_atomics` select them.
fn intel_hpg_only(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some(
            "2cc4c197ee29e291.compute.hlsl"
                | "d3e5b737ea7cc150.compute.hlsl"
                | "55d2bce91ec9abcc.compute.hlsl"
        )
    )
}

/// Replacements compiled solely into `intel/` (and `intel/heap-2097152/`) so
/// non-Intel DXIL outputs remain byte-identical and non-Intel hosts keep the translation.
fn intel_only(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some("7842e2ce8ccd9280.compute.hlsl" | "5e3dd99e0f067aee.compute.hlsl")
    )
}

/// The compiler: a file's path wherever one can be told, so that it is
/// watched (`replacements`) and the file watched is the file run.
fn dxc() -> PathBuf {
    let named = std::env::var_os("DXC").filter(|d| !d.is_empty());
    if let Some(named) = &named
        && !dxc_path::is_bare(named)
    {
        return named.into();
    }
    if cfg!(windows) && named.is_none() {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    // A bare name (`DXC=dxc`, or no `DXC` and no Windows Kits) is looked for
    // on the path here, not left to the system when dxc is started: cargo
    // watches files, so only a file found now can be watched, and a path
    // that changes gives another one.
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=PATHEXT");
    let name = named.unwrap_or_else(|| "dxc".into());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pathext = cfg!(windows).then(|| std::env::var("PATHEXT").unwrap_or_default());
    dxc_path::on_path(&name, &path, pathext.as_deref(), Path::is_file).unwrap_or_else(|| name.into())
}

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(
    dxc: &Path,
    from: &Path,
    to: &Path,
    profile: &str,
    heap_size: Option<u32>,
    opt_flag: &str,
    strict_fp: bool,
    define: Option<&str>,
) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = Command::new(dxc);
    command.args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", opt_flag, "-Qstrip_reflect", "-Qstrip_debug"]);
    if strict_fp {
        command.arg("-Gis");
    }
    if native_matmul(from) {
        command.arg("-enable-16bit-types");
    }
    if let Some(size) = heap_size {
        // No -validator-version pin: dxc 1.8 (the current Windows SDK) rejects
        // 1.9, and the DXIL it emits is what every existing replacement uses.
        command.arg(format!("-DLARP_VIEW_HEAP_SIZE={size}u"));
    }
    if let Some(define) = define {
        command.arg(format!("-D{define}"));
    }
    let run = command
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if !run.status.success() {
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

/// How many dxc runs go at once. The largest (3 MiB) source peaks near
/// 260 MB, so the default four workers stay near 1 GB.
fn parallel_jobs() -> usize {
    if let Ok(val) = std::env::var("LARP_DXC_JOBS")
        && let Ok(n) = val.trim().parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

/// The define of a replacement's build for an Intel card under Windows (`intel/`).
const INTEL_DEFINE: &str = "LARP_COMMITTED_GUARD";
/// The define for wave-size-agnostic Intel-only compute variants (`intel/`, selected strictly
/// by native Windows Intel adapter identity in `larp-gpu` `shader_replace::host_build_for`).
const INTEL_WAVE_AGNOSTIC_DEFINE: &str = "LARP_INTEL_WAVE_AGNOSTIC";

fn replacements() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=LARP_DXC_JOBS");
    // The compiler is an input too: a newer dxc can emit different DXIL, and
    // an output kept from the old one would never be rebuilt. The compiler's
    // file is watched (`dxc` finds the one a bare name has on the path, and
    // watches `PATH` then); `DXC` itself is watched above. One that is no
    // file cannot be watched: say so, since its outputs are not rebuilt when
    // it is replaced.
    let compiler = dxc();
    if compiler.is_file() {
        println!("cargo:rerun-if-changed={}", compiler.display());
    } else {
        println!(
            "cargo:warning=dxc ({}) is not a file found by DXC, the Windows Kits or PATH: the compiler is not \
             cache-tracked, so replacing it does not rebuild target/shader-replace; name its file in DXC",
            compiler.display()
        );
    }
    let mut files = source_files(&sources).unwrap_or_else(|e| {
        panic!(
            "{e}; include `shaders/replace` (also in sparse checkouts); refusing incomplete build"
        )
    });
    // `source_files` lists one directory: a subdirectory under it would be
    // skipped without a word, so refuse it instead of building a smaller set.
    for path in &files {
        if path.is_dir() {
            panic!(
                "{}: subdirectories under shaders/replace are not compiled; move its files up",
                path.display()
            );
        }
    }
    files.sort();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let mut include = None;
    shader_inputs(&shaders, &mut include);
    // The compiler is an input like an include: an output older than the
    // compiler is rebuilt, so a dxc update does not keep stale DXIL.
    if compiler.is_file() {
        include = include.max(modified(&compiler));
    }
    let mut failed: Vec<String> = Vec::new();
    let mut expected_dxil: HashSet<PathBuf> = HashSet::new();
    let mut jobs: Vec<(&Path, PathBuf, &'static str, Option<u32>, &'static str, bool, Option<&'static str>)> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) =
            (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
        else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!("{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}", path.display()));
            continue;
        };
        let from = modified(path);
        if kind != "hlsl" {
            // A `.views`/`.interface` is data for the `.hlsl` of the same
            // name (the stem): one without it would be copied for nothing.
            let source = sources.join(format!("{name}.hlsl"));
            if !source.is_file() {
                failed.push(format!(
                    "{}: no source named {}",
                    path.display(),
                    source.display()
                ));
                continue;
            }
            let to = out.join(format!("{name}.{kind}"));
            if modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let is_intel_hpg_only = intel_hpg_only(path);
        let is_intel_only = intel_only(path);
        let uses_intel_wave = source.contains(INTEL_WAVE_AGNOSTIC_DEFINE);
        // A flag-only edit in build.rs must regenerate all variants (1M and 2M),
        // even when the shader inputs themselves have not changed.
        let from = from.max(modified(Path::new("build.rs")));
        let from = if native_matmul(path) {
            let shared = modified(&sources.join("matmul.hlsli")).expect("missing MatMul include");
            from.max(Some(shared))
        } else {
            from
        };
        let uses_layout = source.lines().any(|line| {
            line.trim_start().starts_with("#include") && line.contains("view_heap_layout.hlsli")
        });
        // Blackwell now uses the compact structured -O3 build. Keep both
        // heap sizes of the sidecar for explicit -Od and oversized packs.
        let needs_nvidia_od = name == "191ecaed66eea3b1.compute";
        // A source that reads a ray query's committed hit has those reads behind a branch
        // under `LARP_COMMITTED_GUARD` (its own, or `trace_shadow_rays.hlsli`'s), or uses
        // `LARP_INTEL_WAVE_AGNOSTIC` for an Intel-only wave-agnostic build: compiled into
        // `intel/`, the builds an Intel card under Windows takes (`larp-gpu` `shader_replace`).
        // Without the define the source is what it was, and so are the other folders' files.
        let intel_define = if uses_intel_wave {
            Some(INTEL_WAVE_AGNOSTIC_DEFINE)
        } else {
            Some(INTEL_DEFINE)
        };
        let needs_intel = is_intel_only
            || uses_intel_wave
            || source.contains(INTEL_DEFINE)
            || source.lines().any(|line| {
                line.trim_start().starts_with("#include") && line.contains("trace_shadow_rays.hlsli")
            });
        let variants: Vec<(PathBuf, Option<u32>, &str, bool, Option<&str>)> = if is_intel_hpg_only {
            [
                (out.join("intel-hpg"), uses_layout.then_some(1_000_000), "-O3", true, Some(INTEL_DEFINE)),
            ]
            .into_iter()
            .chain(uses_layout.then(|| {
                (
                    out.join("intel-hpg").join("heap-2097152"),
                    Some(2_097_152),
                    "-O3",
                    true,
                    Some(INTEL_DEFINE),
                )
            }))
            .collect()
        } else if is_intel_only {
            [
                (out.join("intel"), uses_layout.then_some(1_000_000), "-O3", false, Some(INTEL_DEFINE)),
            ]
            .into_iter()
            .chain(uses_layout.then(|| {
                (out.join("intel").join("heap-2097152"), Some(2_097_152), "-O3", false, Some(INTEL_DEFINE))
            }))
            .collect()
        } else {
            [
                (out.clone(), uses_layout.then_some(1_000_000), "-O3", false, None),
            ]
            .into_iter()
            .chain(uses_layout.then(|| (out.join("heap-2097152"), Some(2_097_152), "-O3", false, None)))
            .chain(needs_nvidia_od.then(|| (out.join("nvidia-od"), uses_layout.then_some(1_000_000), "-Od", false, None)))
            .chain((needs_nvidia_od && uses_layout).then(|| {
                (out.join("nvidia-od").join("heap-2097152"), Some(2_097_152), "-Od", false, None)
            }))
            .chain(needs_intel.then(|| {
                (out.join("intel"), uses_layout.then_some(1_000_000), "-O3", false, intel_define)
            }))
            .chain((needs_intel && uses_layout).then(|| {
                (out.join("intel").join("heap-2097152"), Some(2_097_152), "-O3", false, intel_define)
            }))
            .collect()
        };
        for (dir, heap_size, opt_flag, strict_fp, define) in variants {
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let to = dir.join(format!("{name}.dxil"));
            expected_dxil.insert(to.clone());
            if modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                continue;
            }
            jobs.push((path.as_path(), to, profile, heap_size, opt_flag, strict_fp, define));
        }
    }
    if !jobs.is_empty() {
        // Every job runs in the pool (see `parallel_jobs`), largest first, so
        // the longest compiles never start last and run alone.
        jobs.sort_by_cached_key(|(from, ..)| std::cmp::Reverse(std::fs::metadata(from).map_or(0, |m| m.len())));
        let workers = parallel_jobs().min(jobs.len());
        let next = AtomicUsize::new(0);
        let compile_failed = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(from, ref to, profile, heap_size, opt_flag, strict_fp, define)) = jobs.get(index) else {
                            break;
                        };
                        if let Err(e) = compile(&compiler, from, to, profile, heap_size, opt_flag, strict_fp, define) {
                            compile_failed.lock().unwrap().push((index, e));
                        }
                    }
                });
            }
        });
        let mut compile_failed = compile_failed.into_inner().unwrap();
        compile_failed.sort_by_key(|(index, _)| *index);
        failed.extend(compile_failed.into_iter().map(|(_, e)| e));
    }
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
    fog_two_wave_contract(&expected_dxil);
    ray_query_hit_lint(&compiler, &out, &expected_dxil, jobs.is_empty());
    prune_stale_dxil(&out, &expected_dxil);
}

/// Pinned two-wave fog compute shaders (`MAX_WAVES = 2u` in `g_meet[2][MAX_WAVES][8]`).
/// Every compiled variant must declare `[WaveSize(32)]` (`PSV0` wave lanes `(32, 32)`)
/// and `[numthreads(64, 1, 1)]` so a missing pin can never silently compile for SIMD16.
const FOG_TWO_WAVE_SHADERS: [&str; 3] = [
    "926c46bab3b86bd6.compute.dxil",
    "6871d6e4b3ac9a10.compute.dxil",
    "a10179ab7eda0dc3.compute.dxil",
];

fn psv0_compute_contract(dxil: &[u8]) -> Result<(u8, (u32, u32), (u32, u32, u32)), String> {
    let u32_at = |buf: &[u8], off: usize| -> Result<u32, String> {
        buf.get(off..off + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .ok_or_else(|| format!("truncated DXBC/PSV0 at offset {off}"))
    };
    if dxil.get(0..4) != Some(b"DXBC") {
        return Err("missing DXBC header".to_owned());
    }
    let part_count = u32_at(dxil, 28)? as usize;
    let mut psv: Option<&[u8]> = None;
    for i in 0..part_count {
        let off = u32_at(dxil, 32 + i * 4)? as usize;
        let fourcc = dxil.get(off..off + 4).ok_or("truncated part header")?;
        let size = u32_at(dxil, off + 4)? as usize;
        if fourcc == b"PSV0" {
            psv = Some(dxil.get(off + 8..off + 8 + size).ok_or("truncated PSV0 payload")?);
            break;
        }
    }
    let psv = psv.ok_or("missing PSV0 part")?;
    let info_size = u32_at(psv, 0)? as usize;
    if info_size < 48 || psv.len() < 4 + info_size {
        return Err(format!("PSV0 runtime info too short ({info_size} bytes; need >= 48 for PSV2)"));
    }
    let info = &psv[4..4 + info_size];
    let wave = (u32_at(info, 16)?, u32_at(info, 20)?);
    let stage = info[24];
    let threads = (u32_at(info, 36)?, u32_at(info, 40)?, u32_at(info, 44)?);
    Ok((stage, wave, threads))
}

fn fog_two_wave_contract(expected: &HashSet<PathBuf>) {
    let mut checked: Vec<PathBuf> = expected
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| FOG_TWO_WAVE_SHADERS.contains(&n))
        })
        .cloned()
        .collect();
    checked.sort();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut errors: Vec<String> = Vec::new();
    for path in &checked {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            for &expected_name in &FOG_TWO_WAVE_SHADERS {
                if name == expected_name {
                    seen.insert(expected_name);
                }
            }
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                errors.push(format!("{}: read failed: {e}", path.display()));
                continue;
            }
        };
        match psv0_compute_contract(&bytes) {
            Ok((5, (32, 32), (64, 1, 1))) => {}
            Ok((stage, wave, threads)) => {
                errors.push(format!(
                    "{}: fog_two_wave_contract violation: stage={stage} wave={wave:?} numthreads={threads:?} (required compute stage=5, WaveSize=(32, 32), numthreads=(64, 1, 1))",
                    path.display()
                ));
            }
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    for name in FOG_TWO_WAVE_SHADERS {
        if !seen.contains(name) {
            errors.push(format!("missing expected fog shader variant for {name}"));
        }
    }
    assert!(
        errors.is_empty(),
        "fog_two_wave_contract failed:\n{}",
        errors.join("\n")
    );
}

fn ray_query_hit_lint(
    dxc: &Path,
    out_root: &Path,
    expected: &HashSet<PathBuf>,
    no_compile_jobs: bool,
) {
    if expected.is_empty() {
        return;
    }
    if no_compile_jobs && !dxc.is_file() {
        println!(
            "cargo:warning=hit_lint skipped: dxc ({}) is not a file on this host; {} replacement DXILs were not audited",
            dxc.display(),
            expected.len()
        );
        return;
    }

    let mut paths: Vec<PathBuf> = expected.iter().cloned().collect();
    paths.sort();

    let workers = parallel_jobs().min(paths.len());
    let next = AtomicUsize::new(0);
    let hard_failures: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
    let base_flagged: Mutex<Vec<(usize, String, usize)>> = Mutex::new(Vec::new());
    let intel_count = AtomicUsize::new(0);
    let base_count = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = paths.get(index) else {
                        break;
                    };
                    let variant = hit_lint::classify_variant(out_root, path);
                    match variant {
                        hit_lint::VariantClass::Intel => {
                            intel_count.fetch_add(1, Ordering::Relaxed);
                        }
                        hit_lint::VariantClass::Base => {
                            base_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let rel = path
                        .strip_prefix(out_root)
                        .unwrap_or(path)
                        .display()
                        .to_string();
                    let output = match Command::new(dxc).arg("-dumpbin").arg(path).output() {
                        Ok(o) => o,
                        Err(e) => {
                            hard_failures.lock().unwrap().push((
                                index,
                                format!("{rel}: failed to run {} -dumpbin: {e}", dxc.display()),
                            ));
                            continue;
                        }
                    };
                    if !output.status.success() {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        hard_failures.lock().unwrap().push((
                            index,
                            format!(
                                "{rel}: dxc -dumpbin exited with {}: {}",
                                output.status,
                                stderr.trim()
                            ),
                        ));
                        continue;
                    }
                    let text = match String::from_utf8(output.stdout) {
                        Ok(t) => t,
                        Err(e) => {
                            hard_failures.lock().unwrap().push((
                                index,
                                format!("{rel}: dxc -dumpbin stdout is not valid UTF-8: {e}"),
                            ));
                            continue;
                        }
                    };
                    match hit_lint::lint_disassembly(&text) {
                        Ok(open_reads) if open_reads.is_empty() => {}
                        Ok(open_reads) => match variant {
                            hit_lint::VariantClass::Intel => {
                                let details: Vec<String> =
                                    open_reads.iter().take(5).map(|r| format!("    {r}")).collect();
                                let extra = if open_reads.len() > 5 {
                                    format!("\n    ... and {} more", open_reads.len() - 5)
                                } else {
                                    String::new()
                                };
                                hard_failures.lock().unwrap().push((
                                    index,
                                    format!(
                                        "{rel}: {} open committed-hit read(s) in Intel variant:\n{}{extra}",
                                        open_reads.len(),
                                        details.join("\n")
                                    ),
                                ));
                            }
                            hit_lint::VariantClass::Base => {
                                base_flagged.lock().unwrap().push((index, rel, open_reads.len()));
                            }
                        },
                        Err(e) => {
                            hard_failures.lock().unwrap().push((
                                index,
                                format!("{rel}: hit_lint parse/CFG error: {e}"),
                            ));
                        }
                    }
                }
            });
        }
    });

    let mut hard_failures = hard_failures.into_inner().unwrap();
    hard_failures.sort_by_key(|(index, _)| *index);
    if !hard_failures.is_empty() {
        let msgs: Vec<String> = hard_failures.into_iter().map(|(_, m)| m).collect();
        panic!(
            "ray_query_hit_lint failed ({} file(s)):\n{}",
            msgs.len(),
            msgs.join("\n")
        );
    }

    let mut base_flagged = base_flagged.into_inner().unwrap();
    base_flagged.sort_by_key(|(index, _ , _)| *index);
    let intel_files = intel_count.load(Ordering::Relaxed);
    let base_files = base_count.load(Ordering::Relaxed);
    if !base_flagged.is_empty() {
        let total_open: usize = base_flagged.iter().map(|(_, _, n)| *n).sum();
        println!(
            "cargo:warning=hit_lint: Intel clean ({intel_files} files, 0 open reads); Base report-only: {total_open} open reads across {} of {base_files} files",
            base_flagged.len()
        );
    }
}

fn prune_stale_dxil(dir: &Path, expected: &HashSet<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            prune_stale_dxil(&path, expected);
        } else if path.extension().and_then(|e| e.to_str()) == Some("dxil")
            && !expected.contains(&path)
        {
            std::fs::remove_file(&path)
                .unwrap_or_else(|e| panic!("remove stale {}: {e}", path.display()));
        }
    }
}
