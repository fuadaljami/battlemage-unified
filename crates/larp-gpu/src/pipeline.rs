//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    pub(crate) ambient: Option<crate::ambient::Role>,
    container: Arc<[u8]>,
    // Keep the ordinary hot translation inline; cold quad variant allocates only on success.
    translated: OnceLock<Option<Translated>>,
    /// A pixel program's quad mask variant ([`Shader::quad_translated`]).
    quad: OnceLock<Option<Box<Translated>>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table keeps in memory: containers and their bytes,
/// translations and their bytes.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
    ]
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    shader_hashed(stage, bytes, blake3::hash(bytes))
}

/// `full` was computed from these bytes, not from a pipeline's short recorded name.
fn shader_hashed(stage: &'static str, bytes: &[u8], full: blake3::Hash) -> Arc<Shader> {
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                ambient: (stage == "compute" && crate::rt::is_lite_gi())
                    .then(|| crate::ambient::role(bytes))
                    .flatten(),
                container: Arc::from(bytes),
                translated: OnceLock::new(),
                quad: OnceLock::new(),
            })
        })
        .clone()
}

/// A translated shader and the console resources its code reads.
pub(crate) struct Translated {
    /// Persistent translation metadata. Its `dxil` is always empty: the host
    /// bytecode lives in [`Translated::code`] and is read via [`Shader::dxil`].
    pub(crate) host: larp_shader::emit::HostShader,
    /// Evictable (or pinned) DXIL bytecode behind an independent leaf lock.
    pub(crate) code: Code,
    pub(crate) used: Vec<larp_shader::UsedResource>,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]);
    /// true when its code is not known.
    pub(crate) stores_by_address: bool,
    /// Whether it can store to textures through unordered access
    /// ([`stores_images`]); true when its code is not known.
    pub(crate) stores_images: bool,
    /// A compute program's thread-group size on the console (`numthreads`;
    /// a host group runs one console group, whatever its own size).
    pub(crate) threads: Option<[u32; 3]>,
    /// Its code is a replacement's (`crate::shader_replace`), not the translation's.
    pub(crate) replaced: bool,
    /// Original translated shader + interface preserved ONLY when a `GC_7` compute
    /// replacement was applied, enabling a single scoped `OtherError` PSO retry
    /// without reloading replaced code. Always `None` for every other shader.
    pub(crate) fallback: Option<Box<Translated>>,
}

/// Host DXIL bytecode separated from persistent [`Translated`] metadata so
/// reconstructible translations can be evicted from memory and reloaded on
/// demand while callers hold owned `Arc<[u8]>` leases.
pub(crate) struct Code {
    /// BLAKE3 of the original bytecode, recorded before eviction so any reload
    /// must match original bytecode identity.
    digest: OnceLock<[u8; 32]>,
    len: usize,
    /// Pinned bytecode is never evicted (replacements, synthetic quad-mask
    /// pixel stages, or any entry with an empty/unavailable source container).
    pinned: bool,
    /// Independent leaf lock: no cache access, disk I/O, retranslation,
    /// allocation, or driver call runs while held.
    bytes: Mutex<Option<Arc<[u8]>>>,
    /// Weak handle to an active reload flight so concurrent readers coalesce
    /// and transient failures are dropped once the flight completes.
    reload: Mutex<std::sync::Weak<OnceLock<Result<Arc<[u8]>, String>>>>,
}

impl Code {
    /// Moves `host`'s DXIL out, leaving `host.dxil` empty.
    pub(crate) fn take(host: &mut larp_shader::emit::HostShader, pinned: bool) -> Self {
        Self::from_bytes(std::mem::take(&mut host.dxil), pinned)
    }

    fn from_bytes(bytes: Vec<u8>, pinned: bool) -> Self {
        let bytes: Arc<[u8]> = Arc::from(bytes);
        Self {
            digest: OnceLock::new(),
            len: bytes.len(),
            pinned,
            bytes: Mutex::new(Some(bytes)),
            reload: Mutex::default(),
        }
    }

