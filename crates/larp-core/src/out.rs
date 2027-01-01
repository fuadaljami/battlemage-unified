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
/// On Windows, inspects `STD_ERROR_HANDLE` without mutating handle modes:
/// - `FILE_TYPE_CHAR` / `FILE_TYPE_DISK`: writes directly via `WriteFile`.
/// - `FILE_TYPE_PIPE`: queries `NtQueryInformationFile(FilePipeLocalInformation)`
///   before each chunk and writes only up to `write_quota_available` while the
///   pipe is connected (`FILE_PIPE_CONNECTED_STATE == 3`), breaking immediately
///   if disconnected or full.
/// - Any other handle type returns immediately.
///
/// Zero heap allocation, zero mutex locks, and never mutates pipe handle state.
#[cfg(windows)]
fn write_handle_best_effort(h: *mut core::ffi::c_void, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }

    #[repr(C)]
    struct IoStatusBlock {
        status_or_pointer: usize,
        information: usize,
    }

    #[repr(C)]
    struct FilePipeLocalInformation {
        named_pipe_type: u32,
        named_pipe_configuration: u32,
        maximum_instances: u32,
        current_instances: u32,
        inbound_quota: u32,
        read_data_available: u32,
        outbound_quota: u32,
        write_quota_available: u32,
        named_pipe_state: u32,
        named_pipe_end: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(h_file: *mut core::ffi::c_void) -> u32;
        fn WriteFile(
            h_file: *mut core::ffi::c_void,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationFile(
            file_handle: *mut core::ffi::c_void,
            io_status_block: *mut IoStatusBlock,
            file_information: *mut core::ffi::c_void,
            length: u32,
            file_information_class: u32,
        ) -> i32;
    }

    const INVALID_HANDLE_VALUE: isize = -1;
    const FILE_TYPE_DISK: u32 = 0x0001;
    const FILE_TYPE_CHAR: u32 = 0x0002;
    const FILE_TYPE_PIPE: u32 = 0x0003;
    const FILE_PIPE_LOCAL_INFORMATION: u32 = 24;
    const FILE_PIPE_CONNECTED_STATE: u32 = 3;

    if h.is_null() || (h as isize) == INVALID_HANDLE_VALUE {
        return;
    }

    // SAFETY: Non-mutating Win32/NT handle inspection and bounded WriteFile on caller's handle.
    unsafe {
        match GetFileType(h) {
            FILE_TYPE_DISK | FILE_TYPE_CHAR => {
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
            FILE_TYPE_PIPE => {
                let mut offset = 0usize;
                while offset < bytes.len() {
                    let mut iosb = IoStatusBlock {
                        status_or_pointer: 0,
                        information: 0,
                    };
                    let mut info = core::mem::MaybeUninit::<FilePipeLocalInformation>::zeroed();
                    let status = NtQueryInformationFile(
                        h,
                        &mut iosb,
                        info.as_mut_ptr().cast(),
                        core::mem::size_of::<FilePipeLocalInformation>() as u32,
                        FILE_PIPE_LOCAL_INFORMATION,
                    );
                    if status < 0 {
                        break;
                    }
                    let info = info.assume_init();
                    if info.named_pipe_state != FILE_PIPE_CONNECTED_STATE
                        || info.write_quota_available == 0
                    {
                        break;
                    }
                    let chunk = (bytes.len() - offset)
                        .min(info.write_quota_available as usize)
                        .min(64 * 1024) as u32;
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
            _ => {}
        }
    }
}

#[cfg(windows)]
pub fn eprint_best_effort(text: &str) {
    if text.is_empty() {
        return;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
    }
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    // SAFETY: Standard Win32 query for process stderr handle.
    let h = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    write_handle_best_effort(h, text.as_bytes());
}

#[cfg(unix)]
pub fn eprint_best_effort(text: &str) {
    if text.is_empty() {
        return;
    }

    #[repr(C)]
    struct PollFd {
        fd: core::ffi::c_int,
        events: i16,
        revents: i16,
    }

    #[cfg(target_os = "macos")]
    type NfdsT = u32;
    #[cfg(not(target_os = "macos"))]
    type NfdsT = core::ffi::c_ulong;

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: NfdsT, timeout: core::ffi::c_int) -> core::ffi::c_int;
        fn write(fd: core::ffi::c_int, buf: *const core::ffi::c_void, count: usize) -> isize;
    }

    const STDERR_FD: core::ffi::c_int = 2;
    const POLLOUT: i16 = 0x0004;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;
    const PIPE_BUF_FLOOR: usize = 512;

    let bytes = text.as_bytes();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let mut pfd = PollFd {
            fd: STDERR_FD,
            events: POLLOUT,
            revents: 0,
        };
        // SAFETY: Non-blocking readiness check and raw fd write without locking io::stderr().
        let rc = unsafe { poll(&mut pfd, 1, 0) };
        if rc <= 0
            || (pfd.revents & POLLOUT) == 0
            || (pfd.revents & (POLLERR | POLLHUP | POLLNVAL)) != 0
        {
            break;
        }
        let chunk = (bytes.len() - offset).min(PIPE_BUF_FLOOR);
        let written = unsafe { write(STDERR_FD, bytes.as_ptr().add(offset).cast(), chunk) };
        if written <= 0 {
            break;
        }
        offset += written as usize;
    }
}

