//! 운영체제 기능: 남은 디스크 공간·파일 시스템 종류, 탐색기로 열기, 이 앱에 걸린 방화벽 차단 규칙 세기.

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

/// 방화벽 규칙 한 줄(`v2.32|Action=Block|Active=TRUE|Dir=In|App=C:\…|`)이 이 exe로 **들어오는 것을 막는** 켜진 규칙인지.
/// 규칙은 exe 경로 단위라, 다른 폴더에 있는 P2PS의 규칙은 이 앱과 상관없다.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_inbound_block(rule: &str, exe: &str, expand: impl Fn(&str) -> String) -> bool {
    let has = |k: &str, v: &str| rule.split('|').any(|f| f.split_once('=').is_some_and(|(a, b)| a.eq_ignore_ascii_case(k) && b.eq_ignore_ascii_case(v)));
    let app = rule.split('|').find_map(|f| f.split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case("App")).map(|(_, v)| v));
    has("Action", "Block") && has("Active", "TRUE") && has("Dir", "In") && app.is_some_and(|a| expand(a).to_lowercase() == exe.to_lowercase())
}

/// 이 앱(지금 켜진 exe)에 걸린 방화벽 인바운드 차단 규칙 수. 읽지 못하면 `None`. 읽기만 하고 아무것도 바꾸지 않는다.
#[cfg(windows)]
pub fn firewall_blocks() -> Option<usize> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumValueW, RegOpenKeyExW};

    let exe = std::env::current_exe().ok()?.display().to_string();
    let key: Vec<u16> = std::ffi::OsStr::new(r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut h: HKEY = null_mut();
    // SAFETY: key는 0으로 끝나는 UTF-16, h는 유효한 출력 포인터.
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS {
        return None;
    }
    // 규칙 안의 경로는 `%ProgramFiles%\…`처럼 적혀 있을 수 있다.
    let expand = |s: &str| {
        let mut out = s.to_string();
        for (k, v) in std::env::vars() {
            let tag = format!("%{}%", k.to_lowercase());
            if let Some(i) = out.to_lowercase().find(&tag)
                && out.is_char_boundary(i)
                && out.is_char_boundary(i + tag.len())
            {
                out.replace_range(i..i + tag.len(), &v);
            }
        }
        out
    };
    let mut n = 0;
    let mut name = vec![0u16; 16_384]; // 값 이름의 상한 16,383자
    let mut data = vec![0u16; 32_768];
    for i in 0.. {
        let (mut name_len, mut bytes) = (name.len() as u32, (data.len() * 2) as u32);
        // SAFETY: 두 버퍼의 길이를 그대로 넘긴다(name은 글자 수, data는 바이트 수).
        let r = unsafe { RegEnumValueW(h, i, name.as_mut_ptr(), &mut name_len, null_mut(), null_mut(), data.as_mut_ptr().cast(), &mut bytes) };
        match r {
            ERROR_SUCCESS => {
                let len = (bytes as usize / 2).min(data.len());
                let rule = String::from_utf16_lossy(&data[..len]);
                n += is_inbound_block(rule.trim_end_matches('\0'), &exe, expand) as usize;
            }
            ERROR_MORE_DATA => continue, // 지나치게 긴 규칙은 건너뛴다
            _ => break,
        }
    }
    // SAFETY: 위에서 연 키.
    unsafe { RegCloseKey(h) };
    Some(n)
}

#[cfg(not(windows))]
pub fn firewall_blocks() -> Option<usize> {
    None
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
    fn firewall_rule_lines() {
        let exe = r"C:\Users\u\AppData\Local\P2PS\P2PS.exe";
        let rule = |action: &str, active: &str, dir: &str, app: &str| {
            format!("v2.32|Action={action}|Active={active}|Dir={dir}|Protocol=17|Profile=Private|App={app}|Name=p2ps|")
        };
        let blocks = |r: &str| is_inbound_block(r, exe, |s| s.replace("%LOCALAPPDATA%", r"C:\Users\u\AppData\Local"));
        assert!(blocks(&rule("Block", "TRUE", "In", exe)));
        assert!(blocks(&rule("Block", "TRUE", "In", &exe.to_uppercase())), "경로는 대소문자를 안 가림");
        assert!(blocks(&rule("Block", "TRUE", "In", r"%LOCALAPPDATA%\P2PS\P2PS.exe")));
        assert!(!blocks(&rule("Allow", "TRUE", "In", exe)));
        assert!(!blocks(&rule("Block", "FALSE", "In", exe)), "꺼진 규칙");
        assert!(!blocks(&rule("Block", "TRUE", "Out", exe)));
        assert!(!blocks(&rule("Block", "TRUE", "In", r"C:\Users\u\Downloads\P2PS\p2ps.exe")), "다른 폴더의 P2PS");
        assert!(!blocks("v2.32|Action=Block|Active=TRUE|Dir=In|Name=all|"), "앱을 안 정한 규칙은 세지 않음");
    }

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