    /// Original DXIL length in bytes, resident or evicted.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Whether this entry is pinned against eviction.
    pub(crate) fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Clones an owned lease to the DXIL bytes if currently resident.
    pub(crate) fn resident(&self) -> Option<Arc<[u8]>> {
        self.bytes.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Evicts non-pinned bytecode after recording its BLAKE3 digest outside the
    /// leaf lock; returns the taken `Arc` so the caller drops it unlocked.
    fn evict(&self) -> Option<Arc<[u8]>> {
        if self.pinned {
            return None;
        }
        if self.digest.get().is_none() {
            let bytes = self.resident()?;
            let _ = self.digest.get_or_init(|| *blake3::hash(&bytes).as_bytes());
        }
        self.bytes.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Returns a cloned lease to resident bytecode, or reloads unlocked via
    /// `again`, verifying bytecode length and BLAKE3 identity before publishing
    /// only if the slot is still empty.
    fn get_or_reload(&self, again: impl FnOnce() -> Result<Arc<[u8]>, String>) -> Result<Arc<[u8]>, String> {
        if let Some(bytes) = self.resident() {
            return Ok(bytes);
        }
        let flight = {
            let mut reload = self.reload.lock().unwrap_or_else(|e| e.into_inner());
            reload.upgrade().unwrap_or_else(|| {
                let flight = Arc::new(OnceLock::new());
                *reload = Arc::downgrade(&flight);
                flight
            })
        };
        // Both `self.bytes` and `self.reload` are released before running `again`.
        flight.get_or_init(|| self.reload_once(again)).clone()
    }

    fn reload_once(&self, again: impl FnOnce() -> Result<Arc<[u8]>, String>) -> Result<Arc<[u8]>, String> {
        if let Some(bytes) = self.resident() {
            return Ok(bytes);
        }
        let bytes = again()?;
        let expected = self
            .digest
            .get()
            .ok_or_else(|| "evicted shader code missing recorded digest".to_owned())?;
        if bytes.len() != self.len || blake3::hash(&bytes).as_bytes() != expected {
            return Err(format!(
                "reloaded shader code differs from original translation ({} bytes then, {} bytes now)",
                self.len,
                bytes.len()
            ));
        }
        let published = {
            let mut kept = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = kept.as_ref() {
                return Ok(Arc::clone(existing));
            }
            *kept = Some(Arc::clone(&bytes));
            bytes.len() as u64
        };
        KEPT[3].fetch_add(published, std::sync::atomic::Ordering::Relaxed);
        Ok(bytes)
    }
}

/// Reload successes and transient reload failures since process start.
static RELOADS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Evicts non-pinned DXIL bytecode from all shaders in the global table.
/// Called post-warmup and on `< 4 GiB` commit pressure.
///
/// Lock order: `SHADERS` is locked only to snapshot `Arc<Shader>` handles,
/// each `Code` leaf lock only to take its `Arc<[u8]>`, and memory is freed
/// with no lock held.
pub(crate) fn evict_dxil() -> (usize, usize) {
    let shaders: Vec<Arc<Shader>> = SHADERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or_else(Vec::new, |shaders| shaders.values().cloned().collect());
    let (slots, bytes) = evict_from(&shaders);
    if slots > 0 {
        use std::sync::atomic::Ordering::Relaxed;
        tracing::info!(
            translations = slots,
            freed_mib = format_args!("{:.1}", bytes as f64 / f64::from(1u32 << 20)),
            reloaded_since_start = RELOADS[0].load(Relaxed),
            reload_failures_since_start = RELOADS[1].load(Relaxed),
            "shaders: evicted reconstructible DXIL bytecode from memory; future PSO builds reload from shader cache"
        );
    }
    (slots, bytes)
}

/// Evicts reconstructible DXIL from `shaders`, skipping pinned entries
/// (replacements, synthetic stages, and empty containers).
fn evict_from(shaders: &[Arc<Shader>]) -> (usize, usize) {
    let (mut slots, mut bytes) = (0, 0);
    for shader in shaders {
        if shader.container.is_empty() {
            continue;
        }
        for t in published_translations(&shader.translated, [&shader.quad]) {
            if t.replaced || t.code.is_pinned() {
                continue;
            }
            if let Some(code) = t.code.evict() {
                slots += 1;
                bytes += code.len();
                // Dropped with no lock held.
                drop(code);
            }
        }
    }
    if bytes > 0 {
        let _ = KEPT[3].fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |kept| Some(kept.saturating_sub(bytes as u64)),
        );
    }
    (slots, bytes)
}

impl Shader {
    /// Raw console shader container bytes (read-only).
    pub(crate) fn container(&self) -> &[u8] {
        &self.container
    }

    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        timed(
            &self.translated,
            || {
                let zone = larp_tracy::zone!("shader translation", "{} {}", self.stage, self.hash);
                let mut done = translate(&self.container, false);
                drop(zone);
                // A program that does not translate, with a replacement whose interface is made
                // from the console layout (`shader_replace::without_translation`).
                let mut without = false;
                let mut orig_err: Option<String> = None;
                if let Err(e) = &done
                    && let Some(t) = untranslated(&self.container, &self.hash, self.stage)
                {
                    tracing::debug!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: does not translate, its replacement is used without a translation"
                    );
                    orig_err = Some(e.clone());
                    done = Ok(t);
                    without = true;
                }
                // `LARP_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("LARP_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done
                        && let Some(code) = t.code.resident()
                    {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &code[..]);
                    }
                }
                // Our own code for the program in place of the translation's, its bindings the
                // translation's (`shader_replace`); after the save, which keeps the translator's
                // output.
                match &mut done {
                    Ok(t) => {
                        let gc7_backup = if !without
                            && crate::shader_replace::is_gc7_compute(&self.hash, self.stage)
                        {
                            t.code.resident().map(|orig_bytes| {
                                Box::new(Translated {
                                    host: t.host.clone(),
                                    code: Code::from_bytes(orig_bytes.to_vec(), true),
                                    used: t.used.clone(),
                                    stores: t.stores,
                                    stores_by_address: t.stores_by_address,
                                    stores_images: t.stores_images,
                                    threads: t.threads,
                                    replaced: false,
                                    fallback: None,
                                })
                            })
                        } else {
                            None
                        };
                        let applied = crate::shader_replace::apply(&self.hash, self.stage, &mut t.host);
                        t.replaced = applied.is_some();
                        if t.replaced {
                            // Replacement DXIL is pinned and never evicted.
                            t.code = Code::take(&mut t.host, true);
                            t.fallback = gc7_backup;
                        }
                        if without && applied.is_none() {
                            done = Err(preserved_translation_error(orig_err));
                        }
                    }
                    Err(_) => crate::shader_replace::untranslated(&self.hash, self.stage),
                }
                if let Ok(t) = &done {
                    crate::halves::translated(&self.hash, self.stage, &t.host);
                    #[cfg(feature = "diagnostics")]
                    if let [made, left] = t.host.lds_meetings
                        && made + left > 0
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        LDS_MEETINGS[0].fetch_add(1, Relaxed);
                        LDS_MEETINGS[1].fetch_add(u64::from(made), Relaxed);
                        LDS_MEETINGS[2].fetch_add(u64::from(left), Relaxed);
                        tracing::debug!(
                            hash = %self.hash,
                            made,
                            left,
                            "console waves in two host waves: LDS meetings made, and left out where no LDS write lies \
                             since they met"
                        );
                    }
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(t.code.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                match &done {
                    Ok(t) => tracing::trace!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader: translated"
                    ),
                    // One of the title's known ones (#81): counted, and said in one line for all.
                    Err(e) if known::harmless(self.stage, &self.hash, e) => {
                        tracing::debug!(
                            stage = self.stage,
                            hash = %self.hash,
                            error = %e,
                            "shader: does not translate, its pipelines' draws are dropped (known, harmless, see #81)"
                        );
                        known::met();
                    }
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader: does not translate, its pipelines' draws are dropped"
                    ),
                }
                if let Some(e) = larp_shader::emit::live_quads_fell_back() {
                    tracing::debug!(
                        hash = %self.hash,
                        error = %e,
                        "killed lanes: leave at the kill in this program, which does not translate with them going on \
                         with their quad"
                    );
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() && self.stage == "pixel" {
                    let kills = larp_shader::emit::live_quad_kills(&self.container);
                    if kills > 0 {
                        use std::sync::atomic::Ordering::Relaxed;
                        LIVE_QUADS[0].fetch_add(1, Relaxed);
                        LIVE_QUADS[1].fetch_add(kills as u64, Relaxed);
                        tracing::trace!(hash = %self.hash, kills, "killed lanes go on with their quad");
                    }
                }
                #[cfg(feature = "diagnostics")]
                if done.is_ok() {
                    use std::sync::atomic::Ordering::Relaxed;
                    for (k, n) in larp_shader::emit::lane_reads(&self.container).into_iter().enumerate() {
                        if n > 0 {
                            LANE_READS[2 * k].fetch_add(1, Relaxed);
                            LANE_READS[2 * k + 1].fetch_add(n as u64, Relaxed);
                        }
                    }
                }
                done.ok()
            },
        )
    }

    /// A pixel program's quad mask variant, made on first use: its translation
    /// that begins by killing the pixels the draw's quad sample mask leaves out
    /// and is depth-tested after it runs
    /// (`larp_shader::emit::translate_quad_masked`). None for other stages or
    /// for a program that does not translate. When a replaced pixel shader is
    /// drawn with a quad sample mask (e.g. under-tree foliage shadow dither),
    /// falls back to translating `&self.container` with `quad_masked = true`
    /// while non-quad-masked draws continue using the replacement.
    pub(crate) fn quad_translated(&self) -> Option<&Translated> {
        timed_boxed(
            &self.quad,
            || {
                if self.stage != "pixel" {
                    return None;
                }
                let base = self.translated()?;
                if base.replaced {
                    tracing::debug!(
                        hash = %self.hash,
                        "quad mask variant: falling back to quad-masked translation for replaced pixel program"
                    );
                }
                let zone = larp_tracy::zone!("shader translation (quad mask variant)", "{}", self.hash);
                let done = translate(&self.container, true);
                drop(zone);
                match done {
                    Ok(t) => {
                        KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        KEPT[3].fetch_add(t.code.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        let first = depth_first(&self.container);
                        let stores = t.stores || t.stores_images;
                        tracing::trace!(
                            hash = %self.hash,
                            depth_tested_first_on_the_console = first,
                            stores,
                            "quad mask variant: translated"
                        );
                        #[cfg(feature = "diagnostics")]
                        crate::draw::quad_variant_translated(first, stores);
                        Some(t)
                    }
                    Err(e) => {
                        tracing::warn!(
                            hash = %self.hash,
                            error = %e,
                            "quad mask variant: does not translate, draws with a quad sample mask are drawn whole"
                        );
                        None
                    }
                }
            },
        )
    }

    /// Acquires an owned lease to the DXIL bytecode of `t`, reloading from the
    /// shader cache unlocked if [`evict_dxil`] evicted it. Revalidates both
    /// host-interface compatibility and original bytecode identity before
    /// publishing back into resident memory.
    pub(crate) fn dxil(&self, t: &Translated, quad: bool) -> Result<Arc<[u8]>, String> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut reloaded = false;
        let done = t.code.get_or_reload(|| {
            reloaded = true;
            self.reload_dxil(t, quad)
        });
        match &done {
            Ok(_) if reloaded => {
                RELOADS[0].fetch_add(1, Relaxed);
            }
            Err(error) if reloaded => {
                let failed = RELOADS[1].fetch_add(1, Relaxed) + 1;
                tracing::warn!(
                    stage = self.stage,
                    hash = %self.hash,
                    quad,
                    failed_since_start = failed,
                    %error,
                    "shaders: evicted DXIL reload failed transiently; pipeline remains retryable"
                );
            }
            _ => {}
        }
        done
    }

    fn reload_dxil(&self, expected: &Translated, quad: bool) -> Result<Arc<[u8]>, String> {
        if self.container.is_empty() {
            return Err("shader has no source container for reload".to_owned());
        }
        let zone = larp_tracy::zone!("shader reload (evicted DXIL)", "{} {}", self.stage, self.hash);
        crate::descriptor::host::probe_view_limit();
        let mut host = if quad {
            crate::shader_cache::host_shader_quad_masked(&self.container)
        } else {
            crate::shader_cache::host_shader(&self.container)
        }?;
        drop(zone);
        let _ = larp_shader::emit::live_quads_fell_back();
        let bytes: Arc<[u8]> = Arc::from(std::mem::take(&mut host.dxil));
        if host != expected.host {
            return Err("reloaded shader metadata differs from original translation".to_owned());
        }
        Ok(bytes)
    }
}

