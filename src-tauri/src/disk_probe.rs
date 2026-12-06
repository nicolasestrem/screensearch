//! Free-space probe for the health heartbeat (`03 §7f.6` `DiskHealth.data_free_bytes`, A158).
//!
//! The kernel forbids `unsafe`, so the Win32 call lives here behind [`traits::DiskProbe`]. The
//! storage-bounds unit (A166) reuses the same seam for its low-disk guard.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

/// `GetDiskFreeSpaceExW` on the volume holding a directory.
pub struct Win32DiskProbe;

impl traits::DiskProbe for Win32DiskProbe {
    /// Free bytes available to this process on the volume of `path` (honours per-user quotas),
    /// or `None` when the call fails (for example, the directory does not exist).
    fn free_bytes(&self, path: &Path) -> Option<u64> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free_to_caller = 0_u64;
        // SAFETY: `wide` is a null-terminated UTF-16 string alive for the synchronous call, and
        // the out-pointer is a valid, exclusively borrowed u64.
        let ok = unsafe {
            GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_to_caller), None, None)
        };
        ok.ok().map(|()| free_to_caller)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use traits::DiskProbe;

    #[test]
    fn measures_an_existing_directory_and_refuses_a_missing_one() {
        let dir = std::env::temp_dir();
        assert!(Win32DiskProbe.free_bytes(&dir).is_some_and(|b| b > 0));
        let missing = dir.join("screensearch-no-such-dir-for-disk-probe-test");
        assert_eq!(Win32DiskProbe.free_bytes(&missing), None);
    }
}
