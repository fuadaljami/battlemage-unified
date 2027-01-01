//! Rules for single programs, keyed by hash: what the general forms cannot give a program, and
//! what in its console code justifies the exception. The title is never updated, so a program's
//! code never changes and a rule here is for good. A rule belongs here when only that program
//! needs it; what many programs need is a rule of the translation itself.
//!
//! Three kinds of rule, each with the key available where it is consulted:
//!
//! - Replaced code ([`CODE`]): a stretch of the program's GFX10 code is swapped for other
//!   GFX10 code before the program is decoded (a program may have several such stretches),
//!   on a host of 32-lane waves or on every host as the rule says ([`replace_code`],
//!   consulted from [`crate::native::NativeProgram::patched_code`], which every translation
//!   path builds its IR from). What follows – IR, structurisation, lowering – then treats the
//!   program like any other. The key is the length and FNV-1a of the code, the only bytes
//!   that path holds.
//! - Lowering rules ([`Rules`], [`TABLE`]): what the lowering does differently for the
//!   program ([`rules`], entered in `emit` for every form tried). The key is the first 8
//!   bytes of the BLAKE3 hash of the container's `DXIL` part (the console code and its stage
//!   data): the 16 hex digits whose first 8 the `translate` tool prints as `~code` beside a
//!   container's `#hash`.
//!
//! - Rules by the program's own hash ([`Rule`], [`WHOLE`], [`IDLE_LDS_READS`], and the
//!   lowering lists [`ALIKE`], [`HALF_WAVE_LDS`], [`ONE_THREAD_LDS`], [`BATCHED_LANE_READS`], [`COUNTED_VIEWS`],
//!   [`CHOSEN_SAMPLERS`], [`OWN_BARRIERS`], [`ORDERED_VIEWS`], [`EXCHANGED_ADDS`],
//!   [`BOUNDED_SCALAR_READS`], [`STRIPPED_GONE`]): a
//!   form chosen for the program in `emit`, or a lowering detail ([`rule`], [`idle_lds_reads`],
//!   [`lowering`], [`stripped_gone`]: the lists' analyses are general, the lists say for which
//!   programs they are on). The key is the hash a program is known by ([`hash`]): the first 16 hex digits of the BLAKE3 of
//!   its container, which the saved shaders, the logs and the crash reports name it with.
//!
//! Containers that differ only around the code share either of the first two keys, so such a
//! rule holds for each of them; a rule of the third kind is for the one container.

use crate::dxbc::{Container, FourCC};
use crate::ir::Reg;

/// A stretch of one program's code replaced by other code.
pub(crate) struct Code {
    /// The key: the length in bytes and the FNV-1a (64-bit) of the program's GFX10 code as
    /// stored, which is what is replaced. (Containers that differ only around the code share a
    /// rule.)
    pub len: usize,
    pub fnv: u64,
    /// The bytes replaced, `from..to`: `words`, then `s_nop` up to `to`.
    pub from: usize,
    pub to: usize,
    pub words: &'static [u32],
    /// Whether the rule holds on every host, or only on one of 32-lane waves (code that has
    /// no form there; a host with the console's waves runs the title's code as it is).
    pub every_host: bool,
}

/// The table.
pub(crate) const CODE: &[Code] = include!("by_hash/code.rs");

/// The replacement of CS_DefragHeap_ComputeRelocations' scan (0xcc..0x5dc), for the two builds
/// of the program in [`CODE`]: see the comment of the first.
const DEFRAG_SCAN: &[u32] = include!("by_hash/defrag_scan.rs");

const S_NOP: u32 = 0xBF80_0000;

/// The rules of [`CODE`] for a program's GFX10 code as stored, on this host, in the table's
/// order: a program may have several, each a stretch of its own.
fn code_rules(code: &[u8]) -> impl Iterator<Item = &'static Code> {
    let (len, fnv) = (code.len(), code_key(code));
    CODE.iter()
        .filter(|r| r.every_host || super::host_uses_wave32())
        .filter(move |r| r.len == len && r.fnv == fnv)
}