/// The time taken to have a shader's translation (or its quad mask
/// variant's), in ns since the start: by the thread that made it (with the
/// cache's read and the console program's parse; a variant's includes its
/// program's translation where that was made for it), and by threads that
/// waited for another's to be made. Read by the "host pipelines: all made" line.
pub(crate) static TRANSLATION_NS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// `cell`'s translation, made by `init` on first use, its time counted in
/// [`TRANSLATION_NS`] unless it was there already.
fn timed<T>(cell: &OnceLock<Option<T>>, init: impl FnOnce() -> Option<T>) -> Option<&T> {
    if let Some(t) = cell.get() {
        return t.as_ref();
    }
    let began = std::time::Instant::now();
    let _wait = make::stage(make::Stage::TranslateWait);
    let mut made_here = false;
    let t = cell.get_or_init(|| {
        made_here = true;
        make::translation_initializer();
        init()
    });
    let ns = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
    TRANSLATION_NS[usize::from(!made_here)].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    t.as_ref()
}

/// Read each publication only when its eviction turn arrives, as before:
/// a cold translation published while evicting an earlier cell can still
/// be visited in this sweep.
fn published_translations<'a, T, const N: usize>(
    primary: &'a OnceLock<Option<T>>,
    cold: [&'a OnceLock<Option<Box<T>>>; N],
) -> impl Iterator<Item = &'a T> {
    std::iter::once_with(move || primary.get().and_then(Option::as_ref))
        .chain(cold.into_iter().map(cold_value))
        .flatten()
}

/// Read the published cold payload without initializing it or acquiring a new owner.
fn cold_value<T>(cell: &OnceLock<Option<Box<T>>>) -> Option<&T> {
    cell.get()?.as_deref()
}

/// Preserve the same once-only timing/terminal refusal as the primary translation.
/// A box is made only by the initializer and only for a successful translation.
fn timed_boxed<T>(cell: &OnceLock<Option<Box<T>>>, init: impl FnOnce() -> Option<T>) -> Option<&T> {
    timed(cell, || init().map(Box::new)).map(Box::as_ref)
}

/// Whether the console depth-tests the pixel program of `container` before it
/// runs (its depth control's test-before-the-program bit, 12, with no depth,
/// stencil or coverage export, bits 0 to 2 and 8). For the diagnostics'
/// counts: the translation declares such a program early depth and stencil
/// to the host unless its outputs' kinds forbid it (`larp_shader`
/// `lower::early_depth`), and its quad mask variant does not.
fn depth_first(container: &[u8]) -> bool {
    use larp_shader::{Container, FourCC, HwStage, native::StageIo};
    let Some(programs) = Container::parse(container)
        .ok()
        .and_then(|c| larp_shader::native_programs(c.part(FourCC::DXIL)?.data).ok())
    else {
        return false;
    };
    programs.iter().any(|p| {
        matches!((p.stage, &p.io), (HwStage::Ps, StageIo::Ps { db_shader_control, .. })
            if db_shader_control & 1 << 12 != 0 && db_shader_control & (0b111 | 1 << 8) == 0)
    })
}

/// Outcome of synthesizing a pixel stage for a pixel-less quad-mask pipeline.
pub(crate) enum QuadMaskStage {
    Made(Arc<Shader>),
    Unavailable,
    TransientReload(String),
}

