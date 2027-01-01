//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. The convolutions run on threads of ours (`super::audiowork`),
//! on a copy of their input; everything else completes when submitted.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution ([`convolution`]) with a 1024-point
//! real-to-complex and complex-to-real FFT ([`fft`]). Unsupported stream kinds,
//! channel counts, or block sizes output silence.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

mod convolution;
mod fft;

use convolution::ConvolutionState;

use super::audiowork::Workers;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

const BLOCK_SIZE: usize = 1024;

/// Whether the CPU convolution reverb is enabled. Read once so the audio
/// command path does not query the process environment for every block.
fn reverb_enabled_value(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn reverb_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = reverb_enabled_value(std::env::var("LARP_DSP_REVERB").ok().as_deref());
        if !enabled {
            tracing::info!("audio DSP: CPU convolution reverb disabled; passing dry input through");
        }
        enabled
    })
}

#[inline(always)]
pub(super) fn sanitize_sample(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Copies one mono `BLOCK_SIZE` block into `clean`, replacing any non-finite
/// sample (`NaN`, `±Inf`) with silence (`0.0`) before dry capture or wet FFT.
#[inline]
pub(super) fn sanitize_block(input: &[f32; BLOCK_SIZE], clean: &mut [f32; BLOCK_SIZE]) {
    for (c, &s) in clean.iter_mut().zip(input) {
        *c = sanitize_sample(s);
    }
}

/// Sanitizes a block's linear gain ramp `[start, end]` into `(gain_start, gain_step)`.
/// Non-finite endpoints map to `0.0`; if `end - start` overflows, falls back to
/// `end / BLOCK_SIZE - start / BLOCK_SIZE` so every interpolated gain stays finite.
#[inline]
pub(super) fn sanitize_gain_ramp(gains: [f32; 2]) -> (f32, f32) {
    let g0 = sanitize_sample(gains[0]);
    let g1 = sanitize_sample(gains[1]);
    let denom = BLOCK_SIZE as f32;
    let diff = g1 - g0;
    let step = if diff.is_finite() {
        diff / denom
    } else {
        g1 / denom - g0 / denom
    };
    (g0, sanitize_sample(step))
}

/// Dry bypass for a convolution stream, sanitizing input before dry capture,
/// applying the same gain ramp and mono channel mapping as wet convolution,
/// and zeroing any non-finite final output.
fn dry_passthrough(input: &[f32], output: &mut [f32], gains: [f32; 2]) {
    let input: &[f32; BLOCK_SIZE] = input[..BLOCK_SIZE].try_into().unwrap();
    let output: &mut [f32; BLOCK_SIZE] = (&mut output[..BLOCK_SIZE]).try_into().unwrap();
    let mut clean = [0.0f32; BLOCK_SIZE];
    sanitize_block(input, &mut clean);
    let (gain_start, gain_step) = sanitize_gain_ramp(gains);
    for i in 0..BLOCK_SIZE {
        let g = gain_start + gain_step * (i as f32);
        output[i] = sanitize_sample(clean[i] * g);
    }
}

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: AtomicU32,
    completed: AtomicU32,
    reserved: AtomicU32,
    result: AtomicI32,
}

/// The most blocks of one stream submitted and not computed: a submission
/// past it waits for one (the title looks for a block's result one block
/// later, so a stream with two waiting is late already).
const MOST_WAITING: u32 = 2;

/// What a stream's blocks work on.
struct Work {
    status: Status,
    /// A mono convolution of 1024-frame blocks, computed here ([`convolution`]);
    /// `None` for every other stream, whose output is silence.
    convolution: Mutex<Option<ConvolutionState>>,
    waiting: Mutex<Waiting>,
    computed: Condvar,
}

/// Blocks submitted and not computed, and buffers for their inputs' copies,
/// kept.
#[derive(Default)]
struct Waiting {
    blocks: u32,
    spare: Vec<Vec<f32>>,
}

impl Work {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Once fewer than `most` blocks wait.
    fn under(&self, most: u32) -> std::sync::MutexGuard<'_, Waiting> {
        self.computed
            .wait_while(self.waiting(), |w| w.blocks >= most)
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Says ticket `ticket` is complete: its output and result are seen
    /// before it is.
    fn complete(&self, ticket: u32) {
        self.status.result.store(S_OK, Ordering::Relaxed);
        self.status.completed.store(ticket, Ordering::Release);
    }
}