/// `code` (a program's GFX10 code as stored) with what [`CODE`] replaces in that program on
/// this host.
pub(crate) fn replace_code(code: &mut [u8]) {
    let rules: Vec<&Code> = code_rules(code).collect();
    for rule in rules {
        let words = rule.words.iter().copied().chain(std::iter::repeat(S_NOP));
        for (at, word) in (rule.from..rule.to).step_by(4).zip(words) {
            code[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
}

/// The FNV-1a (64-bit) of a program's code as stored: with the code's length, the key of a
/// [`Code`] rule.
pub fn code_key(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Shared memory required by replacement code on every host, keyed by the same
/// (length, FNV-1a) as [`CODE`]. The last field is the allocation in bytes.
const LDS_BYTES: &[(usize, u64, u32)] = include!("by_hash/lds_bytes.rs");

fn lds_rule(len: usize, fnv: u64) -> Option<u32> {
    LDS_BYTES.iter().find(|e| e.0 == len && e.1 == fnv).map(|e| e.2)
}

/// Only hash candidates. This runs once per lowering attempt, on the original code.
pub(super) fn lds_bytes(code: &[u8], cs: &crate::native::ComputeIo) -> u32 {
    if !LDS_BYTES.iter().any(|e| e.0 == code.len()) {
        return cs.lds_bytes();
    }
    lds_rule(code.len(), code_key(code)).unwrap_or_else(|| cs.lds_bytes())
}

/// What is overridden for one program. The default overrides nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Rules {
    /// `ds_swizzle_b32` gives 0 for a source lane outside EXEC, as the ISA has it (the
    /// instruction reads `thread_valid[j] ? data[j] : 0`), where every lane of the wave walks
    /// the code and EXEC is each lane's guard. Without the rule a swizzle reads whatever the
    /// source lane's register holds.
    pub swizzle_exec: bool,
    /// Registers whose values coming into a join over one of its edges the console never
    /// reads ([`Unread`]): the lowering takes those edges for dead (`Lower::live_edges`), so a
    /// value without a host form there stops nothing. The entry's comment says why no lane
    /// that comes that way reads them.
    pub unread: &'static [Unread],
}

/// Registers no lane carries to a read over one edge into a join: the join's and the
/// predecessor's block, each by the offset of its first instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unread {
    pub join: usize,
    pub from: usize,
    pub regs: &'static [Reg],
}

/// (code hash, the saved container and the program's name, what is overridden).
const TABLE: &[(u64, &str, Rules)] = include!("by_hash/rules.rs");

/// The key of the program in `c`: see the module notes. None without a `DXIL` part.
fn key(c: &Container) -> Option<u64> {
    let code = c.part(FourCC::DXIL)?.data;
    let hash = blake3::hash(code);
    let mut first = [0u8; 8];
    first.copy_from_slice(&hash.as_bytes()[..8]);
    Some(u64::from_be_bytes(first))
}

/// The rules of the program in `c`.
pub(super) fn rules(c: &Container) -> Rules {
    let Some(key) = key(c) else {
        return Rules::default();
    };
    let Some(row) = TABLE.iter().find(|row| row.0 == key) else {
        return Rules::default();
    };
    row.2
}

thread_local! {
    /// The rules of the program being emitted on this thread ([`enter`]).
    static CURRENT: std::cell::Cell<Rules> =
        const { std::cell::Cell::new(Rules { swizzle_exec: false, unread: &[] }) };
}

/// Restores the rules that held before [`enter`] when dropped.
pub(super) struct Entered(Rules);

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}

/// Makes `rules` the current ones on this thread until the result is dropped: the lowering
/// reads them ([`current`]) for every form of the program it tries.
pub(super) fn enter(rules: Rules) -> Entered {
    Entered(CURRENT.replace(rules))
}

/// The rules of the program being emitted on this thread; none outside [`enter`].
pub(super) fn current() -> Rules {
    CURRENT.get()
}

thread_local! {
    /// The hash of the program being emitted on this thread ([`enter_hash`]).
    static HASH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Restores the hash that held before [`enter_hash`] when dropped.
pub(super) struct EnteredHash(u64);

impl Drop for EnteredHash {
    fn drop(&mut self) {
        HASH.set(self.0);
    }
}

/// Makes `hash` ([`hash`]) the current program's on this thread until the result is dropped.
pub(super) fn enter_hash(hash: u64) -> EnteredHash {
    EnteredHash(HASH.replace(hash))
}

/// The hash of the program being emitted on this thread; 0 outside [`enter_hash`].
pub(super) fn current_hash() -> u64 {
    HASH.get()
}

#[cfg(test)]
thread_local! {
    /// For tests on this thread: treat the program being emitted as having [`Rule::NoLdsFence`].
    pub(super) static TEST_NO_LDS_FENCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the program currently being emitted on this thread has [`Rule::NoLdsFence`].
pub(super) fn current_no_lds_fence() -> bool {
    #[cfg(test)]
    if TEST_NO_LDS_FENCE.get() {
        return true;
    }
    rule_of(current_hash()) == Some(Rule::NoLdsFence)
}

/// What is done differently for a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rule {
    /// A console wave64 compute program whose thread group is one console wave, on a host of
    /// 32-lane waves: the program as it is, with the per-lane branches around its cross-lane
    /// code taken by the whole console wave (`widen` in the parent module) and the two host
    /// waves exchanging through group memory – before the forms that leave skips out and
    /// before any approximate form. For a program whose wave is its unit of work (a tile, a probe):
    /// each half-wave on its own would compute half-tile results.
    WaveWide,
    /// A console wave64 compute program on a host of 32-lane waves: before any other form
    /// for such a host, the program as the console runs it with every thread carrying two
    /// console lanes (`lane_pairs` in the parent module). A host wave then is a whole console
    /// wave and gives the wave-wide values itself: no group barrier, no group memory but the
    /// dword the host waves count themselves with. The entry's comment names the wave-wide
    /// values and why each half-wave's own would be wrong.
    LanePairs,
    /// A console wave64 compute program whose thread group is one console wave, on a host of
    /// 32-lane waves: before any approximate form, the program as the console runs it. The
    /// per-lane branches around its wave-wide values are taken by the whole console wave
    /// (`widen` in the parent module, on the program with every skip left in), and the two
    /// host waves exchange those values through group memory. The entry's comment names the
    /// wave-wide values and why each half-wave's own would be wrong.
    ///
    /// Unlike [`Rule::WaveWide`] it is tried after the exact forms, with the resources
    /// (waterfall proofs) tracked on the per-lane form of the program and with the lowering's
    /// rules for console branches (`lower::with_console_branches`: lane loops kept whole in
    /// their regions, values made of scalars read without an exchange).
    ConsoleBranches,
    /// A console wave64 compute program whose thread group is one console wave, on a host of
    /// 32-lane waves: the program as it is, with the per-lane branches around its cross-lane
    /// code taken by the whole console wave (`widen` in the parent module) and the two host
    /// waves exchanging through group memory – before the forms that leave skips out and
    /// before any approximate form – and its first-lane reads of values made of scalars alone
    /// given as what each thread's scalars make (`lower::with_made`, `made`), with no
    /// exchange. For a program whose wave is its unit of work: each half-wave on its own would
    /// compute half-wave results.
    ///
    /// Not `emit`'s own wave-wide form, which starts from the program with its skips left
    /// out: there a wave with no lane in EXEC walks into loops the console never enters with
    /// EXEC empty, and a loop left by a VCC test (`s_cbranch_vccz` back while no lane's compare
    /// holds) never ends, since no lane's compare can hold. It runs to the iteration limit
    /// with every group barrier inside it, which is what stood on the card in four runs
    /// (`ptfx_CS_lightAtlas_Sprite`, 0x3898..0x612c, entered with the skip at 0x377c gone).
    WaveWideMade,
    /// A console wave64 compute program on a host of 32-lane waves whose only wave-wide values
    /// are the allocation idiom's (`lower::wave_local` proves it, or the rule does nothing):
    /// before any other form, each host wave as a wave of its own (`lower::with_local_waves`).
    /// Each host wave counts its own lanes and reserves its own slots with its own atomic add:
    /// no group barrier and no group memory but the dword the host waves count themselves with.
    /// For a program whose first form translates, with the two host waves exchanging lane masks
    /// and the reservation's base through group memory, and loses one host wave's slots on a
    /// host: the entry's comment says what was seen.
    LocalWaves,
    /// A compute program whose unsplit wave must not emit [`super::lower::lds_wave_fence_on`]
    /// shared-memory fences before its LDS accesses: an emergency per-hash kill-switch.
    NoLdsFence,
}

const WHOLE: &[(u64, Rule)] = include!("by_hash/whole.rs");

/// Programs whose LDS reads stay inside the group's memory in the lanes outside EXEC
/// (`lower::with_idle_lds_reads`). Each of them runs on a host of 32-lane waves in a form that
/// leaves skips or early-outs out, so that every lane walks to the group barriers its LDS
/// accesses need; the lanes the console keeps out of a region then stand at its `ds_read`s
/// with whatever their address registers last held (the places of each program with its
/// entries).
// The same holds for every program that reads LDS under a guard; the rule is by hash only so
// that the other programs' translations stay as they are.
const IDLE_LDS_READS: &[u64] = include!("by_hash/idle_lds_reads.rs");

/// Whether the program in `c` is one of [`IDLE_LDS_READS`].
pub(super) fn idle_lds_reads(c: &Container) -> bool {
    idle_lds_reads_of(hash(c))
}

fn idle_lds_reads_of(h: u64) -> bool {
    IDLE_LDS_READS.contains(&h)
}

/// Programs whose scalar `s_ff1_i32_b32` may see a zero word and rely on the empty result
/// yielding `0` instead of `-1` (`lower::with_nought_for_no_bit`).
/// Adapted from Darner (`210767a8`), closes GH #24.
const FIRST_BITS_OF_NOTHING: &[u64] = &[0x8bb2_72e7_63f7_6148, 0x91ca_f91c_fd11_d512];

/// Whether the program in `c` is one of [`FIRST_BITS_OF_NOTHING`].
pub(super) fn nought_for_no_bit(c: &Container) -> bool {
    nought_for_no_bit_of(hash(c))
}

fn nought_for_no_bit_of(h: u64) -> bool {
    FIRST_BITS_OF_NOTHING.binary_search(&h).is_ok()
}

/// Programs that are one console wave per group and keep wave-uniform data in VGPRs: the
/// lowering asks [`super::alike`] what every lane of the console wave holds alike and which
/// blocks the wave reaches together, instead of the plainer `lower::lane_uniform` and
/// `lower::all_lane_blocks`. A first-lane read of a value alike in every lane is then the
/// lane's own value (no exchange), and a branch on such values is one the wave takes
/// together (the two host waves can meet behind it).
const ALIKE: &[u64] = include!("by_hash/alike.rs");

/// Programs whose LDS is read and written in one lane-branch region that only lanes of one
/// half of the console wave enter (`lower::lds_meetings` with the lane's number): one host wave
/// holds all of them, and the halves meet before and after the region.
const HALF_WAVE_LDS: &[u64] = include!("by_hash/half_wave_lds.rs");

/// Programs whose lane reads (`v_readlane_b32` at a lane of the other host wave, in a block
/// every lane runs) that stand together in one block share their two group barriers, one LDS
/// dword each (`Lower::lane_reads`).
const BATCHED_LANE_READS: &[u64] = include!("by_hash/batched_lane_reads.rs");

/// Programs that load a 4-dword buffer view from their table only to read its record count
/// (dword 2) as a number, and use the view for nothing else (`Lower::descriptor_data`): the
/// count is the host view's size over the stride of the program's used-resource entry, as for
/// a view an instruction uses.
const COUNTED_VIEWS: &[u64] = include!("by_hash/counted_views.rs");

/// Programs whose immediate sampler is one of two constants by the branch the wave took
/// (`Lower::chosen_samplers`): each constant gets a static sampler of its own, the sample is made
/// with each at the same place and coordinates, and each channel is taken from the sample of the
/// edge the wave came into the join by. The host has no sampler handle that control flow picks
/// (neither a phi nor a select of handles), so the program does not translate otherwise. What
/// the console code does, and the places of each program: with the entries.
const CHOSEN_SAMPLERS: &[u64] = include!("by_hash/chosen_samplers.rs");

/// Programs of several console waves per group, on a host of 32-lane waves, whose LDS needs no
/// barrier beyond the console's own when each host wave runs as a wave of its own (local waves,
/// `lower::with_local_waves`): between two of the console's `s_barrier`s, every LDS dword that
/// one lane writes and another lane reads is touched only by atomics, or by one lane alone. The
/// two host waves of a console wave then keep every order the program relies on without the
/// group barriers a console wave split in two otherwise gets before its LDS accesses
/// (`lower::lds_meetings`), and the wave-wide values are the allocation idiom's, whose
/// reservation may be an atomic add on a counter in LDS (`lower::wave_local`), shared by the
/// whole group as a buffer counter is by every group. These programs' local waves reserve no
/// exchange dwords. (The host waves' own count, `wave_base`, keeps its barrier in the prologue.)
///
/// The number is the LDS the program's own arrays take, in dwords (the console allocates in
/// 512-byte steps): the dword the host waves count themselves with (`wave_base`) goes after it,
/// inside the 32 KiB a host group may have. Every form of the program gets its LDS cut to that
/// number, so the program must not reach past it: say in the entry what bounds its addresses.
const OWN_BARRIERS: &[(u64, u32)] = include!("by_hash/own_barriers.rs");

/// Pixel programs whose unordered views are all rasterizer ordered on the console (its
/// primitive-ordered section, which waits for the earlier overlapping waves before it reads
/// and writes them): every UAV handle of the program is declared rasterizer ordered
/// (`Shader::heap_handle`). What in the console code shows which views the section orders:
/// with the entries.
const ORDERED_VIEWS: &[u64] = include!("by_hash/ordered_views.rs");

/// Compute programs whose LDS atomic adds (`ds_add_u32`, `ds_add_rtn_u32`) are emitted as a
/// compare-exchange loop on the dword (`lower::Lower::lds_exchanged_add`) instead of an
/// `atomicrmw add`: the same value stored, the same old value returned, for a host driver that
/// refuses the pipeline of the program with the atomic add. What the program adds and what
/// the driver refuses: with the entries.
const EXCHANGED_ADDS: &[u64] = include!("by_hash/exchanged_adds.rs");

/// Programs whose scalar buffer reads (`s_buffer_load_dword*`) of a table's SRV at an offset
/// the code computes must stop at the title's view (`Lower::smem`): each such entry is taken
/// as a slot alone (`HostShader::slot_views`), so the host binds a raw view with the title's
/// bounds and D3D12 gives zero past it, as the console's range check does. Elsewhere the
/// entry may be served from the whole-heap view (`BYTES_IN_HEAP`), which keeps the view's
/// start but not its end. What the program reads past its view: with the entries.
const BOUNDED_SCALAR_READS: &[u64] = include!("by_hash/bounded_scalar_reads.rs");

/// Compute programs whose split-LDS read+write region is guarded by a single common
/// thread-0 predicate (`v_cmp_eq` on `v0 == 0`, `lower::lds_meetings` with `group_thread`).
/// That one thread sees its own accesses in order, no other thread enters the region, and
/// the host waves meet before and after the region.
const ONE_THREAD_LDS: &[u64] = include!("by_hash/one_thread_lds.rs");

/// Programs whose samples of the console's 2D array dimension read a cube array: the code works
/// out a face (`v_cubeid`) and adds 8 times the slice, and the title binds a cube array view
/// (`lower`, `array_kind`). As a 2D array such a read gets nothing: the host gives a program
/// an empty view where the bound one has another shape. What each reads: with the entries.
const CUBE_ARRAYS: &[(u64, usize)] = include!("by_hash/cube_arrays.rs");

/// Track B (`!is_intel()`): NVIDIA-only point-sample texel-center nudge (`+1 / (512 * dim)`)
/// for normalized non-cube `op == 62` samples through constant rounding point samplers.
const ROUNDED_POINT_SAMPLES: &[u64] = include!("by_hash/rounded_point_samples.rs");

/// Pure host gate for [`ROUNDED_POINT_SAMPLES`]: active strictly on native Windows NVIDIA
/// (`nvidia && !intel && !wine`) for listed program hashes.
fn rounded_points_for(h: u64, nvidia: bool, intel: bool, wine: bool) -> bool {
    nvidia && !intel && !wine && ROUNDED_POINT_SAMPLES.contains(&h)
}

/// The lowering details switched on for one program. The default switches nothing on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Lowering {
    /// [`ALIKE`].
    pub alike: bool,
    /// [`HALF_WAVE_LDS`].
    pub halves: bool,
    /// [`BATCHED_LANE_READS`].
    pub batch: bool,
    /// [`COUNTED_VIEWS`].
    pub counted: bool,
    /// [`CHOSEN_SAMPLERS`].
    pub chosen_samplers: bool,
    /// [`OWN_BARRIERS`]: the dwords of LDS the program's own arrays take.
    pub own_barriers: Option<u32>,
    /// [`ORDERED_VIEWS`].
    pub ordered_views: bool,
    /// [`EXCHANGED_ADDS`].
    pub exchanged_adds: bool,
    /// [`ONE_THREAD_LDS`].
    pub one_thread: bool,
    /// [`BOUNDED_SCALAR_READS`].
    pub bounded_scalar_reads: bool,
    /// [`CUBE_ARRAYS`].
    pub cube_array_sample: Option<usize>,
    /// [`ROUNDED_POINT_SAMPLES`].
    pub rounded_points: bool,
    /// Table view containing a scalar unsigned UAV: user-data index and table dword.
    pub uint_buffer: Option<(u8, u32)>,
}

/// The lowering details of the program in `c`.
pub(super) fn lowering(c: &Container) -> Lowering {
    lowering_of(hash(c))
}

fn lowering_of(h: u64) -> Lowering {
    Lowering {
        alike: ALIKE.contains(&h),
        halves: HALF_WAVE_LDS.contains(&h),
        batch: BATCHED_LANE_READS.contains(&h),
        counted: COUNTED_VIEWS.contains(&h),
        chosen_samplers: CHOSEN_SAMPLERS.contains(&h),
        own_barriers: OWN_BARRIERS.iter().find(|e| e.0 == h).map(|e| e.1),
        ordered_views: ORDERED_VIEWS.contains(&h),
        exchanged_adds: EXCHANGED_ADDS.contains(&h),
        one_thread: ONE_THREAD_LDS.contains(&h),
        bounded_scalar_reads: BOUNDED_SCALAR_READS.contains(&h),
        cube_array_sample: CUBE_ARRAYS.iter().find(|e| e.0 == h).map(|e| e.1),
        rounded_points: rounded_points_for(
            h,
            super::host_nvidia(),
            super::lower::host_is_intel(),
            super::on_wine(),
        ),
        // The shadow and raster classifiers access packed tile flags through R32_UINT.
        uint_buffer: matches!(h, 0x9991e29feaa26e3e | 0x67353810417f6c19 | 0x4e9b58cc637d9272)
            .then_some((4, 480)),
    }
}

thread_local! {
    /// The lowering details of the program being emitted on this thread ([`enter_lowering`]).
    static LOWERING: std::cell::Cell<Lowering> =
        const { std::cell::Cell::new(Lowering {
            alike: false,
            halves: false,
            batch: false,
            counted: false,
            chosen_samplers: false,
            own_barriers: None,
            ordered_views: false,
            exchanged_adds: false,
            one_thread: false,
            bounded_scalar_reads: false,
            cube_array_sample: None,
            rounded_points: false,
            uint_buffer: None,
        }) };
}

/// Restores the details that held before [`enter_lowering`] when dropped.
pub(super) struct EnteredLowering(Lowering);

impl Drop for EnteredLowering {
    fn drop(&mut self) {
        LOWERING.set(self.0);
    }
}

/// Makes `l` the current details on this thread until the result is dropped: the lowering
/// reads them ([`current_lowering`]) for every form of the program it tries.
pub(super) fn enter_lowering(l: Lowering) -> EnteredLowering {
    EnteredLowering(LOWERING.replace(l))
}

/// The lowering details of the program being emitted on this thread; none outside
/// [`enter_lowering`].
pub(super) fn current_lowering() -> Lowering {
    LOWERING.get()
}

/// Programs whose stripped forms (`ir::without_early_outs`, `ir::without_skips`, alone or under
/// the wave-wide branches) keep each `s_cbranch_execz` they leave out as a mark, and keep a wave
/// that has no lane left there from what the console does not run behind it (`ir::gone_on`,
/// `lower::Lower::gone`): at an early-out it ends; behind a skip it loads and stores nothing and
/// leaves every loop at its next test. What in the console code asks for it: with the entries.
///
/// Keyed by hash so that no other program reaches the code: CS_ClusterLightsWorldSpace
/// (d3e5b737ea7cc150), whose APPROXIMATE local-waves form also leaves early-outs out, chose
/// another form with it and stays as it was.
pub(super) const STRIPPED_GONE: &[u64] = include!("by_hash/stripped_gone.rs");

/// Whether the program in `c` is one of [`STRIPPED_GONE`].
pub(super) fn stripped_gone(c: &Container) -> bool {
    stripped_gone_of(hash(c))
}

fn stripped_gone_of(h: u64) -> bool {
    STRIPPED_GONE.contains(&h)
}

/// The hash `c` is known by, as a number (its 16 hex digits).
pub(super) fn hash(c: &Container) -> u64 {
    let h = blake3::hash(c.raw);
    u64::from_be_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// The rule for the program in `c`, if it has one.
pub(super) fn rule(c: &Container) -> Option<Rule> {
    rule_of(hash(c))
}

fn rule_of(h: u64) -> Option<Rule> {
    rule_for_host(
        h,
        super::host_nvidia(),
        super::lower::host_intel_windows(),
        super::host_intel_xe_hpg(),
    )
}

fn rule_for_host(h: u64, nvidia: bool, intel: bool, intel_xe_hpg: bool) -> Option<Rule> {
    // CS_ShadowRenderTiledCascadesAlphaCB chooses a filter for the whole console wave.
    // On NVIDIA keep both halves in that decision when targeting 32-lane waves.
    if h == 0x922e_1d0e_e1e1_9a85 && nvidia {
        return Some(Rule::LanePairs);
    }
    if intel {
        match h {
            // Alchemist only: WaveWide stalls TV_Tiled_LocalLights and hangs IGC on
            // both irradiance cache shade passes. Use the normal fallback sequence.
            0x6f22_5b64_1c5b_0708 | 0xa53a_7977_fe76_2268 | 0xbe14_e72d_8636_2031
                if intel_xe_hpg => return None,
            // Under-eye local shadows (8x8x1, bar=0; eb9a057a + its exact twins).
            0xeb9a_057a_81d1_8c42
            | 0x888a_f37a_584a_cf98
            | 0x2889_c213_28c6_9e58
            // Prison wire-glass / SSR sawtooth (CS_RayPrePass_*, 8x8x1, bar=0, ds=3(1/1)).
            | 0xd2b1_69b8_2f67_ec5b
            | 0x7168_dd78_1ca7_efb9
            | 0x0494_59e0_c78e_0d50
            | 0x1127_6d0c_8bbe_180a
            | 0xedb8_e662_37fc_38e6
            | 0xfd83_93c7_f4e0_e3da => return Some(Rule::WaveWide),
            _ => {}
        }
    }
    WHOLE.iter().find(|e| e.0 == h).map(|e| e.1)
}

/// `tiled_lighting:CS_GenerateMaterialMasks` (`#f0c91b4d2578f5bf`), by container header
/// digest (`Container::digest`, DXBC bytes `4..20`). Strictly this one proven digest is
/// tried first as pinned 32-lane [`Rule::LanePairs`] on native Windows Intel 32-lane hosts,
/// with fail-closed fallback to the normal lowering path (`ASTRA_BATCH_2_SHADERS.md` Item 6.8).
pub(super) const INTEL_PAIRS_DIGEST: [u8; 16] = [
    0xe0, 0x06, 0xfc, 0x6e, 0x5e, 0x9c, 0xd5, 0xed,
    0x60, 0x11, 0x32, 0xd8, 0x1d, 0x76, 0xbf, 0xc2,
];

/// Exact identity for `b7953a05b189dfc1` pinned Wave32 `lane_pairs` trial on native Windows
/// Intel Xe-HPG (`W8G-1`).
pub(super) const XE_HPG_B795_HASH: u64 = 0xb795_3a05_b189_dfc1;
pub(super) const XE_HPG_B795_CODE_FNV: u64 = 0x1ab7_edd3_93fe_aa76;

/// Strict native Windows Intel Xe-HPG (`0x56xx`, `min_wave == 8`, Wave32) host gate.
/// Explicitly vetoes AMD, Wine, Battlemage (`!xe_hpg`), UMA (`min_wave != 8`), NVIDIA,
/// and non-Wave32 hosts.
pub(super) fn native_xe_hpg_wave32_host(
    amd: bool,
    amd_windows: bool,
    intel_windows: bool,
    xe_hpg: bool,
    min_wave: u32,
    host_wave32: bool,
) -> bool {
    !amd && !amd_windows && intel_windows && xe_hpg && min_wave == 8 && host_wave32
}

/// Exact native Windows Xe-HPG predicate for the `b7953a05b189dfc1` pinned Wave32 `lane_pairs`
/// trial: requires matching hash, Wave64 CS `[8, 8, 1]`, and unmodified FNV-1a64
/// `0x1ab7_edd3_93fe_aa76`.
pub(super) fn xe_hpg_b795_pairs_match_for(
    h: u64,
    native: &crate::native::NativeProgram,
    amd: bool,
    amd_windows: bool,
    intel_windows: bool,
    xe_hpg: bool,
    min_wave: u32,
    host_wave32: bool,
) -> bool {
    h == XE_HPG_B795_HASH
        && native_xe_hpg_wave32_host(amd, amd_windows, intel_windows, xe_hpg, min_wave, host_wave32)
        && native.stage == crate::native::HwStage::Cs
        && native.wave64
        && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads == [8, 8, 1])
        && code_key(&native.code) == XE_HPG_B795_CODE_FNV
}

pub(super) fn xe_hpg_b795_pairs_match(
    h: u64,
    native: &crate::native::NativeProgram,
    host_wave32: bool,
) -> bool {
    xe_hpg_b795_pairs_match_for(
        h,
        native,
        super::lower::host_is_amd(),
        super::lower::host_amd_windows(),
        super::lower::host_intel_windows(),
        super::lower::host_intel_xe_hpg(),
        super::lower::host_min_wave(),
        host_wave32,
    )
}

#[cfg(test)]
thread_local! {
    /// Tests: synthetic DXBC header digest matched by [`intel_pairs_digest_match`] on this thread.
    pub(super) static TEST_INTEL_PAIRS: std::cell::Cell<Option<[u8; 16]>> = const { std::cell::Cell::new(None) };
}

/// Whether `digest` matches the sole Astra-approved native Windows Intel pairs-first entry.
pub(super) fn intel_pairs_digest_match(digest: &[u8; 16]) -> bool {
    #[cfg(test)]
    if let Some(d) = TEST_INTEL_PAIRS.get() {
        return *digest == d;
    }
    *digest == INTEL_PAIRS_DIGEST
}

/// Effective pairs-first predicate for `f0c91b4d2578f5bf`: native Windows Intel only,
/// Wave32 host, Wave64 compute shader, and exact container digest match.
pub(super) fn intel_pairs_first(
    digest: &[u8; 16],
    stage: crate::native::HwStage,
    wave64: bool,
    host_wave32: bool,
    intel_windows: bool,
) -> bool {
    intel_windows
        && host_wave32
        && stage == crate::native::HwStage::Cs
        && wave64
        && intel_pairs_digest_match(digest)
}

// CS_TemporalResolve2_Water. Adapted from TibixDev, iceboerg00/larp-amd #720
// (d13781ef). The two five-tap fallback searches omit the depth-guided
// taps' ray-ID check. These are byte offsets in this exact program.
const WATER_RESOLVE: u64 = 0x9a33_a94e_2820_9a2f;
const WATER_FALLBACK_LOADS: &[usize] = &[
    0x12244, 0x12294, 0x122d0, 0x12314, 0x1236c,
    0x1246c, 0x124bc, 0x124f8, 0x1253c, 0x12594,
];
// (root table slot, dword in the table), as returned by Lower::table_place.
const WATER_RADIANCE: (u8, u32) = (1, 13 * 8);
const WATER_RAY_ID: (u8, u32) = (1, 6 * 8);
// The center and all 85 guided neighbors mask bit 29 before accepting
// radiance (first v_and_b32 at 0x5f8). The no-ray sentinel also sets it.
pub(super) const WATER_REJECT_BIT: u32 = 1 << 29;

pub(super) fn water_ray_load(hash: u64, place: Option<(u8, u32)>) -> bool {
    hash == WATER_RESOLVE && place == Some(WATER_RAY_ID)
}

pub(super) fn water_fallback_load(hash: u64, offset: usize) -> bool {
    hash == WATER_RESOLVE && WATER_FALLBACK_LOADS.contains(&offset)
}

/// Reuse the ray ID only if the same table already supplies its texture SRV.
pub(super) fn water_ray_view(
    radiance: Option<(u8, u32)>,
    user_data: u8,
    used: &[crate::UsedResource],
) -> Option<(u8, u32)> {
    (radiance == Some(WATER_RADIANCE)
        && used.iter().any(|u| {
            u.root == crate::RootType::Table
                && u.kind == crate::ResourceType::Srv
                && u.user_data == user_data
                && (u.slot, u.table_offset_dwords) == WATER_RAY_ID
                && u.dwords == 8
        }))
    .then_some(WATER_RAY_ID)
}

fn feed_water_fallback(f: &mut Feed, hash: u64) -> bool {
    if hash != WATER_RESOLVE {
        return false;
    }
    f.u64(18);
    f.u32(WATER_REJECT_BIT);
    for (slot, dword) in [WATER_RADIANCE, WATER_RAY_ID] {
        f.u8(slot);
        f.u32(dword);
    }
    f.list(WATER_FALLBACK_LOADS, |f, &offset| f.usize(offset));
    true
}

/// [`rules_for`] of a program no table names.
pub const NO_RULES: [u8; 32] = [0; 32];

fn scoped_digest(cell: &'static std::sync::OnceLock<[u8; 32]>, text: &'static str) -> &'static [u8; 32] {
    cell.get_or_init(|| *blake3::hash(text.as_bytes()).as_bytes())
}

