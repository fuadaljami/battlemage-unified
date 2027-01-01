//! Our own compiled shaders in place of the translator's output, chosen by
//! the title program's hash (the binding contract: `shaders/replace/README.md`).
//!
//! The folder ([`folder`]) is `LARP_SHADER_REPLACE=<folder>` when that is
//! set, else the first that exists of `shader-replace` in the executable's
//! folder (a distribution's layout), then the build tree's
//! `target\shader-replace`, where the build compiles the replacements
//! ([`candidates`] lists them). The folder taken is logged, with any other set
//! that exists beside it, so a package's older shaders shadowing a local build
//! are visible instead of inferred (#2918).
//! `larp run` and `translate` stop at their start, with the folders
//! they looked for, when none is found or it cannot be read ([`open`]):
//! the programs the layer runs are those with their replacements.
//!
//! The folder holds `<hash>.<stage>.dxil`: the 16 hex digits the layer
//! prints for a program, and `vertex`, `pixel`, `compute` or `mesh`. Only
//! the code is replaced: the translation still runs (or comes from the
//! shader cache, which therefore never holds a replacement) and its
//! [`HostShader`] is kept, its `dxil` swapped for the file's bytes. So a
//! replacement binds a subset of what the translation binds; that is
//! checked against the container's `PSV0` at the program's first use.
//!
//! The folder is read once per process, at [`open`]; every file is checked
//! then and a file that is not a usable container is refused with one
//! line. A refused file, or a replacement whose bindings the host does not
//! declare, leaves the translation in place.
//!
//! Beside a container, `<hash>.<stage>.views` declares the structure views
//! the replacement traces with ray queries ([`View`]): what the translation
//! of a program in `sites::TABLE` declares when its walk is substituted, for
//! a program whose walk is not. [`apply`] adds them to the translation's
//! interface. A view declared with `positions` also has its top level's
//! instance array and the pool of the triangles' positions (`crate::rt`) and
//! the counters (`u252`) bound, for the replacement's position reads. A
//! `heap` line says the replacement also traces structures it picks from the
//! view heap by index, which the layer shows in their slots (`crate::rt`
//! "heap slots").
//!
//! A program that does not translate has no interface to take. Its
//! replacement comes with `<hash>.<stage>.interface` ([`Interface`]): the
//! interface is made from the console's layout and that file
//! ([`without_translation`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use larp_shader::emit::sites::{RTAS_VIEWS, SLOT_RT_COUNTS, SLOT_RTAS, USER_RTAS, is_rtas_slot};
use larp_shader::emit::{
    HostShader, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES, StaticSampler, USER_DATA_SPACE,
    USER_GROUP_BASE, UserData,
};
use larp_shader::{Container, DxilProgram, FourCC, HwStage, NativeProgram, ResourceType, RootType, ShaderKind};

/// The stages a replacement can be for, as the layer names them.
const STAGES: [(&str, ShaderKind); 4] = [
    ("vertex", ShaderKind::Vertex),
    ("pixel", ShaderKind::Pixel),
    ("compute", ShaderKind::Compute),
    ("mesh", ShaderKind::Mesh),
];

/// The layer's name of a translated program's stage.
pub fn stage_name(stage: HwStage) -> Option<&'static str> {
    match stage {
        HwStage::Vs => Some("vertex"),
        HwStage::Ps => Some("pixel"),
        HwStage::Cs => Some("compute"),
        HwStage::Ms => Some("mesh"),
        _ => None,
    }
}

/// A resource bound by register, as `PSV0` lists it.
#[derive(Debug, Clone, Copy)]
struct Binding {
    /// PSV resource type: 1 sampler, 2 CBV, 3 to 5 SRV (typed, raw,
    /// structured), 6 to 9 UAV (the same, and structured with a counter).
    kind: u32,
    space: u32,
    lower: u32,
    upper: u32,
    /// Whether the resource is a `RaytracingAccelerationStructure` (DXIL
    /// resource kind 16, in the records of `PSV0` version 1 and later; a raw
    /// SRV by its type).
    structure: bool,
}

/// DXIL's resource kind of a `RaytracingAccelerationStructure`.
const KIND_STRUCTURE: u32 = 16;

/// A structure view a replacement declares: the host top level bound at
/// `t<SLOT_RTAS + k> space1` is the one the title's view names that begins
/// at dword `dword` of the descriptor table at root parameter `slot`, as the
/// translation of a substituted walk declares it (`emit::sites`: root SRV
/// `SLOT_RTAS + k` and a user-data dword of kind `USER_RTAS + k` naming the
/// table and dword, which the shader does not read).
///
/// With `positions` (the word after the dword): also the root UAVs
/// `u<SLOT_INSTANCES + k> space1`, the instance array of that top level,
/// `u<SLOT_POOL> space1`, the pool of the bottom levels' copies of their
/// triangles' positions, and `u<SLOT_RT_COUNTS> space1`, the counters the
/// replacement adds to (`crate::rt::POSITION_COUNTS_AT`), all read only but
/// the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    k: u8,
    slot: u8,
    dword: u32,
    positions: bool,
}

impl std::fmt::Display for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (class, what) = match self.kind {
            4 if self.structure => ('t', "ray-tracing structure"),
            1 => ('s', "sampler"),
            2 => ('b', "constant buffer"),
            3 => ('t', "typed SRV"),
            4 => ('t', "raw SRV"),
            5 => ('t', "structured SRV"),
            6 => ('u', "typed UAV"),
            7 => ('u', "raw UAV"),
            8 => ('u', "structured UAV"),
            9 => ('u', "structured UAV with a counter"),
            _ => ('?', "resource of unknown type"),
        };
        write!(f, "{what} {class}{}", self.lower)?;
        if self.upper != self.lower {
            write!(f, "..{}", self.upper)?;
        }
        write!(f, " space{}", self.space)
    }
}

/// A compact key for the replacement filename's 16 hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ReplacementHash(u64);

impl ReplacementHash {
    fn parse(hash: &str) -> Option<Self> {
        if hash.len() != 16 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        u64::from_str_radix(hash, 16).ok().map(Self)
    }
}

/// A usable file of the folder.
struct File {
    path: PathBuf,
    /// The container, its digest set if the file's did not match.
    bytes: Vec<u8>,
    /// Whether the file's digest was wrong (zero: compiled without
    /// validation) and was set.
    digest_set: bool,
    bindings: Vec<Binding>,
    /// The structure views its `.views` file declares (none without one).
    views: Vec<View>,
    /// Its `.views` file has a `heap` line: it picks structures from the view heap.
    heap: bool,
    /// Its `.interface` file, for a program that does not translate.
    interface: Option<Interface>,
    /// Same program and interface compiled for the 2M-slot descriptor heap.
    wide: Option<Box<File>>,
    /// Sidecar `-Od` build for drivers whose compiler OOMs on the `-O3` binary.
    od: Option<Box<File>>,
    /// Same program and interface compiled with `LARP_COMMITTED_GUARD` defined (`intel/`),
    /// for an Intel card under Windows ([`host_build`]); its `wide` is that build for the
    /// 2M-slot heap.
    intel: Option<Box<File>>,
    /// True when the program exists only under `intel/` (no portable root DXIL):
    /// [`host_build`] returns `None` on non-Intel hosts so they keep the translation.
    intel_only: bool,
    /// True when the program exists only under `intel-hpg/` (no portable or generic
    /// `intel/` DXIL): [`host_build_for`] returns `None` unless the host is native
    /// Windows Intel Xe-HPG (`0x56xx`) with `table_atomics` enabled.
    intel_hpg_only: bool,
}

/// The usable files of the folder, or why the folder was not read.
static FOLDER: OnceLock<Result<HashMap<(ReplacementHash, &'static str), File>, String>> =
    OnceLock::new();

/// Programs replaced; files refused (when the folder was read, or at a
/// program's first use); files whose program does not translate.
static REPLACED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static UNTRANSLATED: AtomicU64 = AtomicU64::new(0);
/// Programs replaced without a translation (an interface from the layout and the file).
static WITHOUT: AtomicU64 = AtomicU64::new(0);

/// What the folder [`open`] read holds, taken just before [`read`]: its path
/// and every file of it and of its variant folders, by name and bytes
/// ([`folder_identity`]).
static READ_IDENTITY: OnceLock<[u8; 32]> = OnceLock::new();

/// What identifies the replacements this run uses, for the pipelines' warm
/// manifest (`pipeline::manifest`): whether they are switched off, whether
/// and why the folder was not read, and what it holds ([`READ_IDENTITY`]).
pub(crate) fn identity() -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&[u8::from(switched_off())]);
    // The hashes `read` leaves to the translated game shaders.
    let native = std::env::var("LARP_NATIVE_SHADERS").unwrap_or_default();
    let mut native: Vec<&str> = native.split_ascii_whitespace().collect();
    native.sort_unstable();
    native.dedup();
    for hash_name in native {
        hash.update(hash_name.as_bytes());
        hash.update(&[0]);
    }
    match FOLDER.get() {
        None => {
            hash.update(b"unopened");
        }
        Some(Err(why)) => {
            hash.update(b"unread");
            hash.update(why.as_bytes());
        }
        Some(Ok(_)) => {
            hash.update(b"read");
            hash.update(READ_IDENTITY.get().map_or(&[0u8; 32][..], |id| &id[..]));
        }
    }
    *hash.finalize().as_bytes()
}

/// The folder's path and its files and those of its variant folders
/// ([`attach_variants`]), each by its path in the folder and its bytes, in
/// sorted order; a file that does not read counts by its error's kind.
fn folder_identity(dir: &Path) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    let mut part = |bytes: &[u8]| {
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    part(dir.as_os_str().as_encoded_bytes());
    for sub in [
        "",
        "heap-2097152",
        "nvidia-od",
        "nvidia-od/heap-2097152",
        "intel",
        "intel/heap-2097152",
        "intel-hpg",
        "intel-hpg/heap-2097152",
    ] {
        let at = if sub.is_empty() { dir.to_path_buf() } else { dir.join(sub) };
        let Ok(entries) = std::fs::read_dir(&at) else {
            part(format!("{sub}: none").as_bytes());
            continue;
        };
        let mut names: Vec<_> =
            entries.flatten().filter(|e| e.path().is_file()).map(|e| e.file_name()).collect();
        names.sort();
        part(format!("{sub}: {}", names.len()).as_bytes());
        for name in names {
            part(name.as_encoded_bytes());
            match std::fs::read(at.join(&name)) {
                Ok(bytes) => part(&bytes),
                Err(e) => part(format!("unreadable: {:?}", e.kind()).as_bytes()),
            }
        }
    }
    *hash.finalize().as_bytes()
}

/// The programs whose replacement in use picks structures from the view heap, by hash.
static HEAP: std::sync::Mutex<Vec<ReplacementHash>> = std::sync::Mutex::new(Vec::new());

/// What `<hash>.<stage>.interface` declares, one per line (`#` begins a comment):
/// - `user <index> group-base`: user-data dword `index` is the number of the first thread
///   group in x (`USER_GROUP_BASE`), which a dispatch in parts sets;
/// - `strides`: the root SRV `t<SLOT_STRIDES> space1`, the stride table of the view heap's
///   buffer views, which also has those views made ready for the dispatch;
/// - `sampler <n> <w0> <w1> <w2> <w3> [compare]`: the immediate sampler `s<n> space0`, the
///   console's four sampler words in hex (a comparison sampler with `compare`), `n` from 0
///   without gaps.
///
/// The rest of the interface is the console layout's (see [`without_translation`]).
#[derive(Debug, Clone, Default)]
struct Interface {
    group_base: Option<u32>,
    strides: bool,
    samplers: Vec<([u32; 4], bool)>,
}

/// These portable lighting replacements embed the 1M-slot heap's null
/// and shared-CBV slots. Use the translation on a wider heap unless a
/// replacement compiled for that layout is available.
fn needs_wide_lighting_variant(hash: &str) -> bool {
    matches!(
        hash,
        "0873f80dd84a3c5c"
            | "32ed072b9f845048"
            | "3592426e3e9142d8"
            | "36f04a4ed0ad1d9b"
            | "b58eb3ca6ee46427"
            | "f22a76fcb967ee59"
            | "f607780aa8e502d0"
    )
}

/// Replacements whose `intel/` variant is a native Windows Intel hardware/wave
/// variant (not a `LARP_COMMITTED_GUARD` ray-query variant): selected strictly
/// by true native Windows Intel adapter identity (`crate::host::is_intel()`),
/// never by `LARP_COMMITTED_GUARD` overrides on NVIDIA, AMD, or Wine.
fn intel_hardware_variant(hash: &str) -> bool {
    hash == "2561af9577c47289"
}

/// Replacements reserved exclusively for native Windows Intel Xe-HPG (`0x56xx`)
/// with `table_atomics` enabled, regardless of directory placement so a
/// flattened/misplaced root or `intel/` copy cannot bypass the HPG gate.
fn intel_hpg_reserved(hash: &str, stage: &str) -> bool {
    stage == "compute"
        && matches!(
            hash,
            "2cc4c197ee29e291" | "d3e5b737ea7cc150" | "55d2bce91ec9abcc"
        )
}

fn raw_entry(hash: &str, stage: &str) -> Option<&'static File> {
    let stage = STAGES.iter().find(|s| s.0 == stage)?.0;
    let key = ReplacementHash::parse(hash)?;
    files().get(&(key, stage))
}

/// Whether this host takes the replacements' builds with the ray queries' `Committed*`
/// getters behind a branch: where the translator's own ray queries have them so
/// (`larp_shader::emit::intel_forms`: an Intel card under Windows, or as
/// `LARP_COMMITTED_GUARD` asks). Asked at each call: the host is known once its device is.
fn committed_guard() -> bool {
    larp_shader::emit::intel_forms() & larp_shader::emit::INTEL_COMMITTED_GUARD != 0
}

/// Whether the host is native Windows discrete Intel Arc Alchemist (Xe-HPG, `0x56xx`).
fn native_intel_xe_hpg() -> bool {
    cfg!(windows) && crate::host::is_intel_xe_hpg()
}

/// The build of replacement `file` for this host:
/// - `intel_hpg_only` files return `Some(file)` strictly when
///   `native_intel_xe_hpg && table_atomics`, and `None` (keep translation) on B580,
///   B570, UMA, NVIDIA, AMD, Wine, or `LARP_TABLE_ATOMICS=0`;
/// - `intel_only` files return `None` when `!guard`;
/// - `intel_hardware_variant(hash)` (`2561af9577c47289`) selects `file.intel`
///   strictly when `native_intel` (`crate::host::is_intel()`) is true, ignoring
///   `LARP_COMMITTED_GUARD` overrides on NV/AMD/Wine;
/// - all other replacements select `file.intel` when `guard` (`committed_guard()`).
fn host_build_for<'a>(
    hash: &str,
    stage: &str,
    file: &'a File,
    guard: bool,
    native_intel: bool,
    native_intel_xe_hpg: bool,
    table_atomics: bool,
) -> Option<&'a File> {
    if file.intel_hpg_only || intel_hpg_reserved(hash, stage) {
        return (file.intel_hpg_only && native_intel_xe_hpg && table_atomics).then_some(file);
    }
    if file.intel_only {
        return guard.then_some(file);
    }
    let use_intel = if intel_hardware_variant(hash) {
        native_intel
    } else {
        guard
    };
    Some(match file.intel.as_deref() {
        Some(intel) if use_intel => intel,
        _ => file,
    })
}

#[cfg(test)]
fn host_build(file: &File, guard: bool) -> Option<&File> {
    host_build_for("", "", file, guard, guard, false, false)
}

/// The build of a replacement for the host's view heap. Every 1M-slot build
/// has the portable heap's null, title-end and heap-view slots built in, so on
/// the wide heap (`LARP_VIEW_HEAP=uncapped`) only a `heap-2097152` build is
/// usable: without one the program is the translation's, as on `main`.
fn pick_heap_variant<'a>(hash: &str, stage: &str, file: &'a File) -> Option<&'a File> {
    if larp_shader::emit::view_heap_limit() == (1 << 21) - 1 {
        if file.wide.is_none() {
            let lighting = needs_wide_lighting_variant(hash);
            tracing::debug!(hash, stage, lighting, "shader replacement: no wide-heap build, the translation is used");
        }
        return file.wide.as_deref();
    }
    Some(file)
}

/// Selects both host build and heap-size variant (`wide_heap` = 2M-slot heap).
/// For `intel_hardware_variant` (`2561af9577c47289`), falls back cleanly to the
/// portable build (1M or 2M) when the Intel variant for that heap is missing,
/// and to `None` (translation) when no matching wide-heap build exists.
#[allow(clippy::too_many_arguments)]
fn select_variant<'a>(
    hash: &str,
    stage: &str,
    file: &'a File,
    guard: bool,
    native_intel: bool,
    native_intel_xe_hpg: bool,
    table_atomics: bool,
    wide_heap: bool,
) -> Option<&'a File> {
    let chosen = host_build_for(
        hash,
        stage,
        file,
        guard,
        native_intel,
        native_intel_xe_hpg,
        table_atomics,
    )?;
    if !wide_heap {
        return Some(chosen);
    }
    if let Some(wide) = chosen.wide.as_deref() {
        return Some(wide);
    }
    if intel_hardware_variant(hash)
        && !std::ptr::eq(chosen, file)
        && let Some(portable_wide) = file.wide.as_deref()
    {
        return Some(portable_wide);
    }
    let lighting = needs_wide_lighting_variant(hash);
    tracing::debug!(hash, stage, lighting, "shader replacement: no wide-heap build, the translation is used");
    None
}

/// The usable file for program `hash` of `stage`.
fn file(hash: &str, stage: &str) -> Option<&'static File> {
    let raw = raw_entry(hash, stage)?;
    let wide = larp_shader::emit::view_heap_limit() == (1 << 21) - 1;
    select_variant(
        hash,
        stage,
        raw,
        committed_guard(),
        crate::host::is_intel(),
        native_intel_xe_hpg(),
        larp_shader::emit::table_atomics(),
        wide,
    )
}

/// Reads the folder, once. Called at the start of `larp run` and
/// `translate`, before any program is translated; each stops on the error,
/// which names the folders looked for.
pub fn open() -> Result<(), String> {
    FOLDER
        .get_or_init(|| {
            if switched_off() {
                tracing::info!(
                    "shader replacements: off (LARP_SHADER_REPLACE=0), every shader is the translation's"
                );
                return Ok(HashMap::new());
            }
            folder().and_then(|dir| {
                // Before the files load: an edit while reading changes this, so it fails closed.
                let _ = READ_IDENTITY.set(folder_identity(&dir));
                read(&dir).map(compact)
            })
        })
        .as_ref()
        .map(|_| ())
        .map_err(Clone::clone)
}

/// `LARP_SHADER_REPLACE=0` (or `off`): no replacement is read and every
/// shader is the translation's, to tell a fault that goes with a
/// replacement from one that does not without moving the folder.
fn switched_off() -> bool {
    std::env::var("LARP_SHADER_REPLACE").is_ok_and(|v| off_value(&v))
}

/// Whether a `LARP_SHADER_REPLACE` value is an off value: `0`, `off` or
/// `none`, in any case, the spaces and quotes around it left out. (`OFF`
/// was taken for a folder of that name, and `larp run` stopped at the start.)
fn off_value(value: &str) -> bool {
    let value = value.trim().trim_matches('"').trim();
    ["0", "off", "none"].iter().any(|off| value.eq_ignore_ascii_case(off))
}

/// The folder a `LARP_SHADER_REPLACE` value names, the spaces and quotes
/// around it left out as for the other folder variables
/// ([`larp_core::config::env_path_value`]): a cmd line's `set X=<folder> &&
/// ...` keeps the space before `&&`, `set X="<folder>"` keeps the quotes, and
/// the folder with either could not be read, which stopped `larp run` at the
/// start. Nothing left names none (the default folders are looked for, as
/// when it is unset).
fn named_folder(value: &std::ffi::OsStr) -> Option<PathBuf> {
    larp_core::config::env_path_value(value)
}

/// The usable files, read by [`open`] at the start.
fn files() -> &'static HashMap<(ReplacementHash, &'static str), File> {
    FOLDER.get().and_then(|f| f.as_ref().ok()).expect("shader_replace::open succeeded at the start")
}

/// The replacements' folder: `LARP_SHADER_REPLACE` when set (and not
/// [`switched_off`]), else the
/// first that exists of [`candidates`].
fn folder() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("LARP_SHADER_REPLACE").as_deref().and_then(named_folder) {
        return Ok(dir);
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("no replacement shaders: the executable's folder is not known ({e})"))?;
    let at = exe.parent().unwrap_or(Path::new("."));
    let looked = candidates(at);
    let taken = first_folder(&looked).ok_or_else(|| {
        let looked: Vec<String> = looked.iter().map(|d| d.display().to_string()).collect();
        format!(
            "no replacement shaders: none of these folders exists: {} (LARP_SHADER_REPLACE=<folder> names another)",
            looked.join(", ")
        )
    })?;
    // #2918: a set that lost, or that the search path never reached, was invisible.
    tracing::info!(folder = %taken.display(), "shader replacements: the folder taken");
    let cwd = std::env::current_dir().ok();
    let others = other_sets(&taken, &looked, cwd.as_deref());
    if !others.is_empty() {
        let others: Vec<String> = others.iter().map(|d| d.display().to_string()).collect();
        tracing::info!(
            folders = %others.join(", "),
            "shader replacements: these other sets exist and are not the one taken"
        );
    }
    Ok(taken)
}

