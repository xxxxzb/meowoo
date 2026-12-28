//! Zero-`unsafe` process physical memory footprint sampling.
//!
//! On macOS this reads `RUsageInfoV4::ri_phys_footprint` via `libproc` (`proc_pid_rusage`),
//! matching macOS Activity Monitor's Memory column without spawning external commands.

/// Outcome of sampling a process's physical memory footprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessMemorySample {
    /// Physical memory footprint in bytes.
    Bytes(u64),
    /// Process could not be inspected due to OS permissions (`EPERM` / `EACCES`),
    /// such as a privileged helper-managed process.
    PermissionDenied,
    /// Process does not exist, has exited (`ESRCH`), or OS sampling is unsupported on this target.
    Unavailable,
}

impl ProcessMemorySample {
    /// Returns the sampled byte count if available.
    #[must_use]
    pub const fn bytes(self) -> Option<u64> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::PermissionDenied | Self::Unavailable => None,
        }
    }
}

/// Samples the physical memory usage of `pid` in bytes, distinguishing permission errors from
/// exited/missing processes so callers never mistake a crashed child for a permission denial.
#[must_use]
pub fn sample_process_memory(pid: u32) -> ProcessMemorySample {
    if pid == 0 {
        return ProcessMemorySample::Unavailable;
    }
    normalize_sample(sample_process_memory_impl(pid))
}

fn normalize_sample(sample: ProcessMemorySample) -> ProcessMemorySample {
    match sample {
        ProcessMemorySample::Bytes(0) => ProcessMemorySample::Unavailable,
        sample => sample,
    }
}

/// Samples the physical memory usage of `pid` in bytes.
///
/// Returns `None` if `pid` is invalid, no longer exists, or cannot be inspected by the current user.
#[must_use]
pub fn process_memory_bytes(pid: u32) -> Option<u64> {
    sample_process_memory(pid).bytes()
}

/// Samples the physical memory usage of the current process in bytes.
#[must_use]
pub fn current_process_memory_bytes() -> Option<u64> {
    process_memory_bytes(std::process::id())
}

#[cfg(target_os = "macos")]
fn sample_process_memory_impl(pid: u32) -> ProcessMemorySample {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return ProcessMemorySample::Unavailable;
    };
    match libproc::pid_rusage::pidrusage::<libproc::pid_rusage::RUsageInfoV4>(pid_i32) {
        Ok(usage) => ProcessMemorySample::Bytes(usage.ri_phys_footprint),
        Err(err) => classify_libproc_error(&err),
    }
}

#[cfg(target_os = "linux")]
fn sample_process_memory_impl(pid: u32) -> ProcessMemorySample {
    match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(status) => parse_linux_vmrss_bytes(&status)
            .map_or(ProcessMemorySample::Unavailable, ProcessMemorySample::Bytes),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            ProcessMemorySample::PermissionDenied
        }
        Err(_) => ProcessMemorySample::Unavailable,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sample_process_memory_impl(_pid: u32) -> ProcessMemorySample {
    ProcessMemorySample::Unavailable
}