fn scoped_rayquery_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_RAYQUERY)
}

fn scoped_alike_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_ALIKE)
}

fn scoped_own_bits_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_OWN_BITS)
}

fn scoped_sites_plan_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_SITES_PLAN)
}

fn scoped_pairs_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_PAIRS)
}

fn scoped_intersect_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_INTERSECT)
}

fn scoped_perm_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_PERM)
}

fn scoped_counted_digest() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_COUNTED)
}

pub(super) fn tag13_gate(program: &crate::native::NativeProgram, host_wave32: bool) -> bool {
    host_wave32
        && program.wave64
        && matches!(
            program.io,
            crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() > 32
        )
}

/// The rules by hash and optional subsystem sources that apply to `container`,
/// as one digest (tags 1–7 for rules/tables, and tags 11–17 for scoped
/// subsystems: `rayquery.rs` + `sites/plan.rs` for `sites`, `alike.rs` for
/// `ALIKE`, `own_bits.rs` for wave64 CS > 32 threads on wave32 hosts,
/// `bitcode/pairs.rs` for `Rule::LanePairs` on wave64 CS targeting wave32,
/// `intersect.rs` for BVH ops, `lower/perm.rs` for `v_perm_b32`/`v_movrel*`,
/// and `counted.rs` for backward branches); [`NO_RULES`] when none applies.
pub fn rules_for(container: &[u8]) -> [u8; 32] {
    let Ok(c) = Container::parse(container) else {
        return NO_RULES;
    };
    let h = hash(&c);
    let program = super::translated_program(&c).ok();
    let r = rules(&c);
    let may_retry_wave32 = super::lower::host_runs_wave64() && !super::host_uses_wave32();
    host_rules_digest_with_digest(h, c.digest, program.as_ref(), r, may_retry_wave32)
}

#[cfg(test)]
fn host_rules_digest(
    h: u64,
    program: Option<&crate::native::NativeProgram>,
    r: Rules,
    may_retry_wave32: bool,
) -> [u8; 32] {
    host_rules_digest_with_digest(h, [0u8; 16], program, r, may_retry_wave32)
}

/// [`rules_digest`] on this host. `may_retry_wave32`: the host's widest waves are 64 lanes
/// and it runs waves of 32 too (AMD RDNA), so `translate` may translate a program once more
/// with the forms for 32 lanes (`lower::with_forced_wave32`). The rules and scoped sources
/// that retry runs through (the 32-lane CODE rules, `own_bits.rs`, `bitcode/pairs.rs`) are
/// then in the digest as well, or an edit to them alone would serve the retried programs a
/// translation made before it. The digest is the host's own wherever the two agree.
fn host_rules_digest_with_digest(
    h: u64,
    container_digest: [u8; 16],
    program: Option<&crate::native::NativeProgram>,
    r: Rules,
    may_retry_wave32: bool,
) -> [u8; 32] {
    let digest = |host_wave32: bool| {
        rules_digest_for_digest(
            h,
            container_digest,
            program,
            r,
            host_wave32,
            #[cfg(test)]
            None,
        )
    };
    let own = digest(super::host_uses_wave32());
    if !may_retry_wave32 {
        return own;
    }
    let forced = super::lower::with_forced_wave32(|| digest(true));
    if forced == own {
        return own;
    }
    let mut both = blake3::Hasher::new();
    both.update(&own);
    both.update(&forced);
    *both.finalize().as_bytes()
}

#[cfg(test)]
fn rules_digest(
    h: u64,
    program: Option<&crate::native::NativeProgram>,
    r: Rules,
    host_wave32: bool,
    tags: Option<&mut Vec<u64>>,
) -> [u8; 32] {
    rules_digest_for_digest(h, [0u8; 16], program, r, host_wave32, tags)
}

