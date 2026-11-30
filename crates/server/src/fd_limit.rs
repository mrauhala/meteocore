//! The process's open-file limit (`RLIMIT_NOFILE`).
//!
//! Engines keep local files open for as long as they serve them: one
//! descriptor per catalogued local GeoTIFF file (engine-geotiff reads them
//! by position, never through a mapping) and per catalogued local NetCDF
//! file (`max_files`, 1024 by default). A few local collections then need
//! more descriptors than the common default soft limit of 1024, and past
//! it the listener can no longer accept connections. So at boot, before
//! any engine opens a file, the server raises its soft limit to the hard
//! limit, as Go programs do, logs the limit at INFO and warns when it is
//! still below [`MIN_OPEN_FILES`]. Only the hard limit, which the container
//! runtime or the service manager sets, bounds it then.

/// The open-file limit under which the server warns at boot: room for
/// thousands of catalogued local files besides its connections, as a
/// deployment of several local radar collections holds.
pub(crate) const MIN_OPEN_FILES: u64 = 8192;

/// The soft limit to raise to, given the soft and hard limits and the
/// platform's cap on a soft limit (macOS `kern.maxfilesperproc`): the hard
/// limit within the cap, or `None` when that is no higher than the soft
/// limit now. Never lowers it.
fn raised_soft(soft: u64, hard: u64, cap: Option<u64>) -> Option<u64> {
    let target = cap.map_or(hard, |cap| hard.min(cap));
    (target > soft).then_some(target)
}

/// Raise the soft open-file limit to the hard one and log the result.
/// Call once at boot, after logging starts and before any engine loads.
#[cfg(unix)]
pub(crate) fn raise() {
    let (soft, hard) = match unix::get() {
        Ok(limits) => limits,
        Err(e) => {
            tracing::warn!("Cannot read the open-file limit: {e}");
            return;
        }
    };
    let mut limit = soft;
    if let Some(target) = raised_soft(soft, hard, unix::cap()) {
        match unix::set_soft(target, hard) {
            Ok(()) => limit = target,
            Err(e) => tracing::warn!(
                soft,
                hard,
                "Cannot raise the open-file limit to {target}: {e}"
            ),
        }
    }
    tracing::info!(limit, hard, previous = soft, "Open-file limit");
    if limit < MIN_OPEN_FILES {
        tracing::warn!(
            limit,
            minimum = MIN_OPEN_FILES,
            "Open-file limit is below {MIN_OPEN_FILES}: every catalogued local GeoTIFF \
             and NetCDF file holds a descriptor; raise the hard limit \
             (`ulimit -Hn`, docker `--ulimit nofile`, systemd `LimitNOFILE`)"
        );
    }
}

/// No `RLIMIT_NOFILE` to raise.
#[cfg(not(unix))]
pub(crate) fn raise() {}

#[cfg(unix)]
mod unix {
    use std::io;

    /// The soft and hard `RLIMIT_NOFILE`.
    pub(super) fn get() -> io::Result<(u64, u64)> {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` writes one `rlimit` into the struct passed.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((limit.rlim_cur, limit.rlim_max))
    }

    /// Set the soft limit, keeping the hard one.
    pub(super) fn set_soft(soft: u64, hard: u64) -> io::Result<()> {
        let limit = libc::rlimit {
            rlim_cur: soft,
            rlim_max: hard,
        };
        // SAFETY: `setrlimit` reads one `rlimit` from the struct passed.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// macOS refuses a soft limit above `kern.maxfilesperproc`, and its
    /// hard limit is often unlimited: cap there, as Go does.
    #[cfg(target_os = "macos")]
    pub(super) fn cap() -> Option<u64> {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: `value` is a `c_int` and `len` its size; the call writes
        // at most `len` bytes and stores the length written.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut value as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && len == std::mem::size_of::<libc::c_int>())
            .then(|| u64::try_from(value).ok())
            .flatten()
    }

    /// The hard limit is the cap: Linux keeps it within `fs.nr_open`.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn cap() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_rises_to_the_hard_one() {
        assert_eq!(raised_soft(1024, 524_288, None), Some(524_288));
        assert_eq!(raised_soft(256, 1024, None), Some(1024));
    }

    #[test]
    fn a_platform_cap_bounds_the_raise() {
        // macOS: an unlimited hard limit, capped at kern.maxfilesperproc.
        assert_eq!(raised_soft(256, u64::MAX, Some(61_440)), Some(61_440));
        assert_eq!(raised_soft(256, 10_240, Some(61_440)), Some(10_240));
    }

    #[test]
    fn the_soft_limit_is_never_lowered_or_set_again() {
        assert_eq!(raised_soft(524_288, 524_288, None), None);
        assert_eq!(raised_soft(65_536, u64::MAX, Some(10_240)), None);
        assert_eq!(raised_soft(4096, 4096, Some(61_440)), None);
    }

    /// The process's own limits read back, and after `raise` the soft one
    /// is at least what it was.
    #[cfg(unix)]
    #[test]
    fn raise_keeps_or_raises_the_soft_limit() {
        let (soft, hard) = unix::get().unwrap();
        assert!(soft <= hard);
        raise();
        let (after, hard_after) = unix::get().unwrap();
        assert!(after >= soft);
        assert_eq!(hard_after, hard, "the hard limit is kept");
    }
}