#[cfg(any(target_os = "macos", test))]
fn classify_libproc_error(err: &str) -> ProcessMemorySample {
    // `libproc` formats errors as `return code = -1, errno = <code>, message = '...'`.
    // On Darwin/BSD: EPERM = 1, EACCES = 13.
    const DARWIN_EPERM: i32 = 1;
    const DARWIN_EACCES: i32 = 13;

    let errno = err
        .split_once("errno = ")
        .and_then(|(_, rest)| rest.split(',').next())
        .and_then(|code| code.trim().parse::<i32>().ok());
    match errno {
        Some(DARWIN_EPERM | DARWIN_EACCES) => ProcessMemorySample::PermissionDenied,
        _ => ProcessMemorySample::Unavailable,
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_vmrss_bytes(status: &str) -> Option<u64> {
    let rss = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kb = rss.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn only_zero_footprints_become_unavailable() {
        use ProcessMemorySample::{Bytes, PermissionDenied, Unavailable};

        let zero = normalize_sample(Bytes(0));
        assert_eq!(zero, Unavailable);
        assert_eq!(zero.bytes(), None);
        for sample in [Bytes(1), Bytes(u64::MAX), PermissionDenied, Unavailable] {
            assert_eq!(normalize_sample(sample), sample);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn current_process_memory_returns_plausible_byte_count() {
        let bytes = current_process_memory_bytes()
            .expect("current process memory footprint should be readable");
        // Guard against unit mistakes (e.g. reporting KB as bytes or multiplying bytes by 1024).
        assert!(
            bytes >= 256 * 1024,
            "current process memory unexpectedly tiny (unit error?): {bytes} bytes"
        );
        assert!(
            bytes < 8 * 1024 * 1024 * 1024,
            "current process memory unexpectedly huge (unit error?): {bytes} bytes"
        );
    }

    #[test]
    fn invalid_or_exited_pid_returns_unavailable() {
        assert_eq!(sample_process_memory(0), ProcessMemorySample::Unavailable);
        assert_eq!(
            sample_process_memory(u32::MAX),
            ProcessMemorySample::Unavailable
        );
        assert_eq!(process_memory_bytes(0), None);

        #[cfg(unix)]
        {
            let mut child = std::process::Command::new("/usr/bin/true")
                .spawn()
                .expect("spawn /usr/bin/true");
            let exited_pid = child.id();
            let _ = child.wait();
            assert_eq!(
                sample_process_memory(exited_pid),
                ProcessMemorySample::Unavailable,
                "reaped child pid {exited_pid} must return Unavailable, not PermissionDenied"
            );
        }
    }

    #[test]
    fn classifies_darwin_libproc_errno_for_permission_vs_missing_process() {
        assert_eq!(
            classify_libproc_error(
                "return code = -1, errno = 1, message = 'Operation not permitted'"
            ),
            ProcessMemorySample::PermissionDenied
        );
        assert_eq!(
            classify_libproc_error("return code = -1, errno = 13, message = 'Permission denied'"),
            ProcessMemorySample::PermissionDenied
        );
        assert_eq!(
            classify_libproc_error("return code = -1, errno = 3, message = 'No such process'"),
            ProcessMemorySample::Unavailable
        );
        assert_eq!(
            classify_libproc_error("unrecognized error"),
            ProcessMemorySample::Unavailable
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn samples_live_child_process_phys_footprint_independently() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("10")
            .spawn()
            .expect("spawn /bin/sleep");
        let child_pid = child.id();
        assert_ne!(child_pid, std::process::id());

        // Give the spawned process a brief moment to exec so its footprint is populated.
        let mut sampled = None;
        for _ in 0..20 {
            if let Some(bytes) = process_memory_bytes(child_pid) {
                sampled = Some(bytes);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let _ = child.kill();
        let _ = child.wait();

        let bytes = sampled.expect("child process phys_footprint should be readable on macOS");
        assert!(
            (64 * 1024..1024 * 1024 * 1024).contains(&bytes),
            "child process footprint out of plausible byte range: {bytes}"
        );
    }

    #[test]
    fn parses_linux_vmrss_status_lines() {
        let sample = "Name:\tmeow\nVmSize:\t123456 kB\nVmRSS:\t   9024 kB\n";
        assert_eq!(parse_linux_vmrss_bytes(sample), Some(9_024 * 1024));
        assert_eq!(parse_linux_vmrss_bytes("Name:\tmeow\n"), None);
        assert_eq!(parse_linux_vmrss_bytes("VmRSS: invalid\nVmRSS: 3 kB"), None);
        assert_eq!(
            parse_linux_vmrss_bytes("VmRSS: 18446744073709551615 kB"),
            Some(u64::MAX)
        );
    }
}