/// The pixel stage of the quad mask variant of a pipeline that has none, for
/// its first stage `first` (`larp_shader::emit::quad_mask_ps`): it reads
/// nothing of the title's and stores nothing. Always pinned against eviction.
pub(crate) fn quad_mask_stage(first: &Shader) -> QuadMaskStage {
    let Some(first_translated) = first.translated() else {
        return QuadMaskStage::Unavailable;
    };
    let first_dxil = match first.dxil(first_translated, false) {
        Ok(bytes) => bytes,
        Err(e) => return QuadMaskStage::TransientReload(e),
    };
    let mut host = match larp_shader::emit::quad_mask_ps(&first_dxil) {
        Ok(host) => host,
        Err(e) => {
            tracing::warn!(first = %first.hash, error = %e, "quad mask variant: no pixel stage made");
            return QuadMaskStage::Unavailable;
        }
    };
    let code = Code::take(&mut host, true);
    let translated = OnceLock::new();
    let _ = translated.set(Some(Translated {
        host,
        code,
        used: Vec::new(),
        stores: false,
        stores_by_address: false,
        stores_images: false,
        threads: None,
        replaced: false,
        fallback: None,
    }));
    QuadMaskStage::Made(Arc::new(Shader {
        stage: "pixel",
        // (not a program's hash: nothing is found by it)
        hash: format!("{}-quad-mask", first.hash),
        ambient: None,
        container: Arc::from([]),
        translated,
        quad: OnceLock::new(),
    }))
}

/// Restores the original translation error when a `without_translation`
/// replacement is later refused during `shader_replace::apply`.
pub(crate) fn preserved_translation_error(orig_err: Option<String>) -> String {
    orig_err.unwrap_or_else(|| "it does not translate, and its replacement was refused".to_owned())
}

/// For a program that does not translate, what its replacement binds when
/// the folder has one with an interface (`shader_replace::without_translation`),
/// and the console resources its code reads, as [`translate`] gives them.
fn untranslated(container: &[u8], hash: &str, stage: &str) -> Option<Translated> {
    use larp_shader::{Container, FourCC};
    let c = Container::parse(container).ok()?;
    let programs = larp_shader::native_programs(c.part(FourCC::DXIL)?.data).ok()?;
    use larp_shader::HwStage;
    let native = programs.iter().find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs))?;
    let host = crate::shader_replace::without_translation(hash, stage, native)?;
    Some(native_half(host, programs, true))
}

/// The translation of `container`, or with `quad_masked` its quad mask variant
/// (`larp_shader::emit::translate_quad_masked`).
fn translate(container: &[u8], quad_masked: bool) -> Result<Translated, String> {
    use larp_shader::{Container, FourCC};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL) {
        Some(part) => larp_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = if quad_masked {
        crate::shader_cache::host_shader_quad_masked(container)?
    } else {
        crate::shader_cache::host_shader(container)?
    };
    Ok(native_half(host, programs, container.is_empty()))
}

/// Translates `s` with software-barycentric triangle mode (`mode`: 1 mesh
/// triangle outputs, 2 stand-in weights), caching it separately from `mode == 0`.
pub(crate) fn translated_with_triangles(
    s: &Shader,
    quad_masked: bool,
    mode: u8,
) -> Option<larp_shader::emit::HostShader> {
    crate::descriptor::host::probe_view_limit();
    crate::shader_cache::host_shader_with_triangles(&s.container, quad_masked, mode).ok()
}

/// [`Translated`] of `host` and the console programs of its container.
fn native_half(
    mut host: larp_shader::emit::HostShader,
    programs: Vec<larp_shader::NativeProgram>,
    pinned: bool,
) -> Translated {
    use larp_shader::HwStage;
    let code = Code::take(&mut host, pinned);
    let stores = programs.is_empty() || programs.iter().any(stores);
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let stores_images = programs.is_empty() || programs.iter().any(stores_images);
    let threads = programs.iter().find_map(|p| match p.io {
        larp_shader::native::StageIo::Cs(cs) => Some(cs.threads),
        _ => None,
    });
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    Translated {
        host,
        code,
        used,
        stores,
        stores_by_address,
        stores_images,
        threads,
        replaced: false,
        fallback: None,
    }
}

/// The console's ray-tracing structure builder (`XboxBvhBuilder.dll`; its programs are the
/// ones with a spilled user-data table) never runs: its calls are answered by host structures
/// (`crate::bvh`), so its stages are dispatched only when those calls are not hooked. Its
/// pipelines are created by the DLL as any other; none gets a host pipeline, and a dispatch of
/// one is dropped (`draw.rs`).
/// Whether `shaders` are a pipeline of the structure builder.
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use larp_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| larp_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(larp_shader::spill::is_spilled))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. After upstream #413,
/// which leaves scalar-memory stores out and counts image stores.
fn stores(program: &larp_shader::NativeProgram) -> bool {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to a texture through unordered
/// access: an image store or atomic, or code that does not decode. With
/// [`stores`] these are all of a program's unordered-access writes.
fn stores_images(program: &larp_shader::NativeProgram) -> bool {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Mimg) && i.name().is_none_or(|n| n.contains("store") || n.contains("atomic"))
    })
}

/// Whether a console program can store through a raw address (title
/// memory by address, `memory.rs`): a flat, global or scalar-memory store
/// or atomic, or code that is not all known. A program that reads by
/// address and stores only through its views writes no copy of title
/// memory by address.
fn stores_by_address(program: &larp_shader::NativeProgram) -> bool {
    use larp_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Smem | Encoding::Flat | Encoding::Global => {
                name.is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
            }
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    host: Arc<make::Pending>,
    /// Its quad mask variant's ([`quad_pipeline`]): the one queued at the
    /// start if the list had it (`make::listed`), else queued when a draw
    /// first asks for it.
    quad: OnceLock<Arc<make::Pending>>,
    /// One of the ray-tracing structure builder's ([`of_builder`]): never made nor run.
    builder: bool,
    shadow_role: Option<crate::shadow_atlas::Role>,
}

pub(crate) fn shadow_role(this: This) -> Option<crate::shadow_atlas::Role> {
    pipeline(this).shadow_role
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::trace!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "pipeline: first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

pub(crate) use make::ForBind;

/// A graphics draw holds the returned pin until the list has bound the PSO.
pub(crate) fn host_for_bind<'a>(this: This) -> Option<ForBind<'a>> {
    if this.is_null() {
        return None;
    }
    make::for_bind(&pipeline(this).host)
}

/// The quad mask variant of a title pipeline's host pipeline: its pixel
/// program's variant in place of the program (`Shader::quad_translated`), or a
/// pixel stage that kills by the mask where it has none, and the sample mask
/// all enabled (the quad mask takes the pipeline's place). Queued on first use;
/// `None` while it is being made, or if it cannot be made.
pub(crate) fn quad_pipeline<'a>(this: This) -> Option<ForBind<'a>> {
    if this.is_null() {
        return None;
    }
    let p = pipeline(this);
    make::for_bind(p.quad.get_or_init(|| make::shared(make::Pending::quad_of(&p.host))))
}

pub(crate) use make::trim_second;

/// Host pipelines queued and not made yet.
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Host pipelines, for the performance panel: made (compiled by the
/// driver) and loaded from the library since the start; being made now (our
/// translation and the driver's compile), and queued and not made yet.
pub(crate) fn host_counts() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    [blobs::MADE.load(Relaxed), blobs::LOADED.load(Relaxed), make::making_now(), make::waiting()]
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(feature = "diagnostics")]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "LARP_SKIP_PIPELINES: expects 16-digit shader hashes, this one is ignored"
                );
                None
            }
        })
        .collect()
}