#[cfg(all(not(windows), not(unix)))]
pub fn eprint_best_effort(text: &str) {
    if text.is_empty() {
        return;
    }
    let _ = io::stderr().write_all(text.as_bytes());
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

    #[cfg(windows)]
    #[test]
    fn eprint_best_effort_pipe_does_not_mutate_wait_mode_and_never_hangs() {
        use std::io::Read;
        use std::process::{Command, Stdio};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
            fn GetNamedPipeHandleStateW(
                h_named_pipe: *mut core::ffi::c_void,
                lp_state: *mut u32,
                lp_cur_instances: *mut u32,
                lp_max_collection_count: *mut u32,
                lp_collect_data_timeout: *mut u32,
                lp_user_name: *mut u16,
                n_max_user_name_size: u32,
            ) -> i32;
            fn CreatePipe(
                h_read_pipe: *mut *mut core::ffi::c_void,
                h_write_pipe: *mut *mut core::ffi::c_void,
                lp_pipe_attributes: *mut core::ffi::c_void,
                n_size: u32,
            ) -> i32;
            fn ReadFile(
                h_file: *mut core::ffi::c_void,
                lp_buffer: *mut u8,
                n_number_of_bytes_to_read: u32,
                lp_number_of_bytes_read: *mut u32,
                lp_overlapped: *mut core::ffi::c_void,
            ) -> i32;
            fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
        }

        const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
        const PIPE_NOWAIT: u32 = 0x0000_0001;
        const CHILD_SENTINEL: &str = "OUT_BEST_EFFORT_PIPE_CHILD";

        let query_mode = |h: *mut core::ffi::c_void| -> u32 {
            let mut mode: u32 = u32::MAX;
            let ok = unsafe {
                GetNamedPipeHandleStateW(
                    h,
                    &mut mode,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                )
            };
            assert_ne!(ok, 0, "GetNamedPipeHandleStateW failed");
            mode
        };

        // Child path: exercises the real `eprint_best_effort` against a real piped stderr.
        if std::env::var_os(CHILD_SENTINEL).is_some() {
            let stderr_h = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
            let mode_before = query_mode(stderr_h);
            assert_eq!(
                mode_before & PIPE_NOWAIT,
                0,
                "expected PIPE_WAIT before eprint_best_effort, got mode={mode_before:#x}"
            );

            // 1. Small write must be delivered.
            eprint_best_effort("small-best-effort-ok\n");
            // 2. >128 KiB write on unread pipe must return without hanging.
            let huge = "X".repeat(140 * 1024);
            eprint_best_effort(&huge);

            let mode_after = query_mode(stderr_h);
            assert_eq!(
                mode_after, mode_before,
                "eprint_best_effort mutated pipe handle mode: before={mode_before:#x} after={mode_after:#x}"
            );
            assert_eq!(mode_after & PIPE_NOWAIT, 0);
            return;
        }

        // Part A: In-process CreatePipe verification (small readback + >128 KiB unread + mode check).
        let mut read_h: *mut core::ffi::c_void = core::ptr::null_mut();
        let mut write_h: *mut core::ffi::c_void = core::ptr::null_mut();
        assert_ne!(
            unsafe { CreatePipe(&mut read_h, &mut write_h, core::ptr::null_mut(), 4096) },
            0,
            "CreatePipe failed"
        );
        let mode_before = query_mode(write_h);
        assert_eq!(mode_before & PIPE_NOWAIT, 0);

        let small = b"hello-createpipe\n";
        write_handle_best_effort(write_h, small);
        let mut recv = [0u8; 64];
        let mut nread: u32 = 0;
        assert_ne!(
            unsafe {
                ReadFile(
                    read_h,
                    recv.as_mut_ptr(),
                    small.len() as u32,
                    &mut nread,
                    core::ptr::null_mut(),
                )
            },
            0
        );
        assert_eq!(&recv[..nread as usize], small);

        // Fill > 128 KiB with no reader: must return immediately without mutating PIPE_WAIT.
        let big = vec![b'B'; 140 * 1024];
        write_handle_best_effort(write_h, &big);
        let mode_after = query_mode(write_h);
        assert_eq!(mode_after, mode_before);
        assert_eq!(mode_after & PIPE_NOWAIT, 0);

        unsafe {
            CloseHandle(read_h);
        }
        // Broken pipe (read end closed) must return immediately without mutating mode.
        write_handle_best_effort(write_h, b"after-close\n");
        unsafe {
            CloseHandle(write_h);
        }

        // Part B: Subprocess with Stdio::piped() exercising public `eprint_best_effort`.
        let exe = std::env::current_exe().expect("current test exe");
        let mut child = Command::new(exe)
            .arg("--exact")
            .arg("out::tests::eprint_best_effort_pipe_does_not_mutate_wait_mode_and_never_hangs")
            .arg("--nocapture")
            .env(CHILD_SENTINEL, "1")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child pipe test");

        // Wait BEFORE draining stderr to prove the >128 KiB write on an unread pipe never deadlocks!
        let status = child.wait().expect("wait child");
        let mut captured = Vec::new();
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_end(&mut captured);
        }
        assert!(
            status.success(),
            "child failed with {status}; stderr={}",
            String::from_utf8_lossy(&captured)
        );
        assert!(
            captured.starts_with(b"small-best-effort-ok\n"),
            "missing small message in piped stderr: {:?}",
            String::from_utf8_lossy(&captured[..captured.len().min(64)])
        );
    }
}
