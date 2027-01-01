//! Broken-pipe-safe stdout/stderr helpers and macros.
//!
//! Standard `println!`/`eprintln!`/`print!`/`eprint!` panic when writing to a
//! broken pipe (for example when a launcher or downstream consumer exits early).
//! Every helper here swallows write errors cleanly while keeping exact output
//! bytes, newline framing, ordering, and exit status.

use std::fmt::Arguments;
use std::io::{self, Write};

/// Writes formatted text to an arbitrary [`Write`] sink, swallowing write errors
/// (such as [`io::ErrorKind::BrokenPipe`]) without panicking.
pub fn write_safe<W: Write>(mut sink: W, args: Arguments<'_>) {
    let _ = sink.write_fmt(args);
}

/// Writes formatted text followed by `\n` to an arbitrary [`Write`] sink,
/// swallowing write errors without panicking.
pub fn writeln_safe<W: Write>(mut sink: W, args: Arguments<'_>) {
    let _ = sink.write_fmt(args);
    let _ = sink.write_all(b"\n");
}

/// Writes formatted text to stdout, swallowing write errors (`BrokenPipe`, etc.).
pub fn print_args(args: Arguments<'_>) {
    let mut out = io::stdout().lock();
    let _ = out.write_fmt(args);
}

/// Writes formatted text + `\n` to stdout, swallowing write errors (`BrokenPipe`, etc.).
pub fn println_args(args: Arguments<'_>) {
    let mut out = io::stdout().lock();
    let _ = out.write_fmt(args);
    let _ = out.write_all(b"\n");
}

/// Writes formatted text + `\n` to stdout and flushes, swallowing write errors.
pub fn println_flushed_args(args: Arguments<'_>) {
    let mut out = io::stdout().lock();
    let _ = out.write_fmt(args);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Writes formatted text to stderr, swallowing write errors (`BrokenPipe`, etc.).
pub fn eprint_args(args: Arguments<'_>) {
    let mut err = io::stderr().lock();
    let _ = err.write_fmt(args);
}

/// Writes formatted text + `\n` to stderr, swallowing write errors (`BrokenPipe`, etc.).
pub fn eprintln_args(args: Arguments<'_>) {
    let mut err = io::stderr().lock();
    let _ = err.write_fmt(args);
    let _ = err.write_all(b"\n");
}

/// Writes `text` to stderr on a best-effort, non-blocking basis for critical
/// crash paths (including panic hooks and SEH filters).
///
/// On Windows, if `STD_ERROR_HANDLE` is a pipe, switches the pipe handle to
/// `PIPE_NOWAIT` before writing via `WriteFile` so a broken or completely full
/// stderr pipe returns immediately with zero panic, zero blocked threads, and
/// zero heap allocation.
#[cfg(windows)]
pub fn eprint_best_effort(text: &str) {
    if text.is_empty() {
        return;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
        fn GetFileType(h_file: *mut core::ffi::c_void) -> u32;
        fn SetNamedPipeHandleState(
            h_named_pipe: *mut core::ffi::c_void,
            lp_mode: *const u32,
            lp_max_collection_count: *const u32,
            lp_collect_data_timeout: *const u32,
        ) -> i32;
        fn WriteFile(
            h_file: *mut core::ffi::c_void,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const INVALID_HANDLE_VALUE: isize = -1;
    const FILE_TYPE_PIPE: u32 = 0x0003;
    const PIPE_NOWAIT: u32 = 0x0000_0001;

    // SAFETY: Standard Win32 handle query and best-effort non-blocking write to STD_ERROR_HANDLE.
    unsafe {
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if h.is_null() || (h as isize) == INVALID_HANDLE_VALUE {
            return;
        }
        if GetFileType(h) == FILE_TYPE_PIPE {
            let mode = PIPE_NOWAIT;
            let _ = SetNamedPipeHandleState(h, &mode, core::ptr::null(), core::ptr::null());
        }
        let bytes = text.as_bytes();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let chunk = (bytes.len() - offset).min(64 * 1024) as u32;
            let mut written: u32 = 0;
            let ok = WriteFile(
                h,
                bytes.as_ptr().add(offset),
                chunk,
                &mut written,
                core::ptr::null_mut(),
            );
            if ok == 0 || written == 0 {
                break;
            }
            offset += written as usize;
        }
    }
}

#[cfg(not(windows))]
pub fn eprint_best_effort(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut err = io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

#[doc(hidden)]
#[macro_export]
macro_rules! __out_print {
    ($($arg:tt)*) => {
        $crate::out::print_args(core::format_args!($($arg)*))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __out_println {
    () => {
        $crate::out::println_args(core::format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::out::println_args(core::format_args!($($arg)*))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __out_println_flushed {
    () => {
        $crate::out::println_flushed_args(core::format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::out::println_flushed_args(core::format_args!($($arg)*))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __out_eprint {
    ($($arg:tt)*) => {
        $crate::out::eprint_args(core::format_args!($($arg)*))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __out_eprintln {
    () => {
        $crate::out::eprintln_args(core::format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::out::eprintln_args(core::format_args!($($arg)*))
    };
}

pub use crate::__out_eprint as eprint;
pub use crate::__out_eprintln as eprintln;
pub use crate::__out_print as print;
pub use crate::__out_println as println;
pub use crate::__out_println_flushed as println_flushed;

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingSink(io::ErrorKind);

    impl Write for FailingSink {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "injected pipe error"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.0, "injected flush error"))
        }
    }

    #[test]
    fn write_and_writeln_swallow_broken_pipe_and_would_block() {
        write_safe(
            FailingSink(io::ErrorKind::BrokenPipe),
            format_args!("hello {}", 1),
        );
        writeln_safe(
            FailingSink(io::ErrorKind::BrokenPipe),
            format_args!("world {}", 2),
        );
        write_safe(FailingSink(io::ErrorKind::WouldBlock), format_args!("blocked"));
        writeln_safe(FailingSink(io::ErrorKind::WriteZero), format_args!("zero"));
    }

    #[test]
    fn writeln_safe_preserves_exact_warm_protocol_bytes_and_ordering() {
        let mut buf = Vec::new();
        let lines = [
            "WARM_STAGE shaders 120/450 (cached=100 translated=18 failed=2)",
            "WARM_STAGE pipelines 500/1200 (cached=350 compiled=145 failed=5)",
            "WARM_DONE shaders=450/450 pipelines=1200/1200 elapsed_ms=9876 manifest_flushed=1",
            "No shader catalog found yet — run the game once to record shaders.",
        ];
        for line in lines {
            writeln_safe(&mut buf, format_args!("{line}"));
        }
        let expected = format!("{}\n", lines.join("\n"));
        assert_eq!(buf, expected.as_bytes());
    }
}