fn skipped_shader(shaders: &[Arc<Shader>]) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("LARP_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() {
        return None;
    }
    shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(&pipeline(this).shaders).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(&p.shaders)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| {
                let why = make::missing(&p.host);
                if why.as_deref() == Some("being made") {
                    make::note_dropped(&p.host);
                }
                why
            })
    };
    if let Some(why) = why {
        note_why_of(this, why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_why(why: String) {
    note_why_of(std::ptr::null_mut(), why);
}

/// [`note_why`] for a draw or dispatch of `this`: its listing line names
/// the pipeline's programs (and whether they are the structure builder's).
#[cfg(feature = "diagnostics")]
pub(crate) fn note_why_of(this: This, why: String) {
    crate::capture::op(0, || {
        let mut line = format!("DROPPED {why}");
        if !this.is_null() {
            let p = pipeline(this);
            for shader in &p.shaders {
                line.push_str(" | ");
                line.push_str(&shader.hash);
                if p.builder {
                    line.push_str(" (the structure builder's)");
                }
            }
        }
        line
    });
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    graphics: Option<Arc<host::GraphicsState>>,
    mut record: created::Record,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline: created");
    let host = make::Pending::new(shaders.clone(), graphics);
    let builder = of_builder(&shaders);
    // The structure builder's are never made; every other is queued for
    // the workers now, and listed for the next start.
    let host = if builder || shaders.is_empty() {
        Arc::new(host)
    } else {
        for s in &shaders {
            record.shader(s);
        }
        created::note(host.key(), &record, &shaders);
        make::created(host)
    };
    let quad = OnceLock::new();
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        host,
        quad,
        builder,
        shadow_role: shaders.first().filter(|s| s.stage == "compute")
            .and_then(|s| crate::shadow_atlas::Role::of(&s.hash)),
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(shaders, None, created::Record::new(false), iid, out)
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        None,
        created::Record::new(false),
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes before the next subobject.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Bytes of a subobject the reader uses, excluding its trailing alignment.
/// Blend and sample-description subobjects are padded to 8 bytes for the next
/// subobject, but the final subobject need not include that padding.
fn subobject_data_size(kind: u32, padded_size: usize) -> usize {
    let data_size = match kind {
        8 => std::mem::size_of::<windows::Win32::Graphics::Direct3D12::D3D12_BLEND_DESC>(),
        17 => std::mem::size_of::<windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC>(),
        _ => return padded_size,
    };
    4 + data_size
}

/// The exclusive end of a subobject. A missing alignment tail is allowed
/// only when the subobject's data ends exactly at the end of the stream.
fn subobject_end(at: usize, padded_size: usize, data_size: usize, total: usize) -> Option<usize> {
    let data_end = at.checked_add(data_size)?;
    let padded_end = at.checked_add(padded_size)?;
    if padded_end <= total {
        Some(padded_end)
    } else {
        (data_end == total).then_some(data_end)
    }
}
/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    let mut graphics = host::GraphicsState::default();
    let mut record = created::Record::new(true);
    let mut at = 0;
    while desc
        .size
        .checked_sub(at)
        .is_some_and(|remaining| remaining >= 8)
    {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject: of unknown size, the rest of the description is ignored"
            );
            break;
        };
        let data_size = subobject_data_size(kind, size);
        let Some(end) = subobject_end(at, size, data_size, desc.size) else {
            tracing::warn!(
                kind,
                at,
                size,
                data_size,
                total = desc.size,
                "pipeline subobject: truncated, the description is rejected"
            );
            return E_INVALIDARG;
        };
        if let Some(stage) = stage {
            // SAFETY: `subobject_end` checked that the 24-byte shader
            // subobject fits in `desc.stream`, with its `Bytecode` at +8.
            let code = unsafe { desc.stream.add(at + 8).cast::<Bytecode>().read_unaligned() };
            shaders.extend(copy(stage, &code));
        }
        // SAFETY: the subobject's data bytes, `data_size`, were checked above.
        unsafe {
            if graphics.read(kind, desc.stream.add(at)) {
                record.subobject(kind, desc.stream.add(at), data_size);
            }
        }
        at = end;
    }
    hand_out(shaders, Some(Arc::new(graphics)), record, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

mod blobs;
pub(crate) use blobs::{WindowsIdentity, dir as blob_dir, set_windows_identity, wake_igc_waiters};
mod catalog;
mod created;
pub(crate) mod host;
mod known;
mod make;
mod manifest;
pub(crate) mod samplers;
mod warm;

pub use warm::{
    PreparationState, PreparationStatus, WarmOptions, WarmProgress, WarmStage, WarmSummary,
    blobs_persisted, compute_preparation_state, has_catalog, inspect_preparation,
    inspect_preparation_in, warm_offline,
};

/// Has the blobs' writer append to the lists of the title's creations
/// (`blobs::save_soon`); called by the host's sweep.
pub(crate) fn save_lists_soon() {
    blobs::save_soon();
}

/// The pipelines' part of the report when the host device is removed
/// (`blobs::removal_note`).
pub(crate) fn removal_note() -> String {
    blobs::removal_note()
}

/// `dump` prints every thread's stack (`larp_loader::dump_stacks`); the
/// stall observer calls it once a run, at its second report of a stall
/// (`crate::stall`).
pub fn stacks_at_stall(dump: fn()) {
    crate::stall::stacks_with(dump);
}

pub use make::configure_graphics_pipeline_residency;

/// Keeps compiled host pipelines, and the list of the pipelines the title
/// creates, in `dir` (a folder of the cache) across runs.
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    blobs::use_pipeline_cache(dir);
}

/// The title's watchdog heartbeat is at `at` (`larp_loader::watchdog_heartbeat`):
/// while the title's threads wait for pipelines it is fed ([`make`]).
pub fn feed_watchdog_at(at: usize) {
    make::feed_watchdog_at(at);
}

/// Pulses the title's watchdog heartbeat once (used by the scoped resize/move timer).
pub fn pulse_watchdog() {
    make::pulse_watchdog();
}

/// Whether the title is kept at its menu while its pipelines are made
/// (`make::holding_input`).
pub fn holding_input() -> bool {
    make::holding_input()
}

/// Holds the calling title thread until every queued pipeline is made
/// (`make::wait_until_all_made`).
pub fn wait_until_all_made() {
    make::wait_until_all_made();
}

/// The detour that calls [`wait_until_all_made`] is placed
/// (`make::render_phases_hooked`).
pub fn render_phases_hooked() {
    make::render_phases_hooked();
}

/// Before the host device is made (`blobs::prepare_host`).
pub(crate) fn prepare_host() {
    blobs::prepare_host();
}

/// At the end of a run: the pipelines' blobs still queued are written
/// (`blobs::end`), and the title's creations the lists on disk lack
/// (`created::save`).
pub fn save_pipeline_cache() {
    blobs::end();
    blobs::save_created();
}

/// The diagnostics report's line of the pipeline blobs (`blobs::report`).
#[cfg(feature = "diagnostics")]
pub(crate) fn blobs_report() {
    blobs::report();
}

/// Pixel programs translated (or taken from the cache) whose killed lanes go on with their
/// quad, and their kills (`larp_shader::emit::live_quad_kills`).
#[cfg(feature = "diagnostics")]
static LIVE_QUADS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Compute programs translated (or taken from the cache), not replaced, whose console waves run
/// as two host waves that meet around their LDS accesses, with their meetings made and left out
/// (`larp_shader::emit::HostShader::lds_meetings`).
#[cfg(feature = "diagnostics")]
static LDS_MEETINGS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The diagnostics report's line of [`LDS_MEETINGS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn lds_meetings_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "compute programs whose console waves are two host waves meeting around their LDS accesses: {} \
         translated since the start, {} meetings made in them and {} left out where no LDS write lies since \
         they met (each named in a line \"console waves in two host waves\")",
        LDS_MEETINGS[0].load(Relaxed),
        LDS_MEETINGS[1].load(Relaxed),
        LDS_MEETINGS[2].load(Relaxed)
    );
}

