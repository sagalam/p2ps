//! 운영체제 기능: 남은 디스크 공간·파일 시스템 종류, 탐색기로 열기.

use std::path::Path;

/// 폴더가 있는 드라이브의 (남은 공간, 파일 시스템 이름). 모르면 None.
#[cfg(windows)]
pub fn disk_info(dir: &Path) -> (Option<u64>, Option<String>) {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW, GetVolumePathNameW};

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free: u64 = 0;
    // SAFETY: wide는 0으로 끝나는 UTF-16, 출력 포인터는 유효한 u64.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, null_mut(), null_mut()) };
    let free = (ok != 0).then_some(free);

    let mut root = [0u16; 300];
    let mut fs_name = [0u16; 64];
    // SAFETY: 버퍼 길이를 그대로 넘긴다.
    let fs = unsafe {
        if GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeInformationW(
                root.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            ) != 0
        {
            let end = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
            Some(String::from_utf16_lossy(&fs_name[..end]))
        } else {
            None
        }
    };
    (free, fs)
}

#[cfg(not(windows))]
pub fn disk_info(_dir: &Path) -> (Option<u64>, Option<String>) {
    (None, None)
}

/// FAT32는 파일 하나가 4 GiB - 1 바이트까지만 된다.
pub const FAT32_MAX_FILE: u64 = 4 * 1024 * 1024 * 1024 - 1;

pub fn is_fat(fs: Option<&str>) -> bool {
    matches!(fs, Some(n) if n.eq_ignore_ascii_case("FAT32") || n.eq_ignore_ascii_case("FAT"))
}

/// 탐색기로 연다. `select`면 그 파일을 골라 둔 채로 폴더를 연다.
pub fn open_in_explorer(path: &Path, select: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        // explorer는 따옴표 처리가 특이해서 직접 만든 인자를 그대로 넘긴다 (경로에는 "가 올 수 없다).
        if select {
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        } else {
            cmd.raw_arg(format!("\"{}\"", path.display()));
        }
        cmd.spawn().map(|_| ())
    }
    #[cfg(not(windows))]
    {
        let target = if select { path.parent().unwrap_or(path) } else { path };
        std::process::Command::new("xdg-open").arg(target).spawn().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fat_names() {
        assert!(is_fat(Some("FAT32")));
        assert!(is_fat(Some("fat")));
        assert!(!is_fat(Some("exFAT")));
        assert!(!is_fat(Some("NTFS")));
        assert!(!is_fat(None));
        assert_eq!(FAT32_MAX_FILE, 4_294_967_295);
    }
}