/// Where the replacements' folder is looked for, in order, from the
/// executable's folder `at`: beside the executable (a distribution's
/// layout), then the build tree's `target\shader-replace`, which `build.rs`
/// writes: one level up from `target\<profile>\` (a plain `cargo build`,
/// as the README builds) and two levels up from `target\<target>\<profile>\`
/// (a build with `--target`). `build.rs` writes only `target\shader-replace`,
/// so the folder one level up is tried only when it is `target`: under
/// `--target` it is `target\<target>`, and a stale `shader-replace` left
/// there must not win over the real one.
fn candidates(at: &Path) -> Vec<PathBuf> {
    let up = at.parent().filter(|d| d.file_name().is_some_and(|n| n.eq_ignore_ascii_case("target")));
    [Some(at), up, at.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
        .map(|d| d.join("shader-replace"))
        .collect()
}

/// The first of `looked` that is a folder.
fn first_folder(looked: &[PathBuf]) -> Option<PathBuf> {
    looked.iter().find(|d| d.is_dir()).cloned()
}

/// The sets that exist and are not `taken`: the candidates after it, and the
/// checkout's own build output when the working directory `cwd` is a
/// repository root -- a set a package's layout never searches, which is the
/// one #2918's report was shadowed by. Named in the log only: the folder
/// taken stays [`first_folder`]'s, so a distribution's install is never
/// overridden by whichever checkout the shell happens to be in.
fn other_sets(taken: &Path, looked: &[PathBuf], cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut others: Vec<PathBuf> =
        looked.iter().filter(|dir| dir.as_path() != taken && dir.is_dir()).cloned().collect();
    let built = cwd
        .and_then(checkout_build_output)
        .filter(|built| built != taken && !others.contains(built));
    if let Some(built) = built {
        others.push(built);
    }
    others
}

/// A checkout's own `target\shader-replace`, when `cwd` is the repository root
/// (`Cargo.toml` beside it). `build.rs` writes that folder.
fn checkout_build_output(cwd: &Path) -> Option<PathBuf> {
    let built = cwd.join("target").join("shader-replace");
    (cwd.join("Cargo.toml").is_file() && built.is_dir()).then_some(built)
}

fn read(dir: &Path) -> Result<HashMap<(String, &'static str), File>, String> {
    let mut files = HashMap::new();
    let mut refused = 0u64;
    // Profiles can keep the translated game shaders for replacements that
    // are incompatible with their host descriptor layout.
    let native = std::env::var("LARP_NATIVE_SHADERS").unwrap_or_default();
    let native: std::collections::HashSet<_> = native.split_ascii_whitespace().collect();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("the replacement shaders' folder {} cannot be read: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    paths.retain(|path| {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        !name.split_once('.').is_some_and(|(hash, _)| native.contains(hash))
    });
    paths.sort();
    // The names as this pass saw them, for the warning below (no second listing).
    let names = file_names(&paths);
    let (declarations, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "views"));
    let (interfaces, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "interface"));
    for path in paths {
        match load(&path) {
            Ok((key, file)) => {
                if intel_hpg_reserved(&key.0, key.1) {
                    refused += 1;
                    tracing::warn!(
                        file = %path.display(),
                        "shader replacement refused: Intel Xe-HPG-only replacement must live under intel-hpg/; the translation is used"
                    );
                } else {
                    files.insert(key, file);
                }
            }
            Err(why) => {
                refused += 1;
                tracing::warn!(file = %path.display(), "shader replacement refused: {why}; the translation is used");
            }
        }
    }
    for path in declarations {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".views").ok_or_else(|| {
            "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.views".to_owned()
        });
        let declared = declared.and_then(|(hash, stage, _)| {
            let key = (hash, stage);
            if !files.contains_key(&key) {
                return Err(format!(
                    "a declaration of structure views with no usable {}.{}.dxil beside it",
                    key.0, key.1
                ));
            }
            let views = views(&path);
            match views {
                Ok((views, heap)) => {
                    let file = files.get_mut(&key).expect("checked above");
                    file.views = views;
                    file.heap = heap;
                    Ok(())
                }
                Err(why) => {
                    // The container was written to trace these views: without them it is not used.
                    let name = files.remove(&key).map(|f| f.path.display().to_string()).unwrap_or_default();
                    Err(format!("{why}; the replacement {name} beside it is not used"))
                }
            }
        });
        if let Err(why) = declared {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement refused: {why}; the translation is used");
        }
    }
    for path in interfaces {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".interface")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.interface".to_owned())
            .and_then(|(hash, stage, _)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("an interface with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                let interface = read_interface(&path)?;
                files.get_mut(&key).expect("checked above").interface = Some(interface);
                Ok(())
            });
        if let Err(why) = declared {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement interface refused: {why}");
        }
    }
    attach_variants(dir, &mut files, &native, &mut refused);
    REFUSED.fetch_add(refused, Relaxed);
    tracing::info!(
        folder = %dir.display(),
        usable = files.len(),
        with_structure_views = files.values().filter(|f| !f.views.is_empty()).count(),
        with_interface = files.values().filter(|f| f.interface.is_some()).count(),
        refused,
        "shader replacements: folder read"
    );
    if let Some(why) = nothing_usable(files.len(), &names) {
        tracing::warn!(folder = %dir.display(), "shader replacements: {why}");
    }
    Ok(files)
}

fn load_variant(path: &Path, base: &File, label: &str, refused: &mut u64) -> Option<File> {
    if !path.is_file() {
        return None;
    }
    match load(path) {
        Ok((_, mut variant)) => {
            variant.views.clone_from(&base.views);
            variant.interface.clone_from(&base.interface);
            variant.heap = base.heap;
            Some(variant)
        }
        Err(why) => {
            *refused += 1;
            tracing::warn!(file = %path.display(), "{label} shader replacement refused: {why}");
            None
        }
    }
}

fn compact(
    files: HashMap<(String, &'static str), File>,
) -> HashMap<(ReplacementHash, &'static str), File> {
    files
        .into_iter()
        .map(|((hash, stage), file)| {
            let hash =
                ReplacementHash::parse(&hash).expect("key() validated the replacement hash");
            ((hash, stage), file)
        })
        .collect()
}

/// A variant inherits the portable file's interface and structure views.
/// Only installed replacements qualify, so removing one also removes its variant.
/// Standalone files found solely under `intel/` load as `intel_only` so non-Intel
/// hosts keep the translated shader while Intel hosts pick up their `intel/` build
/// (and `intel/heap-2097152/` wide build).
fn attach_variants(
    dir: &Path,
    files: &mut HashMap<(String, &'static str), File>,
    native: &std::collections::HashSet<&str>,
    refused: &mut u64,
) {
    for file in files.values_mut() {
        let fname = file
            .path
            .file_name()
            .expect("loaded from the folder")
            .to_owned();
        file.wide = load_variant(&dir.join("heap-2097152").join(&fname), file, "wide", refused).map(Box::new);
        if let Some(mut od) = load_variant(&dir.join("nvidia-od").join(&fname), file, "-Od", refused) {
            od.wide = load_variant(
                &dir.join("nvidia-od").join("heap-2097152").join(&fname),
                file,
                "-Od wide",
                refused,
            )
            .map(Box::new);
            file.od = Some(Box::new(od));
        }
        if let Some(mut intel) = load_variant(&dir.join("intel").join(&fname), file, "Intel", refused) {
            intel.wide =
                load_variant(&dir.join("intel").join("heap-2097152").join(&fname), file, "Intel wide", refused)
                    .map(Box::new);
            file.intel = Some(Box::new(intel));
        }
    }
    let intel_dir = dir.join("intel");
    if let Ok(entries) = std::fs::read_dir(&intel_dir) {
        let mut intel_paths: Vec<PathBuf> =
            entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        intel_paths.sort();
        for path in intel_paths {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name.split_once('.').is_some_and(|(hash, _)| native.contains(hash)) {
                continue;
            }
            let Some((hash, stage, _)) = key(name, ".dxil") else {
                continue;
            };
            if intel_hpg_reserved(&hash, stage) {
                *refused += 1;
                tracing::warn!(
                    file = %path.display(),
                    "Intel-only shader replacement refused: Intel Xe-HPG-only replacement must live under intel-hpg/; the translation is used"
                );
                continue;
            }
            if files.contains_key(&(hash.clone(), stage)) {
                continue;
            }
            match load(&path) {
                Ok((key, mut file)) => {
                    file.intel_only = true;
                    file.wide = load_variant(
                        &intel_dir.join("heap-2097152").join(name),
                        &file,
                        "Intel wide",
                        refused,
                    )
                    .map(Box::new);
                    files.insert(key, file);
                }
                Err(why) => {
                    *refused += 1;
                    tracing::warn!(file = %path.display(), "Intel-only shader replacement refused: {why}; the translation is used");
                }
            }
        }
    }
    let intel_hpg_dir = dir.join("intel-hpg");
    if let Ok(entries) = std::fs::read_dir(&intel_hpg_dir) {
        let mut hpg_paths: Vec<PathBuf> =
            entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        hpg_paths.sort();
        for path in hpg_paths {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name.split_once('.').is_some_and(|(hash, _)| native.contains(hash)) {
                continue;
            }
            let Some((hash, stage, _)) = key(name, ".dxil") else {
                continue;
            };
            if files.contains_key(&(hash.clone(), stage)) {
                continue;
            }
            match load(&path) {
                Ok((key, mut file)) => {
                    file.intel_hpg_only = true;
                    file.wide = load_variant(
                        &intel_hpg_dir.join("heap-2097152").join(name),
                        &file,
                        "Intel Xe-HPG wide",
                        refused,
                    )
                    .map(Box::new);
                    files.insert(key, file);
                }
                Err(why) => {
                    *refused += 1;
                    tracing::warn!(file = %path.display(), "Intel Xe-HPG shader replacement refused: {why}; the translation is used");
                }
            }
        }
    }
}

/// The file names of `paths` (those that are not valid Unicode left out).
fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().filter_map(|p| p.file_name()?.to_str().map(str::to_owned)).collect()
}

/// Whether `name` is an HLSL source, by its extension in any case.
fn is_hlsl(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case("hlsl"))
}

/// Why a folder that gave no usable replacement deserves a warning: every
/// program then runs as translated, and the ray tracing programs among them
/// (the distant shadow traces, the shadow rays, the VBuffer trace) walk the
/// console's own structures, which nothing builds under host ray tracing, so
/// their effects silently miss (`rt::walks_unbuilt`). The usual cause is
/// naming the HLSL sources (`shaders\replace`) in place of the compiled
/// folder the build writes (`target\shader-replace`). `None` when something
/// is usable.
fn nothing_usable(usable: usize, names: &[String]) -> Option<String> {
    if usable > 0 {
        return None;
    }
    let sources = names.iter().filter(|n| is_hlsl(n)).count();
    Some(if sources > 0 {
        format!(
            "no usable replacement: the folder holds {sources} HLSL sources (.hlsl), not compiled .dxil files; \
             name the compiled folder the build writes (target\\shader-replace, or bin\\shader-replace in the \
             package). Without them ray traced shadows and reflections are missing"
        )
    } else {
        "no usable replacement in the folder: every program runs as translated, and ray traced shadows and \
         reflections are missing (LARP_SHADER_REPLACE=0 is the way to run without them on purpose)"
            .to_owned()
    })
}

#[cfg(test)]
#[test]
fn a_folder_of_sources_or_of_nothing_is_warned_about_and_a_usable_one_is_not() {
    let names = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let sources = names(&["002e93a6cc2aa355.compute.hlsl", "002e93a6cc2aa355.compute.views"]);
    assert!(nothing_usable(0, &sources).is_some_and(|w| w.contains("1 HLSL sources") && w.contains("target\\shader-replace")));
    assert!(nothing_usable(0, &names(&[])).is_some_and(|w| w.contains("no usable replacement in the folder")));
    assert_eq!(nothing_usable(85, &sources), None);
    // Any case of the extension.
    assert!(nothing_usable(0, &names(&["002E93A6CC2AA355.COMPUTE.HLSL"])).is_some_and(|w| w.contains("1 HLSL sources")));
}

#[cfg(test)]
#[test]
fn a_folder_of_hlsl_sources_reads_as_nothing_usable_and_its_names_give_the_hint() {
    let dir = std::env::temp_dir().join(format!("larp-shader-replace-sources-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["002e93a6cc2aa355.compute.hlsl", "02737aba304c298a.compute.HLSL", "002e93a6cc2aa355.compute.views"] {
        std::fs::write(dir.join(name), b"// source, not a container").unwrap();
    }
    let files = read(&dir).expect("a readable folder");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
    paths.sort();
    let warning = nothing_usable(files.len(), &file_names(&paths));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(files.is_empty());
    assert!(warning.is_some_and(|w| w.contains("2 HLSL sources") && w.contains("target\\shader-replace")));
}

/// The (hash, stage name, stage) a file of the folder is for, by its name:
/// `<16 lower-case hex digits>.<stage><suffix>`.
fn key(name: &str, suffix: &str) -> Option<(String, &'static str, ShaderKind)> {
    name.strip_suffix(suffix)
        .and_then(|stem| stem.split_once('.'))
        .filter(|(hash, _)| ReplacementHash::parse(hash).is_some())
        .and_then(|(hash, stage)| STAGES.iter().find(|s| s.0 == stage).map(|s| (hash.to_owned(), s.0, s.1)))
}

/// The structure views a `.views` file declares: one per line, `<k> <root
/// parameter> <dword>` (decimal; `#` begins a comment), `k` below
/// `RTAS_VIEWS` and each at most once, the dword a multiple of 8 (a view
/// descriptor is 32 bytes), optionally followed by the word `positions`
/// ([`View`]); and a line `heap` for a replacement that also picks
/// structures from the view heap. Whether it has that line.
fn views(path: &Path) -> Result<(Vec<View>, bool), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    let mut views: Vec<View> = Vec::new();
    let mut heap = false;
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line == "heap" {
            heap = true;
            continue;
        }
        let bad =
            |what: &str| format!("line {}: {what} (a line is `<k> <root parameter> <dword>` [positions])", n + 1);
        let mut words: Vec<&str> = line.split_whitespace().collect();
        let positions = words.len() == 4 && words[3] == "positions";
        if positions {
            words.pop();
        }
        let words: Vec<u32> = words
            .into_iter()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| bad("not three decimal numbers"))?;
        let &[k, slot, dword] = words.as_slice() else {
            return Err(bad("not three numbers"));
        };
        if k >= u32::from(RTAS_VIEWS) {
            return Err(bad(&format!("structure view {k}: there are {RTAS_VIEWS} (t{SLOT_RTAS}..)")));
        }
        let slot = u8::try_from(slot).map_err(|_| bad(&format!("root parameter {slot}")))?;
        if dword % 8 != 0 {
            return Err(bad(&format!("dword {dword} is not the start of a descriptor (a multiple of 8)")));
        }
        if views.iter().any(|v| u32::from(v.k) == k) {
            return Err(bad(&format!("structure view {k} declared twice")));
        }
        views.push(View { k: k as u8, slot, dword, positions });
    }
    if views.is_empty() {
        return Err("it declares no structure view".to_owned());
    }
    Ok((views, heap))
}

/// What an `.interface` file declares ([`Interface`]).
fn read_interface(path: &Path) -> Result<Interface, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    let mut f = Interface::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| format!("line {}: {what}", n + 1);
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["user", index, "group-base"] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                if f.group_base.replace(index).is_some() {
                    return Err(bad("the group base declared twice"));
                }
            }
            ["strides"] => f.strides = true,
            ["sampler", at, w @ ..] if (4..=5).contains(&w.len()) => {
                let at: usize = at.parse().map_err(|_| bad("not a decimal sampler number"))?;
                if at != f.samplers.len() {
                    return Err(bad(&format!("sampler {at} where s{} comes next", f.samplers.len())));
                }
                let compare = match w.get(4) {
                    None => false,
                    Some(&"compare") => true,
                    Some(_) => return Err(bad("the word after the sampler's four is not `compare`")),
                };
                let mut words = [0u32; 4];
                for (k, word) in w[..4].iter().enumerate() {
                    words[k] = u32::from_str_radix(word.trim_start_matches("0x"), 16)
                        .map_err(|_| bad("a sampler word that is not hex"))?;
                }
                f.samplers.push((words, compare));
            }
            _ => {
                return Err(bad(
                    "not `user <index> group-base`, `strides` or `sampler <n> <four hex words> [compare]`",
                ));
            }
        }
    }
    Ok(f)
}

/// A file of the folder: its key (hash, stage) and contents, or why it is
/// refused.
fn load(path: &Path) -> Result<((String, &'static str), File), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let Some((hash, stage, kind)) = key(name, ".dxil") else {
        return Err(
            "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.dxil (or .views, a declaration)".to_owned()
        );
    };
    let mut bytes = std::fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    let c = Container::parse(&bytes).map_err(|e| format!("its container does not parse ({e})"))?;
    if c.size != bytes.len() {
        return Err(format!("{} bytes, its container {}", bytes.len(), c.size));
    }
    let part = c.part(FourCC::DXIL).ok_or("a container without a DXIL part")?;
    let program = DxilProgram::parse(part.data).map_err(|e| format!("its DXIL part does not parse: {e}"))?;
    if program.kind != kind {
        return Err(format!("a {:?} program, named {stage}", program.kind));
    }
    if c.part(FourCC::RTS0).is_some() {
        return Err("it has a root signature of its own (RTS0); the host's is made from the translation".to_owned());
    }
    let bindings = bindings(&c)?;
    let digest = larp_shader::emit::container_digest(&bytes);
    let digest_set = bytes[4..20] != digest;
    if digest_set {
        bytes[4..20].copy_from_slice(&digest);
    }
    let file = File {
        path: path.to_owned(),
        bytes,
        digest_set,
        bindings,
        views: Vec::new(),
        heap: false,
        interface: None,
        wide: None,
        od: None,
        intel: None,
        intel_only: false,
        intel_hpg_only: false,
    };
    Ok(((hash, stage), file))
}

/// The resources a container binds by register (`PSV0`: the runtime
/// info's size and the info, the resource count, the record size, the
/// records, each starting type, space, lower and upper register, from
/// version 1 (24-byte records) then the resource kind and flags).
fn bindings(c: &Container) -> Result<Vec<Binding>, String> {
    let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part: its bindings cannot be checked")?.data;
    let word = |at: usize| {
        psv.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| "a PSV0 part cut short".to_owned())
    };
    let info = word(0)? as usize;
    let count = word(4 + info)? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = word(8 + info)? as usize;
    if stride < 16 {
        return Err(format!("PSV0 resource records of {stride} bytes"));
    }
    (0..count)
        .map(|i| {
            let at = 12 + info + i * stride;
            Ok(Binding {
                kind: word(at)?,
                space: word(at + 4)?,
                lower: word(at + 8)?,
                upper: word(at + 12)?,
                structure: stride >= 24 && word(at + 16)? == KIND_STRUCTURE,
            })
        })
        .collect()
}

/// Auto-declares the layer's view-heap stride table SRV (`t<SLOT_STRIDES> space1`)
/// when a replacement binds it without the base translation having done so.
fn auto_declare_strides(host: &mut HostShader, bindings: &[Binding]) -> bool {
    let wants = bindings.iter().any(|b| {
        b.kind == 4
            && !b.structure
            && b.space == ROOT_CBV_SPACE
            && b.lower <= u32::from(SLOT_STRIDES)
            && u32::from(SLOT_STRIDES) <= b.upper
    });
    if wants && !host.root_srvs.contains(&SLOT_STRIDES) {
        host.root_srvs.push(SLOT_STRIDES);
        return true;
    }
    false
}

/// Whether the host's root signature declares register `register` of
/// binding `b`'s kind for a stage translated as `host`
/// (`pipeline::host::HostPipeline::new`): user data as root constants at
/// `b0 space0`, root views at `b/t/u<root parameter> space1` (SRVs and UAVs
/// are raw views or, the layer's own, root descriptors), immediate samplers
/// at `s<n> space0`. A structure binds only at a host structure's slot
/// (`t<SLOT_RTAS + k>`), and nothing else does.
fn declared(host: &HostShader, b: &Binding, register: u32) -> bool {
    let root = |slots: &[u8]| b.space == ROOT_CBV_SPACE && u8::try_from(register).is_ok_and(|r| slots.contains(&r));
    match b.kind {
        2 => {
            (b.space == USER_DATA_SPACE && register == 0 && host.user_data_dwords() > 0) || root(&host.root_cbvs)
        }
        4 => root(&host.root_srvs) && u8::try_from(register).is_ok_and(is_rtas_slot) == b.structure,
        7 => root(&host.root_uavs),
        1 => b.space == SAMPLER_SPACE && (register as usize) < host.static_samplers.len(),
        _ => false,
    }
}

/// What the host declares for a stage translated as `host`, for the log.
fn interface(host: &HostShader) -> String {
    let slots = |s: &[u8]| s.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let user = host
        .user_data
        .iter()
        .map(|u| format!("{}:{}/{:?}/{}", u.index, u.slot, u.root, u.dword))
        .collect::<Vec<_>>()
        .join(" ");
    let (structures, raw): (Vec<u8>, Vec<u8>) = host.root_srvs.iter().partition(|&&s| is_rtas_slot(s));
    format!(
        "user data b0 space0 {} dwords [dword:root parameter/type/dword {user}]; root CBVs b space1 [{}]; raw SRVs t \
         space1 [{}]; structures t space1 [{}]; raw UAVs u space1 [{}]; immediate samplers s0..s{} space0",
        host.user_data_dwords(),
        slots(&host.root_cbvs),
        slots(&raw),
        slots(&structures),
        slots(&host.root_uavs),
        host.static_samplers.len() as i64 - 1,
    )
}