/// Programs translated (or taken from the cache) that read other lanes as the console's lanes, and
/// those instructions, by kind (`larp_shader::emit::lane_reads`): pixel reads within a quad,
/// compute samples with implicit derivatives, `ds_bpermute_b32` in a compute wave of 64.
#[cfg(feature = "diagnostics")]
static LANE_READS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The diagnostics report's line of [`LANE_READS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn lane_reads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    let n = |k: usize| LANE_READS[k].load(Relaxed);
    tracing::debug!(
        "cross-lane reads as the console's, translated since the start: pixel programs reading within their \
         quads through quad operations (helper lanes included) {} ({} reads); compute programs sampling by \
         gradients from their quads {} ({} samples); compute programs permuting within each half of a wave of \
         64 {} ({} permutes)",
        n(0),
        n(1),
        n(2),
        n(3),
        n(4),
        n(5)
    );
}

/// The diagnostics report's line of [`LIVE_QUADS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn live_quads_report() {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "pixel programs whose killed lanes go on with their quad (structure::live_quad_sources): {} \
         translated since the start, {} kills in them (each named in a line \"killed lanes go on \
         with their quad\")",
        LIVE_QUADS[0].load(Relaxed),
        LIVE_QUADS[1].load(Relaxed)
    );
}

#[cfg(test)]
mod stream_tests {
    use super::{PIPELINE_IIDS, StreamDesc, create_stream, release, subobject_data_size, subobject_end};

    #[test]
    fn create_stream_reads_unaligned_shader_bytecode_without_ub() {
        // Place a 24-byte vertex shader subobject (kind = 1, empty Bytecode at +8)
        // at unaligned offsets (+1 and +4) inside an aligned backing buffer.
        #[repr(align(8))]
        struct Backing([u8; 32]);

        for offset in [1usize, 4usize] {
            let mut backing = Backing([0u8; 32]);
            let subobject = &mut backing.0[offset..offset + 24];
            subobject[0..4].copy_from_slice(&1u32.to_le_bytes()); // vertex shader

            let desc = StreamDesc { size: 24, stream: subobject.as_ptr() };
            let mut out = std::ptr::null();
            let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut out);
            assert_eq!(hr, 0, "offset {offset}: expected S_OK");
            assert!(!out.is_null());
            assert_eq!(release(out), 0);
        }
    }

    #[test]
    fn stream_subobject_bounds_allow_only_missing_final_padding() {
        // Blend (336 padded, 332 read) and sample description (16 padded,
        // 12 read) may omit their final 4-byte alignment tail.
        assert_eq!(subobject_data_size(8, 336), 332);
        assert_eq!(subobject_data_size(17, 16), 12);
        assert_eq!(subobject_end(0, 336, 332, 336), Some(336));
        assert_eq!(subobject_end(0, 336, 332, 332), Some(332));
        assert_eq!(subobject_end(0, 16, 12, 12), Some(12));

        // Rasterizer's 48 bytes are its 4-byte type plus 44-byte data, not
        // trailing padding; other subobjects have no optional tail either.
        assert_eq!(subobject_data_size(10, 48), 48);
        assert_eq!(subobject_data_size(9, 8), 8);
        assert_eq!(subobject_end(0, 48, 48, 48), Some(48));
        assert_eq!(subobject_end(0, 8, 8, 8), Some(8));
        assert_eq!(subobject_end(8, 8, 8, 16), Some(16));

        // Partial padding is not enough to start another subobject.
        assert_eq!(subobject_end(0, 336, 332, 333), None);
        assert_eq!(subobject_end(0, 336, 332, 335), None);
        assert_eq!(subobject_end(0, 336, 332, 331), None);
        assert_eq!(subobject_end(0, 16, 12, 13), None);
        assert_eq!(subobject_end(0, 16, 12, 15), None);

        // Checked arithmetic still rejects wrapped offsets and ends.
        assert_eq!(subobject_end(usize::MAX, 8, 4, usize::MAX), None);
        assert_eq!(subobject_end(usize::MAX - 3, 8, 4, usize::MAX), None);
    }
}

#[cfg(test)]
mod dxil_eviction_tests {
    use std::sync::{Arc, OnceLock};
    use std::sync::atomic::Ordering;

    use super::{Code, KEPT, Shader, Translated, cold_value, evict_from, published_translations, timed_boxed};