fn rules_digest_for_digest(
    h: u64,
    container_digest: [u8; 16],
    program: Option<&crate::native::NativeProgram>,
    r: Rules,
    host_wave32: bool,
    #[cfg(test)] tags: Option<&mut Vec<u64>>,
) -> [u8; 32] {
    rules_digest_with_scoped_and_digest(
        h,
        container_digest,
        program,
        r,
        host_wave32,
        scoped_rayquery_digest(),
        scoped_sites_plan_digest(),
        scoped_alike_digest(),
        scoped_own_bits_digest(),
        scoped_pairs_digest(),
        scoped_intersect_digest(),
        scoped_perm_digest(),
        scoped_counted_digest(),
        #[cfg(test)]
        tags,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn rules_digest_with_scoped(
    h: u64,
    program: Option<&crate::native::NativeProgram>,
    r: Rules,
    host_wave32: bool,
    scoped_rayquery: &[u8; 32],
    scoped_sites_plan: &[u8; 32],
    scoped_alike: &[u8; 32],
    scoped_own_bits: &[u8; 32],
    scoped_pairs: &[u8; 32],
    scoped_intersect: &[u8; 32],
    scoped_perm: &[u8; 32],
    scoped_counted: &[u8; 32],
    tags: Option<&mut Vec<u64>>,
) -> [u8; 32] {
    rules_digest_with_scoped_and_digest(
        h,
        [0u8; 16],
        program,
        r,
        host_wave32,
        scoped_rayquery,
        scoped_sites_plan,
        scoped_alike,
        scoped_own_bits,
        scoped_pairs,
        scoped_intersect,
        scoped_perm,
        scoped_counted,
        tags,
    )
}

#[allow(clippy::too_many_arguments)]
fn rules_digest_with_scoped_and_digest(
    h: u64,
    container_digest: [u8; 16],
    program: Option<&crate::native::NativeProgram>,
    r: Rules,
    host_wave32: bool,
    scoped_rayquery: &[u8; 32],
    scoped_sites_plan: &[u8; 32],
    scoped_alike: &[u8; 32],
    scoped_own_bits: &[u8; 32],
    scoped_pairs: &[u8; 32],
    scoped_intersect: &[u8; 32],
    scoped_perm: &[u8; 32],
    scoped_counted: &[u8; 32],
    #[cfg(test)] mut tags: Option<&mut Vec<u64>>,
) -> [u8; 32] {
    let mut f = Feed(blake3::Hasher::new());
    let mut any = false;
    macro_rules! push_tag {
        ($tag:expr) => {{
            f.u64($tag);
            #[cfg(test)]
            if let Some(log) = tags.as_deref_mut() {
                log.push($tag);
            }
        }};
    }
    // [`CODE`], by the code of the program `translate` builds from
    // (`NativeProgram::patched_code`), on this host
    for rule in program.into_iter().flat_map(|p| code_rules(&p.code)) {
        let Code { len, fnv, from, to, words, every_host } = rule;
        push_tag!(1);
        f.usize(*len);
        f.u64(*fnv);
        f.usize(*from);
        f.usize(*to);
        f.list(words, |f, &w| f.u32(w));
        f.bool(*every_host);
        any = true;
    }
    // [`LDS_BYTES`], by the same stored code key
    if let Some(bytes) = program.and_then(|p| lds_rule(p.code.len(), code_key(&p.code))) {
        push_tag!(10);
        f.u32(bytes);
        any = true;
    }
    // [`TABLE`], by the code's key
    if r != Rules::default() {
        let Rules { swizzle_exec, unread } = r;
        push_tag!(2);
        f.bool(swizzle_exec);
        f.list(unread, |f, u| {
            let Unread { join, from, regs } = u;
            f.usize(*join);
            f.usize(*from);
            f.list(regs, |f, &r| f.reg(r));
        });
        any = true;
    }
    // [`WHOLE`]
    if let Some(rule) = rule_of(h) {
        push_tag!(3);
        f.u64(match rule {
            Rule::WaveWide => 0,
            Rule::LanePairs => 1,
            Rule::ConsoleBranches => 2,
            Rule::WaveWideMade => 3,
            Rule::LocalWaves => 4,
            Rule::NoLdsFence => 5,
        });
        any = true;
    }
    // the lowering lists
    let l = lowering_of(h);
    // (`ONE_THREAD_LDS` under tag 8 of its own, so other lists' digests stay unchanged)
    if (Lowering { one_thread: false, ..l }) != Lowering::default() {
        let Lowering {
            alike, halves, batch, counted, chosen_samplers, own_barriers, ordered_views, exchanged_adds,
            one_thread: _, bounded_scalar_reads, cube_array_sample, rounded_points, uint_buffer,
        } = l;
        push_tag!(4);
        for on in [alike, halves, batch, counted, chosen_samplers] {
            f.bool(on);
        }
        match own_barriers {
            None => f.u64(0),
            Some(dwords) => {
                f.u64(1);
                f.u32(dwords);
            }
        }
        f.bool(ordered_views);
        f.bool(exchanged_adds);
        if let Some((user_data, dword)) = uint_buffer {
            f.u64(8);
            f.u64(u64::from(user_data));
            f.u32(dword);
        }
        // Only when on, so that the digest of every program the list does not name stays
        // as it was.
        if bounded_scalar_reads {
            f.u64(9);
        }
        if let Some(offset) = cube_array_sample {
            f.u64(13);
            f.usize(offset);
        }
        // Only when active (native Windows NVIDIA + listed hash), so Intel/AMD/Wine
        // program keys suffer zero drift.
        if rounded_points {
            f.u64(15);
        }
        any = true;
    }
    if l.one_thread {
        push_tag!(8);
        any = true;
    }
    if idle_lds_reads_of(h) {
        push_tag!(5);
        any = true;
    }
    if stripped_gone_of(h) {
        push_tag!(6);
        any = true;
    }
    if feed_water_fallback(&mut f, h) {
        #[cfg(test)]
        if let Some(log) = tags.as_deref_mut() {
            log.push(18);
        }
        any = true;
    }
    // (tag 7 + tag 11 for scoped `emit/rayquery.rs` and `emit/sites/plan.rs`)
    let has_site = super::sites::feed(h, &mut f);
    if has_site {
        #[cfg(test)]
        if let Some(log) = tags.as_deref_mut() {
            log.push(7);
        }
        push_tag!(11);
        f.bytes(scoped_rayquery);
        f.bytes(scoped_sites_plan);
        any = true;
    }
    // Wave16 eligibility, restricted Xe-HPG unpin, and Xe2 high-VGPR unpin consult alike::find.
    if l.alike
        || (super::intel_forms() & (super::INTEL_WAVE16_AGNOSTIC | super::INTEL_WAVE16_EXTENDED) != 0
            && program.is_some_and(|p| p.stage == crate::native::HwStage::Cs))
        || super::lower::xe_hpg_unpin_program_gate(program, host_wave32)
        || super::lower::xe2_high_vgpr_unpin_program_gate(program, host_wave32)
    {
        push_tag!(12);
        f.bytes(scoped_alike);
        any = true;
    }
    if program.is_some_and(|p| tag13_gate(p, host_wave32))
        || (super::intel_forms() & super::INTEL_WAVE16_EXTENDED != 0
            && program.is_some_and(|p| p.stage == crate::native::HwStage::Cs && !p.wave64))
    {
        push_tag!(13);
        f.bytes(scoped_own_bits);
        any = true;
    }
    let pairs_first = super::lower::host_intel_windows()
        && host_wave32
        && intel_pairs_digest_match(&container_digest)
        && program.is_none_or(|p| p.stage == crate::native::HwStage::Cs && p.wave64);
    let pairs_by_rule = host_wave32
        && rule_of(h) == Some(Rule::LanePairs)
        && program.is_none_or(|p| p.stage == crate::native::HwStage::Cs && p.wave64);
    if pairs_by_rule || pairs_first {
        push_tag!(14);
        f.bytes(scoped_pairs);
        if pairs_first {
            f.bytes(&container_digest);
        }
        any = true;
    }
    let features = program.map_or(crate::gfx10::CodeFeatures::ALL, |p| {
        crate::gfx10::scan_features(&p.patched_code())
    });
    if features.bvh {
        push_tag!(15);
        f.bytes(scoped_intersect);
        any = true;
    }
    if features.perm_or_indexed_vgpr {
        push_tag!(16);
        f.bytes(scoped_perm);
        any = true;
    }
    if features.backward_branch || has_site {
        push_tag!(17);
        f.bytes(scoped_counted);
        any = true;
    }
    if h == super::lower::XE_HPG_F41A_HASH
        && !super::lower::host_is_amd()
        && !super::lower::host_amd_windows()
        && super::lower::host_intel_windows()
        && super::lower::host_intel_xe_hpg()
        && super::lower::host_min_wave() == 8
        && host_wave32
    {
        push_tag!(19);
        any = true;
    }
    if h == XE_HPG_B795_HASH
        && native_xe_hpg_wave32_host(
            super::lower::host_is_amd(),
            super::lower::host_amd_windows(),
            super::lower::host_intel_windows(),
            super::lower::host_intel_xe_hpg(),
            super::lower::host_min_wave(),
            host_wave32,
        )
        && program.is_none_or(|p| {
            p.stage == crate::native::HwStage::Cs
                && p.wave64
                && matches!(p.io, crate::native::StageIo::Cs(cs) if cs.threads == [8, 8, 1])
                && code_key(&p.code) == XE_HPG_B795_CODE_FNV
        })
    {
        push_tag!(21);
        f.bytes(scoped_pairs);
        any = true;
    }
    if nought_for_no_bit_of(h) {
        push_tag!(22);
        f.u64(u64::from_le_bytes(*b"no_bits0"));
        any = true;
    }
    if any { *f.0.finalize().as_bytes() } else { NO_RULES }
}

/// The encoding [`rules_for`] digests: every number as 8 bytes little-endian, a list with its
/// length first, a choice by a number of its own.
pub(super) struct Feed(blake3::Hasher);

impl Feed {
    pub(super) fn u64(&mut self, v: u64) {
        self.0.update(&v.to_le_bytes());
    }

    pub(super) fn usize(&mut self, v: usize) {
        self.u64(v as u64);
    }

    pub(super) fn u32(&mut self, v: u32) {
        self.u64(u64::from(v));
    }

    pub(super) fn u8(&mut self, v: u8) {
        self.u64(u64::from(v));
    }

    pub(super) fn bool(&mut self, v: bool) {
        self.u64(u64::from(v));
    }

    pub(super) fn reg(&mut self, r: Reg) {
        match r {
            Reg::S(n) => {
                self.u64(0);
                self.u8(n);
            }
            Reg::Scc => self.u64(1),
            Reg::V(n) => {
                self.u64(2);
                self.u8(n);
            }
        }
    }

    pub(super) fn list<T>(&mut self, items: &[T], mut each: impl FnMut(&mut Self, &T)) {
        self.usize(items.len());
        for item in items {
            each(self, item);
        }
    }

    pub(super) fn bytes(&mut self, v: &[u8]) {
        self.usize(v.len());
        self.0.update(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each program once per table: of a hash [`TABLE`], [`WHOLE`] or [`OWN_BARRIERS`] names
    /// twice only the first entry would be read, and a list that names one twice holds a copy
    /// meant for another program. ([`CODE`] may hold several stretches of one program's code.)
    /// The tables are grouped by program family, not sorted; lookups and [`rules_for`] do not
    /// depend on the order.
    #[test]
    fn tables_name_each_program_once() {
        let tables: [(&str, Vec<u64>); 15] = [
            ("CUBE_ARRAYS", CUBE_ARRAYS.iter().map(|e| e.0).collect()),
            ("TABLE", TABLE.iter().map(|e| e.0).collect()),
            ("WHOLE", WHOLE.iter().map(|e| e.0).collect()),
            ("OWN_BARRIERS", OWN_BARRIERS.iter().map(|e| e.0).collect()),
            ("IDLE_LDS_READS", IDLE_LDS_READS.to_vec()),
            ("FIRST_BITS_OF_NOTHING", FIRST_BITS_OF_NOTHING.to_vec()),
            ("ALIKE", ALIKE.to_vec()),
            ("HALF_WAVE_LDS", HALF_WAVE_LDS.to_vec()),
            ("BATCHED_LANE_READS", BATCHED_LANE_READS.to_vec()),
            ("COUNTED_VIEWS", COUNTED_VIEWS.to_vec()),
            ("CHOSEN_SAMPLERS", CHOSEN_SAMPLERS.to_vec()),
            ("ORDERED_VIEWS", ORDERED_VIEWS.to_vec()),
            ("EXCHANGED_ADDS", EXCHANGED_ADDS.to_vec()),
            ("BOUNDED_SCALAR_READS", BOUNDED_SCALAR_READS.to_vec()),
            ("STRIPPED_GONE", STRIPPED_GONE.to_vec()),
        ];
        for (name, table) in tables {
            let mut seen = std::collections::HashSet::new();
            let twice: Vec<String> = table
                .iter()
                .filter(|&&h| !seen.insert(h))
                .map(|h| format!("{h:016x}"))
                .collect();
            assert!(twice.is_empty(), "{name} names {twice:?} more than once");
        }
    }

    #[test]
    fn scoped_and_core_sources_are_disjoint_and_unparsed_rules_stay_empty() {
        let core = crate::sources();
        let scoped = crate::scoped_sources();
        let aux = crate::aux_sources();
        assert!(!core.is_empty());
        assert_eq!(scoped.len(), 8);
        assert_eq!(aux.len(), 5);
        for s in scoped {
            assert!(!core.contains(s), "scoped source leaked into core sources");
            assert!(!aux.contains(s), "scoped source overlapped aux sources");
        }
        for s in aux {
            assert!(!core.contains(s), "aux source leaked into core sources");
        }
        assert_eq!(rules_for(b"not-a-dxbc"), NO_RULES);
    }

    fn cs_program(wave64: bool, threads: [u32; 3]) -> crate::native::NativeProgram {
        crate::native::NativeProgram {
            stage: crate::native::HwStage::Cs,
            wave64,
            vgprs: 0,
            layout: Vec::new(),
            used: Vec::new(),
            io: crate::native::StageIo::Cs(crate::native::ComputeIo { rsrc2: 0, threads }),
            code: 0xBF81_0000u32.to_le_bytes().to_vec(),
        }
    }

    /// On a host of 64-lane waves that may retry a program with the forms for 32 lanes
    /// (AMD RDNA), the scoped sources that retry runs (`own_bits.rs` for a wave64 CS of
    /// more than 32 threads) reach the program's digest; without the retry, as before.
    #[test]
    fn retry_with_wave32_forms_keys_what_the_retry_runs() {
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0002;
        let p = cs_program(true, [64, 1, 1]);
        let own = host_rules_digest(UNLISTED, Some(&p), Rules::default(), false);
        assert_eq!(own, NO_RULES, "a wave64 host alone runs no 32-lane forms for it");
        let retried = host_rules_digest(UNLISTED, Some(&p), Rules::default(), true);
        assert_ne!(retried, own, "the retry runs own_bits.rs, which must reach the key");
        let forced = rules_digest(UNLISTED, Some(&p), Rules::default(), true, None);
        assert_ne!(retried, forced, "both forms are keyed, not only the retry's");
        // A program the 32-lane forms treat the same keeps its digest.
        let small = cs_program(true, [32, 1, 1]);
        assert_eq!(
            host_rules_digest(UNLISTED, Some(&small), Rules::default(), true),
            host_rules_digest(UNLISTED, Some(&small), Rules::default(), false)
        );
    }

    #[test]
    fn tag13_gate_respects_wave64_cs_threads_and_host() {
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0001;
        assert_eq!(rule_of(UNLISTED), None);
        for threads in [[64, 1, 1], [8, 8, 1], [128, 1, 1]] {
            let p = cs_program(true, threads);
            let mut tags = Vec::new();
            let d = rules_digest(UNLISTED, Some(&p), Rules::default(), true, Some(&mut tags));
            assert!(tags.contains(&13), "threads {threads:?} on wave32 host must emit tag 13");
            assert_ne!(d, NO_RULES);

            tags.clear();
            let d_off = rules_digest(UNLISTED, Some(&p), Rules::default(), false, Some(&mut tags));
            assert!(!tags.contains(&13), "wave64 host must not emit tag 13");
            assert_eq!(d_off, NO_RULES);
        }

        let small = cs_program(true, [32, 1, 1]);
        let mut tags = Vec::new();
        let d_small = rules_digest(UNLISTED, Some(&small), Rules::default(), true, Some(&mut tags));
        assert!(!tags.contains(&13));
        assert_eq!(d_small, NO_RULES);

        let w32 = cs_program(false, [64, 1, 1]);
        tags.clear();
        let _ = rules_digest(UNLISTED, Some(&w32), Rules::default(), true, Some(&mut tags));
        assert!(!tags.contains(&13));

        for stage in [crate::native::HwStage::Ps, crate::native::HwStage::Vs] {
            let mut gfx = cs_program(true, [64, 1, 1]);
            gfx.stage = stage;
            gfx.io = crate::native::StageIo::None;
            tags.clear();
            let _ = rules_digest(UNLISTED, Some(&gfx), Rules::default(), true, Some(&mut tags));
            assert!(!tags.contains(&13), "{stage:?} must not emit tag 13");
        }
    }

    #[test]
    fn tag13_includes_local_waves() {
        // `0x1aa247ed3653b616` has `Rule::LocalWaves` which falls back to `own_bits::find`.
        const H: u64 = 0x1aa247ed3653b616;
        assert_eq!(rule_of(H), Some(Rule::LocalWaves));
        let p = cs_program(true, [128, 1, 1]);
        let mut tags = Vec::new();
        let _ = rules_digest(H, Some(&p), Rules::default(), true, Some(&mut tags));
        assert!(tags.contains(&3));
        assert!(tags.contains(&13), "LocalWaves fallback must keep tag 13");
    }

    #[test]
    fn tag12_includes_wave16_uniformity_proof() {
        let old = super::super::lower::TEST_INTEL_FORMS.replace(Some(super::super::INTEL_WAVE16_AGNOSTIC));
        let p = cs_program(false, [32, 1, 1]);
        let mut tags = Vec::new();
        let _ = rules_digest(0xDEAD_BEEF_CAFE_0002, Some(&p), Rules::default(), false, Some(&mut tags));
        super::super::lower::TEST_INTEL_FORMS.set(old);
        assert!(tags.contains(&12));
    }

    #[test]
    fn tag12_and_tag13_include_wave16_extended() {
        let old = super::super::lower::TEST_INTEL_FORMS.replace(Some(super::super::INTEL_WAVE16_EXTENDED));
        let p = cs_program(false, [8, 4, 1]);
        let mut tags = Vec::new();
        let _ = rules_digest(0xDEAD_BEEF_CAFE_0003, Some(&p), Rules::default(), false, Some(&mut tags));
        super::super::lower::TEST_INTEL_FORMS.set(old);
        assert!(tags.contains(&12), "INTEL_WAVE16_EXTENDED CS must emit tag 12: {tags:?}");
        assert!(tags.contains(&13), "INTEL_WAVE16_EXTENDED wave32 CS must emit tag 13: {tags:?}");
    }

    #[test]
    fn tag12_iff_alike() {
        let p = cs_program(true, [32, 1, 1]);
        let mut tags = Vec::new();
        let _ = rules_digest(ALIKE[0], Some(&p), Rules::default(), false, Some(&mut tags));
        assert!(tags.contains(&4));
        assert!(tags.contains(&12), "ALIKE entry must emit tag 12: {tags:?}");

        tags.clear();
        let _ = rules_digest(0xDEAD_BEEF_CAFE_0002, Some(&p), Rules::default(), false, Some(&mut tags));
        assert!(!tags.contains(&12));
    }

    #[test]
    fn tag11_iff_sites() {
        let h_site = super::super::sites::first_table_hash();
        let p = cs_program(false, [64, 1, 1]);
        let mut tags = Vec::new();
        let _ = rules_digest(h_site, Some(&p), Rules::default(), false, Some(&mut tags));
        assert!(
            tags.contains(&7) && tags.contains(&11) && tags.contains(&17),
            "sites entry must emit tags 7, 11, and 17: {tags:?}"
        );

        tags.clear();
        let _ = rules_digest(0xDEAD_BEEF_CAFE_0003, Some(&p), Rules::default(), false, Some(&mut tags));
        assert!(!tags.contains(&7) && !tags.contains(&11) && !tags.contains(&17));
    }

    #[test]
    fn tags_14_to_17_gate_by_rule_and_code_features() {
        let to_bytes = |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0004;

        // Tag 14: Rule::LanePairs only on wave64 CS targeting wave32 host.
        let h_pairs = WHOLE
            .iter()
            .find(|(_, r)| *r == Rule::LanePairs)
            .expect("LanePairs rule entry")
            .0;
        let cs64 = cs_program(true, [64, 1, 1]);
        let mut tags = Vec::new();
        let _ = rules_digest(h_pairs, Some(&cs64), Rules::default(), true, Some(&mut tags));
        assert!(tags.contains(&14), "LanePairs wave64 CS on wave32 must emit tag 14: {tags:?}");
        tags.clear();
        let _ = rules_digest(h_pairs, Some(&cs64), Rules::default(), false, Some(&mut tags));
        assert!(!tags.contains(&14), "wave64 host must not emit tag 14: {tags:?}");

        // Tag 15: BVH opcode (`image_bvh64_intersect_ray`: MIMG op 0xE7 => bit 7 in bit 0).
        let mut p_bvh = cs_program(false, [64, 1, 1]);
        p_bvh.code = to_bytes(&[0xF000_0000 | (0x67u32 << 18) | 1, 0x0000_0000, 0xBF81_0000]);
        tags.clear();
        let _ = rules_digest(UNLISTED, Some(&p_bvh), Rules::default(), false, Some(&mut tags));
        assert!(tags.contains(&15) && !tags.contains(&16) && !tags.contains(&17), "{tags:?}");

        // Tag 16: v_perm_b32 / v_movrel*.
        let mut p_perm = cs_program(false, [64, 1, 1]);
        p_perm.code = to_bytes(&[0xD400_0000 | (0x344 << 16), 0x0402_0000, 0xBF81_0000]);
        tags.clear();
        let _ = rules_digest(UNLISTED, Some(&p_perm), Rules::default(), false, Some(&mut tags));
        assert!(tags.contains(&16) && !tags.contains(&15) && !tags.contains(&17), "{tags:?}");

        // Tag 17: backward branch.
        let mut p_loop = cs_program(false, [64, 1, 1]);
        p_loop.code = to_bytes(&[0x0600_0200, 0xBF82_FFFE, 0xBF81_0000]);
        tags.clear();
        let _ = rules_digest(UNLISTED, Some(&p_loop), Rules::default(), false, Some(&mut tags));
        assert!(tags.contains(&17) && !tags.contains(&15) && !tags.contains(&16), "{tags:?}");

        // None program fails closed on code feature tags (15..=17).
        tags.clear();
        let _ = rules_digest(UNLISTED, None, Rules::default(), false, Some(&mut tags));
        assert!(tags.contains(&15) && tags.contains(&16) && tags.contains(&17), "{tags:?}");
    }

    #[test]
    fn flipping_each_scoped_digest_changes_only_matching_programs() {
        let to_bytes = |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0011;
        let h_site = super::super::sites::first_table_hash();
        let h_alike = ALIKE[0];
        let h_pairs = WHOLE.iter().find(|(_, r)| *r == Rule::LanePairs).unwrap().0;

        let p_plain = cs_program(false, [64, 1, 1]);
        let p_own_off = cs_program(true, [32, 1, 1]);
        let p_own_on = cs_program(true, [64, 1, 1]);
        let p_pairs = {
            let mut p = cs_program(true, [32, 1, 1]);
            p.code = vec![0x00, 0x00, 0x81, 0xBF]; // s_endpgm
            p
        };
        let mut p_bvh = cs_program(false, [64, 1, 1]);
        p_bvh.code = to_bytes(&[0xF000_0000 | (0x67u32 << 18) | 1, 0x0000_0000, 0xBF81_0000]);
        let mut p_perm = cs_program(false, [64, 1, 1]);
        p_perm.code = to_bytes(&[0xD400_0000 | (0x344 << 16), 0x0402_0000, 0xBF81_0000]);
        let mut p_loop = cs_program(false, [64, 1, 1]);
        p_loop.code = to_bytes(&[0x0600_0200, 0xBF82_FFFE, 0xBF81_0000]);

        let base: [[u8; 32]; 8] = std::array::from_fn(|i| [0x10 + i as u8; 32]);
        let eval = |d: &[[u8; 32]; 8]| -> Vec<[u8; 32]> {
            vec![
                rules_digest_with_scoped(h_site, Some(&p_plain), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(h_alike, Some(&p_own_off), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(UNLISTED, Some(&p_own_on), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(h_pairs, Some(&p_pairs), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(UNLISTED, Some(&p_bvh), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(UNLISTED, Some(&p_perm), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(UNLISTED, Some(&p_loop), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
                rules_digest_with_scoped(UNLISTED, Some(&p_plain), Rules::default(), true, &d[0], &d[1], &d[2], &d[3], &d[4], &d[5], &d[6], &d[7], None),
            ]
        };

        let ref_out = eval(&base);
        // Expected changed indices when each scoped module digest flips:
        // 0:rayquery -> [0], 1:sites/plan -> [0], 2:alike -> [1], 3:own_bits -> [2],
        // 4:pairs -> [3], 5:intersect -> [4], 6:perm -> [5], 7:counted -> [0, 6]
        let expected: [&[usize]; 8] = [&[0], &[0], &[1], &[2], &[3], &[4], &[5], &[0, 6]];
        for (slot, want_changed) in expected.iter().enumerate() {
            let mut mutated = base;
            mutated[slot][0] ^= 1;
            let got = eval(&mutated);
            for (idx, (g, r)) in got.iter().zip(ref_out.iter()).enumerate() {
                assert_eq!(
                    g != r,
                    want_changed.contains(&idx),
                    "slot {slot} flip mismatched at program index {idx}"
                );
            }
        }
    }

    /// #3683's three-bucket flip test, kept beside #3875's eight-bucket one (merge of
    /// both): the other five scoped digests are held fixed.
    #[test]
    fn flipping_rayquery_alike_own_bits_changes_only_matching_programs() {
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0010;
        let h_site = super::super::sites::first_table_hash();
        let h_alike = ALIKE[0];
        let p_w32 = cs_program(false, [64, 1, 1]);
        let p_own_off = cs_program(true, [32, 1, 1]);
        let p_own_on = cs_program(true, [64, 1, 1]);

        let d_rq0 = [0x11u8; 32];
        let d_al0 = [0x22u8; 32];
        let d_ob0 = [0x33u8; 32];
        let flip = |mut d: [u8; 32]| {
            d[0] ^= 1;
            d
        };
        let compute = |h, p: &crate::native::NativeProgram, hw32, rq: &[u8; 32], al: &[u8; 32], ob: &[u8; 32]| {
            let k = [0x44u8; 32];
            rules_digest_with_scoped(h, Some(p), Rules::default(), hw32, rq, &k, al, ob, &k, &k, &k, &k, None)
        };
        let baseline = [
            compute(h_site, &p_w32, true, &d_rq0, &d_al0, &d_ob0),
            compute(h_alike, &p_own_off, true, &d_rq0, &d_al0, &d_ob0),
            compute(UNLISTED, &p_own_on, true, &d_rq0, &d_al0, &d_ob0),
            compute(UNLISTED, &p_w32, true, &d_rq0, &d_al0, &d_ob0),
        ];

        let after_rq = [
            compute(h_site, &p_w32, true, &flip(d_rq0), &d_al0, &d_ob0),
            compute(h_alike, &p_own_off, true, &flip(d_rq0), &d_al0, &d_ob0),
            compute(UNLISTED, &p_own_on, true, &flip(d_rq0), &d_al0, &d_ob0),
            compute(UNLISTED, &p_w32, true, &flip(d_rq0), &d_al0, &d_ob0),
        ];
        assert_ne!(after_rq[0], baseline[0]);
        assert_eq!(after_rq[1..], baseline[1..]);

        let after_al = [
            compute(h_site, &p_w32, true, &d_rq0, &flip(d_al0), &d_ob0),
            compute(h_alike, &p_own_off, true, &d_rq0, &flip(d_al0), &d_ob0),
            compute(UNLISTED, &p_own_on, true, &d_rq0, &flip(d_al0), &d_ob0),
            compute(UNLISTED, &p_w32, true, &d_rq0, &flip(d_al0), &d_ob0),
        ];
        assert_ne!(after_al[1], baseline[1]);
        assert_eq!(after_al[0], baseline[0]);
        assert_eq!(after_al[2..], baseline[2..]);

        let after_ob = [
            compute(h_site, &p_w32, true, &d_rq0, &d_al0, &flip(d_ob0)),
            compute(h_alike, &p_own_off, true, &d_rq0, &d_al0, &flip(d_ob0)),
            compute(UNLISTED, &p_own_on, true, &d_rq0, &d_al0, &flip(d_ob0)),
            compute(UNLISTED, &p_w32, true, &d_rq0, &d_al0, &flip(d_ob0)),
        ];
        assert_ne!(after_ob[2], baseline[2]);
        assert_eq!(after_ob[..2], baseline[..2]);
        assert_eq!(after_ob[3], baseline[3]);

        let w64_base = compute(UNLISTED, &p_own_on, false, &d_rq0, &d_al0, &d_ob0);
        let w64_flip = compute(UNLISTED, &p_own_on, false, &d_rq0, &d_al0, &flip(d_ob0));
        assert_eq!(w64_flip, w64_base);
    }

    #[test]
    fn digest_injective_over_tables() {
        let mut all_hashes: Vec<u64> = WHOLE
            .iter()
            .map(|e| e.0)
            .chain(OWN_BARRIERS.iter().map(|e| e.0))
            .chain(CUBE_ARRAYS.iter().map(|e| e.0))
            .chain(IDLE_LDS_READS.iter().copied())
            .chain(FIRST_BITS_OF_NOTHING.iter().copied())
            .chain(ALIKE.iter().copied())
            .chain(HALF_WAVE_LDS.iter().copied())
            .chain(BATCHED_LANE_READS.iter().copied())
            .chain(COUNTED_VIEWS.iter().copied())
            .chain(CHOSEN_SAMPLERS.iter().copied())
            .chain(ORDERED_VIEWS.iter().copied())
            .chain(EXCHANGED_ADDS.iter().copied())
            .chain(STRIPPED_GONE.iter().copied())
            .chain([0x9991e29feaa26e3e, 0x67353810417f6c19, 0x4e9b58cc637d9272, WATER_RESOLVE])
            .chain(super::super::sites::table_hashes())
            .collect();
        all_hashes.sort_unstable();
        all_hashes.dedup();

        let site_digest = |h: u64| -> Option<[u8; 32]> {
            let mut f = Feed(blake3::Hasher::new());
            super::super::sites::feed(h, &mut f).then(|| *f.0.finalize().as_bytes())
        };
        let mut rows: Vec<(u64, [u8; 32])> = all_hashes
            .into_iter()
            .map(|h| (h, rules_digest(h, None, Rules::default(), false, None)))
            .collect();
        for i in 0..rows.len() {
            for j in (i + 1)..rows.len() {
                let (h1, d1) = rows[i];
                let (h2, d2) = rows[j];
                let eq_vals = rule_of(h1) == rule_of(h2)
                    && lowering_of(h1) == lowering_of(h2)
                    && idle_lds_reads_of(h1) == idle_lds_reads_of(h2)
                    && nought_for_no_bit_of(h1) == nought_for_no_bit_of(h2)
                    && stripped_gone_of(h1) == stripped_gone_of(h2)
                    && (h1 == WATER_RESOLVE) == (h2 == WATER_RESOLVE)
                    && site_digest(h1) == site_digest(h2);
                assert_eq!(d1 == d2, eq_vals, "digest equality mismatch for {h1:#018x} vs {h2:#018x}");
            }
        }
        rows.clear();
    }

    /// The decoration blur's two programs, and no other, read their table's SRV with bounds.
    #[test]
    fn bounded_scalar_reads_name_the_decoration_blur_only() {
        for h in [0xfd67_a8f1_ed9d_bd52, 0x99c7_7b68_6a2d_332c] {
            let on = Lowering { bounded_scalar_reads: true, ..Lowering::default() };
            assert_eq!(lowering_of(h), on, "{h:016x}");
        }
        assert!(!lowering_of(0xfd67_a8f1_ed9d_bd53).bounded_scalar_reads);
        assert_eq!(BOUNDED_SCALAR_READS.len(), 2);
    }

    #[test]
    fn nought_for_no_bit_keys_only_the_two_programs() {
        assert_eq!(
            FIRST_BITS_OF_NOTHING,
            &[0x8bb2_72e7_63f7_6148, 0x91ca_f91c_fd11_d512]
        );
        assert!(
            FIRST_BITS_OF_NOTHING.windows(2).all(|w| w[0] < w[1]),
            "FIRST_BITS_OF_NOTHING must stay strictly sorted for binary_search"
        );

        let mut expected = Feed(blake3::Hasher::new());
        expected.u64(22);
        expected.u64(u64::from_le_bytes(*b"no_bits0"));
        let expected_digest = *expected.0.finalize().as_bytes();
        assert_ne!(expected_digest, NO_RULES);

        struct Reset {
            amd: Option<bool>,
            amd_win: Option<bool>,
            intel_win: Option<bool>,
            xe_hpg: Option<bool>,
            wave32: Option<bool>,
            forms: Option<u32>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_AMD.set(self.amd);
                super::super::lower::TEST_HOST_AMD_WINDOWS.set(self.amd_win);
                super::super::lower::TEST_HOST_INTEL_WINDOWS.set(self.intel_win);
                super::super::lower::TEST_HOST_INTEL_XE_HPG.set(self.xe_hpg);
                super::super::lower::TEST_HOST_WAVE32.set(self.wave32);
                super::super::lower::TEST_INTEL_FORMS.set(self.forms);
            }
        }
        let _r = Reset {
            amd: super::super::lower::TEST_HOST_AMD.replace(Some(false)),
            amd_win: super::super::lower::TEST_HOST_AMD_WINDOWS.replace(Some(false)),
            intel_win: super::super::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(false)),
            xe_hpg: super::super::lower::TEST_HOST_INTEL_XE_HPG.replace(Some(false)),
            wave32: super::super::lower::TEST_HOST_WAVE32.replace(Some(true)),
            forms: super::super::lower::TEST_INTEL_FORMS.replace(Some(0)),
        };

        let listed = [0x8bb2_72e7_63f7_6148u64, 0x91ca_f91c_fd11_d512];
        let unlisted = [
            0u64,
            u64::MAX,
            0x8bb2_72e7_63f7_6147,
            0x8bb2_72e7_63f7_6149,
            0x91ca_f91c_fd11_d511,
            0x91ca_f91c_fd11_d513,
            0x1234_5678_9abc_def0,
        ];
        let plain_prog = cs_program(false, [32, 1, 1]);
        // Verify on NVIDIA Wave32, Intel Wave32, and AMD Wave64 (both retry modes).
        for &(label, amd, amd_w, intel_w, host_w32, may_retry) in &[
            ("NV Wave32", false, false, false, true, false),
            ("Intel Wave32", false, false, true, true, false),
            ("AMD Wave64", true, true, false, false, false),
            ("AMD Wave64+retry32", true, true, false, false, true),
        ] {
            super::super::lower::TEST_HOST_AMD.set(Some(amd));
            super::super::lower::TEST_HOST_AMD_WINDOWS.set(Some(amd_w));
            super::super::lower::TEST_HOST_INTEL_WINDOWS.set(Some(intel_w));
            super::super::lower::TEST_HOST_WAVE32.set(Some(host_w32));

            for h in listed {
                assert!(nought_for_no_bit_of(h), "{label}: {h:#018x} must match");
                let mut tags = Vec::new();
                let d = rules_digest(h, Some(&plain_prog), Rules::default(), host_w32, Some(&mut tags));
                assert_eq!(tags, vec![22], "{label}: {h:#018x} tags");
                assert_eq!(d, expected_digest, "{label}: {h:#018x} rules_digest");
                assert_eq!(
                    host_rules_digest(h, Some(&plain_prog), Rules::default(), may_retry),
                    expected_digest,
                    "{label}: {h:#018x} host_rules_digest"
                );
            }
            for h in unlisted {
                assert!(!nought_for_no_bit_of(h), "{label}: {h:#018x} must not match");
                let mut tags = Vec::new();
                let d = rules_digest(h, Some(&plain_prog), Rules::default(), host_w32, Some(&mut tags));
                assert!(!tags.contains(&22), "{label}: {h:#018x} leaked tag 22: {tags:?}");
                assert_eq!(d, NO_RULES, "{label}: {h:#018x} digest drifted");
                assert_eq!(
                    host_rules_digest(h, Some(&plain_prog), Rules::default(), may_retry),
                    NO_RULES,
                    "{label}: {h:#018x} host_rules_digest drifted"
                );
            }
        }
    }
}

#[cfg(test)]
mod tiled_shadow_tests {
    use super::{Rule, WHOLE, rule_for_host, stripped_gone_of};

    /// Keep the stripped forms' marks even for programs that try lane pairs first.
    const SHADOWS: [u64; 9] = [
        0xd7db57731ada919b,
        0xb4b0427232707598,
        0xabd7a22106898c66,
        0xf133e35efed2a48a,
        0x20b78ee12ecdb57d,
        0xce79e9eba7ae0348,
        0xfa0bd10a35bfef3c,
        0x922e1d0ee1e19a85,
        0xbe6ce5d849d51127,
    ];

    #[test]
    fn cascades_alpha_pairs_on_nvidia_only() {
        let alpha = 0x922e_1d0e_e1e1_9a85;
        assert_eq!(rule_for_host(alpha, true, false, false), Some(Rule::LanePairs));
        assert_eq!(rule_for_host(alpha, false, false, false), None);
        assert_eq!(rule_for_host(alpha, false, true, false), None);
        for h in SHADOWS.into_iter().filter(|&h| h != alpha) {
            let default = rule_for_host(h, false, false, false);
            assert_eq!(rule_for_host(h, true, false, false), default);
            assert_eq!(rule_for_host(h, false, true, false), default);
        }
    }

    #[test]
    fn only_alchemist_bypasses_three_wave_wide_rules() {
        let bypass = [0x6f22_5b64_1c5b_0708, 0xa53a_7977_fe76_2268, 0xbe14_e72d_8636_2031];
        for h in bypass {
            assert_eq!(rule_for_host(h, false, true, true), None, "{h:#018x}");
            // Xe2, NVIDIA, AMD/Wine, and a stray Xe-HPG flag with no Intel forms.
            for (nv, intel, hpg) in [
                (false, true, false),
                (true, false, false),
                (false, false, false),
                (false, false, true),
            ] {
                assert_eq!(rule_for_host(h, nv, intel, hpg), Some(Rule::WaveWide), "{h:#018x}");
            }
        }
        for &(h, _) in WHOLE {
            if !bypass.contains(&h) {
                assert_eq!(rule_for_host(h, false, true, true), rule_for_host(h, false, true, false), "{h:#018x}");
            }
        }
    }

    #[test]
    fn visual_bug_families_wave_wide_on_intel_only() {
        const NEW_INTEL_WAVE_WIDE: [u64; 8] = [
            0x888a_f37a_584a_cf98,
            0x2889_c213_28c6_9e58,
            0xd2b1_69b8_2f67_ec5b,
            0x7168_dd78_1ca7_efb9,
            0x0494_59e0_c78e_0d50,
            0x1127_6d0c_8bbe_180a,
            0xedb8_e662_37fc_38e6,
            0xfd83_93c7_f4e0_e3da,
        ];
        for h in NEW_INTEL_WAVE_WIDE {
            assert_eq!(rule_for_host(h, false, true, true), Some(Rule::WaveWide), "{h:#018x}");
            assert_eq!(rule_for_host(h, false, true, false), Some(Rule::WaveWide), "{h:#018x}");
            assert_eq!(rule_for_host(h, true, true, false), Some(Rule::WaveWide), "{h:#018x}");
            assert_eq!(rule_for_host(h, false, false, false), None, "{h:#018x}");
            assert_eq!(rule_for_host(h, true, false, false), None, "{h:#018x}");
        }
        // Under-eye shadow primary hash overrides WHOLE's LanePairs on Intel only.
        let primary = 0xeb9a_057a_81d1_8c42;
        assert_eq!(rule_for_host(primary, false, true, true), Some(Rule::WaveWide));
        assert_eq!(rule_for_host(primary, false, true, false), Some(Rule::WaveWide));
        assert_eq!(rule_for_host(primary, true, true, false), Some(Rule::WaveWide));
        assert_eq!(rule_for_host(primary, false, false, false), Some(Rule::LanePairs));
        assert_eq!(rule_for_host(primary, true, false, false), Some(Rule::LanePairs));
        // Preserve NVIDIA's tiled-shadow override.
        assert_eq!(rule_for_host(0x922e_1d0e_e1e1_9a85, true, false, false), Some(Rule::LanePairs));
    }

    #[test]
    fn every_shadow_program_is_stripped_gone() {
        for h in SHADOWS {
            assert!(stripped_gone_of(h), "{h:#018x}");
        }
    }

    #[test]
    fn idle_lds_reads_includes_369c() {
        assert!(super::idle_lds_reads_of(0x369c_be90_6ea7_2764));
    }

    #[test]
    fn intel_wave_wide_rules_require_host_intel_windows_not_intel_forms() {
        struct Reset {
            intel_win: Option<bool>,
            forms: Option<u32>,
            nv: Option<bool>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_INTEL_WINDOWS.set(self.intel_win);
                super::super::lower::TEST_INTEL_FORMS.set(self.forms);
                super::super::lower::TEST_HOST_NVIDIA.set(self.nv);
            }
        }
        let _r = Reset {
            intel_win: super::super::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(false)),
            forms: super::super::lower::TEST_INTEL_FORMS.replace(Some(super::super::INTEL_COMMITTED_GUARD)),
            nv: super::super::lower::TEST_HOST_NVIDIA.replace(Some(false)),
        };
        assert_eq!(super::rule_of(0xfd83_93c7_f4e0_e3da), None);
        super::super::lower::TEST_HOST_INTEL_WINDOWS.set(Some(true));
        assert_eq!(super::rule_of(0xfd83_93c7_f4e0_e3da), Some(Rule::WaveWide));
    }
}

#[cfg(test)]
mod w3a_tests {
    use super::*;

    fn cs_program(wave64: bool, threads: [u32; 3]) -> crate::native::NativeProgram {
        crate::native::NativeProgram {
            stage: crate::native::HwStage::Cs,
            wave64,
            vgprs: 8,
            layout: Vec::new(),
            used: Vec::new(),
            io: crate::native::StageIo::Cs(crate::native::ComputeIo { rsrc2: 0, threads }),
            code: Vec::new(),
        }
    }

    #[test]
    fn intel_pairs_f0c91b4d_digest_gate_and_tag14_cache_key() {
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0077;
        let mut near_miss = INTEL_PAIRS_DIGEST;
        near_miss[15] ^= 1;
        let cs64 = cs_program(true, [64, 1, 1]);
        let cs32 = cs_program(false, [64, 1, 1]);

        // Pure predicate checks: exact digest + native Windows Intel + Wave32 host + Wave64 CS only.
        assert!(intel_pairs_first(&INTEL_PAIRS_DIGEST, crate::native::HwStage::Cs, true, true, true));
        assert!(!intel_pairs_first(&near_miss, crate::native::HwStage::Cs, true, true, true));
        assert!(!intel_pairs_first(&INTEL_PAIRS_DIGEST, crate::native::HwStage::Cs, true, true, false));
        assert!(!intel_pairs_first(&INTEL_PAIRS_DIGEST, crate::native::HwStage::Cs, true, false, true));
        assert!(!intel_pairs_first(&INTEL_PAIRS_DIGEST, crate::native::HwStage::Cs, false, true, true));
        assert!(!intel_pairs_first(&INTEL_PAIRS_DIGEST, crate::native::HwStage::Ps, true, true, true));

        struct ResetIntel(Option<bool>, Option<u32>, Option<bool>);
        impl Drop for ResetIntel {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_INTEL_WINDOWS.set(self.0);
                super::super::lower::TEST_INTEL_FORMS.set(self.1);
                super::super::lower::TEST_HOST_INTEL_XE_HPG.set(self.2);
            }
        }
        let _r = ResetIntel(
            super::super::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(true)),
            super::super::lower::TEST_INTEL_FORMS.replace(Some(0)),
            super::super::lower::TEST_HOST_INTEL_XE_HPG.replace(Some(false)),
        );

        let k = [0x44u8; 32];
        let p0 = [0x55u8; 32];
        let mut p1 = p0;
        p1[0] ^= 1;

        // Native Windows Intel + exact digest -> Tag 14 emitted even when rule_of(UNLISTED) is None,
        // and flipping scoped_pairs perturbs the rules digest.
        let mut tags = Vec::new();
        let d0 = rules_digest_with_scoped_and_digest(
            UNLISTED, INTEL_PAIRS_DIGEST, Some(&cs64), Rules::default(), true,
            &k, &k, &k, &k, &p0, &k, &k, &k, Some(&mut tags),
        );
        assert!(tags.contains(&14), "INTEL_PAIRS_DIGEST on Intel W32 must emit tag 14: {tags:?}");
        let d1 = rules_digest_with_scoped_and_digest(
            UNLISTED, INTEL_PAIRS_DIGEST, Some(&cs64), Rules::default(), true,
            &k, &k, &k, &k, &p1, &k, &k, &k, None,
        );
        assert_ne!(d0, d1, "flipping scoped_pairs must perturb INTEL_PAIRS_DIGEST key");

        // Near-miss digest does NOT emit tag 14 and is unaffected by scoped_pairs.
        tags.clear();
        let dm0 = rules_digest_with_scoped_and_digest(
            UNLISTED, near_miss, Some(&cs64), Rules::default(), true,
            &k, &k, &k, &k, &p0, &k, &k, &k, Some(&mut tags),
        );
        let dm1 = rules_digest_with_scoped_and_digest(
            UNLISTED, near_miss, Some(&cs64), Rules::default(), true,
            &k, &k, &k, &k, &p1, &k, &k, &k, None,
        );
        assert!(!tags.contains(&14), "near-miss digest must not emit tag 14");
        assert_eq!(dm0, dm1);

        // Wave32 CS does NOT emit tag 14.
        tags.clear();
        let _ = rules_digest_with_scoped_and_digest(
            UNLISTED, INTEL_PAIRS_DIGEST, Some(&cs32), Rules::default(), true,
            &k, &k, &k, &k, &p0, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&14));

        // Non-Intel (NV / AMD / Wine) negative control: Tag 14 stays off even for exact digest.
        super::super::lower::TEST_HOST_INTEL_WINDOWS.set(Some(false));
        tags.clear();
        let dn0 = rules_digest_with_scoped_and_digest(
            UNLISTED, INTEL_PAIRS_DIGEST, Some(&cs64), Rules::default(), true,
            &k, &k, &k, &k, &p0, &k, &k, &k, Some(&mut tags),
        );
        let dn1 = rules_digest_with_scoped_and_digest(
            UNLISTED, INTEL_PAIRS_DIGEST, Some(&cs64), Rules::default(), true,
            &k, &k, &k, &k, &p1, &k, &k, &k, None,
        );
        assert!(!tags.contains(&14), "non-Intel host must not emit tag 14 for INTEL_PAIRS_DIGEST");
        assert_eq!(dn0, dn1);
    }

    #[test]
    fn xe_hpg_unpin_tag12_scoped_alike_key() {
        const UNLISTED: u64 = 0xDEAD_BEEF_CAFE_0088;
        let cs32 = cs_program(false, [32, 1, 1]);
        let cs64 = cs_program(true, [64, 1, 1]);

        struct Reset {
            iw: Option<bool>,
            xh: Option<bool>,
            mw: Option<u32>,
            ifm: Option<u32>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_INTEL_WINDOWS.set(self.iw);
                super::super::lower::TEST_HOST_INTEL_XE_HPG.set(self.xh);
                super::super::lower::TEST_HOST_MIN_WAVE.set(self.mw);
                super::super::lower::TEST_INTEL_FORMS.set(self.ifm);
            }
        }
        let _r = Reset {
            iw: super::super::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(true)),
            xh: super::super::lower::TEST_HOST_INTEL_XE_HPG.replace(Some(true)),
            mw: super::super::lower::TEST_HOST_MIN_WAVE.replace(Some(8)),
            ifm: super::super::lower::TEST_INTEL_FORMS.replace(Some(0)),
        };

        let k = [0x44u8; 32];
        let a0 = [0x22u8; 32];
        let mut a1 = a0;
        a1[0] ^= 1;

        // Xe-HPG + min_wave=8 + Wave32 CS -> Tag 12 active.
        let mut tags = Vec::new();
        let d0 = rules_digest_with_scoped_and_digest(
            UNLISTED, [0; 16], Some(&cs32), Rules::default(), true,
            &k, &k, &a0, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        let d1 = rules_digest_with_scoped_and_digest(
            UNLISTED, [0; 16], Some(&cs32), Rules::default(), true,
            &k, &k, &a1, &k, &k, &k, &k, &k, None,
        );
        assert!(tags.contains(&12), "Xe-HPG min_wave=8 Wave32 CS must emit tag 12: {tags:?}");
        assert_ne!(d0, d1);

        // Wave64 CS does not hit Xe-HPG Wave32 unpin tag 12.
        tags.clear();
        let _ = rules_digest_with_scoped_and_digest(
            UNLISTED, [0; 16], Some(&cs64), Rules::default(), true,
            &k, &k, &a0, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&12));

        // B580 (!xe_hpg) negative control: tag 12 stays off (with intel_forms=0).
        super::super::lower::TEST_HOST_INTEL_XE_HPG.set(Some(false));
        tags.clear();
        let _ = rules_digest_with_scoped_and_digest(
            UNLISTED, [0; 16], Some(&cs32), Rules::default(), true,
            &k, &k, &a0, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&12), "B580 (!xe_hpg) must not trigger Xe-HPG unpin tag 12");

        // min_wave == 0 negative control: tag 12 stays off.
        super::super::lower::TEST_HOST_INTEL_XE_HPG.set(Some(true));
        super::super::lower::TEST_HOST_MIN_WAVE.set(Some(0));
        tags.clear();
        let _ = rules_digest_with_scoped_and_digest(
            UNLISTED, [0; 16], Some(&cs32), Rules::default(), true,
            &k, &k, &a0, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&12), "min_wave == 0 must not trigger Xe-HPG unpin tag 12");
    }

    #[test]
    fn rounded_point_samples_gates_strictly_to_nvidia_non_intel_non_wine() {
        const H: u64 = 0x52a8_6f2c_41d1_882b;
        const OTHER: u64 = 0x9991_e29f_eaa2_6e3e;

        // Pure predicate matrix: only native Windows NVIDIA on the exact hash enables it.
        assert!(rounded_points_for(H, true, false, false));
        assert!(!rounded_points_for(H, false, false, false)); // AMD / unknown
        assert!(!rounded_points_for(H, false, true, false));  // Intel
        assert!(!rounded_points_for(H, true, true, false));   // Intel exclusion
        assert!(!rounded_points_for(H, true, false, true));   // Wine NVIDIA
        assert!(!rounded_points_for(H, false, false, true));  // Wine AMD
        assert!(!rounded_points_for(H, false, true, true));   // Wine Intel
        assert!(!rounded_points_for(OTHER, true, false, false));
        assert!(!rounded_points_for(0, true, false, false));
    }

    #[test]
    fn rounded_point_samples_perturbs_rules_digest_only_when_active() {
        const H: u64 = 0x52a8_6f2c_41d1_882b;
        const OTHER: u64 = 0xDEAD_BEEF_CAFE_0052;
        struct Reset {
            nv: Option<bool>,
            intel: Option<bool>,
            forms: Option<u32>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_NVIDIA.set(self.nv);
                super::super::lower::TEST_HOST_INTEL.set(self.intel);
                super::super::lower::TEST_INTEL_FORMS.set(self.forms);
            }
        }
        let _r = Reset {
            nv: super::super::lower::TEST_HOST_NVIDIA.replace(Some(false)),
            intel: super::super::lower::TEST_HOST_INTEL.replace(Some(false)),
            forms: super::super::lower::TEST_INTEL_FORMS.replace(Some(0)),
        };

        let mut cs = cs_program(false, [64, 1, 1]);
        cs.code = 0xBF81_0000u32.to_le_bytes().to_vec(); // s_endpgm (no code features)
        let k = [0x44u8; 32];

        // AMD/unknown (`nvidia=false, intel=false`): inactive -> no tag 4 for H.
        let mut tags = Vec::new();
        let d_off = rules_digest_with_scoped_and_digest(
            H, [0; 16], Some(&cs), Rules::default(), false,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&4), "non-NVIDIA must not emit tag 4 for H: {tags:?}");
        assert_eq!(d_off, NO_RULES);

        // Intel (`nvidia=false, intel=true`) and conflicting (`nvidia=true, intel=true`): identical NO_RULES, no tag 4.
        super::super::lower::TEST_HOST_INTEL.set(Some(true));
        tags.clear();
        let d_intel = rules_digest_with_scoped_and_digest(
            H, [0; 16], Some(&cs), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&4), "Intel must not emit tag 4 for H: {tags:?}");
        assert_eq!(d_intel, NO_RULES);
        super::super::lower::TEST_HOST_NVIDIA.set(Some(true));
        tags.clear();
        let d_intel_nv = rules_digest_with_scoped_and_digest(
            H, [0; 16], Some(&cs), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&4), "Intel exclusion must block tag 4 even if nvidia=true: {tags:?}");
        assert_eq!(d_intel_nv, NO_RULES);

        // NVIDIA (`nvidia=true, intel=false`): active on H only (when not under Wine).
        super::super::lower::TEST_HOST_INTEL.set(Some(false));
        tags.clear();
        let d_nv = rules_digest_with_scoped_and_digest(
            H, [0; 16], Some(&cs), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        let d_other = rules_digest_with_scoped_and_digest(
            OTHER, [0; 16], Some(&cs), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, None,
        );
        assert_eq!(d_other, NO_RULES, "unlisted hash must stay unaffected on NVIDIA");
        if !super::super::on_wine() {
            assert!(tags.contains(&4), "NVIDIA must emit tag 4 for H: {tags:?}");
            assert_ne!(d_nv, NO_RULES);
        }
    }

    #[test]
    fn cube_array_programs_reach_the_lowering() {
        assert_eq!(CUBE_ARRAYS.len(), 6);
        for &(h, offset) in CUBE_ARRAYS {
            assert_eq!(lowering_of(h).cube_array_sample, Some(offset));
        }
        assert_eq!(lowering_of(0).cube_array_sample, None);
    }

    #[test]
    fn reflection_lds_and_code_rules_are_well_formed_and_keyed() {
        const OPAQUE: u64 = 0x425f_4f8e_ab8c_7578; // 71883e40620a567a
        const ALPHA: u64 = 0x4a91_3b36_d8c4_f41d;  // 34992f2b65a789a5
        const STD: u64 = 0x5760_82ff_a6c8_171c;    // 63381c3250b287fa
        const FULL: u64 = 0x0af3_8db4_05c5_9ec3;   // ff6fdf23ce0b9048
        const WATER: u64 = 0x50dd_1599_dd20_8467;  // 9a33a94e28209a2f

        let header = crate::native::ComputeIo {
            rsrc2: 3 << 15,
            threads: [8, 8, 1],
        };
        assert_eq!(header.lds_bytes(), 1536);

        for &(len, fnv, bytes) in LDS_BYTES {
            assert!(CODE.iter().any(|r| r.len == len && r.fnv == fnv && r.every_host));
            assert!(bytes != 0 && bytes % 512 == 0 && bytes <= 32 * 1024);
            assert_eq!(LDS_BYTES.iter().filter(|e| (e.0, e.1) == (len, fnv)).count(), 1);
        }

        for (len, fnv, count, allocation) in [
            (8512usize, OPAQUE, 10usize, Some(4608u32)),
            (9728, ALPHA, 15, Some(4608)),
            (5504, STD, 10, None),
            (14336, FULL, 10, None),
            (78528, WATER, 5, None),
        ] {
            assert_eq!(lds_rule(len, fnv), allocation);
            let matching: Vec<&Code> = CODE.iter().filter(|r| r.len == len && r.fnv == fnv).collect();
            assert_eq!(matching.len(), count);
            let mut occupied = vec![false; len];
            for r in matching {
                assert!(r.every_host);
                assert_eq!((r.from % 4, r.to % 4), (0, 0));
                assert!(r.from < r.to && r.to <= len);
                assert!(r.words.len() * 4 <= r.to - r.from);
                assert!(!occupied[r.from..r.to].contains(&true));
                occupied[r.from..r.to].fill(true);
            }
            let unrelated = vec![0u8; len];
            assert_eq!(lds_bytes(&unrelated, &header), 1536);
        }
    }

    #[test]
    fn water_fallback_only_guards_two_five_tap_searches_and_keys_tag18() {
        for base in [0x12244usize, 0x1246c] {
            for delta in [0, 0x50, 0x8c, 0xd0, 0x128] {
                let offset = base + delta;
                assert!(water_fallback_load(0x9a33_a94e_2820_9a2f, offset));
                assert!(!water_fallback_load(WATER_RESOLVE ^ 1, offset));
            }
        }
        assert!(!water_fallback_load(WATER_RESOLVE, 0x112bc));
        assert!(!water_fallback_load(WATER_RESOLVE, 0x127b8));

        let mut tags = Vec::new();
        let mut cs = cs_program(false, [64, 1, 1]);
        cs.code = 0xBF81_0000u32.to_le_bytes().to_vec();
        let d = rules_digest(WATER_RESOLVE, Some(&cs), Rules::default(), false, Some(&mut tags));
        assert!(tags.contains(&18), "WATER_RESOLVE must emit tag 18: {tags:?}");
        assert_ne!(d, NO_RULES);

        let id = crate::UsedResource {
            kind: crate::ResourceType::Srv,
            root: crate::RootType::Table,
            table_offset_dwords: 48,
            lower_bound: 6,
            stride: 0,
            dwords: 8,
            user_data: 4,
            slot: 1,
        };
        let color = Some((1, 104));
        assert!(water_ray_load(WATER_RESOLVE, Some((1, 48))));
        assert!(!water_ray_load(WATER_RESOLVE ^ 1, Some((1, 48))));
        assert_eq!(water_ray_view(color, 4, &[id]), Some((1, 48)));
        assert_eq!(water_ray_view(color, 4, &[]), None);
        assert_eq!(water_ray_view(Some((2, 104)), 4, &[id]), None);
    }

    #[test]
    fn xe_hpg_f41a_digest_tag_is_strictly_scoped() {
        const F41A: u64 = super::super::lower::XE_HPG_F41A_HASH;
        const OTHER: u64 = F41A ^ 1;
        struct Reset {
            amd: Option<bool>,
            amd_win: Option<bool>,
            intel_win: Option<bool>,
            xe_hpg: Option<bool>,
            min_wave: Option<u32>,
            wave32: Option<bool>,
            forms: Option<u32>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_AMD.set(self.amd);
                super::super::lower::TEST_HOST_AMD_WINDOWS.set(self.amd_win);
                super::super::lower::TEST_HOST_INTEL_WINDOWS.set(self.intel_win);
                super::super::lower::TEST_HOST_INTEL_XE_HPG.set(self.xe_hpg);
                super::super::lower::TEST_HOST_MIN_WAVE.set(self.min_wave);
                super::super::lower::TEST_HOST_WAVE32.set(self.wave32);
                super::super::lower::TEST_INTEL_FORMS.set(self.forms);
            }
        }
        let _r = Reset {
            amd: super::super::lower::TEST_HOST_AMD.replace(Some(false)),
            amd_win: super::super::lower::TEST_HOST_AMD_WINDOWS.replace(Some(false)),
            intel_win: super::super::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(true)),
            xe_hpg: super::super::lower::TEST_HOST_INTEL_XE_HPG.replace(Some(true)),
            min_wave: super::super::lower::TEST_HOST_MIN_WAVE.replace(Some(8)),
            wave32: super::super::lower::TEST_HOST_WAVE32.replace(Some(true)),
            forms: super::super::lower::TEST_INTEL_FORMS.replace(Some(0)),
        };

        let mut cs = cs_program(true, [8, 4, 1]);
        cs.code = 0xBF81_0000u32.to_le_bytes().to_vec();
        let k = [0x55u8; 32];

        // Native Windows Xe-HPG (min_wave == 8, wave32 == true): emits tag 19 for F41A only.
        let mut tags = Vec::new();
        let d_hpg = rules_digest_with_scoped_and_digest(
            F41A, [0; 16], Some(&cs), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert_eq!(tags, vec![19], "Xe-HPG F41A must emit only tag 19: {tags:?}");
        assert_ne!(d_hpg, NO_RULES);
        let d_host = host_rules_digest_with_digest(F41A, [0; 16], Some(&cs), Rules::default(), false);
        assert_eq!(d_host, d_hpg);

        // Other hashes on Xe-HPG: zero digest drift (NO_RULES).
        tags.clear();
        let d_other = rules_digest_with_scoped_and_digest(
            OTHER, [0; 16], Some(&cs), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(tags.is_empty(), "other hashes on Xe-HPG must not emit tag 19: {tags:?}");
        assert_eq!(d_other, NO_RULES);
        assert_eq!(
            host_rules_digest_with_digest(OTHER, [0; 16], Some(&cs), Rules::default(), false),
            NO_RULES
        );

        // Non-Xe-HPG hosts (B580, UMA, NVIDIA, AMD, Wine, wave64): zero digest drift for F41A.
        for &(label, amd, amd_w, intel_w, is_hpg, min_w, w32, retry_w32) in &[
            ("B580 (!xe_hpg)", false, false, true, false, 16, true, false),
            ("UMA (min_wave=16)", false, false, true, true, 16, true, false),
            ("NVIDIA", false, false, false, false, 32, true, false),
            ("AMD", true, true, false, false, 32, false, true),
            ("Wine", false, false, false, true, 8, true, false),
            ("Xe-HPG wave64", false, false, true, true, 8, false, false),
            ("Contradictory AMD+Intel", true, false, true, true, 8, true, false),
        ] {
            super::super::lower::TEST_HOST_AMD.set(Some(amd));
            super::super::lower::TEST_HOST_AMD_WINDOWS.set(Some(amd_w));
            super::super::lower::TEST_HOST_INTEL_WINDOWS.set(Some(intel_w));
            super::super::lower::TEST_HOST_INTEL_XE_HPG.set(Some(is_hpg));
            super::super::lower::TEST_HOST_MIN_WAVE.set(Some(min_w));
            super::super::lower::TEST_HOST_WAVE32.set(Some(w32));
            tags.clear();
            let d = rules_digest_with_scoped_and_digest(
                F41A, [0; 16], Some(&cs), Rules::default(), w32,
                &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
            );
            assert!(
                !tags.contains(&19),
                "{label} must not emit tag 19 for F41A: {tags:?}"
            );
            assert_eq!(d, NO_RULES, "{label} must have NO_RULES for F41A");
            assert_eq!(
                host_rules_digest_with_digest(F41A, [0; 16], Some(&cs), Rules::default(), retry_w32),
                NO_RULES,
                "{label} host_rules_digest_with_digest must have zero drift"
            );
        }
    }

    #[test]
    fn xe_hpg_b795_digest_tag_and_absent_6f22_tag_20_are_strictly_scoped() {
        const H_6F22: u64 = 0x6f22_5b64_1c5b_0708;

        struct Reset {
            amd: Option<bool>,
            amd_win: Option<bool>,
            intel_win: Option<bool>,
            xe_hpg: Option<bool>,
            min_wave: Option<u32>,
            wave32: Option<bool>,
            forms: Option<u32>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                super::super::lower::TEST_HOST_AMD.set(self.amd);
                super::super::lower::TEST_HOST_AMD_WINDOWS.set(self.amd_win);
                super::super::lower::TEST_HOST_INTEL_WINDOWS.set(self.intel_win);
                super::super::lower::TEST_HOST_INTEL_XE_HPG.set(self.xe_hpg);
                super::super::lower::TEST_HOST_MIN_WAVE.set(self.min_wave);
                super::super::lower::TEST_HOST_WAVE32.set(self.wave32);
                super::super::lower::TEST_INTEL_FORMS.set(self.forms);
            }
        }
        let _r = Reset {
            amd: super::super::lower::TEST_HOST_AMD.replace(Some(false)),
            amd_win: super::super::lower::TEST_HOST_AMD_WINDOWS.replace(Some(false)),
            intel_win: super::super::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(true)),
            xe_hpg: super::super::lower::TEST_HOST_INTEL_XE_HPG.replace(Some(true)),
            min_wave: super::super::lower::TEST_HOST_MIN_WAVE.replace(Some(8)),
            wave32: super::super::lower::TEST_HOST_WAVE32.replace(Some(true)),
            forms: super::super::lower::TEST_INTEL_FORMS.replace(Some(super::super::INTEL_COMMITTED_GUARD)),
        };

        // 1. Predicate rejection matrix for mismatched code key / host gate on retained b795.
        let mut cs_8x8 = cs_program(true, [8, 8, 1]);
        cs_8x8.code = vec![0u8; 22_592];
        assert!(
            !xe_hpg_b795_pairs_match_for(XE_HPG_B795_HASH, &cs_8x8, false, false, true, true, 8, true),
            "wrong code FNV must fail closed for b795"
        );
        assert!(native_xe_hpg_wave32_host(false, false, true, true, 8, true));
        for &(label, amd, amd_w, intel_w, is_hpg, min_w, w32) in &[
            ("B580 (!xe_hpg)", false, false, true, false, 16, true),
            ("B570 (!xe_hpg)", false, false, true, false, 16, true),
            ("UMA (min_wave=16)", false, false, true, true, 16, true),
            ("NVIDIA", false, false, false, false, 32, true),
            ("AMD", true, true, false, false, 32, false),
            ("Wine", false, false, false, true, 8, true),
            ("Xe-HPG wave64", false, false, true, true, 8, false),
            ("Contradictory AMD+Intel", true, false, true, true, 8, true),
            ("Contradictory AMD_WIN+Intel", false, true, true, true, 8, true),
        ] {
            assert!(
                !native_xe_hpg_wave32_host(amd, amd_w, intel_w, is_hpg, min_w, w32),
                "{label} must be rejected by native_xe_hpg_wave32_host"
            );
        }

        // 2. Tag 20 is absent for 6f22 after W8H-1 rollback; tag 21 remains active for b795.
        let k = [0x55u8; 32];
        let k_pairs_alt = [0x99u8; 32];
        let mut tags = Vec::new();
        let _d_6f22_hpg = rules_digest_with_scoped_and_digest(
            H_6F22, [0; 16], None, Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&20), "Xe-HPG 6f22 must not emit retired tag 20: {tags:?}");
        assert!(!tags.contains(&21), "Xe-HPG 6f22 must not emit tag 21: {tags:?}");

        tags.clear();
        let d_b795_hpg = rules_digest_with_scoped_and_digest(
            XE_HPG_B795_HASH, [0; 16], None, Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        let d_b795_hpg_alt = rules_digest_with_scoped_and_digest(
            XE_HPG_B795_HASH, [0; 16], None, Rules::default(), true,
            &k, &k, &k, &k, &k_pairs_alt, &k, &k, &k, None,
        );
        assert!(tags.contains(&21), "Xe-HPG b795 must emit tag 21: {tags:?}");
        assert!(!tags.contains(&20), "Xe-HPG b795 must not emit retired tag 20: {tags:?}");
        assert_ne!(
            d_b795_hpg, d_b795_hpg_alt,
            "b795 tag 21 must incorporate scoped_pairs digest so pairs.rs edits invalidate cache"
        );

        // Wrong code key with concrete program suppresses tag 21 even on Xe-HPG.
        tags.clear();
        let _ = rules_digest_with_scoped_and_digest(
            XE_HPG_B795_HASH, [0; 16], Some(&cs_8x8), Rules::default(), true,
            &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
        );
        assert!(!tags.contains(&21), "b795 wrong FNV must suppress tag 21: {tags:?}");

        // Other hosts (B580, UMA, NVIDIA, AMD, Wine, Wave64): zero tag 20 or 21!
        for &(label, amd, amd_w, intel_w, is_hpg, min_w, w32) in &[
            ("B580", false, false, true, false, 16, true),
            ("UMA", false, false, true, true, 16, true),
            ("NVIDIA", false, false, false, false, 32, true),
            ("AMD", true, true, false, false, 32, false),
            ("Wine", false, false, false, true, 8, true),
            ("Xe-HPG wave64", false, false, true, true, 8, false),
        ] {
            super::super::lower::TEST_HOST_AMD.set(Some(amd));
            super::super::lower::TEST_HOST_AMD_WINDOWS.set(Some(amd_w));
            super::super::lower::TEST_HOST_INTEL_WINDOWS.set(Some(intel_w));
            super::super::lower::TEST_HOST_INTEL_XE_HPG.set(Some(is_hpg));
            super::super::lower::TEST_HOST_MIN_WAVE.set(Some(min_w));
            super::super::lower::TEST_HOST_WAVE32.set(Some(w32));
            for (name, h) in [("6f22", H_6F22), ("b795", XE_HPG_B795_HASH)] {
                tags.clear();
                let _ = rules_digest_with_scoped_and_digest(
                    h, [0; 16], None, Rules::default(), w32,
                    &k, &k, &k, &k, &k, &k, &k, &k, Some(&mut tags),
                );
                assert!(
                    !tags.contains(&20) && !tags.contains(&21),
                    "{label} must never emit tag 20/21 for {name}: {tags:?}"
                );
            }
        }
    }
}