/// The declared structure views, for the log: `t<slot>=<root parameter>/<dword>`, and
/// `+positions` for one declared with them.
fn views_text(views: &[View]) -> String {
    if views.is_empty() {
        return "none declared".to_owned();
    }
    let positions = |v: &View| {
        if v.positions {
            format!("+positions(u{},u{})", crate::rt::SLOT_INSTANCES + v.k, crate::rt::SLOT_POOL)
        } else {
            String::new()
        }
    };
    views
        .iter()
        .map(|v| format!("t{}={}/{}{}", SLOT_RTAS + v.k, v.slot, v.dword, positions(v)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a container binds the positions' pool (`u<SLOT_POOL> space1`).
fn reads_positions(file: &File) -> bool {
    file.bindings.iter().any(|b| {
        b.kind == 7 && b.space == ROOT_CBV_SPACE && (b.lower..=b.upper).contains(&u32::from(crate::rt::SLOT_POOL))
    })
}

/// vkd3d-proton's hash of a shader (`vkd3d_shader_hash`, FNV-1 over the
/// bytes): the name of its dumps (`VKD3D_SHADER_DUMP_PATH`).
fn fnv1(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| h.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(b))
}

/// `host` with the structure views `views` declared as the translation of a
/// substituted walk declares them (`emit::sites`): root SRV `SLOT_RTAS + k`,
/// and a user-data dword of kind `USER_RTAS + k` naming the view's table and
/// dword, at the first dword after the translation's last (so the root
/// constants, `user_data_dwords`, cover it). A view the translation already
/// declares must be declared at the same place; why not otherwise.
fn with_views(host: &HostShader, views: &[View]) -> Result<HostShader, String> {
    let mut with = host.clone();
    for v in views {
        let root = RootType::Other(USER_RTAS + u32::from(v.k));
        if let Some(u) = host.user_data.iter().find(|u| u.root == root) {
            if (u.slot, u.dword) != (v.slot, v.dword) {
                return Err(format!(
                    "it declares structure view {} at root parameter {} dword {}, the translation at root parameter {} \
                     dword {}",
                    v.k, v.slot, v.dword, u.slot, u.dword
                ));
            }
        } else {
            let index = with.user_data.iter().map(|u| u.index + 1).max().unwrap_or(0);
            with.user_data.push(UserData { index, slot: v.slot, root, dword: v.dword });
        }
        let slot = SLOT_RTAS + v.k;
        if !with.root_srvs.contains(&slot) {
            with.root_srvs.push(slot);
        }
        if v.positions {
            for slot in [crate::rt::SLOT_INSTANCES + v.k, crate::rt::SLOT_POOL, SLOT_RT_COUNTS] {
                if !with.root_uavs.contains(&slot) {
                    with.root_uavs.push(slot);
                }
            }
        }
    }
    Ok(with)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NvidiaShadowPolicy {
    UseO3,
    UseOd,
    SkipByOverride,
    SkipMissingOd,
}

// Upstream #5603: the structured -O3 shader is ~41 KB. Legacy flat packs
// (~173 KB) can exhaust Blackwell's compiler (#249) and still need -Od.
const STRUCTURED_O3_MAX_BYTES: usize = 80_000;

/// Selects how `191ecaed66eea3b1` (`CS_ShadowRenderTiledCascades`) is loaded:
/// - Blackwell on >= 616.00 takes compact -O3 directly, otherwise -Od or skip.
/// - Ada/Ampere/Turing (`#1201`) keep the `-O3` replacement so blocky shadows do not regress.
/// - `LARP_NVIDIA_SHADOW_REPLACE` overrides: `1`/`o3`/`on`, `od`, or `0`/`off`/`skip`.
fn nvidia_shadow_policy(
    hash: &str,
    stage: &str,
    env_override: Option<&str>,
    driver_version: Option<u32>,
    is_blackwell: bool,
    has_od: bool,
    o3_bytes: usize,
) -> NvidiaShadowPolicy {
    if stage != "compute" || hash != "191ecaed66eea3b1" {
        return NvidiaShadowPolicy::UseO3;
    }
    match env_override.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "o3" | "on") => return NvidiaShadowPolicy::UseO3,
        Some("od") => {
            return if has_od {
                NvidiaShadowPolicy::UseOd
            } else {
                NvidiaShadowPolicy::UseO3
            };
        }
        Some("0" | "off" | "skip") => return NvidiaShadowPolicy::SkipByOverride,
        _ => {}
    }
    if is_blackwell && driver_version.is_some_and(|v| v >= 61600) && o3_bytes > STRUCTURED_O3_MAX_BYTES {
        return if has_od {
            NvidiaShadowPolicy::UseOd
        } else {
            NvidiaShadowPolicy::SkipMissingOd
        };
    }
    NvidiaShadowPolicy::UseO3
}

/// Reads NVIDIA driver/Blackwell metadata only if the host D3D12 device is
/// already initialized. Offline `larp translate` runs without a host device and
/// must not lazily initialize D3D12 here, because host creation mutates the
/// process-wide `HOST_MAX_WAVE` mid-run (#3238).
fn initialized_nvidia_shadow_info<T>(
    cell: &std::sync::OnceLock<Option<T>>,
    inspect: impl FnOnce(&T) -> (Option<u32>, bool),
) -> (Option<u32>, bool) {
    match crate::host::initialized(cell) {
        Some(host) => inspect(host),
        None => (None, false),
    }
}

// BLAKE3 of the validated, stripped cs_6_6 containers, portable then
// wide. A different build must pass the hardware oracle before adding
// its identity here. A filename or a sidecar alone grants no exception.
const MATMUL: [(&str, [&str; 2]); 4] = [
    ("e4576c6eca0f8ce3", [
        "00b08c654b4a7079e08a5e711975d157fd4cd18f339aabbf85d494b9da72b420",
        "27ef9e7c98bf5d1026423e62defbc1867bd6ddb80c4b7017b42342ac7c8cecc3",
    ]),
    ("0709e8356abd9082", [
        "292b4035e9245bd6bd269719c93669794dd804365a2ed45ab4f04bbc6cc794cd",
        "f686a020b6b310d11b8f2532fe47440d16ba6ae63b9132b991b15b9bd9e5ab99",
    ]),
    ("f8425d3c03df62a0", [
        "8d3c30cba30670dd5f1390a92b05e9c5841fa492d82106a10289d0f3a5cfd498",
        "0ece46c8ab6213932eae5a8f1fda9cc4b23466aeb51fda9cb54c450fc63d54e2",
    ]),
    ("7de0f9db96ddd295", [
        "0baad2a1cf5e318687ca9df2e17608b61784e7dde8cb3b1453a194ee807d3160",
        "21213cb3d8ef4f8f9ff1e9840bbdce928b295cd33c9b77c4685a93882a031eda",
    ]),
];

fn matmul_format(hash: &str) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
    use windows::Win32::Graphics::Dxgi::Common::*;
    if hash == MATMUL[0].0 { DXGI_FORMAT_R16_UINT } else { DXGI_FORMAT_R16G16B16A16_UINT }
}

fn typed_matmul_supported(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device, hash: &str) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: matmul_format(hash), ..Default::default() };
    // SAFETY: the query writes only to the live format support structure.
    unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            size_of_val(&support) as u32,
        ).is_ok()
            && support.Support1.contains(D3D12_FORMAT_SUPPORT1_BUFFER | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW)
            && support.Support2.contains(D3D12_FORMAT_SUPPORT2_UAV_TYPED_LOAD | D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE)
    }
}

// Work on the prospective host only. Declining must leave the translation intact.
fn replacement_halves<'a>(
    host: &mut HostShader,
    hash: &str,
    stage: &str,
    digest: impl FnOnce() -> &'a str,
    wide: bool,
    no_sidecars: bool,
    supported: impl FnOnce() -> bool,
) -> Result<(), &'static str> {
    if let Some((_, builds)) = MATMUL.iter().find(|(guest, _)| *guest == hash) {
        if stage != "compute" || host.stage != HwStage::Cs || !no_sidecars
            || builds[usize::from(wide)] != digest()
            || !host.user_data.iter().any(|u| u.index == 4 && u.slot == 0 && u.root == RootType::Table && u.dword == 0)
            || !host.root_srvs.contains(&252)
            || host.half_views != [(0, 0), (0, 8), (0, 16)]
        {
            return Err("unverified MatMul variant or binding contract");
        }
        if !supported() {
            return Err("native 16-bit operations or typed UAV access unavailable");
        }
    } else {
        host.half_views.clear();
    }
    host.half_accesses = 0;
    Ok(())
}

#[cfg(test)]
fn matmul_host() -> HostShader {
    HostShader {
        stage: HwStage::Cs,
        dxil: vec![],
        user_data: vec![UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 }],
        root_srvs: vec![252],
        root_cbvs: vec![],
        root_uavs: vec![],
        root_indexed_views: vec![],
        samplers: vec![],
        static_samplers: vec![],
        half_views: vec![(0, 0), (0, 8), (0, 16)],
        half_accesses: 16,
        lds_meetings: [9, 15],
        constant_reads: vec![(0, 24, 32, 0)],
        slot_views: vec![(0, 0), (0, 1), (0, 2)],
    }
}

#[test]
fn only_audited_matmul_keeps_unsigned_twins() {
    for (hash, builds) in MATMUL {
        for wide in [false, true] {
            let mut host = matmul_host();
            let digest = builds[usize::from(wide)];
            replacement_halves(&mut host, hash, "compute", || digest, wide, true, || true).unwrap();
            assert_eq!(host.half_views, matmul_host().half_views);
            assert_eq!(host.half_accesses, 0);
        }
    }
    let mut other = matmul_host();
    replacement_halves(&mut other, "0000000000000000", "compute", || unreachable!(), false, true, || unreachable!()).unwrap();
    assert!(other.half_views.is_empty());
    assert_eq!(other.half_accesses, 0);
}

#[test]
fn mismatched_matmul_keeps_translation() {
    let (hash, [digest, wide]) = MATMUL[0];
    let reject = |mut host: HostShader, stage: &str, id: &str, clean, supported| {
        let places = host.half_views.clone();
        assert!(replacement_halves(&mut host, hash, stage, || id, false, clean, || supported).is_err());
        assert_eq!(host.half_views, places);
        assert_eq!(host.half_accesses, 16);
    };
    reject(matmul_host(), "pixel", digest, true, true);
    reject(matmul_host(), "compute", digest, true, false);
    reject(matmul_host(), "compute", digest, false, true);
    for bad in ["custom", wide, MATMUL[1].1[0]] {
        reject(matmul_host(), "compute", bad, true, true);
    }
    let mutations: [fn(&mut HostShader); 9] = [
        |h| h.stage = HwStage::Ps,
        |h| h.user_data[0].index = 3,
        |h| h.user_data[0].slot = 1,
        |h| h.user_data[0].root = RootType::Constants,
        |h| h.user_data[0].dword = 1,
        |h| h.root_srvs.clear(),
        |h| h.half_views.clear(),
        |h| h.half_views.push((0, 24)),
        |h| h.half_views.swap(1, 2),
    ];
    for change in mutations {
        let mut host = matmul_host();
        change(&mut host);
        reject(host, "compute", digest, true, true);
    }
}

#[test]
fn added_v06_replacements_and_untouched_matmul_identities() {
    // Untouched Strike 1 MatMul trio digests remain byte-identical.
    assert_eq!(MATMUL[0].0, "e4576c6eca0f8ce3");
    assert_eq!(
        MATMUL[0].1,
        [
            "00b08c654b4a7079e08a5e711975d157fd4cd18f339aabbf85d494b9da72b420",
            "27ef9e7c98bf5d1026423e62defbc1867bd6ddb80c4b7017b42342ac7c8cecc3",
        ]
    );
    assert_eq!(MATMUL[1].0, "0709e8356abd9082");
    assert_eq!(
        MATMUL[1].1,
        [
            "292b4035e9245bd6bd269719c93669794dd804365a2ed45ab4f04bbc6cc794cd",
            "f686a020b6b310d11b8f2532fe47440d16ba6ae63b9132b991b15b9bd9e5ab99",
        ]
    );
    assert_eq!(MATMUL[2].0, "f8425d3c03df62a0");
    assert_eq!(
        MATMUL[2].1,
        [
            "8d3c30cba30670dd5f1390a92b05e9c5841fa492d82106a10289d0f3a5cfd498",
            "0ece46c8ab6213932eae5a8f1fda9cc4b23466aeb51fda9cb54c450fc63d54e2",
        ]
    );
    // 7de0f9db96ddd295 accepts only its audited portable/wide digests.
    let (gemv_hash, [gemv_portable, gemv_wide]) = MATMUL[3];
    assert_eq!(gemv_hash, "7de0f9db96ddd295");
    for (wide, digest) in [(false, gemv_portable), (true, gemv_wide)] {
        let mut host = matmul_host();
        replacement_halves(&mut host, gemv_hash, "compute", || digest, wide, true, || true).unwrap();
        assert_eq!(host.half_views, matmul_host().half_views);
        assert_eq!(host.half_accesses, 0);
    }
    let mut bad = matmul_host();
    assert!(replacement_halves(&mut bad, gemv_hash, "compute", || gemv_wide, false, true, || true).is_err());
    assert_eq!(bad.half_accesses, 16);
    // 0c028454b58543f0 is a pure float/uint shadow clear shader (no unsigned half-view twins).
    let mut shadow = matmul_host();
    replacement_halves(&mut shadow, "0c028454b58543f0", "compute", || unreachable!(), false, true, || unreachable!()).unwrap();
    assert!(shadow.half_views.is_empty());
    // Sources for both new replacements exist in shaders/replace/.
    let replace_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
    assert!(replace_dir.join("0c028454b58543f0.compute.hlsl").is_file());
    assert!(replace_dir.join("7de0f9db96ddd295.compute.hlsl").is_file());
}

#[cfg(test)]
mod matmul_parity;

/// The wave lanes a DXIL container declares, as `PSV0`'s runtime info has them
/// (minimum and maximum expected wave lane count, bytes 16..24 of the info):
/// both the `[WaveSize]` of a compute program that declares one, `(0, 0)` for
/// one that declares none. `None` for a container without that info.
pub(crate) fn wave_lanes(dxil: &[u8]) -> Option<(u32, u32)> {
    let c = Container::parse(dxil).ok()?;
    let psv = c.part(FourCC::PSV0)?.data;
    let word = |at: usize| psv.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    let info = word(0)? as usize;
    if info < 24 {
        return None;
    }
    Some((word(4 + 16)?, word(4 + 20)?))
}

/// Refuses a compute shader replacement whose declared `[WaveSize]` (`PSV0`
/// `(min, max)`) has no overlap with the host adapter's supported
/// `(WaveLaneCountMin, WaveLaneCountMax)` range (e.g. `[WaveSize(16)]` on
/// NVIDIA `32..=32` or AMD `32..=64`), declares a reversed range, or whose
/// host range is unknown (fail-closed per Astra soundness gate).
fn wave_range_refusal(stage: &str, declared: Option<(u32, u32)>, host: Option<(u32, u32)>) -> Option<String> {
    if stage != "compute" {
        return None;
    }
    let (dmin, dmax) = declared?;
    if dmin == 0 && (dmax == 0 || dmax == u32::MAX) {
        return None;
    }
    if dmin != 0 && dmax != 0 && dmin > dmax {
        return Some(format!(
            "it declares an invalid reversed wave lane range ({dmin}..={dmax})"
        ));
    }
    let Some((hmin, hmax)) = host.filter(|&(lo, hi)| lo != 0 && hi >= lo) else {
        return Some(format!(
            "it declares wave lanes ({dmin}..={dmax}), but host supported wave range is unknown"
        ));
    };
    let supported = match (dmin, dmax) {
        (lo, 0) => lo <= hmax,
        (0, hi) => hi >= hmin,
        (lo, hi) => lo <= hmax && hi >= hmin,
    };
    (!supported).then(|| {
        format!("it declares wave lanes ({dmin}..={dmax}), outside host supported range ({hmin}..={hmax})")
    })
}

/// Refuses a compute shader replacement whose `PSV0` runtime info declares a
/// non-compute shader stage (`psv_stage != 5`).
fn compute_psv_stage_refusal(stage: &str, dxil: &[u8]) -> Option<String> {
    if stage != "compute" {
        return None;
    }
    let meta = compute_dxil_meta(dxil)?;
    match meta.psv_stage {
        Some(s) if s != 5 => Some(format!(
            "compute replacement declares non-compute PSV0 shader stage {s} (expected 5)"
        )),
        _ => None,
    }
}

/// Exact parsed hash for `CS_TraceShadowRays_Full` (`07c93bfb77fecebb`), whose
/// two-wave `larc_tile_vote[2]` / `larc_tile_part[2][7]` cross-wave reductions
/// require `[WaveSize(32)]` on a 64-thread workgroup (`[numthreads(64, 1, 1)]`).
const FULL_SHADOWSUM_COMPUTE_HASH: ReplacementHash = ReplacementHash(0x07c9_3bfb_77fe_cebb);

/// Refuses the `07c93bfb77fecebb` compute replacement unless `PSV0` metadata
/// proves `cs_6_6+`, compute stage 5, exact `[WaveSize(32)]` (`(32, 32)`), and
/// `[numthreads(64, 1, 1)]`, and the host wave-lane range supports 32-lane
/// waves (refusing Wave64-only hosts, Wave16-only hosts, unknown host wave
/// ranges, and missing/unpinned/incompatible `PSV0` wave-size metadata).
fn full_shadowsum_wave32_refusal(
    hash: &str,
    stage: &str,
    dxil: &[u8],
    host: Option<(u32, u32)>,
) -> Option<String> {
    if stage != "compute" || ReplacementHash::parse(hash) != Some(FULL_SHADOWSUM_COMPUTE_HASH) {
        return None;
    }
    let Some(meta) = compute_dxil_meta(dxil) else {
        return Some(
            "07c93bfb77fecebb requires parseable compute DXIL with PSV0 [WaveSize(32)] metadata"
                .to_owned(),
        );
    };
    let (sm_maj, sm_min) = meta.shader_model;
    if sm_maj < 6 || (sm_maj == 6 && sm_min < 6) {
        return Some(format!(
            "07c93bfb77fecebb requires cs_6_6+ for [WaveSize(32)], got cs_{sm_maj}_{sm_min}"
        ));
    }
    if meta.psv_stage != Some(5) {
        return Some(format!(
            "07c93bfb77fecebb requires PSV0 compute stage 5, got {:?}",
            meta.psv_stage
        ));
    }
    if meta.wave_lanes != Some((32, 32)) {
        return Some(format!(
            "07c93bfb77fecebb requires exact PSV0 [WaveSize(32)] ((32, 32)), got {:?}",
            meta.wave_lanes
        ));
    }
    if meta.numthreads != Some((64, 1, 1)) {
        return Some(format!(
            "07c93bfb77fecebb requires PSV0 numthreads (64, 1, 1), got {:?}",
            meta.numthreads
        ));
    }
    let Some((hmin, hmax)) = host.filter(|&(lo, hi)| lo != 0 && hi >= lo) else {
        return Some(
            "07c93bfb77fecebb requires Wave32, but host supported wave range is unknown".to_owned(),
        );
    };
    if hmin > 32 || hmax < 32 {
        return Some(format!(
            "07c93bfb77fecebb requires Wave32, unsupported by host wave range ({hmin}..={hmax})"
        ));
    }
    None
}

/// Exact parsed compute-only policy hashes for Gather_Classified_7 (`GC_7`)
/// and loose Gather_Classified_3 (`GC_3`, see `indirect.rs`).
const GC7_COMPUTE_HASH: ReplacementHash = ReplacementHash(0x90f6_6a7c_e8cd_6085);
const GC3_COMPUTE_HASH: ReplacementHash = ReplacementHash(0x915e_d81e_a580_a276);

/// Authenticated per-heap BLAKE3 digests `(wide_heap, blake3_hex)` for reviewed
/// B580 `GC_7` (`90f66a7ce8cd6085`) compute replacements, verified against
/// freshly compiled DXC SM 6.6 `WaveSize(32)` `(8, 4, 1)` artifacts.
const GC7_APPROVED_DIGESTS: &[(bool, &str)] = &[
    (false, "93bae44c1ac472d32e7e6161321e5944775ac1702df00d8f3b4799cd1490cd3e"),
    (true, "001ea87817cede0518611facbf61c0da84f6185499339147a8b0ab7ca5d803fe"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComputePolicy {
    Allow,
    RefuseLooseGc3,
    Gc7Strict,
}

fn compute_policy(hash: &str, stage: &str) -> ComputePolicy {
    if stage != "compute" {
        return ComputePolicy::Allow;
    }
    match ReplacementHash::parse(hash) {
        Some(GC3_COMPUTE_HASH) => ComputePolicy::RefuseLooseGc3,
        Some(GC7_COMPUTE_HASH) => ComputePolicy::Gc7Strict,
        _ => ComputePolicy::Allow,
    }
}

pub(crate) fn is_gc7_compute(hash: &str, stage: &str) -> bool {
    compute_policy(hash, stage) == ComputePolicy::Gc7Strict
}

fn refuse_without_translation_policy(hash: &str, stage: &str) -> Option<&'static str> {
    match compute_policy(hash, stage) {
        ComputePolicy::RefuseLooseGc3 => {
            Some("loose GC_3 (915ed81ea580a276) compute replacement is refused")
        }
        ComputePolicy::Gc7Strict => {
            Some("GC_7 (90f66a7ce8cd6085) compute replacement is refused without translation")
        }
        ComputePolicy::Allow => None,
    }
}

/// Parsed DXIL + PSV0 compute metadata for strict replacement verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ComputeDxilMeta {
    pub shader_model: (u8, u8),
    pub wave_lanes: Option<(u32, u32)>,
    pub numthreads: Option<(u32, u32, u32)>,
    pub psv_stage: Option<u8>,
}