    fn empty_host() -> larp_shader::emit::HostShader {
        larp_shader::emit::HostShader {
            stage: larp_shader::HwStage::Ps,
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
            lds_meetings: [0, 0],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    }

    fn make_shader(
        stage: &'static str,
        hash: &str,
        container: &[u8],
        dxil: Vec<u8>,
        replaced: bool,
        pinned: bool,
    ) -> Arc<Shader> {
        let translated = OnceLock::new();
        let _ = translated.set(Some(Translated {
            host: empty_host(),
            code: Code::from_bytes(dxil, pinned),
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            replaced,
            fallback: None,
        }));
        Arc::new(Shader {
            stage,
            hash: hash.to_owned(),
            ambient: None,
            container: Arc::from(container),
            translated,
            quad: OnceLock::new(),
        })
    }

    #[test]
    fn pinned_synthetic_quad_mask_and_replacement_shaders_survive_eviction() {
        // Synthetic quad-mask pixel stage: replaced=false AND empty container AND pinned=true.
        let quad_mask = make_shader("pixel", "abcd1234-quad-mask", &[], vec![1, 2, 3, 4], false, true);
        // Empty container even if pinned=false must still never be evicted.
        let empty_container = make_shader("pixel", "empty-src", &[], vec![5, 6, 7], false, false);
        // Applied replacement shader: replaced=true, non-empty container, pinned=true.
        let replaced = make_shader("compute", "deadbeef00000001", &[9, 9], vec![10, 20, 30], true, true);
        // Replacement without original translation: pinned=true.
        let without_translation = make_shader("compute", "deadbeef00000002", &[8, 8], vec![40, 50], true, true);

        let all = vec![
            Arc::clone(&quad_mask),
            Arc::clone(&empty_container),
            Arc::clone(&replaced),
            Arc::clone(&without_translation),
        ];
        let (slots, bytes) = evict_from(&all);
        assert_eq!((slots, bytes), (0, 0), "pinned/replacement/empty-container shaders must never evict");

        for s in &all {
            let t = s.translated.get().unwrap().as_ref().unwrap();
            assert!(t.code.resident().is_some(), "{} must remain resident after eviction", s.hash);
        }
    }

    #[test]
    fn reconstructible_shader_evicts_updates_resident_bytes_and_reloads_while_lease_stays_valid() {
        let payload = vec![0x44, 0x58, 0x42, 0x43, 0x11, 0x22, 0x33, 0x44, 0x55];
        let payload_len = payload.len();
        let shader = make_shader("pixel", "reconstruct00001", &[0xAA, 0xBB], payload.clone(), false, false);
        let t = shader.translated.get().unwrap().as_ref().unwrap();

        // Seed KEPT[3] as initial translation would.
        KEPT[3].fetch_add(payload_len as u64, Ordering::Relaxed);
        let before_evict = KEPT[3].load(Ordering::Relaxed);

        // Hold an in-flight Arc lease across eviction.
        let lease = t.code.resident().expect("initially resident");
        let (slots, bytes) = evict_from(std::slice::from_ref(&shader));
        assert_eq!((slots, bytes), (1, payload_len));
        assert!(t.code.resident().is_none(), "slot must be evicted");
        assert_eq!(&lease[..], &payload[..], "in-flight Arc lease must stay valid after eviction");
        assert!(KEPT[3].load(Ordering::Relaxed) <= before_evict - payload_len as u64);

        // Reload must run with both `bytes` and `reload` locks released.
        let before_reload = KEPT[3].load(Ordering::Relaxed);
        let reloaded = t
            .code
            .get_or_reload(|| {
                assert!(t.code.bytes.try_lock().is_ok(), "DXIL bytes lock must be released during reload");
                assert!(t.code.reload.try_lock().is_ok(), "DXIL reload lock must be released during reload");
                Ok(Arc::from(payload.clone()))
            })
            .expect("matching reload should succeed");
        assert_eq!(&reloaded[..], &payload[..]);
        assert!(t.code.resident().is_some());
        assert!(KEPT[3].load(Ordering::Relaxed) >= before_reload + payload_len as u64);

        // Second eviction + mismatched reload rejected without publishing, then valid reload succeeds.
        let (slots2, bytes2) = evict_from(std::slice::from_ref(&shader));
        assert_eq!((slots2, bytes2), (1, payload_len));
        let bad = t.code.get_or_reload(|| Ok(Arc::from(vec![0u8; payload_len])));
        assert!(bad.is_err(), "digest mismatch must be rejected");
        assert!(t.code.resident().is_none(), "failed reload must leave slot empty");
        let good = t.code.get_or_reload(|| Ok(Arc::from(payload.clone()))).expect("retry after mismatch must succeed");
        assert_eq!(&good[..], &payload[..]);
        assert!(t.code.resident().is_some());
        // Clean up global KEPT[3] accounting added by this test.
        let _ = evict_from(std::slice::from_ref(&shader));
    }

    #[test]
    fn transient_reload_failure_stays_retryable_and_does_not_cache_error() {
        let payload = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02];
        let shader = make_shader("compute", "retry00000000001", &[0x01], payload.clone(), false, false);
        let t = shader.translated.get().unwrap().as_ref().unwrap();
        let (slots, _) = evict_from(std::slice::from_ref(&shader));
        assert_eq!(slots, 1);

        let first = t.code.get_or_reload(|| Err("transient I/O error".to_owned()));
        assert!(first.is_err());
        assert!(t.code.resident().is_none(), "transient failure must leave slot empty");

        // Subsequent attempt must NOT reuse the cached Err; it must invoke `again` and succeed.
        let second = t.code.get_or_reload(|| Ok(Arc::from(payload.clone()))).expect("retry must succeed");
        assert_eq!(&second[..], &payload[..]);
        assert!(t.code.resident().is_some());
        let _ = evict_from(std::slice::from_ref(&shader));
    }

    #[test]
    fn cold_translation_payloads_are_lazy_and_keep_their_identity() {
        let make_translated = |bytes: Vec<u8>| Translated {
            host: empty_host(),
            code: Code::from_bytes(bytes, false),
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            replaced: false,
            fallback: None,
        };
        let s = make_shader("pixel", "0000000000000001", &[0x11, 0x22], vec![1; 100], false, false);
        assert!(s.quad.get().is_none());
        let quad = timed_boxed(&s.quad, || Some(make_translated(vec![3; 20]))).unwrap();
        assert!(std::ptr::eq(quad, s.quad_translated().unwrap()));
        assert_eq!(&*s.dxil(quad, true).unwrap(), &[3; 20]);
        assert_eq!(evict_from(std::slice::from_ref(&s)), (2, 120));
        assert!(std::ptr::eq(quad, s.quad_translated().unwrap()));
        assert!(quad.code.resident().is_none());

        let refused = OnceLock::<Option<Box<Translated>>>::new();
        assert!(cold_value(&refused).is_none());
        assert!(timed_boxed(&refused, || None).is_none());
        assert!(matches!(refused.get(), Some(None)));
        assert!(timed_boxed(&refused, || panic!("a refusal is terminal")).is_none());

        let inline = std::mem::size_of::<OnceLock<Option<Translated>>>();
        let boxed = std::mem::size_of::<OnceLock<Option<Box<Translated>>>>();
        assert!(inline > boxed);
    }

    #[test]
    fn eviction_observes_cold_publications_after_earlier_slots() {
        let primary = OnceLock::from(Some(1u32));
        let quad = OnceLock::new();
        let mut slots = published_translations(&primary, [&quad]);
        assert_eq!(slots.next(), Some(&1));
        quad.set(Some(Box::new(2))).unwrap();
        assert_eq!(slots.next(), Some(&2));
        assert_eq!(slots.next(), None);
    }