/// A convolution's block.
struct Job {
    work: Arc<Work>,
    input: Vec<f32>,
    gains: [f32; 2],
    output: *mut f32,
    ticket: u32,
}

// SAFETY: `output` is the title's buffer for this block, the block's until
// its ticket is complete; deactivating the stream waits for its blocks.
unsafe impl Send for Job {}

fn run(job: Job) {
    let Job {
        work,
        input,
        gains,
        output,
        ticket,
    } = job;
    // SAFETY: the title's output buffer holds one block (1024 mono frames).
    let output = unsafe { std::slice::from_raw_parts_mut(output, BLOCK_SIZE) };
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut conv = work.convolution.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = conv.as_mut() {
            c.process(&input, output, gains);
        }
    }));
    if ran.is_err() {
        tracing::error!("audio DSP: a block's convolution panicked; its output is silence");
        output.fill(0.0);
    }
    work.complete(ticket);
    let mut waiting = work.waiting();
    waiting.blocks -= 1;
    waiting.spare.push(input);
    work.computed.notify_all();
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    /// Submissions of one stream from several threads take turns: tickets
    /// go up one by one, and blocks reach the stream's thread in their
    /// order. The last ticket handed out.
    submit: Mutex<u32>,
    /// Whether its blocks are convolved ([`Work::convolution`]).
    convolves: bool,
    /// Its number, which picks its audio thread; `None`: its blocks are
    /// computed as they are submitted (the tests').
    thread: Option<usize>,
    work: Arc<Work>,
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    static STREAMS: AtomicU32 = AtomicU32::new(0);
    let convolution = ConvolutionState::from_desc(desc);
    let new = Box::new(Stream {
        dsp,
        frames: desc.frames,
        channels: desc.channels,
        submit: Mutex::new(0),
        convolves: convolution.is_some(),
        thread: (!cfg!(test)).then(|| STREAMS.fetch_add(1, Ordering::Relaxed) as usize),
        work: Arc::new(Work {
            status: Status {
                submitted: AtomicU32::new(0),
                completed: AtomicU32::new(0),
                reserved: AtomicU32::new(0),
                result: AtomicI32::new(S_OK),
            },
            convolution: Mutex::new(convolution),
            waiting: Mutex::default(),
            computed: Condvar::new(),
        }),
    });
    let raw = Box::into_raw(new);
    // SAFETY: checked non-null; `raw` lives until `XDspDeactivate`, and the
    // status pointer is taken after the box gave up ownership.
    unsafe {
        status.write(&raw const (*(*raw).work).status);
        stream.write(raw);
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // Wait for every in-flight worker block before dropping the stream and its status.
    drop(stream.work.under(1));
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// A mono 1024-frame convolution's block ([`convolution`]) goes to the stream's
/// audio thread, which completes it; any other stream's output is silence,
/// complete at once.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command; shared, as
    // other threads poll its status.
    let (stream, command) = unsafe { (&*stream, &*command) };
    let work = &stream.work;
    let mut last = stream.submit.lock().unwrap_or_else(|e| e.into_inner());
    let next = last.wrapping_add(1);
    *last = next;
    work.status.submitted.store(next, Ordering::Release);
    if stream.convolves && !command.output.is_null() && !command.input.is_null() {
        if reverb_enabled() {
            let mut input = {
                let mut waiting = work.under(MOST_WAITING);
                waiting.blocks += 1;
                waiting.spare.pop().unwrap_or_default()
            };
            input.clear();
            // SAFETY: the title's input buffer holds one block of the stream
            // (1024 mono frames). Sanitize non-finite samples before worker handoff.
            let raw_input = unsafe { std::slice::from_raw_parts(command.input, BLOCK_SIZE) };
            input.extend(raw_input.iter().map(|&s| sanitize_sample(s)));
            let job = Job {
                work: work.clone(),
                input,
                gains: command.gains,
                output: command.output,
                ticket: next,
            };
            let left = match stream.thread {
                Some(number) => {
                    static WORKERS: OnceLock<Workers<Job>> = OnceLock::new();
                    WORKERS
                        .get_or_init(|| Workers::new("reverb", super::audiowork::counts().1, run))
                        .send(number, job)
                        .err()
                }
                None => Some(job),
            };
            if let Some(job) = left {
                run(job);
            }
        } else {
            // Keep ticket completion ordered behind any earlier worker block.
            drop(work.under(1));
            // SAFETY: mono 1024-sample convolution stream; title provides one
            // `BLOCK_SIZE` input block and one `BLOCK_SIZE` output block.
            let (input, output) = unsafe {
                (
                    std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                    std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
                )
            };
            dry_passthrough(input, output, command.gains);
            work.complete(next);
        }
    } else {
        // (After the blocks before it: tickets complete in order.)
        drop(work.under(1));
        if !command.output.is_null() {
            let samples = (stream.frames * stream.channels) as usize;
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
        work.complete(next);
    }
    drop(last);
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
pub(super) fn test_desc(kind: u32, frames: u32, channels: u32, ir: &[f32]) -> StreamDesc {
    StreamDesc {
        kind,
        options: 0,
        frames,
        channels,
        ir_floats: ir.len() as u32,
        ir: if ir.is_empty() {
            std::ptr::null()
        } else {
            ir.as_ptr()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::fft::{FFT_SIZE, IFFT_SCALE};
    use super::*;

    #[test]
    fn reverb_switch_defaults_on_and_accepts_off_values() {
        assert!(reverb_enabled_value(None));
        assert!(reverb_enabled_value(Some("1")));
        assert!(reverb_enabled_value(Some("true")));
        assert!(!reverb_enabled_value(Some("0")));
        assert!(!reverb_enabled_value(Some("off")));
        assert!(!reverb_enabled_value(Some(" false ")));
    }

    #[test]
    fn dry_bypass_preserves_input_and_gain_ramp() {
        let input = vec![1.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];
        dry_passthrough(&input, &mut output, [0.25, 0.75]);
        assert!((output[0] - 0.25).abs() < 1e-6);
        assert!((output[BLOCK_SIZE - 1] - (0.25 + 0.5 * 1023.0 / 1024.0)).abs() < 1e-6);
    }

    #[test]
    fn dry_wet_and_combined_sanitize_non_finite_inputs_and_gains() {
        // 1. Dry-only impulse & non-finite input sanitization.
        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let mut dry_out = vec![0.0f32; BLOCK_SIZE];
        dry_passthrough(&impulse, &mut dry_out, [0.25, 0.75]);
        assert!((dry_out[0] - 0.25).abs() < 1e-6);
        assert!(dry_out[1..].iter().all(|&s| s == 0.0));

        let mut clean_in = vec![0.0f32; BLOCK_SIZE];
        clean_in[0] = 1.0;
        clean_in[100] = 0.25;
        let mut dirty_in = clean_in.clone();
        dirty_in[7] = f32::NAN;
        dirty_in[8] = f32::INFINITY;
        dirty_in[9] = f32::NEG_INFINITY;

        let mut dry_clean = vec![0.0f32; BLOCK_SIZE];
        let mut dry_dirty = vec![0.0f32; BLOCK_SIZE];
        dry_passthrough(&clean_in, &mut dry_clean, [0.5, 1.0]);
        dry_passthrough(&dirty_in, &mut dry_dirty, [0.5, 1.0]);
        assert!(dry_dirty.iter().all(|s| s.is_finite()));
        assert_eq!(dry_dirty, dry_clean);

        // 2. Wet-only and combined dry+wet output with `non_finite_input_is_silence` across
        // multiple partitions (confirming no duplicate dry in wet path and exact clean parity).
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[2 * 4] = 1.0;
        ir[FFT_SIZE + 2 * 7] = 0.5;
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv_dirty = ConvolutionState::from_desc(&desc).unwrap();
        let mut conv_clean = ConvolutionState::from_desc(&desc).unwrap();
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let (mut wet_dirty, mut wet_clean) = (vec![0.0f32; BLOCK_SIZE], vec![0.0f32; BLOCK_SIZE]);

        for (block, (d_in, c_in)) in [
            (&dirty_in, &clean_in),
            (&zeros, &zeros),
            (&zeros, &zeros),
            (&zeros, &zeros),
        ]
        .into_iter()
        .enumerate()
        {
            let gains = [0.25, 0.75];
            dry_passthrough(d_in, &mut dry_dirty, gains);
            dry_passthrough(c_in, &mut dry_clean, gains);
            conv_dirty.process(d_in, &mut wet_dirty, gains);
            conv_clean.process(c_in, &mut wet_clean, gains);

            assert!(dry_dirty.iter().all(|s| s.is_finite()), "dry block {block}");
            assert!(wet_dirty.iter().all(|s| s.is_finite()), "wet block {block}");
            assert_eq!(dry_dirty, dry_clean, "dry parity block {block}");
            assert_eq!(wet_dirty, wet_clean, "wet parity block {block}");

            let combined_dirty: Vec<f32> = dry_dirty
                .iter()
                .zip(&wet_dirty)
                .map(|(&d, &w)| sanitize_sample(d + w))
                .collect();
            let combined_clean: Vec<f32> = dry_clean
                .iter()
                .zip(&wet_clean)
                .map(|(&d, &w)| sanitize_sample(d + w))
                .collect();
            assert!(
                combined_dirty.iter().all(|s| s.is_finite()),
                "combined block {block}"
            );
            assert_eq!(combined_dirty, combined_clean, "combined parity block {block}");
        }

        // 3. NaN/Inf gains and overflow protection on both dry and wet paths.
        for bad_gains in [
            [f32::NAN, 1.0],
            [1.0, f32::NAN],
            [f32::NAN, f32::NAN],
            [f32::INFINITY, 1.0],
            [1.0, f32::NEG_INFINITY],
            [f32::MAX, -f32::MAX],
        ] {
            let mut out_dry = vec![1.0f32; BLOCK_SIZE];
            let mut out_wet = vec![1.0f32; BLOCK_SIZE];
            dry_passthrough(&impulse, &mut out_dry, bad_gains);
            conv_clean.process(&impulse, &mut out_wet, bad_gains);
            assert!(
                out_dry.iter().all(|s| s.is_finite()),
                "dry non-finite for gains {bad_gains:?}"
            );
            assert!(
                out_wet.iter().all(|s| s.is_finite()),
                "wet non-finite for gains {bad_gains:?}"
            );
            if bad_gains[0].is_nan() && bad_gains[1].is_nan() {
                assert!(out_dry.iter().all(|&s| s == 0.0));
                assert!(out_wet.iter().all(|&s| s == 0.0));
            }
        }

        // Overflowing dry product `f32::MAX * 4.0 -> Inf` zeroes to silence.
        let huge = vec![f32::MAX; BLOCK_SIZE];
        let mut out_huge = vec![1.0f32; BLOCK_SIZE];
        dry_passthrough(&huge, &mut out_huge, [4.0, 4.0]);
        assert!(out_huge.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn unsupported_modes_output_silence_and_publish_completion() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(
            dsp_mem.as_mut_ptr().cast(),
            dsp_mem.len() as u32,
            1,
            4,
            2,
            &mut dsp,
        );
        assert_eq!(hr, S_OK);
        assert!(!dsp.is_null());

        let dummy_ir = vec![1.0f32; FFT_SIZE];
        for (kind, frames, channels, ir) in [
            (CONVOLUTION, BLOCK_SIZE as u32, 2, &[][..]),
            (CONVOLUTION, 0x200, 1, dummy_ir.as_slice()),
            (2, BLOCK_SIZE as u32, 1, &[][..]),
        ] {
            let desc = test_desc(kind, frames, channels, ir);
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);
            assert!(!status_ptr.is_null());
            assert!(!stream.is_null());

            let samples = (frames * channels) as usize;
            let input = vec![1.0f32; samples];
            let mut output = vec![1.0f32; samples + 16];
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, 1);
            assert!(output[..samples].iter().all(|&s| s == 0.0));
            assert!(output[samples..].iter().all(|&s| s == 1.0));

            // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
            let status = unsafe { &*status_ptr };
            assert_eq!(status.submitted.load(Ordering::Acquire), 1);
            assert_eq!(status.completed.load(Ordering::Acquire), 1);
            assert_eq!(status.result.load(Ordering::Relaxed), S_OK);

            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn active_mono_convolution_runs_through_submit_command() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                1,
                4,
                2,
                &mut dsp,
            ),
            S_OK
        );

        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];
        let cmd = Command {
            gains: [0.25, 0.75],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0u32;
        assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
        assert_eq!(ticket, 1);

        // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
        let status = unsafe { &*status_ptr };
        assert_eq!(
            (
                status.submitted.load(Ordering::Acquire),
                status.completed.load(Ordering::Acquire),
                status.result.load(Ordering::Relaxed),
            ),
            (1, 1, S_OK)
        );

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected = 2.0
                * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                * IFFT_SCALE
                * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: {sample} vs {expected}"
            );
        }

        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// On the audio thread, blocks come out as computed in place, their tickets in order, and
    /// the title may reuse its input buffer at once.
    #[test]
    fn the_thread_computes_the_same_blocks() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let ir: Vec<f32> = (0..3 * FFT_SIZE)
            .map(|i| ((i * 7919) % 1000) as f32 / 1e4)
            .collect();
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut sounds = Vec::new();
        for thread in [None, Some(0)] {
            let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
            assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
            // SAFETY: a stream nothing else uses yet.
            unsafe { (*stream).thread = thread };
            let mut input = vec![0f32; BLOCK_SIZE];
            let mut outputs = vec![vec![0f32; BLOCK_SIZE]; 20];
            for (j, output) in outputs.iter_mut().enumerate() {
                for (i, x) in input.iter_mut().enumerate() {
                    *x = ((i + j * BLOCK_SIZE) as f32 * 0.003).sin();
                }
                let command = Command {
                    gains: [1.0, 0.5],
                    input: input.as_ptr(),
                    output: output.as_mut_ptr(),
                    reserved: 0,
                };
                let mut ticket = 0;
                assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
                assert_eq!(ticket, j as u32 + 1);
                input.fill(9.0);
            }
            let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
            // SAFETY: the status lives until the stream is deactivated below.
            while unsafe { &*status }.completed.load(Ordering::Acquire) != 20 {
                assert!(std::time::Instant::now() < until, "a block never completed");
                std::thread::yield_now();
            }
            assert_eq!(XDspDeactivate(stream), S_OK);
            sounds.push(outputs);
        }
        assert!(sounds[0] == sounds[1], "the thread computed other samples");
        assert!(sounds[0][5].iter().any(|&x| x != 0.0), "no reverb computed");
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// A NaN/Inf sample submitted on the DSP worker thread is sanitized so the
    /// affected block and all subsequent blocks stay finite.
    #[test]
    fn nan_input_keeps_subsequent_dsp_blocks_finite() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[2 * 4] = 1.0;
        ir[FFT_SIZE + 2 * 7] = 0.5;
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        // SAFETY: a stream nothing else uses yet.
        unsafe { (*stream).thread = Some(0) };

        let mut bad = vec![0.0f32; BLOCK_SIZE];
        bad[0] = 1.0;
        bad[7] = f32::NAN;
        bad[8] = f32::INFINITY;
        bad[9] = f32::NEG_INFINITY;
        let good = vec![0.25f32; BLOCK_SIZE];
        let mut outputs = vec![vec![0.0f32; BLOCK_SIZE]; 4];
        for (j, output) in outputs.iter_mut().enumerate() {
            let input = if j == 0 { &bad } else { &good };
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, j as u32 + 1);
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        for (j, output) in outputs.iter().enumerate() {
            assert!(
                output.iter().all(|s| s.is_finite()),
                "block {j} contains non-finite sample after NaN/Inf input"
            );
        }
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}

/// Sizes and offsets matching GDK `xdspaudio.h`.
#[cfg(test)]
mod abi {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_layout!(StreamDesc, 28, {
            kind: 0,
            options: 4,
            frames: 8,
            channels: 12,
            ir_floats: 16,
            ir: 20,
        });
        assert_layout!(Status, 16, {
            submitted: 0,
            completed: 4,
            reserved: 8,
            result: 12,
        });
        assert_layout!(Command, 32, {
            gains: 0,
            input: 8,
            output: 16,
            reserved: 24,
        });
    }
}
