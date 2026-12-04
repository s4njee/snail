//! Free space on the volume that holds a path, for the low-disk pause of a long download
//! (backlog E20.9). Snail never deletes anything to make room: it stops adding and says why.

use std::path::Path;

/// The space on one volume, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpace {
    /// What an unprivileged process may still write.
    pub available: u64,
    pub total: u64,
}

/// The floor a background download stops at: the larger of 2 GiB and 5% of the volume.
pub fn floor_bytes(total: u64) -> u64 {
    (2 * 1024 * 1024 * 1024_u64).max(total / 20)
}

impl DiskSpace {
    /// Whether writing more would take the volume under [`floor_bytes`].
    pub fn is_low(&self) -> bool {
        self.available < floor_bytes(self.total)
    }
}

/// The volume holding `path` (or its nearest existing ancestor). `None` when the platform
/// cannot say, in which case callers carry on rather than stop for an unknown.
pub fn space(path: &Path) -> Option<DiskSpace> {
    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    platform_space(probe)
}

#[cfg(unix)]
fn platform_space(path: &Path) -> Option<DiskSpace> {
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated string and `stat` a writable statvfs.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let block = stat.f_frsize as u64;
    Some(DiskSpace {
        available: (stat.f_bavail as u64).saturating_mul(block),
        total: (stat.f_blocks as u64).saturating_mul(block),
    })
}

#[cfg(windows)]
fn platform_space(path: &Path) -> Option<DiskSpace> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0_u64;
    let mut total = 0_u64;
    // SAFETY: `wide` is NUL-terminated; the out-pointers are valid u64s.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(DiskSpace { available, total })
}

#[cfg(not(any(unix, windows)))]
fn platform_space(_path: &Path) -> Option<DiskSpace> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_floor_is_two_gib_or_five_percent() {
        let gib = 1024 * 1024 * 1024_u64;
        assert_eq!(floor_bytes(10 * gib), 2 * gib);
        assert_eq!(floor_bytes(1000 * gib), 50 * gib);
        let low = DiskSpace {
            available: gib,
            total: 100 * gib,
        };
        assert!(low.is_low());
        let fine = DiskSpace {
            available: 20 * gib,
            total: 100 * gib,
        };
        assert!(!fine.is_low());
    }

    #[test]
    fn the_temp_volume_reports_space() {
        let space = space(&std::env::temp_dir().join("not-yet-created/child")).unwrap();
        assert!(space.total > 0 && space.available <= space.total);
    }
}