pub(crate) fn compute_dxil_meta(dxil: &[u8]) -> Option<ComputeDxilMeta> {
    let c = Container::parse(dxil).ok()?;
    let dxil_part = c.part(FourCC::DXIL)?;
    let prog = DxilProgram::parse(dxil_part.data).ok()?;
    if prog.kind != ShaderKind::Compute {
        return None;
    }
    let wave = wave_lanes(dxil);
    let (numthreads, psv_stage) = c
        .part(FourCC::PSV0)
        .and_then(|p| {
            let psv = p.data;
            let word = |at: usize| {
                psv.get(at..at + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            };
            let info = word(0)? as usize;
            if psv.len() < 4 + info {
                return None;
            }
            let stage = (info >= 25).then(|| psv[4 + 24]);
            let threads = if info >= 48 {
                Some((word(4 + 36)?, word(4 + 40)?, word(4 + 44)?))
            } else {
                None
            };
            Some((threads, stage))
        })
        .unwrap_or((None, None));
    Some(ComputeDxilMeta {
        shader_model: prog.shader_model,
        wave_lanes: wave,
        numthreads,
        psv_stage,
    })
}

/// Verifies the pre-mutation original translated `HostShader` satisfies the
/// `gather_classified_xe2.hlsli` binding contract (`b0` >= 8 dwords with tables
/// at 4/5 and group base at 7, `t252`/`t253` space1, `s0..=6` non-comparison
/// samplers + comparison sampler `s7`).
fn gc7_interface_valid(host: &HostShader) -> Result<(), String> {
    if host.stage != HwStage::Cs {
        return Err(format!("GC_7 expected compute stage, got {:?}", host.stage));
    }
    if host.user_data_dwords() < 8 {
        return Err(format!(
            "GC_7 requires >= 8 b0 user-data dwords, got {}",
            host.user_data_dwords()
        ));
    }
    let has_table = |idx: u32| {
        host.user_data
            .iter()
            .any(|u| u.index == idx && u.root == RootType::Table)
    };
    if !has_table(4) || !has_table(5) {
        return Err("GC_7 requires descriptor table user-data dwords at indices 4 and 5".to_owned());
    }
    if !host
        .user_data
        .iter()
        .any(|u| u.index == 7 && u.root == RootType::Other(USER_GROUP_BASE))
    {
        return Err("GC_7 requires USER_GROUP_BASE user-data dword at index 7".to_owned());
    }
    if !host.root_srvs.contains(&SLOT_TABLES) || !host.root_srvs.contains(&SLOT_SHIFTS) {
        return Err("GC_7 requires root SRVs t252 (SLOT_TABLES) and t253 (SLOT_SHIFTS)".to_owned());
    }
    if host.static_samplers.len() < 8 {
        return Err(format!(
            "GC_7 requires >= 8 static samplers (s0..=6 + comparison s7), got {}",
            host.static_samplers.len()
        ));
    }
    for (idx, s) in host.static_samplers[..7].iter().enumerate() {
        if (s.filter & 0x80) != 0 {
            return Err(format!("GC_7 static sampler s{idx} must not be a comparison sampler"));
        }
    }
    if (host.static_samplers[7].filter & 0x80) == 0 {
        return Err("GC_7 static sampler s7 must be a comparison sampler".to_owned());
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Gc7Decision {
    Allow,
    SkipIneligibleHost,
    Refuse(String),
}

fn gc7_evaluate(
    caps_ok: bool,
    wide_heap: bool,
    approved: &[(bool, &str)],
    file_bytes: &[u8],
    clean_file: bool,
    host: &HostShader,
) -> Gc7Decision {
    if !caps_ok {
        return Gc7Decision::SkipIneligibleHost;
    }
    match gc7_verify_candidate(true, wide_heap, approved, file_bytes, clean_file, host) {
        Ok(()) => Gc7Decision::Allow,
        Err(why) => Gc7Decision::Refuse(why),
    }
}

/// Full fail-closed eligibility gate for `GC_7` (`90f66a7ce8cd6085`), evaluated
/// on the final selected DXIL bytes and original `HostShader` BEFORE any mutation.
fn gc7_verify_candidate(
    caps_ok: bool,
    wide_heap: bool,
    approved: &[(bool, &str)],
    file_bytes: &[u8],
    clean_file: bool,
    host: &HostShader,
) -> Result<(), String> {
    if !caps_ok {
        return Err("host does not meet strict B580 (8086:e20b, SM 6.6, WaveOps, Wave32) GC_7 gate".to_owned());
    }
    if !clean_file {
        return Err("GC_7 file is unvalidated (digest_set) or has unexpected sidecar metadata".to_owned());
    }
    let digest = blake3::hash(file_bytes).to_hex();
    if !approved
        .iter()
        .any(|&(w, hex)| w == wide_heap && hex == digest.as_str())
    {
        return Err(format!(
            "GC_7 digest {} is not approved for active heap (wide={wide_heap})",
            &digest[..16]
        ));
    }
    let meta = compute_dxil_meta(file_bytes)
        .ok_or_else(|| "GC_7 DXIL container failed compute metadata parse".to_owned())?;
    let (sm_maj, sm_min) = meta.shader_model;
    if sm_maj < 6 || (sm_maj == 6 && sm_min < 6) {
        return Err(format!("GC_7 requires cs_6_6+, got cs_{sm_maj}_{sm_min}"));
    }
    if meta.psv_stage != Some(5) {
        return Err(format!("GC_7 requires PSV0 compute stage 5, got {:?}", meta.psv_stage));
    }
    if meta.wave_lanes != Some((32, 32)) {
        return Err(format!(
            "GC_7 requires exact pinned wave_lanes (32, 32), got {:?}",
            meta.wave_lanes
        ));
    }
    if meta.numthreads != Some((8, 4, 1)) {
        return Err(format!(
            "GC_7 requires numthreads (8, 4, 1), got {:?}",
            meta.numthreads
        ));
    }
    gc7_interface_valid(host)?;
    Ok(())
}

fn raw_entry_if_open(hash: &str, stage: &str) -> Option<&'static File> {
    let stage = STAGES.iter().find(|s| s.0 == stage)?.0;
    let key = ReplacementHash::parse(hash)?;
    FOLDER.get()?.as_ref().ok()?.get(&(key, stage))
}

/// Graphics-stage replacement shaders in `shaders/replace/` whose constant-row
/// `ud[2]`/`ud[3]` cbuffer reads omit the `#2811` NVIDIA `USER_ZERO` (`ud_zero`)
/// guard. Skipped only on NVIDIA (`0x10DE`) so native translation runs; Intel
/// and AMD keep all replacements.
const NVIDIA_USER_ZERO_GATED: &[(&str, &str)] = &[
    ("43e24028d4a1faef", "pixel"),
    ("43fc2af1f70920f1", "pixel"),
    ("64ea0f3428db6a24", "pixel"),
    ("6539386abadf88c7", "pixel"),
    ("7c649c422f6208e4", "pixel"),
    ("c3f65a5eb6b8cbb3", "pixel"),
    ("89a622617919c92a", "mesh"),
    ("a6a6702e5c2a8ba9", "mesh"),
    ("adc5c689b0552cc2", "mesh"),
    ("b7a81f5b96f4ca93", "mesh"),
];

fn is_nvidia_user_zero_gated(hash: &str, stage: &str) -> bool {
    NVIDIA_USER_ZERO_GATED
        .iter()
        .any(|&(h, s)| h == hash && s == stage)
}

/// Puts the replacement for program `hash` of `stage`, if the folder has a
/// usable one, in place of `host`'s code, with the structure views it
/// declares added to the interface. The file's path when it did.
pub fn apply(hash: &str, stage: &str, host: &mut HostShader) -> Option<&'static Path> {
    if larp_shader::emit::host_nvidia() && is_nvidia_user_zero_gated(hash, stage) {
        return None;
    }
    let policy = compute_policy(hash, stage);
    if policy == ComputePolicy::RefuseLooseGc3 {
        if raw_entry_if_open(hash, stage).is_some() {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                "shader replacement refused: loose GC_3 compute replacement is denied; the translation is used"
            );
        }
        return None;
    }
    if policy == ComputePolicy::Gc7Strict && raw_entry_if_open(hash, stage).is_none() {
        return None;
    }
    let raw = raw_entry(hash, stage)?;
    let guard = committed_guard();
    let native_intel = crate::host::is_intel();
    let native_hpg = native_intel_xe_hpg();
    let table_atomics = larp_shader::emit::table_atomics();
    let wide = larp_shader::emit::view_heap_limit() == (1 << 21) - 1;
    let base = host_build_for(hash, stage, raw, guard, native_intel, native_hpg, table_atomics)?;
    let o3_variant = select_variant(hash, stage, raw, guard, native_intel, native_hpg, table_atomics, wide);
    let od_variant = base.od.as_deref().and_then(|f| pick_heap_variant(hash, stage, f));
    let env = std::env::var("LARP_NVIDIA_SHADOW_REPLACE").ok();
    let file = if stage == "compute" && hash == "191ecaed66eea3b1" {
        let (ver, blackwell) = initialized_nvidia_shadow_info(crate::host::host_cell(), |h| {
            (h.nvidia_driver_version(), h.is_nvidia_blackwell())
        });
        match nvidia_shadow_policy(
            hash,
            stage,
            env.as_deref(),
            ver,
            blackwell,
            od_variant.is_some(),
            o3_variant.map_or(usize::MAX, |f| f.bytes.len()),
        ) {
            NvidiaShadowPolicy::SkipByOverride => {
                tracing::warn!(hash, "shader replacement skipped by LARP_NVIDIA_SHADOW_REPLACE override");
                return None;
            }
            NvidiaShadowPolicy::SkipMissingOd => {
                if let Some(version) = ver {
                    tracing::warn!(
                        hash,
                        driver = format_args!("{}.{:02}", version / 100, version % 100),
                        "shader replacement skipped on NVIDIA Blackwell >= 616.00 driver (nvidia-od sidecar missing; set LARP_NVIDIA_SHADOW_REPLACE=1 to force)"
                    );
                } else {
                    tracing::warn!(hash, "shader replacement skipped (nvidia-od sidecar missing)");
                }
                return None;
            }
            NvidiaShadowPolicy::UseOd => {
                let driver = ver.map_or_else(|| "override".to_owned(), |v| format!("{}.{:02}", v / 100, v % 100));
                tracing::info!(
                    hash,
                    driver = %driver,
                    "shader replacement using -Od variant for 191ecaed66eea3b1 on NVIDIA Blackwell >= 616.00 driver to avoid compiler OOM (#249) while keeping shadow fixes (#1201/#1215)"
                );
                od_variant?
            }
            NvidiaShadowPolicy::UseO3 => {
                if env
                    .as_deref()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("od"))
                    && od_variant.is_none()
                {
                    tracing::warn!(
                        hash,
                        stage,
                        "LARP_NVIDIA_SHADOW_REPLACE=od requested, but nvidia-od variant is missing; falling back to default replacement"
                    );
                }
                o3_variant?
            }
        }
    } else {
        o3_variant?
    };
    if policy == ComputePolicy::Gc7Strict {
        let clean_file = !file.digest_set && file.views.is_empty() && !file.heap && file.interface.is_none();
        match gc7_evaluate(
            crate::host::gc7_host_eligible(),
            wide,
            GC7_APPROVED_DIGESTS,
            &file.bytes,
            clean_file,
            host,
        ) {
            Gc7Decision::Allow => {}
            Gc7Decision::SkipIneligibleHost => {
                tracing::debug!(
                    hash,
                    stage,
                    "shader replacement skipped: host is not B580 GC_7 eligible; using translation"
                );
                return None;
            }
            Gc7Decision::Refuse(why) => {
                REFUSED.fetch_add(1, Relaxed);
                tracing::warn!(
                    hash,
                    stage,
                    file = %file.path.display(),
                    "shader replacement refused: {why}; the translation is used"
                );
                return None;
            }
        }
    }
    if let Some(why) = compute_psv_stage_refusal(stage, &file.bytes)
        .or_else(|| full_shadowsum_wave32_refusal(hash, stage, &file.bytes, crate::host::wave_lane_range()))
        .or_else(|| wave_range_refusal(stage, wave_lanes(&file.bytes), crate::host::wave_lane_range()))
    {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            "shader replacement refused: {why}; the translation is used"
        );
        return None;
    }
    let mut with = match with_views(host, &file.views) {
        Ok(with) => with,
        Err(why) => {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: {why}; the translation is used"
            );
            return None;
        }
    };
    // Auto-declare the view-heap stride table SRV (`t<SLOT_STRIDES> space1`) so
    // replacement shaders using `intel_table_atomics.hlsli` never get refused
    // when the base translation did not need it.
    auto_declare_strides(&mut with, &file.bindings);
    let undeclared = file.bindings.iter().find_map(|b| {
        let unbounded = b.upper < b.lower || b.upper - b.lower >= 256;
        (unbounded || (b.lower..=b.upper).any(|r| !declared(&with, b, r))).then_some(b)
    });
    if let Some(b) = undeclared {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            "shader replacement refused: it binds {b}, which the host does not declare for this program (it \
             declares: {}); the translation is used",
            interface(&with)
        );
        return None;
    }
    // Other replacements need this only when the info log is enabled.
    let digest = std::cell::LazyCell::new(|| blake3::hash(&file.bytes).to_hex());
    if let Err(why) = replacement_halves(
        &mut with, hash, stage, || digest.as_str(), larp_shader::emit::view_heap_limit() == (1 << 21) - 1,
        file.views.is_empty() && !file.heap && file.interface.is_none() && !file.digest_set,
        || crate::host::host_native_16bit() && crate::host::host_if_initialized()
            .is_some_and(|h| typed_matmul_supported(&h.device, hash)),
    ) {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(hash, stage, file = %file.path.display(), "shader replacement refused: {why}; the translation is used");
        return None;
    }
    *host = with;
    host.dxil = file.bytes.clone();
    // And it takes every entry of its tables as a view's slot alone: none
    // is named by its bytes' place for it
    // (`larp_shader::emit::BYTES_IN_HEAP`).
    host.slot_views = host
        .user_data
        .iter()
        .filter(|u| u.root == RootType::Table)
        .map(|u| (u.slot, larp_shader::emit::EVERY_ENTRY))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    // (nor are the translation's meetings its)
    host.lds_meetings = [0; 2];
    REPLACED.fetch_add(1, Relaxed);
    if file.heap {
        let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
        let hash = ReplacementHash::parse(hash).expect("entry validated the replacement hash");
        if !heap.contains(&hash) {
            heap.push(hash);
        }
    }
    tracing::info!(
        hash,
        stage,
        file = %file.path.display(),
        size = file.bytes.len(),
        blake3 = %&digest[..16],
        vkd3d_hash = format_args!("{:016x}", fnv1(&file.bytes)),
        digest = if file.digest_set { "set (the file's did not match)" } else { "kept" },
        structure_views = %views_text(&file.views),
        heap_structures = file.heap,
        positions = if reads_positions(file) { "read" } else { "not read" },
        interface = %interface(host),
        "shader replaced"
    );
    Some(&file.path)
}

/// Program `hash` of `stage` does not translate: said if the folder has a
/// replacement for it, which then is not used.
pub fn untranslated(hash: &str, stage: &str) {
    if refuse_without_translation_policy(hash, stage).is_some() {
        return;
    }
    let Some(file) = file(hash, stage) else {
        return;
    };
    if file.interface.is_some() {
        // Its interface from the layout was refused: said there.
        return;
    }
    UNTRANSLATED.fetch_add(1, Relaxed);
    tracing::warn!(
        hash,
        stage,
        file = %file.path.display(),
        "shader replacement not used: the program does not translate, and its binding interface comes from the \
         translation"
    );
}

/// For program `hash` of `stage`, which does not translate, the interface
/// its replacement's `.interface` file asks for, if the folder has both: what
/// [`apply`] then puts the replacement in. Made from the console layout
/// `native`, as the translation binds the same parameters:
/// - user data for each `Constants` and `Table` parameter: dword `d` of the
///   parameter at index `user_data + d` (a parameter's ranges share it);
/// - the table lists `t<SLOT_TABLES>` when a table holds views;
/// - root descriptors (`Descriptor` parameters) as root views `b`, `t` or
///   `u<root parameter> space1` by the kind the used-resource list gives (a
///   root UAV gets no bias dword: the replacement reads it from its start);
/// - what the file adds ([`Interface`]).
///
/// A program with a spilled user-data table is refused (its parameters'
/// dwords are not where the layout says), as is a layout parameter of another
/// kind.
pub fn without_translation(hash: &str, stage: &str, native: &NativeProgram) -> Option<HostShader> {
    if let Some(why) = refuse_without_translation_policy(hash, stage) {
        if raw_entry_if_open(hash, stage).is_some() {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(hash, stage, "shader replacement refused: {why}");
        }
        return None;
    }
    // An interface cannot authenticate the translator's half-view plan.
    if MATMUL.iter().any(|(guest, _)| *guest == hash) {
        return None;
    }
    let file = file(hash, stage)?;
    let f = file.interface.as_ref()?;
    let refuse = |why: String| {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(hash, stage, file = %file.path.display(), "shader replacement refused: {why}");
        None
    };
    if let Some(why) =
        full_shadowsum_wave32_refusal(hash, stage, &file.bytes, crate::host::wave_lane_range())
    {
        return refuse(why);
    }
    if larp_shader::spill::is_spilled(native) {
        return refuse("the program does not translate and has a spilled user-data table".to_owned());
    }
    let mut host = HostShader {
        stage: native.stage,
        dxil: Vec::new(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0; 2],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
    };
    for p in &native.layout {
        match p.root {
            RootType::Constants | RootType::Table => {
                for dword in 0..p.sgprs.max(1) {
                    let index = u32::from(p.user_data) + dword;
                    if !host.user_data.iter().any(|u| u.index == index) {
                        host.user_data.push(UserData { index, slot: p.slot, root: p.root, dword });
                    }
                }
            }
            RootType::Descriptor => {
                let kinds: Vec<ResourceType> =
                    native.used.iter().filter(|u| u.slot == p.slot && u.root == p.root).map(|u| u.kind).collect();
                let list = match kinds.first() {
                    Some(ResourceType::Cbv) => &mut host.root_cbvs,
                    Some(ResourceType::Srv) => &mut host.root_srvs,
                    Some(ResourceType::Uav) => &mut host.root_uavs,
                    _ => return refuse(format!("root descriptor parameter {} is read as {kinds:?}", p.slot)),
                };
                if !list.contains(&p.slot) {
                    list.push(p.slot);
                }
            }
            RootType::ImmediateSampler | RootType::ResourceHeap | RootType::SamplerHeap => {}
            RootType::Other(n) => return refuse(format!("a layout parameter of kind {n}")),
        }
    }
    let views_in_tables =
        native.used.iter().any(|u| u.root == RootType::Table && !matches!(u.kind, ResourceType::Sampler));
    if views_in_tables {
        host.root_srvs.push(SLOT_TABLES);
    }
    if f.strides {
        host.root_srvs.push(SLOT_STRIDES);
    }
    // The bytes each raw buffer view of the heap begins early by, as the
    // translation binds them for a program that reads views from tables or
    // the heap.
    if views_in_tables || f.strides {
        host.root_srvs.push(SLOT_SHIFTS);
    }
    if let Some(index) = f.group_base {
        if host.user_data.iter().any(|u| u.index == index) {
            return refuse(format!("user-data dword {index} is the layout's and the group base's"));
        }
        host.user_data.push(UserData { index, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 });
    }
    for &(words, compare) in &f.samplers {
        let mut s = StaticSampler::from_words(words);
        if compare {
            s.filter |= 0x80;
        }
        host.samplers.push(words);
        host.static_samplers.push(s);
    }
    host.user_data.sort_by_key(|u| u.index);
    WITHOUT.fetch_add(1, Relaxed);
    tracing::debug!(
        hash,
        stage,
        file = %file.path.display(),
        interface = %interface(&host),
        "shader replacement: the program does not translate, the replacement's interface is made from the console \
         layout and its .interface file"
    );
    Some(host)
}

/// Whether the replacement in use for program `hash` picks structures from
/// the view heap (its `.views` file's `heap` line).
pub fn heap_structures(hash: &str) -> bool {
    ReplacementHash::parse(hash).is_some_and(|hash| {
        HEAP.lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&hash)
    })
}

#[cfg(test)]
pub(crate) fn with_test_heap_structures<R>(hash: &str, f: impl FnOnce() -> R) -> R {
    let parsed = ReplacementHash::parse(hash).expect("valid replacement hash");
    let inserted = {
        let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
        if heap.contains(&parsed) {
            false
        } else {
            heap.push(parsed);
            true
        }
    };
    struct Guard(ReplacementHash, bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.1 {
                let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = heap.iter().position(|&h| h == self.0) {
                    heap.swap_remove(pos);
                }
            }
        }
    }
    let _g = Guard(parsed, inserted);
    f()
}

/// Programs replaced, files refused and files for programs that do not
/// translate (and have no interface of their own), since the start.
pub fn counts() -> [u64; 3] {
    [REPLACED.load(Relaxed), REFUSED.load(Relaxed), UNTRANSLATED.load(Relaxed)]
}

/// The diagnostics report's line.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    let [replaced, refused, untranslated] = counts();
    let without_translation = WITHOUT.load(Relaxed);
    tracing::debug!(
        replaced,
        without_translation,
        refused,
        untranslated,
        "shader replacements since the start: programs replaced, of which without a translation (an interface \
         from the layout), files refused (when the folder was read or at the program's first use), files for \
         programs that do not translate"
    );
}

#[cfg(test)]
mod tests {
    use super::{NvidiaShadowPolicy, nvidia_shadow_policy};

    const LEGACY_O3: usize = 173_496;

    #[test]
    fn replacement_folder_is_looked_for_beside_the_exe_then_in_both_build_tree_layouts() {
        use std::path::Path;
        let repo = Path::new("repo");
        let target = repo.join("target");
        // `cargo build --release -p larp`: target\release\larp.exe, and build.rs
        // writes target\shader-replace, one level up.
        let plain = target.join("release");
        assert_eq!(
            super::candidates(&plain),
            vec![
                plain.join("shader-replace"),
                target.join("shader-replace"),
                repo.join("shader-replace"),
            ]
        );
        // `--target x86_64-pc-windows-msvc`: target\<target>\release\larp.exe,
        // two levels up, as before, and not target\<target>\shader-replace,
        // which the build never writes.
        let explicit = target.join("x86_64-pc-windows-msvc").join("release");
        assert_eq!(super::candidates(&explicit), vec![explicit.join("shader-replace"), target.join("shader-replace")]);
    }

