//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution ([`convolution`]) with a 1024-point
//! real-to-complex and complex-to-real FFT ([`fft`]). Unsupported stream kinds,
//! channel counts, or block sizes output silence.
//!
//! `LARP_APU_ASYNC=1` (or `dsp`) runs the blocks on one worker thread
//! instead: a submit counts the command in `submitted` and returns its
//! ticket, the worker computes the block and then publishes `completed`
//! (after the output and the result), in submission order. The title's
//! one-block-later check sees it done unless the worker is a whole block
//! behind. Deactivation waits for the stream's blocks to finish.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{Ordering, fence};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock};

mod convolution;
mod fft;

use convolution::ConvolutionState;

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

/// Dry bypass for a convolution stream, preserving the DSP command's gain ramp.
fn dry_passthrough(input: &[f32], output: &mut [f32], gains: [f32; 2]) {
    let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
    for i in 0..BLOCK_SIZE {
        output[i] = input[i] * (gains[0] + gain_step * i as f32);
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
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    convolution: Option<ConvolutionState>,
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
    let new = Box::new(Stream {
        dsp,
        frames: desc.frames,
        channels: desc.channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        convolution: ConvolutionState::from_desc(desc),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // Blocks the DSP worker has yet to finish (`LARP_APU_ASYNC`) use the
    // stream: wait for them. Inline, every block is complete already.
    // SAFETY: made by `XDspActivate`.
    let status: *const Status = unsafe { &raw const *(*stream).status };
    // SAFETY: as above.
    while unsafe {
        std::ptr::read_volatile(&raw const (*status).completed)
            != std::ptr::read_volatile(&raw const (*status).submitted)
    } {
        std::thread::yield_now();
    }
    fence(Ordering::Acquire);
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Processes one block and publishes completion: mono 1024-sample convolution
/// runs on the CPU; unsupported modes write silence. With `LARP_APU_ASYNC`
/// the block is computed and completed on the DSP worker.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    submit(stream, command, ticket, super::apu::dsp_async())
}

fn submit(stream: *mut Stream, command: *const Command, ticket: *mut u32, run_async: bool) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title's command, copied (the worker may run it later).
    let command = unsafe { command.read_unaligned() };
    // SAFETY: a stream from `XDspActivate`; its status block lives as long.
    let status: *mut Status = unsafe { &raw mut *(*stream).status };
    // SAFETY: only the submitting thread writes `submitted`.
    let next = unsafe { std::ptr::read_volatile(&raw const (*status).submitted) }.wrapping_add(1);
    if run_async {
        // SAFETY: as above; the title reads it on other threads.
        unsafe { std::ptr::write_volatile(&raw mut (*status).submitted, next) };
        let worker = dsp_worker();
        worker.jobs.lock().unwrap_or_else(|e| e.into_inner()).push_back(Job { stream, command, ticket: next });
        worker.ready.notify_one();
    } else {
        // SAFETY: a stream from `XDspActivate`, its command.
        unsafe { run_block(stream, &command) };
        // SAFETY: as above.
        unsafe {
            std::ptr::write_volatile(&raw mut (*status).submitted, next);
            complete(status, next);
        }
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

/// Computes one block of `stream` into the command's output.
///
/// # Safety
/// `stream` is a live stream from `XDspActivate` whose blocks no other
/// thread is computing; the command's buffers are the title's, of one block.
unsafe fn run_block(stream: *mut Stream, command: &Command) {
    if command.output.is_null() {
        return;
    }
    // SAFETY: see above; only the convolution state is borrowed mutably (the
    // submitting thread touches the status block meanwhile).
    let (convolution, frames, channels) = unsafe { (&mut (*stream).convolution, (*stream).frames, (*stream).channels) };
    if let Some(conv) = convolution.as_mut()
        && !command.input.is_null()
    {
        // SAFETY: mono 1024-sample convolution stream; title provides one
        // `BLOCK_SIZE` input block and one `BLOCK_SIZE` output block.
        let (input, output) = unsafe {
            (
                std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
            )
        };
        if reverb_enabled() {
            conv.process(input, output, command.gains);
        } else {
            dry_passthrough(input, output, command.gains);
        }
    } else {
        let samples = (frames * channels) as usize;
        // SAFETY: the title's output buffer holds one block of the stream.
        unsafe { std::ptr::write_bytes(command.output, 0, samples) };
    }
}

/// Publishes block `ticket` as done: result, then (after the output) `completed`.
///
/// # Safety
/// `status` is a live stream's status block.
unsafe fn complete(status: *mut Status, ticket: u32) {
    // SAFETY: the status block is read by title code on other threads; the
    // release fence ensures output samples are visible before `completed`.
    unsafe {
        std::ptr::write_volatile(&raw mut (*status).result, S_OK);
        fence(Ordering::Release);
        std::ptr::write_volatile(&raw mut (*status).completed, ticket);
    }
}

/// A block waiting for the DSP worker.
struct Job {
    stream: *mut Stream,
    command: Command,
    ticket: u32,
}

// SAFETY: the stream is not freed while it has blocks queued (deactivation
// waits for them) and the buffers are the title's, kept until completion.
unsafe impl Send for Job {}

struct Worker {
    jobs: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

/// The DSP worker, started at the first asynchronous submit; it runs the
/// blocks of every stream in submission order.
fn dsp_worker() -> &'static Worker {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static STARTED: OnceLock<()> = OnceLock::new();
    let worker = WORKER.get_or_init(|| Worker { jobs: Mutex::new(VecDeque::new()), ready: Condvar::new() });
    STARTED.get_or_init(|| {
        let spawned = std::thread::Builder::new().name("larp DSP worker".into()).spawn(move || {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
            // SAFETY: this thread's own priority (above normal).
            unsafe { SetThreadPriority(GetCurrentThread(), 1) };
            loop {
                let job = {
                    let mut jobs = worker.jobs.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(job) = jobs.pop_front() {
                            break job;
                        }
                        jobs = worker.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
                    }
                };
                // SAFETY: see `Job`; the last touch of the stream is `completed`.
                unsafe {
                    run_block(job.stream, &job.command);
                    complete(&raw mut *(*job.stream).status, job.ticket);
                }
            }
        });
        if let Err(error) = spawned {
            // Nothing would complete: better to stop than to hang silently.
            panic!("audio DSP: no worker thread for LARP_APU_ASYNC: {error}");
        }
    });
    worker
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
            assert_eq!(status.submitted, 1);
            assert_eq!(status.completed, 1);
            assert_eq!(status.result, S_OK);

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
            (status.submitted, status.completed, status.result),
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
}

#[cfg(test)]
mod async_tests {
    use super::fft::FFT_SIZE;
    use super::*;

    /// On the worker, blocks give the same output as inline, complete in
    /// order, and deactivation waits for the last.
    #[test]
    fn worker_blocks_match_inline_and_complete_in_order() {
        let mut mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(XDspConnectWithMaximumStreamLimit(mem.as_mut_ptr().cast(), mem.len() as u32, 1, 4, 2, &mut dsp), S_OK);
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[3] = 0.5;
        ir[100] = -0.25;
        let desc = test_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let open = || {
            let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
            assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
            (status, stream)
        };
        let ((_, inline), (status, worker)) = (open(), open());
        const BLOCKS: usize = 8;
        let inputs: Vec<Vec<f32>> = (0..BLOCKS).map(|b| (0..BLOCK_SIZE).map(|i| ((i * 7 + b * 13) % 31) as f32 / 31.0 - 0.5).collect()).collect();
        let mut expected = vec![vec![0.0f32; BLOCK_SIZE]; BLOCKS];
        let mut got = vec![vec![0.0f32; BLOCK_SIZE]; BLOCKS];
        for b in 0..BLOCKS {
            let command = |output: *mut f32| Command { gains: [0.5, 1.0], input: inputs[b].as_ptr(), output, reserved: 0 };
            let mut ticket = 0;
            assert_eq!(submit(inline, &command(expected[b].as_mut_ptr()), &mut ticket, false), S_OK);
            assert_eq!(submit(worker, &command(got[b].as_mut_ptr()), &mut ticket, true), S_OK);
            assert_eq!(ticket, b as u32 + 1);
            // SAFETY: the live status block.
            assert_eq!(unsafe { std::ptr::read_volatile(&raw const (*status).submitted) }, b as u32 + 1);
        }
        // Deactivation waits for the worker's blocks.
        assert_eq!(XDspDeactivate(worker), S_OK);
        assert_eq!(got, expected);
        assert_eq!(XDspDeactivate(inline), S_OK);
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