    #[test]
    fn concurrent_cold_translation_initializes_and_allocates_one_owner() {
        let cell = OnceLock::new();
        let ready = std::sync::Barrier::new(8);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let mut readers = Vec::new();
            for _ in 0..8 {
                readers.push(scope.spawn(|| {
                    ready.wait();
                    let t = timed_boxed(&cell, || {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Some(Translated {
                            host: empty_host(),
                            code: Code::from_bytes(vec![9; 32], false),
                            used: Vec::new(),
                            stores: false,
                            stores_by_address: false,
                            stores_images: false,
                            threads: None,
                            replaced: false,
                            fallback: None,
                        })
                    })
                    .unwrap();
                    (std::ptr::from_ref(t) as usize, t.code.len())
                }));
            }
            for reader in readers {
                assert_eq!(
                    reader.join().unwrap(),
                    (std::ptr::from_ref(cold_value(&cell).unwrap()) as usize, 32)
                );
            }
        });
        assert_eq!(calls.into_inner(), 1);
    }

    /// Minimal valid console pixel DXBC container (`s_endpgm`, `FSSM` PS record at `0x30`)
    /// so `translate(&container, true)` produces a real quad-masked DXIL translation.
    fn minimal_ps_container() -> Vec<u8> {
        fn w32(b: &mut [u8], at: usize, v: u32) {
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn w64(b: &mut [u8], at: usize, v: u64) {
            b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        const PS_RECORD: usize = 0x68;
        const STAGE_DATA: usize = PS_RECORD + 0x54;
        const PATCH_BYTES: usize = 4 + 10 * 10 * 4;
        const CODE: usize = STAGE_DATA + 0x14c + 8 * PATCH_BYTES;
        let mut payload = vec![0u8; CODE];
        w64(&mut payload, 0, 6);
        for slot in [0x08, 0x10, 0x18, 0x20, 0x28, 0x48, 0x60] {
            w64(&mut payload, slot, 0xDEAD_BEEF_DEAD_BEEF);
        }
        w64(&mut payload, 0x30, PS_RECORD as u64);
        w64(&mut payload, PS_RECORD, CODE as u64);
        w64(&mut payload, PS_RECORD + 8, 4); // 1 dword: s_endpgm
        w32(&mut payload, PS_RECORD + 0x14, 1 << 5); // Wave32
        w32(&mut payload, PS_RECORD + 0x50, 4); // 4 VGPRs
        // Export patch table: patch_size = 0, 8 MRT offsets = u32::MAX (none).
        for mrt in 0..8 {
            w32(&mut payload, STAGE_DATA + 0x14c + mrt * PATCH_BYTES, u32::MAX);
        }
        payload.extend_from_slice(&0xBF81_0000u32.to_le_bytes()); // s_endpgm

        let mut fssm = b"FSSM".to_vec();
        fssm.extend_from_slice(&0x101u32.to_le_bytes());
        fssm.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        fssm.extend_from_slice(&payload);
        let mut compressed = vec![0u8; zlib_rs::compress_bound(fssm.len())];
        let (packed, status) = zlib_rs::compress_slice(&mut compressed, &fssm, Default::default());
        assert_eq!(status, zlib_rs::ReturnCode::Ok);

        const DXIL_PART: usize = 36;
        const PART_DATA: usize = DXIL_PART + 8;
        const XDAT: usize = PART_DATA + 24;
        const NATIVE_BLOB: usize = XDAT + 24;

        let mut container = vec![0u8; NATIVE_BLOB];
        container[..4].copy_from_slice(b"DXBC");
        w32(&mut container, 20, 1);
        w32(&mut container, 28, 1);
        w32(&mut container, 32, DXIL_PART as u32);
        container[DXIL_PART..DXIL_PART + 4].copy_from_slice(b"DXIL");
        w32(&mut container, PART_DATA, 0x00066); // Pixel SM 6.6
        container[PART_DATA + 8..PART_DATA + 12].copy_from_slice(b"DXIL");
        w32(&mut container, PART_DATA + 12, 0x106);
        container[XDAT..XDAT + 4].copy_from_slice(b"XDAT");
        w32(&mut container, XDAT + 4, 1);
        w32(&mut container, XDAT + 8, 0x24);
        w32(&mut container, XDAT + 12, 0x0d);
        w32(&mut container, XDAT + 16, (NATIVE_BLOB - PART_DATA) as u32);
        w32(&mut container, XDAT + 20, (24 + packed.len()) as u32);
        container.extend_from_slice(b"XBCH");
        container.extend_from_slice(&3u32.to_le_bytes());
        container.extend_from_slice(&(packed.len() as u64).to_le_bytes());
        container.extend_from_slice(&(fssm.len() as u64).to_le_bytes());
        container.extend_from_slice(packed);

        let size = container.len().next_multiple_of(4);
        container.resize(size, 0);
        w32(&mut container, 24, size as u32);
        w32(&mut container, DXIL_PART + 4, (size - PART_DATA) as u32);
        w32(&mut container, PART_DATA + 4, ((size - PART_DATA) / 4) as u32);
        container
    }

    #[test]
    fn replaced_pixel_shader_quad_translated_falls_back_to_container_translation() {
        let container = minimal_ps_container();
        let replaced_dxil = vec![0x44, 0x58, 0x42, 0x43, 0xAA, 0xBB, 0xCC, 0xDD];
        let shader = make_shader("pixel", "43e24028d4a1faef", &container, replaced_dxil.clone(), true, true);

        // Non-quad-masked draws continue using the replacement pixel shader.
        let base = shader.translated().expect("base replacement present");
        assert!(base.replaced);
        assert_eq!(&*shader.dxil(base, false).unwrap(), &replaced_dxil[..]);

        // Quad-masked draws fall back to translating `&self.container` with `quad_masked = true`.
        let quad = shader
            .quad_translated()
            .expect("replaced pixel shader must produce quad-masked fallback translation");
        assert!(!quad.replaced, "quad-masked fallback must come from translator, not replacement");
        let quad_bytes = shader.dxil(quad, true).expect("quad-masked DXIL bytes");
        assert_ne!(&*quad_bytes, &replaced_dxil[..]);
        assert!(
            quad.host.user_data.iter().any(|u| matches!(
                u.root,
                larp_shader::RootType::Other(k) if k == larp_shader::emit::USER_QUAD_MASK
            )),
            "quad-masked fallback must request USER_QUAD_MASK: {:?}",
            quad.host.user_data
        );
    }

    #[test]
    fn quad_translated_variant_does_not_inherit_replacement_heap_structures() {
        let container = minimal_ps_container();
        let replaced_dxil = vec![0x44, 0x58, 0x42, 0x43, 0xAA, 0xBB, 0xCC, 0xDD];
        let hash = "43e24028d4a1faef";
        let shader = make_shader("pixel", hash, &container, replaced_dxil, true, true);

        crate::shader_replace::with_test_heap_structures(hash, || {
            let base = shader.translated().expect("base replacement present");
            assert!(base.replaced);
            assert!(
                super::host::stage_heap_structures(base, &shader.hash),
                "replaced variant should retain replacement heap_structures"
            );

            let quad = shader
                .quad_translated()
                .expect("quad-masked fallback translation present");
            assert!(!quad.replaced);
            assert!(
                !super::host::stage_heap_structures(quad, &shader.hash),
                "translated quad variant must not inherit replacement-only heap_structures"
            );
        });
    }
}