    #[test]
    fn a_stale_target_triple_shader_replace_does_not_win_over_the_build_output() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let repo = std::env::temp_dir().join(format!("larp-shader-replace-order-{}-{unique}", std::process::id()));
        let triple = repo.join("target").join("x86_64-pc-windows-msvc");
        let built = repo.join("target").join("shader-replace");
        std::fs::create_dir_all(triple.join("shader-replace")).unwrap();
        std::fs::create_dir_all(triple.join("release")).unwrap();
        std::fs::create_dir_all(&built).unwrap();
        let found = super::first_folder(&super::candidates(&triple.join("release")));
        std::fs::remove_dir_all(&repo).unwrap();
        assert_eq!(found, Some(built));
    }

    #[test]
    fn the_sets_that_lose_or_are_never_searched_are_named_and_the_taken_one_is_not() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("larp-shader-replace-others-{}-{unique}", std::process::id()));
        let repo = root.join("repo");
        let package_bin = root.join("Larp").join("bin");
        let packaged = package_bin.join("shader-replace");
        let sibling = root.join("Larp").join("shader-replace");
        let built = repo.join("target").join("shader-replace");
        std::fs::create_dir_all(&packaged).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&built).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        let looked = vec![packaged.clone(), sibling.clone()];
        // Started from the checkout: its build output is named although the
        // search path never reached it, and the candidates after `taken` too.
        let from_checkout = super::other_sets(&packaged, &looked, Some(&repo));
        // Started from a package: nothing of the checkout is named.
        let from_package = super::other_sets(&packaged, &looked, Some(&package_bin));
        // A build output that is already a candidate is not named twice.
        let candidate_copy = super::other_sets(&packaged, &looked, Some(&repo));
        let deduplicated = super::other_sets(&built, &[packaged.clone(), built.clone()], Some(&repo));
        // Every set is the taken one: nothing to say.
        let alone = super::other_sets(&packaged, std::slice::from_ref(&packaged), None);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(from_checkout, vec![sibling.clone(), built.clone()]);
        assert_eq!(from_package, vec![sibling.clone()]);
        assert_eq!(candidate_copy, from_checkout);
        assert_eq!(deduplicated, vec![packaged]);
        assert!(alone.is_empty());
    }

    #[test]
    fn no_set_that_exists_is_reported_as_none() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("larp-shader-replace-none-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let looked = vec![root.join("bin").join("shader-replace"), root.join("target").join("shader-replace")];
        let taken = super::first_folder(&looked);
        let others = super::other_sets(&root, &looked, Some(&root));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(taken, None);
        assert!(others.is_empty());
    }

    #[test]
    fn replacement_hash_uses_inline_u64_and_preserves_filename_format() {
        assert_eq!(
            std::mem::size_of::<super::ReplacementHash>(),
            std::mem::size_of::<u64>()
        );
        let hash = super::ReplacementHash::parse("191ecaed66eea3b1").unwrap();
        assert_eq!(hash.0, 0x191ecaed66eea3b1);

        assert!(super::ReplacementHash::parse("191ECAED66EEA3B1").is_none());
        assert!(super::ReplacementHash::parse("191ecaed66eea3").is_none());
        assert!(super::ReplacementHash::parse("191ecaed66eea3bZ").is_none());
        let (parsed, stage, _) = super::key("191ecaed66eea3b1.compute.dxil", ".dxil").unwrap();
        assert_eq!(super::ReplacementHash::parse(&parsed), Some(hash));
        assert_eq!(stage, "compute");
        assert!(super::key("191ECAED66EEA3B1.compute.dxil", ".dxil").is_none());
    }

    #[test]
    fn compact_structured_o3_bypasses_blackwell_od_fallback_at_ceiling() {
        use NvidiaShadowPolicy::*;
        let cap = super::STRUCTURED_O3_MAX_BYTES;
        for driver in [61600, 61714, 62099, 62147] {
            let policy = |size, od, setting| {
                nvidia_shadow_policy("191ecaed66eea3b1", "compute", setting, Some(driver), true, od, size)
            };
            assert_eq!(policy(cap, true, None), UseO3);
            assert_eq!(policy(cap, false, None), UseO3);
            assert_eq!(policy(cap + 1, true, None), UseOd);
            assert_eq!(policy(cap + 1, false, None), SkipMissingOd);
            assert_eq!(policy(cap, true, Some("od")), UseOd);
            assert_eq!(policy(cap, true, Some("off")), SkipByOverride);
        }
    }

    #[test]
    fn nvidia_shadow_policy_scopes_oom_workaround_to_blackwell_and_selects_od() {
        const H: &str = "191ecaed66eea3b1";
        // Non-Blackwell NVIDIA (e.g. Ada/Ampere/Turing) keeps -O3 across 616+ and 621.47+.
        for drv in [61692, 61742, 62147, 65000] {
            assert_eq!(nvidia_shadow_policy(H, "compute", None, Some(drv), false, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);
            assert_eq!(nvidia_shadow_policy(H, "compute", None, Some(drv), false, false, LEGACY_O3), NvidiaShadowPolicy::UseO3);
        }

        // Non-NVIDIA adapters (Intel Arc / AMD Radeon: no NVIDIA driver version, not Blackwell) stay untouched.
        assert_eq!(nvidia_shadow_policy(H, "compute", None, None, false, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);
        assert_eq!(nvidia_shadow_policy(H, "compute", None, None, false, false, LEGACY_O3), NvidiaShadowPolicy::UseO3);

        // Blackwell on driver >= 616.00 (including 621.47 and 650.00) selects -Od when present, or SkipMissingOd when absent.
        for drv in [61600, 61656, 61664, 61692, 61714, 62147, 65000] {
            assert_eq!(nvidia_shadow_policy(H, "compute", None, Some(drv), true, true, LEGACY_O3), NvidiaShadowPolicy::UseOd);
            assert_eq!(
                nvidia_shadow_policy(H, "compute", None, Some(drv), true, false, LEGACY_O3),
                NvidiaShadowPolicy::SkipMissingOd
            );
        }

        // Blackwell below 616.00 or without a known driver version keeps existing -O3 behavior.
        for drv in [57283, 61599] {
            assert_eq!(nvidia_shadow_policy(H, "compute", None, Some(drv), true, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);
            assert_eq!(nvidia_shadow_policy(H, "compute", None, Some(drv), true, false, LEGACY_O3), NvidiaShadowPolicy::UseO3);
        }
        assert_eq!(nvidia_shadow_policy(H, "compute", None, None, true, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);

        assert_eq!(nvidia_shadow_policy(H, "compute", Some("1"), Some(61664), true, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);
        assert_eq!(nvidia_shadow_policy(H, "compute", Some("o3"), Some(61664), true, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);
        assert_eq!(nvidia_shadow_policy(H, "compute", Some("od"), Some(61742), false, true, LEGACY_O3), NvidiaShadowPolicy::UseOd);
        assert_eq!(nvidia_shadow_policy(H, "compute", Some("od"), Some(61742), false, false, LEGACY_O3), NvidiaShadowPolicy::UseO3);
        assert_eq!(nvidia_shadow_policy(H, "compute", Some("0"), Some(61742), false, true, LEGACY_O3), NvidiaShadowPolicy::SkipByOverride);
        assert_eq!(nvidia_shadow_policy(H, "compute", Some("off"), Some(62147), true, true, LEGACY_O3), NvidiaShadowPolicy::SkipByOverride);
        assert_eq!(nvidia_shadow_policy(H, "compute", Some("0"), Some(62147), true, true, LEGACY_O3), NvidiaShadowPolicy::SkipByOverride);
        assert_eq!(nvidia_shadow_policy("07c93bfb77fecebb", "compute", Some("0"), Some(61664), true, true, LEGACY_O3), NvidiaShadowPolicy::UseO3);
    }

    #[test]
    fn nvidia_shadow_info_skips_uninitialized_host_without_creating_device() {
        use std::sync::OnceLock;
        const H: &str = "191ecaed66eea3b1";

        let uninitialized: OnceLock<Option<(Option<u32>, bool)>> = OnceLock::new();
        let mut called = false;
        let (ver, blackwell) = super::initialized_nvidia_shadow_info(&uninitialized, |&(v, b)| {
            called = true;
            (v, b)
        });
        assert!(!called);
        assert!(uninitialized.get().is_none());
        assert_eq!((ver, blackwell), (None, false));
        assert_eq!(
            nvidia_shadow_policy(H, "compute", None, ver, blackwell, true, LEGACY_O3),
            NvidiaShadowPolicy::UseO3
        );
        assert_eq!(
            nvidia_shadow_policy(H, "compute", Some("od"), ver, blackwell, true, LEGACY_O3),
            NvidiaShadowPolicy::UseOd
        );

        let initialized: OnceLock<Option<(Option<u32>, bool)>> = OnceLock::new();
        let _ = initialized.set(Some((Some(61714), true)));
        let (ver, blackwell) = super::initialized_nvidia_shadow_info(&initialized, |&(v, b)| (v, b));
        assert_eq!((ver, blackwell), (Some(61714), true));
        assert_eq!(
            nvidia_shadow_policy(H, "compute", None, ver, blackwell, true, LEGACY_O3),
            NvidiaShadowPolicy::UseOd
        );
    }
}

#[cfg(test)]
mod env_tests {
    use super::{named_folder, off_value};
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[test]
    fn the_off_values_are_read_whatever_their_case_and_spaces() {
        for v in ["0", "off", "none", "OFF", "Off", " None ", "0 ", "\"off\""] {
            assert!(off_value(v), "{v:?} turns the replacements off");
        }
        for v in ["1", r"D:\shaders", "offline"] {
            assert!(!off_value(v), "{v:?} is not an off value");
        }
    }

    #[test]
    fn a_named_folder_is_taken_without_the_spaces_around_it() {
        // `set LARP_SHADER_REPLACE=D:\x && larp ...` in cmd keeps the space
        // before `&&`; Windows names never end in a space.
        assert_eq!(named_folder(OsStr::new(r"D:\larp\shader-replace ")), Some(PathBuf::from(r"D:\larp\shader-replace")));
        assert_eq!(named_folder(OsStr::new(r"D:\larp\shader-replace")), Some(PathBuf::from(r"D:\larp\shader-replace")));
        // cmd keeps the quotes of `set X="D:\My Games\shader-replace"`.
        assert_eq!(
            named_folder(OsStr::new(r#""D:\My Games\shader-replace" "#)),
            Some(PathBuf::from(r"D:\My Games\shader-replace"))
        );
        // Only spaces or quotes: as if unset, the default folders are looked for.
        assert_eq!(named_folder(OsStr::new("  ")), None);
        assert_eq!(named_folder(OsStr::new(r#""""#)), None);
    }

    #[test]
    fn intel_table_atomics_guard_covers_heap_raw_interlocked_sites() {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PpBranch {
            GuardThen,
            GuardElse,
            Other,
        }

        let replace_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("shaders")
            .join("replace");
        assert!(replace_dir.is_dir(), "missing {}", replace_dir.display());

        let water_tile_exempt = [
            "1aa247ed3653b616.compute.hlsl",
            "d3c330847c597f3c.compute.hlsl",
            "ecbdc68c0c21db6f.compute.hlsl",
        ];

        let mut offenders = Vec::new();
        for entry in std::fs::read_dir(&replace_dir).expect("read shaders/replace") {
            let path = entry.expect("dir entry").path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if ext != "hlsl" && ext != "hlsli" {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if water_tile_exempt.contains(&name) {
                continue;
            }

            let src = std::fs::read_to_string(&path).expect("read hlsl");
            let mut stack: Vec<PpBranch> = Vec::new();
            let mut in_block_comment = false;
            let mut in_intel_helper = false;
            let mut helper_brace_depth: i32 = 0;

            for (idx, raw_line) in src.lines().enumerate() {
                let mut line = raw_line;
                if in_block_comment {
                    if let Some(end) = line.find("*/") {
                        line = &line[end + 2..];
                        in_block_comment = false;
                    } else {
                        continue;
                    }
                }
                while let Some(start) = line.find("/*") {
                    if let Some(rel_end) = line[start + 2..].find("*/") {
                        let end = start + 2 + rel_end + 2;
                        if end >= line.len() {
                            line = &line[..start];
                            break;
                        }
                        // Only check the slice before/after inline block comments via a simple owned string when needed.
                        let mut stripped = String::with_capacity(line.len());
                        stripped.push_str(&line[..start]);
                        stripped.push_str(&line[end..]);
                        // Re-check on stripped string below by handling inline comments cleanly:
                        if stripped.trim_start().starts_with('#') {
                            line = raw_line;
                        }
                        break;
                    } else {
                        line = &line[..start];
                        in_block_comment = true;
                        break;
                    }
                }

                let code = line.split("//").next().unwrap_or("").trim();
                if let Some(dir) = code.strip_prefix('#') {
                    let dir = dir.trim_start();
                    if let Some(rest) = dir.strip_prefix("ifdef") {
                        let ident = rest.split_whitespace().next().unwrap_or("");
                        stack.push(if ident == "LARP_COMMITTED_GUARD" {
                            PpBranch::GuardThen
                        } else {
                            PpBranch::Other
                        });
                    } else if let Some(rest) = dir.strip_prefix("ifndef") {
                        let ident = rest.split_whitespace().next().unwrap_or("");
                        stack.push(if ident == "LARP_COMMITTED_GUARD" {
                            PpBranch::GuardElse
                        } else {
                            PpBranch::Other
                        });
                    } else if dir.starts_with("if") {
                        stack.push(PpBranch::Other);
                    } else if dir.starts_with("else") {
                        if let Some(top) = stack.last_mut() {
                            *top = match *top {
                                PpBranch::GuardThen => PpBranch::GuardElse,
                                PpBranch::GuardElse => PpBranch::GuardThen,
                                PpBranch::Other => PpBranch::Other,
                            };
                        }
                    } else if dir.starts_with("endif") {
                        stack.pop();
                        if !stack.contains(&PpBranch::GuardThen) {
                            in_intel_helper = false;
                            helper_brace_depth = 0;
                        }
                    }
                    continue;
                }

                if stack.contains(&PpBranch::GuardThen) && code.starts_with("void intel_table_atomic_") {
                    in_intel_helper = true;
                    helper_brace_depth = 0;
                }
                if in_intel_helper {
                    helper_brace_depth += code.matches('{').count() as i32;
                    helper_brace_depth -= code.matches('}').count() as i32;
                    if helper_brace_depth <= 0 && code.contains('}') {
                        in_intel_helper = false;
                    }
                    continue;
                }

                if stack.contains(&PpBranch::GuardElse) {
                    continue;
                }
                if code.contains(".Interlocked") && !code.contains("rt_counts.Interlocked") {
                    offenders.push(format!("{name}:{}: {code}", idx + 1));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "Unguarded raw heap .Interlocked* calls found outside #else of LARP_COMMITTED_GUARD:\n{}",
            offenders.join("\n")
        );
    }
}

/// Check the shared tile handoff in the five 32-thread shadow-ray replacements (#313).
/// Kept in `larp-gpu` so `crates/larp-shader/` stays untouched (`Cache: NONE`).
#[cfg(test)]
mod shadow_ray_tile_sync_tests {
    const SYNC: &str = "GroupMemoryBarrierWithGroupSync();";

    fn body(source: &str) -> String {
        let (_, main) = source.split_once("void comp_main()").expect("compute body");
        let (body, _) = main.split_once("[WaveSize(32)]").expect("entry point");
        body.lines()
            .map(|line| line.split("//").next().unwrap_or("").trim())
            .collect()
    }

    fn depth(code: &str) -> usize {
        code.matches('{').count() - code.matches('}').count()
    }

    // Anchors on `write`, splits at the first `SYNC` AFTER `write`, verifies full-body
    // brace depth at that sync equals `level`, no intervening `pending_forbidden` occurs
    // between `write` and `SYNC`, and `read` appears after `SYNC`.
    fn ordered_handoff(
        code: &str,
        write: &str,
        pending_forbidden: &str,
        read: &str,
        level: usize,
    ) -> bool {
        let Some((before_write, tail)) = code.split_once(write) else {
            return false;
        };
        let Some((pending, after)) = tail.split_once(SYNC) else {
            return false;
        };
        let prefix_len = before_write.len() + write.len() + pending.len();
        depth(&code[..prefix_len]) == level
            && !pending.contains(pending_forbidden)
            && after.contains(read)
    }

    // Checkerboard runs at function scope. The other passes have one uniform mode check.
    fn ordered(code: &str, write: &str, read: &str, level: usize) -> bool {
        ordered_handoff(code, write, read, read, level)
    }

    #[test]
    fn checkerboard() {
        let code = body(include_str!(
            "../../../shaders/replace/559d9f0184e15fe3.compute.hlsl"
        ));
        assert!(ordered_handoff(
            &code,
            "tile_hdr = _5529;",
            "tile_hdr",
            "uint _5692 = tile_hdr;",
            1
        ));

        // Negative: removing the post-write barrier before `uint _5692 = tile_hdr;` must fail.
        let target = format!("{SYNC}uint _5692 = tile_hdr;");
        let removed = code.replacen(&target, "uint _5692 = tile_hdr;", 1);
        assert_ne!(removed, code, "expected barrier immediately before `uint _5692 = tile_hdr;`");
        assert!(!ordered_handoff(
            &removed,
            "tile_hdr = _5529;",
            "tile_hdr",
            "uint _5692 = tile_hdr;",
            1
        ));

        // Negative: moving the barrier after `uint _5692 = tile_hdr;` must also fail.
        let delayed = code.replacen(&target, &format!("uint _5692 = tile_hdr;{SYNC}"), 1);
        assert_ne!(delayed, code);
        assert!(!ordered_handoff(
            &delayed,
            "tile_hdr = _5529;",
            "tile_hdr",
            "uint _5692 = tile_hdr;",
            1
        ));
    }

    fn assert_tile_handoff(source: &str, value: &str, leader: &str, old: &str) {
        assert!(source.contains("[WaveSize(32)]") && source.contains("[numthreads(32, 1, 1)]"));
        let (_, tail) = source
            .split_once(&format!("tile_entry = {value};"))
            .expect("tile_entry assignment");
        let call = format!("uint atlas_entry = shadow_rays_tile_entry(tile_entry, {leader});");
        let (_, stores) = tail.split_once(&call).expect("shadow_rays_tile_entry handoff");
        assert!(stores.contains("255u < atlas_entry") && stores.contains("4294967040u + atlas_entry"));
        assert!(!source.contains(old), "stale groupshared tile entry read `{old}` must be removed");
    }

    #[test]
    fn half() {
        let source = include_str!("../../../shaders/replace/002e93a6cc2aa355.compute.hlsl");
        assert_tile_handoff(source, "_17861", "0u", "_79[512u]");
        assert!(!source.contains("groupshared uint _79[640];"));
        let helper = include_str!("../../../shaders/replace/trace_shadow_rays.hlsli");
        assert!(helper.contains("WaveActiveBallot(true).x & (1u << leader)"));
        assert!(helper.contains("WaveReadLaneAt(entry, live ? leader : WaveGetLaneIndex())"));
        assert!(helper.contains("return live ? value : 0u;"));
        assert!(helper.contains("static RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> intel_rq;"));
    }

    #[test]
    fn quarter() {
        let source = include_str!("../../../shaders/replace/0e64f14fae060d04.compute.hlsl");
        assert_tile_handoff(source, "_19544", "_261 << 3u", "_91[_19578]");
    }

    #[test]
    fn eighth() {
        let source = include_str!("../../../shaders/replace/96ccb14ef981fd85.compute.hlsl");
        assert_tile_handoff(source, "_22614", "_237 << 3u", "_92[_22651]");
    }

    #[test]
    fn full_adaptive() {
        let source = include_str!("../../../shaders/replace/dbdbf36298727135.compute.hlsl");
        assert_tile_handoff(source, "_33649", "0u", "_77[512u]");
        assert!(!source.contains("groupshared uint _77[640];"));
        let code = body(source);
        let (outer, rest) = code.split_once("if (_35269)").expect("outer lane branch");
        assert!(outer.contains("bool runTail = false;"));
        assert!(outer.contains("uint tile_entry = 0u;"));
        assert_eq!(code.matches("runTail").count(), 3);
        let (lanes, tail) = rest.split_once("if (runTail){").expect("guarded tail");
        let (_, producer) = lanes.split_once("if (_35315){").expect("inner lane branch");
        assert!(producer.contains("runTail = true;}_35267 = _36554;}else{_35267 = _36543;}"));
        let (inputs, _) = tail.split_once("shadow_rays_tile_entry(tile_entry, 0u)").expect("tile handoff");
        assert!(!inputs.contains('}'), "handoff escaped runTail");
        for (operand, usage) in [
            ("_33227", "_33777 = 0.5f + float(_33227);"),
            ("_33228", "_33660 = float(_33228);"),
            ("_33229", "_33772 = float(_33229);"),
            ("_33231", "_33676 = 0.5f + float(_33231);"),
        ] {
            assert!(
                outer.contains(&format!("uint {operand};")),
                "{operand} must survive both branches"
            );
            assert!(
                producer.matches(&format!("{operand} = ")).count() == 2,
                "missing {operand} assignment"
            );
            assert!(tail.contains(usage), "lost {operand} in tail");
        }
    }

    #[test]
    fn full_shadowsum_cross_wave_tile_sync() {
        let source = include_str!("../../../shaders/replace/07c93bfb77fecebb.compute.hlsl");
        assert!(source.contains("groupshared uint larc_tile_vote[2];"));
        assert!(source.contains("groupshared uint larc_tile_part[2][7];"));
        let code = body(source);
        assert!(code.contains("uint larc_wave = _108 >> 5u;"));
        // Tile flags UAV must not be cleared early or written from both waves;
        // single writer lane 0 writes the final combined tileFlags once.
        assert!(!code.contains("= 0.0f.xxxx;"), "early tile flags clear races the other wave");
        assert_eq!(source.matches("heap_rwtex2d_float(_13697)").count(), 1);
        assert!(source.contains("uint tileFlags = (_315 & 16u) | (_13684 ? 2u : 0u);"));
        assert!(source.contains("tileFlags |= 1u;"));
        assert!(source.contains("heap_rwtex2d_float(_13697)[uint2(_274, _275)] = asfloat(tileFlags);"));
        // Simple-path vote _13684 must combine both wave32s via larc_tile_vote
        // and order the +672 tile-flags UAV load ahead of the leader's later overwrite.
        assert!(code.contains("InterlockedAdd(_79[1u], 32u, _107);"));
        assert!(code.contains(
            "larc_tile_vote[larc_wave] = (_13675 != 0u) ? 1u : 0u;}AllMemoryBarrierWithGroupSync();bool _13684 = (larc_tile_vote[0u] | larc_tile_vote[1u]) != 0u;"
        ));
        // Tile agreement votes, min, sums, near-distance min, and count vote must reduce across both wave32s.
        let (_, after_part) = code.split_once("larc_tile_part[larc_wave][6u] = asuint(_14836_w);}").expect("larc_tile_part store");
        let after_part = after_part.strip_prefix(SYNC).expect("sync after larc_tile_part store");
        for expected in [
            "larc_tile_part[0u][0u] == larc_tile_part[1u][0u]",
            "larc_tile_part[0u][1u] == larc_tile_part[1u][1u]",
            "uint _14819 = min(larc_tile_part[0u][3u], larc_tile_part[1u][3u]);",
            "float _14820 = asfloat(larc_tile_part[0u][4u]) + asfloat(larc_tile_part[1u][4u]);",
            "float _14821 = asfloat(larc_tile_part[0u][5u]) + asfloat(larc_tile_part[1u][5u]);",
            "float _14836 = min(asfloat(larc_tile_part[0u][6u]), asfloat(larc_tile_part[1u][6u]));",
            &format!("larc_tile_vote[larc_wave] = (_14850 != 0u) ? 1u : 0u;}}{SYNC}bool _14858 = (larc_tile_vote[0u] | larc_tile_vote[1u]) != 0u;"),
        ] {
            assert!(after_part.contains(expected), "missing cross-wave reduction: {expected}");
        }
        // Preserve RT_ONE_QUERY include and Intel committed guard atomics.
        assert!(source.contains("#include \"trace_shadow_rays.hlsli\""));
        assert!(source.contains("#ifdef LARP_COMMITTED_GUARD"));
        assert!(source.contains("[WaveSize(32)]"));
        assert!(source.contains("[numthreads(64, 1, 1)]"));
    }

    #[test]
    fn full_shadowsum_wave32_refusal_enforces_psv_and_wave32_host() {
        use super::full_shadowsum_wave32_refusal;

        fn synth_dxil(
            sm_minor: u32,
            psv_info: Option<(u32, u8, (u32, u32), (u32, u32, u32))>,
        ) -> Vec<u8> {
            let mut dxil_part = vec![0u8; 28];
            let ver = (5u32 << 16) | (6u32 << 4) | sm_minor; // Compute SM 6.<sm_minor>
            dxil_part[0..4].copy_from_slice(&ver.to_le_bytes());
            dxil_part[4..8].copy_from_slice(&7u32.to_le_bytes());
            dxil_part[8..12].copy_from_slice(b"DXIL");
            dxil_part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
            dxil_part[16..20].copy_from_slice(&16u32.to_le_bytes());
            dxil_part[20..24].copy_from_slice(&4u32.to_le_bytes());
            dxil_part[24..28].copy_from_slice(&[0x42, 0x43, 0xC0, 0xDE]);

            let mut parts: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"DXIL", dxil_part)];
            if let Some((info_size, stage_byte, (wmin, wmax), (tx, ty, tz))) = psv_info {
                let info = info_size as usize;
                let mut psv = vec![0u8; 4 + info];
                psv[0..4].copy_from_slice(&info_size.to_le_bytes());
                if info >= 24 {
                    psv[4 + 16..4 + 20].copy_from_slice(&wmin.to_le_bytes());
                    psv[4 + 20..4 + 24].copy_from_slice(&wmax.to_le_bytes());
                }
                if info >= 25 {
                    psv[4 + 24] = stage_byte;
                }
                if info >= 48 {
                    psv[4 + 36..4 + 40].copy_from_slice(&tx.to_le_bytes());
                    psv[4 + 40..4 + 44].copy_from_slice(&ty.to_le_bytes());
                    psv[4 + 44..4 + 48].copy_from_slice(&tz.to_le_bytes());
                }
                parts.push((b"PSV0", psv));
            }
            let header_len = 32 + parts.len() * 4;
            let mut out = vec![0u8; header_len];
            out[0..4].copy_from_slice(b"DXBC");
            out[20..24].copy_from_slice(&1u32.to_le_bytes());
            out[28..32].copy_from_slice(&(parts.len() as u32).to_le_bytes());
            for (i, (cc, data)) in parts.into_iter().enumerate() {
                let off = out.len() as u32;
                out[32 + i * 4..36 + i * 4].copy_from_slice(&off.to_le_bytes());
                out.extend_from_slice(cc);
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&data);
            }
            let total = out.len() as u32;
            out[24..28].copy_from_slice(&total.to_le_bytes());
            out
        }

        let hash = "07c93bfb77fecebb";
        let valid_w32 = synth_dxil(6, Some((52, 5, (32, 32), (64, 1, 1))));

        // Wave32-capable hosts accept valid cs_6_6 [WaveSize(32)] [numthreads(64,1,1)] PSV0.
        for host in [Some((32, 32)), Some((16, 32)), Some((8, 32)), Some((32, 64))] {
            assert!(
                full_shadowsum_wave32_refusal(hash, "compute", &valid_w32, host).is_none(),
                "expected Wave32 accept for host {host:?}"
            );
        }

        // Wave64-only, Wave16-only, and unknown/invalid host ranges must refuse.
        for host in [Some((64, 64)), Some((64, 128)), Some((16, 16)), None, Some((0, 0)), Some((64, 32))] {
            assert!(
                full_shadowsum_wave32_refusal(hash, "compute", &valid_w32, host).is_some(),
                "expected refusal for host {host:?}"
            );
        }

        // Missing PSV0, truncated PSV0, unpinned/non-Wave32 PSV0, non-compute stage, wrong numthreads, and SM < 6.6 refuse.
        let bad_blobs = [
            ("missing PSV0", synth_dxil(6, None)),
            ("short PSV0 v0 (12B)", synth_dxil(6, Some((12, 5, (32, 32), (64, 1, 1))))),
            ("PSV1 missing numthreads (36B)", synth_dxil(6, Some((36, 5, (32, 32), (64, 1, 1))))),
            ("unpinned (0, 0)", synth_dxil(6, Some((52, 5, (0, 0), (64, 1, 1))))),
            ("unpinned (0, u32::MAX)", synth_dxil(6, Some((52, 5, (0, u32::MAX), (64, 1, 1))))),
            ("Wave64 pinned (64, 64)", synth_dxil(6, Some((52, 5, (64, 64), (64, 1, 1))))),
            ("range (32, 64)", synth_dxil(6, Some((52, 5, (32, 64), (64, 1, 1))))),
            ("range (16, 32)", synth_dxil(6, Some((52, 5, (16, 32), (64, 1, 1))))),
            ("Wave16 pinned (16, 16)", synth_dxil(6, Some((52, 5, (16, 16), (64, 1, 1))))),
            ("non-compute PSV stage", synth_dxil(6, Some((52, 0, (32, 32), (64, 1, 1))))),
            ("wrong numthreads", synth_dxil(6, Some((52, 5, (32, 32), (32, 1, 1))))),
            ("SM 6.5", synth_dxil(5, Some((52, 5, (32, 32), (64, 1, 1))))),
        ];
        for (label, blob) in &bad_blobs {
            assert!(
                full_shadowsum_wave32_refusal(hash, "compute", blob, Some((16, 32))).is_some(),
                "expected refusal for {label}"
            );
        }

        // Scoped strictly to 07c93bfb77fecebb compute; other hashes and stages are unaffected.
        assert!(full_shadowsum_wave32_refusal("191ecaed66eea3b1", "compute", &bad_blobs[0].1, Some((64, 64))).is_none());
        assert!(full_shadowsum_wave32_refusal(hash, "pixel", &bad_blobs[0].1, Some((64, 64))).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn live_b580_debug_layer_07c93bfb_compute_pso() {
        use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, ID3DBlob};
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::*;
        use windows::core::Interface;

        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.expect("DXGI factory");
        let mut intel_adapter = None;
        let mut adapter_name = String::new();
        for i in 0.. {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
                break;
            };
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.VendorId == 0x8086 {
                let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
                intel_adapter = Some(adapter);
                break;
            }
        }
        let Some(adapter) = intel_adapter else {
            eprintln!("SKIP live_b580_debug_layer_07c93bfb_compute_pso: no Intel adapter found");
            return;
        };

        let mut debug: Option<ID3D12Debug> = None;
        unsafe { D3D12GetDebugInterface(&mut debug) }.expect("D3D12 Debug Layer");
        unsafe { debug.as_ref().unwrap().EnableDebugLayer() };

        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice on Intel adapter");
        let device = device.expect("device");
        let info_queue: ID3D12InfoQueue = device.cast().expect("ID3D12InfoQueue");
        unsafe { info_queue.ClearStoredMessages() };

        let srv = |register: u32, space: u32| D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: register,
                    RegisterSpace: space,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let params = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 8,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            srv(252, 1),
            srv(253, 1),
            srv(248, 1),
            srv(255, 1),
        ];
        let sampler = |reg: u32| D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
            MaxLOD: f32::MAX,
            ShaderRegister: reg,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            ..Default::default()
        };
        let samplers = [sampler(0), sampler(1)];
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: samplers.len() as u32,
                    pStaticSamplers: samplers.as_ptr(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
                },
            },
        };
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        if let Err(e) = unsafe { D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, Some(&mut err)) } {
            let msg = err
                .map(|b| unsafe {
                    String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize())).into_owned()
                })
                .unwrap_or_default();
            panic!("root signature serialize failed: {e}: {msg}");
        }
        let blob = blob.expect("rs blob");
        let rs_bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature");

        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("shader-replace");
        let variants = [
            "07c93bfb77fecebb.compute.dxil",
            "heap-2097152/07c93bfb77fecebb.compute.dxil",
            "intel/07c93bfb77fecebb.compute.dxil",
            "intel/heap-2097152/07c93bfb77fecebb.compute.dxil",
        ];
        for rel in variants {
            let path = base.join(rel);
            let dxil = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            assert!(
                super::full_shadowsum_wave32_refusal("07c93bfb77fecebb", "compute", &dxil, Some((16, 32))).is_none(),
                "{rel} must pass Wave32 PSV gate"
            );
            assert!(
                super::full_shadowsum_wave32_refusal("07c93bfb77fecebb", "compute", &dxil, Some((64, 64))).is_some(),
                "{rel} must refuse Wave64-only host"
            );
            let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: unsafe { std::mem::transmute_copy(&rs) },
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: dxil.as_ptr().cast(),
                    BytecodeLength: dxil.len(),
                },
                ..Default::default()
            };
            let created: windows::core::Result<ID3D12PipelineState> =
                unsafe { device.CreateComputePipelineState(&pso_desc) };
            if let Err(e) = created {
                let count = unsafe { info_queue.GetNumStoredMessagesAllowedByRetrievalFilter() };
                let mut msgs = Vec::new();
                for i in 0..count {
                    let mut len = 0usize;
                    if unsafe { info_queue.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u8; len];
                    let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if unsafe { info_queue.GetMessage(i, Some(msg_ptr), &mut len) }.is_err() {
                        continue;
                    }
                    let msg = unsafe { &*msg_ptr };
                    let text = unsafe {
                        let bytes = std::slice::from_raw_parts(msg.pDescription.cast::<u8>(), msg.DescriptionByteLength);
                        String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes)).into_owned()
                    };
                    msgs.push(format!("[sev={} id={}] {text}", msg.Severity.0, msg.ID.0));
                }
                panic!("CreateComputePipelineState({rel}) on {adapter_name}: {e}\n{}", msgs.join("\n"));
            }
        }

        let count = unsafe { info_queue.GetNumStoredMessagesAllowedByRetrievalFilter() };
        let mut issues = Vec::new();
        for i in 0..count {
            let mut len = 0usize;
            if unsafe { info_queue.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if unsafe { info_queue.GetMessage(i, Some(msg_ptr), &mut len) }.is_err() {
                continue;
            }
            let msg = unsafe { &*msg_ptr };
            let sev = msg.Severity;
            if matches!(
                sev,
                D3D12_MESSAGE_SEVERITY_CORRUPTION
                    | D3D12_MESSAGE_SEVERITY_ERROR
                    | D3D12_MESSAGE_SEVERITY_WARNING
            ) {
                let text = unsafe {
                    let bytes = std::slice::from_raw_parts(msg.pDescription.cast::<u8>(), msg.DescriptionByteLength);
                    String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes)).into_owned()
                };
                issues.push(format!("[sev={} id={}] {text}", sev.0, msg.ID.0));
            }
        }
        eprintln!(
            "live_b580_debug_layer_07c93bfb_compute_pso: adapter={adapter_name} variants={} stored_msgs={count} issues={}",
            variants.len(),
            issues.len()
        );
        assert!(
            issues.is_empty(),
            "D3D12 Debug Layer reported {} errors/warnings on {adapter_name}:\n{}",
            issues.len(),
            issues.join("\n")
        );
    }

    #[test]
    fn intel_only_replacement_is_hidden_on_non_intel_hosts() {
        let intel = super::File {
            path: std::path::PathBuf::from("intel/5e3dd99e0f067aee.compute.dxil"),
            bytes: Vec::new(),
            digest_set: false,
            bindings: Vec::new(),
            views: Vec::new(),
            heap: false,
            interface: None,
            wide: None,
            od: None,
            intel: None,
            intel_only: true,
            intel_hpg_only: false,
        };
        assert!(super::host_build(&intel, false).is_none());
        assert!(super::host_build(&intel, true).is_some());
    }

    #[test]
    fn light_atlas_2561af95_selects_intel_variant_strictly_by_native_intel_identity() {
        const H: &str = "2561af9577c47289";
        let stub = |path: &str| super::File {
            path: std::path::PathBuf::from(path),
            bytes: Vec::new(),
            digest_set: false,
            bindings: Vec::new(),
            views: Vec::new(),
            heap: false,
            interface: None,
            wide: None,
            od: None,
            intel: None,
            intel_only: false,
            intel_hpg_only: false,
        };

        let mut intel_full = stub("intel/2561af9577c47289.compute.dxil");
        intel_full.wide = Some(Box::new(stub("intel/heap-2097152/2561af9577c47289.compute.dxil")));
        let mut portable_full = stub("2561af9577c47289.compute.dxil");
        portable_full.wide = Some(Box::new(stub("heap-2097152/2561af9577c47289.compute.dxil")));
        portable_full.intel = Some(Box::new(intel_full));

        // 1. NV / AMD / Wine (`native_intel = false`): ALWAYS selects portable, even if
        //    `LARP_COMMITTED_GUARD=1` (`guard = true`) is forced!
        for guard in [false, true] {
            let m1 = super::select_variant(H, "compute", &portable_full, guard, false, false, false, false)
                .expect("1M portable");
            assert_eq!(m1.path, std::path::Path::new("2561af9577c47289.compute.dxil"));

            let m2 = super::select_variant(H, "compute", &portable_full, guard, false, false, false, true)
                .expect("2M portable");
            assert_eq!(m2.path, std::path::Path::new("heap-2097152/2561af9577c47289.compute.dxil"));
        }

        // 2. Native Windows Intel (`native_intel = true`): selects `intel/` for both heaps,
        //    even if `LARP_COMMITTED_GUARD=0` (`guard = false`) is forced!
        for guard in [false, true] {
            let m1 = super::select_variant(H, "compute", &portable_full, guard, true, false, false, false)
                .expect("1M intel");
            assert_eq!(m1.path, std::path::Path::new("intel/2561af9577c47289.compute.dxil"));

            let m2 = super::select_variant(H, "compute", &portable_full, guard, true, false, false, true)
                .expect("2M intel");
            assert_eq!(m2.path, std::path::Path::new("intel/heap-2097152/2561af9577c47289.compute.dxil"));
        }

        // 3. Missing `intel/` variant on native Intel falls back safely to portable (both heaps).
        let mut portable_no_intel = stub("2561af9577c47289.compute.dxil");
        portable_no_intel.wide = Some(Box::new(stub("heap-2097152/2561af9577c47289.compute.dxil")));
        assert_eq!(
            super::select_variant(H, "compute", &portable_no_intel, true, true, false, false, false)
                .expect("fallback 1M")
                .path,
            std::path::Path::new("2561af9577c47289.compute.dxil")
        );
        assert_eq!(
            super::select_variant(H, "compute", &portable_no_intel, true, true, false, false, true)
                .expect("fallback 2M")
                .path,
            std::path::Path::new("heap-2097152/2561af9577c47289.compute.dxil")
        );

        // 4. Missing `intel/heap-2097152/` falls back to portable `heap-2097152/`, and missing
        //    both wide variants returns `None` (safe fallback to translation).
        let mut portable_no_intel_wide = stub("2561af9577c47289.compute.dxil");
        portable_no_intel_wide.wide = Some(Box::new(stub("heap-2097152/2561af9577c47289.compute.dxil")));
        portable_no_intel_wide.intel = Some(Box::new(stub("intel/2561af9577c47289.compute.dxil")));
        assert_eq!(
            super::select_variant(H, "compute", &portable_no_intel_wide, true, true, false, false, true)
                .expect("fallback to portable 2M")
                .path,
            std::path::Path::new("heap-2097152/2561af9577c47289.compute.dxil")
        );

        let mut no_wide_at_all = stub("2561af9577c47289.compute.dxil");
        no_wide_at_all.intel = Some(Box::new(stub("intel/2561af9577c47289.compute.dxil")));
        assert!(super::select_variant(H, "compute", &no_wide_at_all, true, true, false, false, true).is_none());
        assert!(super::select_variant(H, "compute", &no_wide_at_all, true, false, false, false, true).is_none());

        // 5. Non-hardware-variant ray-query replacement (`3592426e3e9142d8`) still honors `guard`.
        let mut rq = stub("3592426e3e9142d8.compute.dxil");
        rq.intel = Some(Box::new(stub("intel/3592426e3e9142d8.compute.dxil")));
        assert_eq!(
            super::select_variant("3592426e3e9142d8", "compute", &rq, true, false, false, false, false)
                .expect("forced committed guard")
                .path,
            std::path::Path::new("intel/3592426e3e9142d8.compute.dxil")
        );
        assert_eq!(
            super::select_variant("3592426e3e9142d8", "compute", &rq, false, true, false, false, false)
                .expect("guard off")
                .path,
            std::path::Path::new("3592426e3e9142d8.compute.dxil")
        );
    }

    #[test]
    fn intel_hpg_only_replacement_selection_and_gating() {
        const HPG_HASHES: [&str; 3] = [
            "2cc4c197ee29e291",
            "d3e5b737ea7cc150",
            "55d2bce91ec9abcc",
        ];
        let stub = |path: &str, hpg_only: bool| super::File {
            path: std::path::PathBuf::from(path),
            bytes: Vec::new(),
            digest_set: false,
            bindings: Vec::new(),
            views: Vec::new(),
            heap: false,
            interface: None,
            wide: None,
            od: None,
            intel: None,
            intel_only: false,
            intel_hpg_only: hpg_only,
        };

        for hash in HPG_HASHES {
            let rel_1m = format!("intel-hpg/{hash}.compute.dxil");
            let rel_2m = format!("intel-hpg/heap-2097152/{hash}.compute.dxil");
            let mut hpg_file = stub(&rel_1m, true);
            hpg_file.wide = Some(Box::new(stub(&rel_2m, false)));

            // Admitted ONLY when native_intel_xe_hpg && table_atomics (1M and 2M heaps).
            for guard in [false, true] {
                let m1 = super::select_variant(hash, "compute", &hpg_file, guard, true, true, true, false)
                    .expect("Xe-HPG + table_atomics 1M");
                assert_eq!(m1.path, std::path::Path::new(&rel_1m));

                let m2 = super::select_variant(hash, "compute", &hpg_file, guard, true, true, true, true)
                    .expect("Xe-HPG + table_atomics 2M");
                assert_eq!(m2.path, std::path::Path::new(&rel_2m));
            }

            // Missing wide variant on 2M heap returns None (safe fallback to translation).
            let hpg_no_wide = stub(&rel_1m, true);
            assert!(
                super::select_variant(hash, "compute", &hpg_no_wide, true, true, true, true, true).is_none(),
                "{hash}: missing 2M wide variant must fail closed"
            );

            // Excluded hosts and disabled table_atomics MUST return None (both 1M and 2M).
            for &(label, guard, native_intel, native_hpg, table_atomics) in &[
                ("B580/B570/UMA (Intel non-HPG)", true, true, false, true),
                ("B580/B570/UMA guard=false", false, true, false, true),
                ("NVIDIA", false, false, false, false),
                ("NVIDIA forced guard", true, false, false, true),
                ("AMD", false, false, false, false),
                ("Wine", true, false, false, true),
                ("Xe-HPG with LARP_TABLE_ATOMICS=0", true, true, true, false),
            ] {
                for wide_heap in [false, true] {
                    assert!(
                        super::select_variant(
                            hash,
                            "compute",
                            &hpg_file,
                            guard,
                            native_intel,
                            native_hpg,
                            table_atomics,
                            wide_heap,
                        )
                        .is_none(),
                        "{hash} / {label} (wide_heap={wide_heap}) must reject intel_hpg_only replacement"
                    );
                }
            }

            // `host_build` test helper remains false for `intel_hpg_only`.
            assert!(super::host_build(&hpg_file, false).is_none());
            assert!(super::host_build(&hpg_file, true).is_none());

            // Misplaced / flattened root or `intel/` copy (`intel_hpg_only == false`) of reserved hash
            // MUST be refused on B580, atomics-off, and even Xe-HPG at selection time.
            for (kind, p1, p2) in [
                ("root", format!("{hash}.compute.dxil"), format!("heap-2097152/{hash}.compute.dxil")),
                ("intel", format!("intel/{hash}.compute.dxil"), format!("intel/heap-2097152/{hash}.compute.dxil")),
            ] {
                let mut misplaced = stub(&p1, false);
                misplaced.wide = Some(Box::new(stub(&p2, false)));
                for &(label, guard, native_intel, native_hpg, table_atomics) in &[
                    ("B580 misplaced", true, true, false, true),
                    ("Xe-HPG atomics-off misplaced", true, true, true, false),
                    ("Xe-HPG atomics-on misplaced", true, true, true, true),
                    ("NVIDIA misplaced", false, false, false, false),
                ] {
                    for wide_heap in [false, true] {
                        assert!(
                            super::select_variant(
                                hash,
                                "compute",
                                &misplaced,
                                guard,
                                native_intel,
                                native_hpg,
                                table_atomics,
                                wide_heap,
                            )
                            .is_none(),
                            "{hash} / {kind} / {label} (wide_heap={wide_heap}) must refuse misplaced copy"
                        );
                    }
                }
            }
        }

        // Device-ID matrix backing `crate::host::is_intel_xe_hpg()`:
        assert!(crate::host::is_xe_hpg_device(0x8086, 0x56a0)); // Arc A770
        assert!(crate::host::is_xe_hpg_device(0x8086, 0x56a1)); // Arc A750
        assert!(!crate::host::is_xe_hpg_device(0x8086, 0xe20b)); // Arc B580
        assert!(!crate::host::is_xe_hpg_device(0x8086, 0xe20c)); // Arc B570
        assert!(!crate::host::is_xe_hpg_device(0x8086, 0x64a0)); // Lunar Lake 130V UMA
        assert!(!crate::host::is_xe_hpg_device(0x8086, 0xb080)); // Panther Lake B390 UMA
        assert!(!crate::host::is_xe_hpg_device(0x10de, 0x56a0)); // NVIDIA
        assert!(!crate::host::is_xe_hpg_device(0x1002, 0x56a0)); // AMD

        // `read()` on a folder with misplaced root or `intel/` copies must refuse them and never load as non-HPG.
        let dir = std::env::temp_dir().join(format!(
            "larp_shader_replace_misplaced_hpg_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("intel")).expect("create temp dir");
        let dummy = synth_compute_dxil((6, 6), 5, (32, 32), (8, 4, 1));
        for hash in HPG_HASHES {
            std::fs::write(dir.join(format!("{hash}.compute.dxil")), &dummy).unwrap();
            std::fs::write(dir.join(format!("intel/{hash}.compute.dxil")), &dummy).unwrap();
        }
        let loaded = super::read(&dir).expect("read folder with misplaced root/intel copies");
        for hash in HPG_HASHES {
            assert!(
                !loaded.contains_key(&(hash.to_owned(), "compute")),
                "read() must refuse misplaced root/intel copy of {hash}.compute.dxil"
            );
        }
        // When valid `intel-hpg/` copies also exist beside misplaced root/intel copies, only `intel-hpg/` loads.
        std::fs::create_dir_all(dir.join("intel-hpg")).unwrap();
        for hash in HPG_HASHES {
            std::fs::write(dir.join(format!("intel-hpg/{hash}.compute.dxil")), &dummy).unwrap();
        }
        let loaded = super::read(&dir).expect("read folder with root + intel + intel-hpg copies");
        for hash in HPG_HASHES {
            let entry = loaded
                .get(&(hash.to_owned(), "compute"))
                .unwrap_or_else(|| panic!("valid intel-hpg copy of {hash} must still load"));
            assert!(entry.intel_hpg_only, "{hash}: loaded entry must retain intel_hpg_only=true");
            assert!(super::select_variant(hash, "compute", entry, true, true, false, true, false).is_none());
            assert!(super::select_variant(hash, "compute", entry, true, true, true, false, false).is_none());
            assert!(super::select_variant(hash, "compute", entry, true, true, true, true, false).is_some());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_identity_tracks_intel_hpg_variants() {
        let dir = std::env::temp_dir().join(format!(
            "larp_shader_replace_intel_hpg_id_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mut prev_id = super::folder_identity(&dir);
        let hpg = dir.join("intel-hpg");
        let hpg_wide = hpg.join("heap-2097152");
        std::fs::create_dir_all(&hpg_wide).expect("create intel-hpg/heap-2097152");
        for hash in ["2cc4c197ee29e291", "d3e5b737ea7cc150", "55d2bce91ec9abcc"] {
            let file1 = hpg.join(format!("{hash}.compute.dxil"));
            std::fs::write(&file1, b"v1").expect("write 1M hpg");
            let id1 = super::folder_identity(&dir);
            assert_ne!(prev_id, id1, "adding intel-hpg/{hash} must change folder_identity");

            std::fs::write(&file1, b"v2").expect("update 1M hpg");
            let id2 = super::folder_identity(&dir);
            assert_ne!(id1, id2, "modifying intel-hpg/{hash} must change folder_identity");

            let file2 = hpg_wide.join(format!("{hash}.compute.dxil"));
            std::fs::write(&file2, b"w1").expect("write 2M hpg");
            let id3 = super::folder_identity(&dir);
            assert_ne!(id2, id3, "adding intel-hpg/heap-2097152/{hash} must change folder_identity");
            prev_id = id3;
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn live_b580_debug_layer_c4c_compute_psos() {
        use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, ID3DBlob};
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::*;
        use windows::core::Interface;

        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.expect("DXGI factory");
        let mut intel_adapter = None;
        let mut adapter_name = String::new();
        for i in 0.. {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
                break;
            };
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.VendorId == 0x8086 {
                let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
                intel_adapter = Some(adapter);
                break;
            }
        }
        let Some(adapter) = intel_adapter else {
            eprintln!("SKIP live_b580_debug_layer_c4c_compute_psos: no Intel adapter found");
            return;
        };

        let mut debug: Option<ID3D12Debug> = None;
        unsafe { D3D12GetDebugInterface(&mut debug) }.expect("D3D12 Debug Layer");
        unsafe { debug.as_ref().unwrap().EnableDebugLayer() };

        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice on Intel adapter");
        let device = device.expect("device");
        let info_queue: ID3D12InfoQueue = device.cast().expect("ID3D12InfoQueue");
        unsafe { info_queue.ClearStoredMessages() };

        let srv = |register: u32, space: u32| D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: register,
                    RegisterSpace: space,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let params = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 8,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            srv(252, 1),
            srv(253, 1),
        ];
        let sampler = |reg: u32, compare: bool| D3D12_STATIC_SAMPLER_DESC {
            Filter: if compare {
                D3D12_FILTER_COMPARISON_MIN_MAG_MIP_LINEAR
            } else {
                D3D12_FILTER_MIN_MAG_MIP_LINEAR
            },
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: if compare {
                D3D12_COMPARISON_FUNC_LESS_EQUAL
            } else {
                D3D12_COMPARISON_FUNC_ALWAYS
            },
            MaxLOD: f32::MAX,
            ShaderRegister: reg,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            ..Default::default()
        };
        let make_rs = |samplers: &[D3D12_STATIC_SAMPLER_DESC]| -> ID3D12RootSignature {
            let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
                Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                    Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                        NumParameters: params.len() as u32,
                        pParameters: params.as_ptr(),
                        NumStaticSamplers: samplers.len() as u32,
                        pStaticSamplers: samplers.as_ptr(),
                        Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
                    },
                },
            };
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            if let Err(e) = unsafe { D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, Some(&mut err)) } {
                let msg = err
                    .map(|b| unsafe {
                        String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize())).into_owned()
                    })
                    .unwrap_or_default();
                panic!("root signature serialize failed: {e}: {msg}");
            }
            let blob = blob.expect("rs blob");
            let rs_bytes = unsafe {
                std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
            };
            unsafe { device.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature")
        };

        let rs_191 = make_rs(&[
            sampler(0, false), sampler(1, false), sampler(2, false), sampler(3, true),
            sampler(4, false),
        ]);

        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("shader-replace");
        let cases: [(&str, &ID3D12RootSignature); 6] = [
            ("191ecaed66eea3b1.compute.dxil", &rs_191),
            ("heap-2097152/191ecaed66eea3b1.compute.dxil", &rs_191),
            ("nvidia-od/191ecaed66eea3b1.compute.dxil", &rs_191),
            ("nvidia-od/heap-2097152/191ecaed66eea3b1.compute.dxil", &rs_191),
            ("intel/191ecaed66eea3b1.compute.dxil", &rs_191),
            ("intel/heap-2097152/191ecaed66eea3b1.compute.dxil", &rs_191),
        ];
        for (rel, rs) in cases {
            let path = base.join(rel);
            let dxil = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: unsafe { std::mem::transmute_copy(rs) },
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: dxil.as_ptr().cast(),
                    BytecodeLength: dxil.len(),
                },
                ..Default::default()
            };
            let created: windows::core::Result<ID3D12PipelineState> =
                unsafe { device.CreateComputePipelineState(&pso_desc) };
            if let Err(e) = created {
                let count = unsafe { info_queue.GetNumStoredMessagesAllowedByRetrievalFilter() };
                let mut msgs = Vec::new();
                for i in 0..count {
                    let mut len = 0usize;
                    if unsafe { info_queue.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u8; len];
                    let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if unsafe { info_queue.GetMessage(i, Some(msg_ptr), &mut len) }.is_err() {
                        continue;
                    }
                    let msg = unsafe { &*msg_ptr };
                    let text = unsafe {
                        let bytes = std::slice::from_raw_parts(msg.pDescription.cast::<u8>(), msg.DescriptionByteLength);
                        String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes)).into_owned()
                    };
                    msgs.push(format!("[sev={} id={}] {text}", msg.Severity.0, msg.ID.0));
                }
                panic!("CreateComputePipelineState({rel}) on {adapter_name}: {e}\n{}", msgs.join("\n"));
            }
        }

        let count = unsafe { info_queue.GetNumStoredMessagesAllowedByRetrievalFilter() };
        let mut issues = Vec::new();
        for i in 0..count {
            let mut len = 0usize;
            if unsafe { info_queue.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if unsafe { info_queue.GetMessage(i, Some(msg_ptr), &mut len) }.is_err() {
                continue;
            }
            let msg = unsafe { &*msg_ptr };
            if matches!(
                msg.Severity,
                D3D12_MESSAGE_SEVERITY_CORRUPTION
                    | D3D12_MESSAGE_SEVERITY_ERROR
                    | D3D12_MESSAGE_SEVERITY_WARNING
            ) {
                let text = unsafe {
                    let bytes = std::slice::from_raw_parts(msg.pDescription.cast::<u8>(), msg.DescriptionByteLength);
                    String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes)).into_owned()
                };
                issues.push(format!("[sev={} id={}] {text}", msg.Severity.0, msg.ID.0));
            }
        }
        eprintln!(
            "live_b580_debug_layer_c4c_compute_psos: adapter={adapter_name} variants={} stored_msgs={count} issues={}",
            cases.len(),
            issues.len()
        );
        assert!(
            issues.is_empty(),
            "D3D12 Debug Layer reported {} errors/warnings on {adapter_name}:\n{}",
            issues.len(),
            issues.join("\n")
        );
    }

    #[test]
    fn rejects_missing_or_late_sync() {
        let check = |code: &str| ordered(code, "store;", "load;", 1);
        assert!(check(&format!("{{store;{SYNC}load;}}")));
        assert!(!check("{store;load;}"));
        assert!(!check(&format!("{{store;load;{SYNC}}}")));
    }

    #[test]
    fn rejects_sync_inside_either_lane_branch() {
        let check = |code: &str| ordered(code, "_77[512u] = _33649;", "_77[512u]", 2);
        let start = "{{if (_35269){if (_35315){_77[512u] = _33649;";
        let end = "if (runTail){uint x = _77[512u];}}}";
        assert!(check(&[start, "}}", SYNC, end].concat()));
        assert!(!check(&[start, "}", SYNC, "}", end].concat()));
        assert!(!check(&[start, SYNC, "}}", end].concat()));
    }

    #[test]
    fn wave_range_refusal_checks_overlap_with_host_range() {
        use super::wave_range_refusal;
        // Non-compute or undeclared (0, 0) / (0, u32::MAX) / None never refuse, even on unknown hosts.
        assert!(wave_range_refusal("pixel", Some((16, 16)), Some((32, 32))).is_none());
        assert!(wave_range_refusal("compute", Some((0, 0)), Some((32, 32))).is_none());
        assert!(wave_range_refusal("compute", Some((0, 0)), None).is_none());
        assert!(wave_range_refusal("compute", Some((0, u32::MAX)), None).is_none());
        assert!(wave_range_refusal("compute", Some((0, u32::MAX)), Some((32, 32))).is_none());
        assert!(wave_range_refusal("compute", None, Some((32, 32))).is_none());
        // Reversed declared range refuses regardless of host range.
        assert!(wave_range_refusal("compute", Some((64, 32)), Some((32, 64))).is_some());
        assert!(wave_range_refusal("compute", Some((64, 32)), None).is_some());
        // Fail closed when a compute replacement declares [WaveSize] and host range is unknown.
        assert!(wave_range_refusal("compute", Some((16, 16)), None).is_some());
        assert!(wave_range_refusal("compute", Some((32, 32)), None).is_some());
        assert!(wave_range_refusal("compute", Some((32, 32)), Some((0, 0))).is_some());
        // Exact match or overlap succeeds.
        assert!(wave_range_refusal("compute", Some((16, 16)), Some((16, 32))).is_none());
        assert!(wave_range_refusal("compute", Some((32, 32)), Some((32, 64))).is_none());
        assert!(wave_range_refusal("compute", Some((16, 32)), Some((32, 32))).is_none());
        // Disjoint range refuses (e.g. [WaveSize(16)] on NVIDIA 32..=32 or AMD 32..=64).
        assert!(wave_range_refusal("compute", Some((16, 16)), Some((32, 32))).is_some());
        assert!(wave_range_refusal("compute", Some((16, 16)), Some((32, 64))).is_some());
        assert!(wave_range_refusal("compute", Some((64, 64)), Some((16, 32))).is_some());
        assert!(wave_range_refusal("compute", Some((64, 0)), Some((16, 32))).is_some());
        assert!(wave_range_refusal("compute", Some((0, 16)), Some((32, 64))).is_some());
    }

    #[test]
    fn compute_psv_stage_refusal_rejects_non_compute_stage() {
        use super::compute_psv_stage_refusal;
        fn synth_compute_dxil(psv_stage: Option<u8>) -> Vec<u8> {
            let mut dxil_part = vec![0u8; 28];
            let ver = (5u32 << 16) | (6u32 << 4) | 6u32; // Compute SM 6.6
            dxil_part[0..4].copy_from_slice(&ver.to_le_bytes());
            dxil_part[4..8].copy_from_slice(&7u32.to_le_bytes());
            dxil_part[8..12].copy_from_slice(b"DXIL");
            dxil_part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
            dxil_part[16..20].copy_from_slice(&16u32.to_le_bytes());
            dxil_part[20..24].copy_from_slice(&4u32.to_le_bytes());
            dxil_part[24..28].copy_from_slice(&[0x42, 0x43, 0xC0, 0xDE]);

            let mut parts: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"DXIL", dxil_part)];
            if let Some(stage_byte) = psv_stage {
                let mut psv = vec![0u8; 4 + 48];
                psv[0..4].copy_from_slice(&48u32.to_le_bytes());
                psv[4 + 24] = stage_byte;
                psv[4 + 36..4 + 40].copy_from_slice(&64u32.to_le_bytes());
                psv[4 + 40..4 + 44].copy_from_slice(&1u32.to_le_bytes());
                psv[4 + 44..4 + 48].copy_from_slice(&1u32.to_le_bytes());
                parts.push((b"PSV0", psv));
            }
            let header_len = 32 + parts.len() * 4;
            let mut out = vec![0u8; header_len];
            out[0..4].copy_from_slice(b"DXBC");
            out[20..24].copy_from_slice(&1u32.to_le_bytes());
            out[28..32].copy_from_slice(&(parts.len() as u32).to_le_bytes());
            for (i, (cc, data)) in parts.into_iter().enumerate() {
                let off = out.len() as u32;
                out[32 + i * 4..36 + i * 4].copy_from_slice(&off.to_le_bytes());
                out.extend_from_slice(cc);
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&data);
            }
            let total = out.len() as u32;
            out[24..28].copy_from_slice(&total.to_le_bytes());
            out
        }

        let valid_compute = synth_compute_dxil(Some(5));
        assert!(compute_psv_stage_refusal("compute", &valid_compute).is_none());
        let no_psv = synth_compute_dxil(None);
        assert!(compute_psv_stage_refusal("compute", &no_psv).is_none());
        // Non-compute PSV0 stage (0 = Pixel, 1 = Vertex) must refuse for compute replacements.
        let pixel_psv = synth_compute_dxil(Some(0));
        assert!(compute_psv_stage_refusal("compute", &pixel_psv).is_some());
        let vertex_psv = synth_compute_dxil(Some(1));
        assert!(compute_psv_stage_refusal("compute", &vertex_psv).is_some());
        // Non-compute stages are unaffected.
        assert!(compute_psv_stage_refusal("pixel", &pixel_psv).is_none());
    }

    #[test]
    fn compute_psv_stage_refusal_decodes_36_byte_psv1_without_numthreads() {
        use super::{compute_dxil_meta, compute_psv_stage_refusal};

        let mut dxil_part = vec![0u8; 28];
        let ver = (5u32 << 16) | (6u32 << 4) | 6u32; // Compute SM 6.6
        dxil_part[0..4].copy_from_slice(&ver.to_le_bytes());
        dxil_part[4..8].copy_from_slice(&7u32.to_le_bytes());
        dxil_part[8..12].copy_from_slice(b"DXIL");
        dxil_part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
        dxil_part[16..20].copy_from_slice(&16u32.to_le_bytes());
        dxil_part[20..24].copy_from_slice(&4u32.to_le_bytes());
        dxil_part[24..28].copy_from_slice(&[0x42, 0x43, 0xC0, 0xDE]);

        // 36-byte PSVRuntimeInfo1 with stage = 0 (Pixel) and 0 resource bindings.
        let mut psv = vec![0u8; 4 + 36 + 4];
        psv[0..4].copy_from_slice(&36u32.to_le_bytes());
        psv[4 + 24] = 0; // Pixel stage
        psv[4 + 36..4 + 40].copy_from_slice(&0u32.to_le_bytes()); // 0 resource bindings

        let parts: [(&[u8; 4], Vec<u8>); 2] = [(b"DXIL", dxil_part), (b"PSV0", psv)];
        let header_len = 32 + parts.len() * 4;
        let mut dxil = vec![0u8; header_len];
        dxil[0..4].copy_from_slice(b"DXBC");
        dxil[20..24].copy_from_slice(&1u32.to_le_bytes());
        dxil[28..32].copy_from_slice(&(parts.len() as u32).to_le_bytes());
        for (i, (cc, data)) in parts.into_iter().enumerate() {
            let off = dxil.len() as u32;
            dxil[32 + i * 4..36 + i * 4].copy_from_slice(&off.to_le_bytes());
            dxil.extend_from_slice(cc);
            dxil.extend_from_slice(&(data.len() as u32).to_le_bytes());
            dxil.extend_from_slice(&data);
        }
        let total = dxil.len() as u32;
        dxil[24..28].copy_from_slice(&total.to_le_bytes());

        let meta = compute_dxil_meta(&dxil).expect("compute meta from 36-byte PSV1");
        assert_eq!(meta.psv_stage, Some(0));
        assert_eq!(meta.numthreads, None);
        assert!(compute_psv_stage_refusal("compute", &dxil).is_some());
    }

    #[test]
    fn auto_declare_strides_only_adds_slot_strides_srv() {
        use larp_shader::emit::{ROOT_CBV_SPACE, SLOT_STRIDES};
        use super::{Binding, auto_declare_strides, declared};

        let mut host = super::HostShader {
            stage: larp_shader::HwStage::Cs,
            dxil: Vec::new(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        };
        let stride_binding = Binding {
            kind: 4,
            space: ROOT_CBV_SPACE,
            lower: u32::from(SLOT_STRIDES),
            upper: u32::from(SLOT_STRIDES),
            structure: false,
        };
        assert!(!declared(&host, &stride_binding, u32::from(SLOT_STRIDES)));
        assert!(auto_declare_strides(&mut host, &[stride_binding]));
        assert!(declared(&host, &stride_binding, u32::from(SLOT_STRIDES)));
        assert!(!auto_declare_strides(&mut host, &[stride_binding]));
        assert_eq!(host.root_srvs.iter().filter(|&&s| s == SLOT_STRIDES).count(), 1);

        // Unrelated SRV or structure binding must remain undeclared.
        let other = Binding { kind: 4, space: ROOT_CBV_SPACE, lower: 99, upper: 99, structure: false };
        let rtas = Binding {
            kind: 4,
            space: ROOT_CBV_SPACE,
            lower: u32::from(SLOT_STRIDES),
            upper: u32::from(SLOT_STRIDES),
            structure: true,
        };
        assert!(!auto_declare_strides(&mut host, &[other, rtas]));
        assert!(!declared(&host, &other, 99));
        assert!(!declared(&host, &rtas, u32::from(SLOT_STRIDES)));
    }

    #[test]
    fn replacement_prefix_24() {
        for lane in 0u32..128 {
            let mask = if lane >= 32 { u32::MAX } else { (1u32 << (lane & 31)) - 1 };
            assert_eq!(mask.count_ones(), lane.min(32), "lane {lane}");
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
        let old = "countbits((WaveGetLaneIndex() >= 32u) ? 4294967295u : ((1u << (WaveGetLaneIndex() & 31u)) - 1u))";
        let new = "min(WaveGetLaneIndex(), 32u)";
        let cases = [
            ("1250dc0656b3c091.compute.hlsl", 13usize),
            ("381ef16494cc782d.compute.hlsl", 7usize),
            ("3592426e3e9142d8.compute.hlsl", 4usize),
        ];
        for (file, expected) in cases {
            let src = std::fs::read_to_string(dir.join(file)).expect(file);
            assert_eq!(src.matches(old).count(), 0, "{file} still has unclipped all-ones prefix");
            assert_eq!(src.matches(new).count(), expected, "{file} clipped prefix count");
        }
    }

    #[test]
    fn fog_two_wave_contract() {
        // SLM savings: g_meet[2][16][8] (1024 B) -> g_meet[2][2][8] (128 B) = 896 B saved.
        let old_bytes = 2usize * 16 * 8 * 4;
        let new_bytes = 2usize * 2 * 8 * 4;
        assert_eq!(old_bytes - new_bytes, 896);

        // Two-wave meeting/reduction oracle across both leader orders, alternating sets,
        // partial masks, and empty contributions.
        let run_meetings = |leader_order: [usize; 2]| {
            let mut g_meet = [[[0u32; 8]; 2]; 2];
            let mut meet_set = 0usize;
            let mut next_set = || {
                let m = meet_set;
                meet_set ^= 1;
                m
            };

            // Meeting 0 (set 0): partial masks in both waves for meet_minmax + meet_any.
            let m0 = next_set();
            let wave_vals: [(bool, u32, u32); 2] = [(true, 17, 42), (true, 9, 100)];
            for &w in &leader_order {
                let (any, lo, hi) = wave_vals[w];
                g_meet[m0][w][0] = u32::from(any);
                g_meet[m0][w][1] = lo;
                g_meet[m0][w][2] = hi;
            }
            let any = (0..2).fold(0u32, |a, k| a | g_meet[m0][k][0]) != 0;
            let lo = (0..2).fold(u32::MAX, |a, k| a.min(g_meet[m0][k][1]));
            let hi = (0..2).fold(0u32, |a, k| a.max(g_meet[m0][k][2]));
            assert!(any);
            assert_eq!((lo, hi), (9, 100));

            // Meeting 1 (set 1): empty wave 0, active wave 1 for meet_sums (wave 0 + wave 1 order).
            let m1 = next_set();
            assert_ne!(m0, m1);
            let sums: [([f32; 3], [f32; 3], u32); 2] = [
                ([0.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0),
                ([1.5, 2.25, 3.75], [0.5, 0.25, 0.125], 11),
            ];
            for &w in &leader_order {
                let (s, t, n) = sums[w];
                g_meet[m1][w][0] = s[0].to_bits();
                g_meet[m1][w][1] = s[1].to_bits();
                g_meet[m1][w][2] = s[2].to_bits();
                g_meet[m1][w][3] = t[0].to_bits();
                g_meet[m1][w][4] = t[1].to_bits();
                g_meet[m1][w][5] = t[2].to_bits();
                g_meet[m1][w][6] = n;
            }
            let sum_s: [f32; 3] = std::array::from_fn(|c| {
                f32::from_bits(g_meet[m1][0][c]) + f32::from_bits(g_meet[m1][1][c])
            });
            let sum_t: [f32; 3] = std::array::from_fn(|c| {
                f32::from_bits(g_meet[m1][0][3 + c]) + f32::from_bits(g_meet[m1][1][3 + c])
            });
            let count = g_meet[m1][0][6] + g_meet[m1][1][6];
            assert_eq!(sum_s, [1.5, 2.25, 3.75]);
            assert_eq!(sum_t, [0.5, 0.25, 0.125]);
            assert_eq!(count, 11);

            // Meeting 2 (reuses set 0): both waves empty.
            let m2 = next_set();
            assert_eq!(m2, m0);
            for &w in &leader_order {
                g_meet[m2][w][0] = 0;
            }
            assert_eq!(g_meet[m2][0][0] + g_meet[m2][1][0], 0);
        };
        run_meetings([0, 1]);
        run_meetings([1, 0]);

        // Source contract on all three fog compute shaders.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
        for file in [
            "926c46bab3b86bd6.compute.hlsl",
            "6871d6e4b3ac9a10.compute.hlsl",
            "a10179ab7eda0dc3.compute.hlsl",
        ] {
            let src = std::fs::read_to_string(dir.join(file)).expect(file);
            assert!(src.contains("static const uint MAX_WAVES = 2u;"), "{file} MAX_WAVES != 2u");
            assert!(!src.contains("static const uint MAX_WAVES = 16u;"), "{file} still has 16u");
            assert!(src.contains("groupshared uint g_meet[2][MAX_WAVES][8];"), "{file} g_meet layout");
            assert!(src.contains("[WaveSize(32)]"), "{file} missing [WaveSize(32)]");
            assert!(src.contains("[numthreads(64, 1, 1)]"), "{file} missing [numthreads(64, 1, 1)]");
        }
    }

    #[test]
    fn range_scale_endpoints() {
        let range_scale_255 = |d: f32| -> f32 {
            let bits = d.to_bits();
            if bits == 0x437f_0000 {
                return 1.0f32;
            }
            if bits == 0xc37f_0000 {
                return -1.0f32;
            }
            f32::from_bits(0x437e_ffff) * (1.0f32 / d)
        };
        let raw_scale = |d: f32| -> f32 { f32::from_bits(0x437e_ffff) * (1.0f32 / d) };

        // Full signed integer range -255..=255.
        for di in -255i32..=255i32 {
            let d = di as f32;
            let got = range_scale_255(d);
            match di {
                255 => assert_eq!(got.to_bits(), 0x3f80_0000),
                -255 => assert_eq!(got.to_bits(), 0xbf80_0000),
                0 => assert_eq!(got.to_bits(), 0x7f80_0000),
                _ => assert_eq!(got.to_bits(), raw_scale(d).to_bits(), "d={di}"),
            }
        }
        // Synthetic -0.0 must preserve IEEE -Inf (no epsilon or clamp).
        assert_eq!(range_scale_255(-0.0f32).to_bits(), 0xff80_0000);

        // Exhaustive 256 x 256 byte pairs.
        for a in 0u32..=255 {
            for b in 0u32..=255 {
                let d = (a as f32) - (b as f32);
                let got = range_scale_255(d);
                if a == 255 && b == 0 {
                    assert_eq!(got.to_bits(), 0x3f80_0000);
                } else if a == 0 && b == 255 {
                    assert_eq!(got.to_bits(), 0xbf80_0000);
                } else if a == b {
                    assert_eq!(got.to_bits(), 0x7f80_0000);
                } else {
                    assert_eq!(got.to_bits(), raw_scale(d).to_bits(), "({a}, {b})");
                }
            }
        }

        // Source contract on shaders/replace/19acd330dacc8f32.pixel.hlsl.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../shaders/replace/19acd330dacc8f32.pixel.hlsl");
        let src = std::fs::read_to_string(&path).expect("19acd330dacc8f32.pixel.hlsl");
        assert_eq!(src.matches("range_scale_255(").count(), 17);
        assert_eq!(src.matches("0x437effffu").count(), 1);
        assert_eq!(src.matches("0x3b808081u").count(), 101);
    }

    #[test]
    fn gc7_quarantine() {
        use super::{
            ComputePolicy, apply, compute_policy, is_gc7_compute, refuse_without_translation_policy,
            without_translation,
        };
        let gc7 = "90f66a7ce8cd6085";
        let gc3 = "915ed81ea580a276";

        // Exact compute-only policy matching.
        assert_eq!(compute_policy(gc7, "compute"), ComputePolicy::Gc7Strict);
        assert_eq!(compute_policy(gc3, "compute"), ComputePolicy::RefuseLooseGc3);
        assert!(is_gc7_compute(gc7, "compute"));
        assert!(!is_gc7_compute(gc3, "compute"));
        assert!(refuse_without_translation_policy(gc7, "compute").is_some());
        assert!(refuse_without_translation_policy(gc3, "compute").is_some());

        // Wrong stage must not match compute-only policy.
        for stage in ["pixel", "vertex", "mesh", ""] {
            assert_eq!(compute_policy(gc7, stage), ComputePolicy::Allow, "gc7 stage {stage}");
            assert_eq!(compute_policy(gc3, stage), ComputePolicy::Allow, "gc3 stage {stage}");
            assert!(refuse_without_translation_policy(gc7, stage).is_none());
            assert!(refuse_without_translation_policy(gc3, stage).is_none());
        }

        // Wrong hashes (including GC_2, GC_6, neighbors) and malformed keys must not match.
        for bad in [
            "8bbcbda6008eaa37",
            "df3aef23e6df0b24",
            "90f66a7ce8cd6084",
            "915ed81ea580a277",
            "90F66A7CE8CD6085",
            "915ED81EA580A276",
            "90f66a7ce8cd608",
            "90f66a7ce8cd60850",
            "90f66a7ce8cd608g",
            "",
        ] {
            assert_eq!(compute_policy(bad, "compute"), ComputePolicy::Allow, "key {bad}");
            assert!(!is_gc7_compute(bad, "compute"));
        }

        // Normal route leaves HostShader unmutated for both GC_7 and loose GC_3.
        let orig_dxil = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let mut host = super::HostShader {
            stage: larp_shader::HwStage::Cs,
            dxil: orig_dxil.clone(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: vec![252, 253],
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [3, 1],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        };
        assert!(apply(gc7, "compute", &mut host).is_none());
        assert_eq!(host.dxil, orig_dxil);
        assert_eq!(host.lds_meetings, [3, 1]);
        assert!(apply(gc3, "compute", &mut host).is_none());
        assert_eq!(host.dxil, orig_dxil);
        assert_eq!(host.lds_meetings, [3, 1]);

        // Translation-failure route refuses both GC_7 and loose GC_3 independently,
        // preserving the original translation error in `pipeline::resolve_untranslated_error`.
        let native = larp_shader::NativeProgram {
            stage: larp_shader::HwStage::Cs,
            wave64: false,
            vgprs: 0,
            layout: Vec::new(),
            used: Vec::new(),
            io: Default::default(),
            code: Vec::new(),
        };
        assert!(without_translation(gc7, "compute", &native).is_none());
        assert!(without_translation(gc3, "compute", &native).is_none());
        assert_eq!(
            crate::pipeline::preserved_translation_error(Some("original translator fault".to_owned())),
            "original translator fault"
        );
    }

    #[test]
    fn gc7_summary_interval() {
        // HLSL firstbitlow(x) = x.trailing_zeros(); unsigned firstbithigh(x) = 31 - x.leading_zeros().
        let interval = |raw_summary: u32| -> Option<(u32, u32)> {
            let bkt_mask = raw_summary & 0x1f;
            if bkt_mask == 0 {
                return None;
            }
            let lo = bkt_mask.trailing_zeros();
            let hi = 31 - bkt_mask.leading_zeros();
            Some((lo, hi))
        };

        // Enumerate all 32 low 5-bit masks.
        assert_eq!(interval(0x00), None);
        for low in 1u32..=0x1f {
            let (lo, hi) = interval(low).expect("nonzero low mask");
            assert!(lo <= hi && hi <= 4, "low={low:#x} -> ({lo}, {hi})");
            assert_ne!(low & (1 << lo), 0);
            assert_ne!(low & (1 << hi), 0);
            for b in 0..lo {
                assert_eq!(low & (1 << b), 0);
            }
            for b in (hi + 1)..5 {
                assert_eq!(low & (1 << b), 0);
            }
        }

        // Required edge and upper-bit poison cases.
        assert_eq!(interval(0x20), None);
        assert_eq!(interval(0x21), Some((0, 0)));
        assert_eq!(interval(0x11), Some((0, 4)));
        assert_eq!(interval(0x8000_0000), None);
        assert_eq!(interval(0xffff_ffe0), None);
        assert_eq!(interval(0x8000_0010), Some((4, 4)));
        assert_eq!(interval(0xffff_ffff), Some((0, 4)));

        // Upper-bound arithmetic across max bucket (4) and max bit (31).
        let max_vol_id = (4u32 << 5) + 31;
        let max_col_idx = (max_vol_id << 1) | 1;
        let max_frame_record_end = (max_vol_id * 9 + 10 + 1) * 16;
        assert_eq!(max_vol_id, 159);
        assert_eq!(max_col_idx, 319);
        assert_eq!(max_frame_record_end, 23_072);
    }

    #[test]
    fn gc7_one_wave_union() {
        // 8x4x1 threadgroup = 32 lanes.
        // Active lane 0 (lower half) sees summary 0x01 and word mask 0x0000_0001;
        // active lane 16 (upper half) sees summary 0x10 and word mask 0x0000_0002.
        let mut active = [false; 32];
        let mut summary = [0u32; 32];
        let mut word_bkt0 = [0u32; 32];
        active[0] = true;
        summary[0] = 0x01;
        word_bkt0[0] = 0x0000_0001;
        active[16] = true;
        summary[16] = 0x10;
        word_bkt0[16] = 0x0000_0002;

        let wave_or = |vals: &[u32; 32], start: usize, len: usize| -> u32 {
            (start..start + len)
                .filter(|&i| active[i])
                .fold(0u32, |acc, i| acc | vals[i])
        };

        // Single 32-lane logical wave sees the full union of both summary and data masks.
        let single_summary = wave_or(&summary, 0, 32) & 0x1f;
        let single_word = wave_or(&word_bkt0, 0, 32);
        assert_eq!(single_summary, 0x11);
        assert_eq!((single_summary.trailing_zeros(), 31 - single_summary.leading_zeros()), (0, 4));
        assert_eq!(single_word, 0x0000_0003);

        // Split 16-lane waves diverge on both OR sites (losing the opposite half's buckets and bits).
        let half0_summary = wave_or(&summary, 0, 16) & 0x1f;
        let half1_summary = wave_or(&summary, 16, 16) & 0x1f;
        let half0_word = wave_or(&word_bkt0, 0, 16);
        let half1_word = wave_or(&word_bkt0, 16, 16);
        assert_ne!(half0_summary, single_summary);
        assert_ne!(half1_summary, single_summary);
        assert_ne!(half0_word, single_word);
        assert_ne!(half1_word, single_word);

        // Verify GC_2 and GC_6 wrappers exclude GATHER_HAS_LOCAL_VOLUMES while GC_7 enables it.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
        let gc7_src = std::fs::read_to_string(dir.join("90f66a7ce8cd6085.compute.hlsl")).unwrap();
        let gc2_src = std::fs::read_to_string(dir.join("8bbcbda6008eaa37.compute.hlsl")).unwrap();
        let gc6_src = std::fs::read_to_string(dir.join("df3aef23e6df0b24.compute.hlsl")).unwrap();
        assert!(gc7_src.contains("#include \"view_heap_layout.hlsli\""));
        assert!(gc7_src.contains("#define GATHER_HAS_LOCAL_VOLUMES 1"));
        assert!(!gc7_src.contains("Wave=NONE"));
        assert!(gc2_src.contains("#define GATHER_HAS_LOCAL_VOLUMES 0"));
        assert!(gc6_src.contains("#define GATHER_HAS_LOCAL_VOLUMES 0"));
    }

    fn synth_compute_dxil(
        sm: (u8, u8),
        psv_stage: u8,
        wave: (u32, u32),
        threads: (u32, u32, u32),
    ) -> Vec<u8> {
        let mut dxil_part = Vec::new();
        let ver = (5u32 << 16) | (u32::from(sm.0) << 4) | u32::from(sm.1);
        dxil_part.extend_from_slice(&ver.to_le_bytes());
        dxil_part.extend_from_slice(&7u32.to_le_bytes()); // 28 bytes = 7 dwords
        dxil_part.extend_from_slice(b"DXIL");
        dxil_part.extend_from_slice(&((1u32 << 8) | 6).to_le_bytes());
        dxil_part.extend_from_slice(&16u32.to_le_bytes());
        dxil_part.extend_from_slice(&4u32.to_le_bytes());
        dxil_part.extend_from_slice(&[0x42, 0x43, 0xC0, 0xDE]);

        let mut psv_part = Vec::new();
        psv_part.extend_from_slice(&48u32.to_le_bytes());
        let mut info = [0u8; 48];
        info[16..20].copy_from_slice(&wave.0.to_le_bytes());
        info[20..24].copy_from_slice(&wave.1.to_le_bytes());
        info[24] = psv_stage;
        info[36..40].copy_from_slice(&threads.0.to_le_bytes());
        info[40..44].copy_from_slice(&threads.1.to_le_bytes());
        info[44..48].copy_from_slice(&threads.2.to_le_bytes());
        psv_part.extend_from_slice(&info);
        psv_part.extend_from_slice(&0u32.to_le_bytes());

        let parts: [(&[u8; 4], &[u8]); 2] = [(b"PSV0", &psv_part), (b"DXIL", &dxil_part)];
        let header_len = 32 + parts.len() * 4;
        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&1u32.to_le_bytes());
        let total_size = header_len + parts.iter().map(|(_, d)| 8 + d.len()).sum::<usize>();
        out.extend_from_slice(&(total_size as u32).to_le_bytes());
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        let mut off = header_len as u32;
        for (_, d) in &parts {
            out.extend_from_slice(&off.to_le_bytes());
            off += 8 + d.len() as u32;
        }
        for (fourcc, d) in &parts {
            out.extend_from_slice(*fourcc);
            out.extend_from_slice(&(d.len() as u32).to_le_bytes());
            out.extend_from_slice(d);
        }
        out
    }

    fn valid_gc7_host() -> super::HostShader {
        use larp_shader::emit::{SLOT_SHIFTS, SLOT_TABLES, StaticSampler, USER_GROUP_BASE, UserData};
        use larp_shader::{HwStage, RootType};
        let mut static_samplers = Vec::new();
        for i in 0..8 {
            let mut s = StaticSampler::from_words([0; 4]);
            if i == 7 {
                s.filter |= 0x80;
            } else {
                s.filter &= !0x80;
            }
            static_samplers.push(s);
        }
        super::HostShader {
            stage: HwStage::Cs,
            dxil: vec![1, 2, 3, 4],
            user_data: vec![
                UserData { index: 4, slot: 0, root: RootType::Table, dword: 0 },
                UserData { index: 5, slot: 1, root: RootType::Table, dword: 0 },
                UserData { index: 7, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 },
            ],
            samplers: vec![[0; 4]; 8],
            static_samplers,
            root_cbvs: Vec::new(),
            root_srvs: vec![SLOT_TABLES, SLOT_SHIFTS],
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    }

    #[test]
    fn gc7_eligibility_closed() {
        use super::{GC7_APPROVED_DIGESTS, gc7_verify_candidate};
        use crate::host::gc7_host_caps_eligible;

        const SM_6_6: u32 = 0x66;
        const SM_6_5: u32 = 0x65;

        // Host capability matrix: only native Windows Intel 0xe20b, SM >= 6.6, WaveOps, range containing 32.
        assert!(gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_6, true, Some((16, 32))));
        assert!(gc7_host_caps_eligible(true, false, true, 0xe20b, 0x67, true, Some((32, 32))));
        // Non-B580 adapters: Alchemist, UMA (7dxx / 64a0 / b080), NVIDIA/AMD (!is_intel), Wine, non-Windows.
        for dev in [0x56a0u32, 0x56a5, 0x7d55, 0x64a0, 0xb080, 0x0000] {
            assert!(!gc7_host_caps_eligible(true, false, true, dev, SM_6_6, true, Some((16, 32))));
        }
        assert!(!gc7_host_caps_eligible(true, false, false, 0xe20b, SM_6_6, true, Some((32, 32))));
        assert!(!gc7_host_caps_eligible(true, true, true, 0xe20b, SM_6_6, true, Some((16, 32))));
        assert!(!gc7_host_caps_eligible(false, false, true, 0xe20b, SM_6_6, true, Some((16, 32))));
        // SM < 6.6, !wave_ops, bad/unknown wave ranges.
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_5, true, Some((16, 32))));
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, 0, true, Some((16, 32))));
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_6, false, Some((16, 32))));
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_6, true, None));
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_6, true, Some((0, 32))));
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_6, true, Some((16, 16))));
        assert!(!gc7_host_caps_eligible(true, false, true, 0xe20b, SM_6_6, true, Some((64, 64))));

        let good_dxil = synth_compute_dxil((6, 6), 5, (32, 32), (8, 4, 1));
        let good_hex = blake3::hash(&good_dxil).to_hex().to_string();
        let host = valid_gc7_host();

        // Empty approved set fails closed on Commit 18 (or fails on mismatched digest).
        assert!(gc7_verify_candidate(true, false, &[], &good_dxil, true, &host).is_err());
        if GC7_APPROVED_DIGESTS.is_empty() {
            assert!(gc7_verify_candidate(true, false, GC7_APPROVED_DIGESTS, &good_dxil, true, &host).is_err());
        }

        // Exact matching approved entry passes for matching heap only.
        let approved = [(false, good_hex.as_str())];
        assert!(gc7_verify_candidate(true, false, &approved, &good_dxil, true, &host).is_ok());
        // Opposite heap rejected.
        assert!(gc7_verify_candidate(true, true, &approved, &good_dxil, true, &host).is_err());
        // Wrong digest rejected.
        let wrong_approved = [(false, "0000000000000000000000000000000000000000000000000000000000000000")];
        assert!(gc7_verify_candidate(true, false, &wrong_approved, &good_dxil, true, &host).is_err());
        // Unvalidated / dirty file rejected.
        assert!(gc7_verify_candidate(true, false, &approved, &good_dxil, false, &host).is_err());
        // Caps false rejected.
        assert!(gc7_verify_candidate(false, false, &approved, &good_dxil, true, &host).is_err());

        // Range-only wave_lanes (16, 32) or unspecified (0, 0) / (0, u32::MAX) rejected.
        for bad_wave in [(16, 32), (0, 0), (0, u32::MAX), (16, 16), (64, 64)] {
            let bad = synth_compute_dxil((6, 6), 5, bad_wave, (8, 4, 1));
            let hex = blake3::hash(&bad).to_hex().to_string();
            assert!(gc7_verify_candidate(true, false, &[(false, hex.as_str())], &bad, true, &host).is_err());
        }
        // Wrong numthreads or shader model < 6.6 rejected.
        for (sm, threads) in [((6, 5), (8, 4, 1)), ((6, 6), (64, 1, 1)), ((6, 6), (4, 8, 1))] {
            let bad = synth_compute_dxil(sm, 5, (32, 32), threads);
            let hex = blake3::hash(&bad).to_hex().to_string();
            assert!(gc7_verify_candidate(true, false, &[(false, hex.as_str())], &bad, true, &host).is_err());
        }

        // Interface checks: undersized b0, missing table 5, missing t253, sampler mismatch.
        let mut small_b0 = valid_gc7_host();
        small_b0.user_data.retain(|u| u.index < 7);
        assert!(gc7_verify_candidate(true, false, &approved, &good_dxil, true, &small_b0).is_err());

        let mut no_t253 = valid_gc7_host();
        no_t253.root_srvs.retain(|&s| s != larp_shader::emit::SLOT_SHIFTS);
        assert!(gc7_verify_candidate(true, false, &approved, &good_dxil, true, &no_t253).is_err());

        let mut bad_s7 = valid_gc7_host();
        bad_s7.static_samplers[7].filter &= !0x80;
        assert!(gc7_verify_candidate(true, false, &approved, &good_dxil, true, &bad_s7).is_err());

        let mut bad_s0 = valid_gc7_host();
        bad_s0.static_samplers[0].filter |= 0x80;
        assert!(gc7_verify_candidate(true, false, &approved, &good_dxil, true, &bad_s0).is_err());
    }

    #[test]
    fn gc7_final_pair() {
        use super::{GC7_APPROVED_DIGESTS, bindings, compute_dxil_meta, declared, gc7_verify_candidate};
        use crate::host::gc7_host_caps_eligible;

        assert_eq!(GC7_APPROVED_DIGESTS.len(), 2);
        assert!(!GC7_APPROVED_DIGESTS[0].0 && GC7_APPROVED_DIGESTS[1].0);
        assert_ne!(GC7_APPROVED_DIGESTS[0].1, GC7_APPROVED_DIGESTS[1].1);

        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shader-replace");
        let gc7_default_path = target.join("90f66a7ce8cd6085.compute.dxil");
        let gc7_wide_path = target.join("heap-2097152/90f66a7ce8cd6085.compute.dxil");
        if !gc7_default_path.is_file() || !gc7_wide_path.is_file() {
            return;
        }
        let default_bytes = std::fs::read(&gc7_default_path).unwrap();
        let wide_bytes = std::fs::read(&gc7_wide_path).unwrap();
        let default_hex = blake3::hash(&default_bytes).to_hex().to_string();
        let wide_hex = blake3::hash(&wide_bytes).to_hex().to_string();
        assert_eq!(default_hex, GC7_APPROVED_DIGESTS[0].1);
        assert_eq!(wide_hex, GC7_APPROVED_DIGESTS[1].1);

        // Both DXIL containers must be DXC-validated (non-zero DXBC digest) and carry
        // exact cs_6_6, PSV compute stage 5, WaveSize(32), numthreads(8, 4, 1).
        for (label, bytes) in [("default", &default_bytes), ("wide", &wide_bytes)] {
            assert_ne!(&bytes[4..20], &[0u8; 16], "{label} GC_7 missing DXBC digest");
            let meta = compute_dxil_meta(bytes).expect("GC_7 meta");
            assert_eq!(meta.shader_model, (6, 6), "{label} SM");
            assert_eq!(meta.psv_stage, Some(5), "{label} PSV stage");
            assert_eq!(meta.wave_lanes, Some((32, 32)), "{label} wave_lanes");
            assert_eq!(meta.numthreads, Some((8, 4, 1)), "{label} numthreads");
        }

        let host = valid_gc7_host();
        // Every PSV0 binding in both compiled GC_7 DXILs must be declared by the verified interface.
        for bytes in [&default_bytes, &wide_bytes] {
            let c = larp_shader::Container::parse(bytes).unwrap();
            for b in bindings(&c).unwrap() {
                assert!(b.upper >= b.lower && b.upper - b.lower < 256);
                for r in b.lower..=b.upper {
                    assert!(declared(&host, &b, r), "undeclared binding {b} reg {r}");
                }
            }
        }

        // Exact matching heap passes on eligible B580 host; opposite heap is rejected.
        let b580_ok = gc7_host_caps_eligible(true, false, true, 0xe20b, 0x66, true, Some((16, 32)));
        assert!(b580_ok);
        assert!(gc7_verify_candidate(b580_ok, false, GC7_APPROVED_DIGESTS, &default_bytes, true, &host).is_ok());
        assert!(gc7_verify_candidate(b580_ok, true, GC7_APPROVED_DIGESTS, &wide_bytes, true, &host).is_ok());
        assert!(gc7_verify_candidate(b580_ok, true, GC7_APPROVED_DIGESTS, &default_bytes, true, &host).is_err());
        assert!(gc7_verify_candidate(b580_ok, false, GC7_APPROVED_DIGESTS, &wide_bytes, true, &host).is_err());

        // Host matrix: excluded adapters always fail closed and preserve original HostShader.
        let excluded_hosts = [
            gc7_host_caps_eligible(true, false, true, 0x56a0, 0x66, true, Some((16, 32))), // Alchemist
            gc7_host_caps_eligible(true, false, true, 0x7d55, 0x66, true, Some((16, 32))), // Xe-LPG UMA
            gc7_host_caps_eligible(true, false, true, 0x64a0, 0x66, true, Some((16, 32))), // 130V UMA
            gc7_host_caps_eligible(true, false, true, 0xb080, 0x66, true, Some((16, 32))), // B390 UMA
            gc7_host_caps_eligible(true, false, false, 0xe20b, 0x66, true, Some((32, 32))), // NV/AMD
            gc7_host_caps_eligible(true, true, true, 0xe20b, 0x66, true, Some((16, 32))),  // Wine
        ];
        for caps in excluded_hosts {
            assert!(!caps);
            assert!(gc7_verify_candidate(caps, false, GC7_APPROVED_DIGESTS, &default_bytes, true, &host).is_err());
            assert!(gc7_verify_candidate(caps, true, GC7_APPROVED_DIGESTS, &wide_bytes, true, &host).is_err());
        }

        // Refusal restoration: host DXIL and metadata stay intact when candidate is refused,
        // and non-eligible host policy exclusion does NOT increment `REFUSED`.
        let mut preserved = valid_gc7_host();
        let orig_dxil = preserved.dxil.clone();
        assert!(gc7_verify_candidate(false, false, GC7_APPROVED_DIGESTS, &default_bytes, true, &preserved).is_err());
        assert_eq!(
            super::gc7_evaluate(false, false, GC7_APPROVED_DIGESTS, &default_bytes, true, &preserved),
            super::Gc7Decision::SkipIneligibleHost
        );
        assert!(matches!(
            super::gc7_evaluate(true, true, GC7_APPROVED_DIGESTS, &default_bytes, true, &preserved),
            super::Gc7Decision::Refuse(_)
        ));
        assert_eq!(preserved.dxil, orig_dxil);
        let refused_before = super::REFUSED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(super::apply("90f66a7ce8cd6085", "compute", &mut preserved).is_none());
        assert_eq!(
            super::REFUSED.load(std::sync::atomic::Ordering::Relaxed),
            refused_before,
            "non-eligible host policy exclusion must not increment REFUSED"
        );
        assert_eq!(preserved.dxil, orig_dxil);
    }

    #[test]
    fn nvidia_user_zero_gated_matches_local_constant_ud_graphics_shaders() {
        for &(hash, stage) in super::NVIDIA_USER_ZERO_GATED {
            assert!(super::is_nvidia_user_zero_gated(hash, stage), "missing {hash}.{stage}");
            assert!(!super::is_nvidia_user_zero_gated(hash, "compute"), "wrong stage matched {hash}");
        }
        assert_eq!(super::NVIDIA_USER_ZERO_GATED.len(), 10);
        // 19acd330dacc8f32 carries the `ud_zero` guard and stays active on NVIDIA.
        assert!(!super::is_nvidia_user_zero_gated("19acd330dacc8f32", "pixel"));
        assert!(!super::is_nvidia_user_zero_gated("0000000000000000", "pixel"));
    }

    #[test]
    fn bloom_composite_nonfinite_guard_without_fp16_cap() {
        let source = include_str!("../../../shaders/replace/7c649c422f6208e4.pixel.hlsl");
        let lines: Vec<&str> = source.lines().map(str::trim).collect();
        let sample_idx = lines
            .iter()
            .position(|&l| l == "float3 bloomRGB = bloomTex.Sample(s2, bloomUV).rgb;")
            .expect("bloomTex.Sample line");
        let mad_idx = lines
            .iter()
            .position(|&l| l == "color = mad(r040.x, expScale * bloomRGB, localExp * color);")
            .expect("bloom composite mad line");
        assert!(sample_idx < mad_idx, "guard window must precede composite mad");
        let between: Vec<&str> = lines[sample_idx + 1..mad_idx]
            .iter()
            .copied()
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            between,
            ["bloomRGB = all(isfinite(bloomRGB)) ? bloomRGB : 0.0f.xxx;"],
            "expected only the non-finite bloomRGB guard between sample and composite"
        );
        assert!(!source.contains("65504"), "7c649c422f6208e4 must not introduce a 65504 FP16 cap");
        assert!(!source.contains("finite_hdr"), "7c649c422f6208e4 must not import general finite_hdr");
        assert!(super::is_nvidia_user_zero_gated("7c649c422f6208e4", "pixel"));
    }
}
