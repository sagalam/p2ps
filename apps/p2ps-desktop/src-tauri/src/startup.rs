//! Windows에 로그인하면 트레이로 시작 (v0.7.1). 내 계정의 `Run` 레지스트리 값 하나라 관리자 권한이 필요 없다.
//! 값 이름은 제품 이름과 같은 `P2PS`: 앱을 지울 때 설치 프로그램(NSIS)이 이 이름의 값을 같이 지운다.

/// 이 인자로 켜지면 창을 숨긴 채 트레이로만 시작한다.
pub const TRAY_ARG: &str = "--tray";
#[cfg(windows)]
const NAME: &str = "P2PS";

pub fn wants_tray(args: &[String]) -> bool {
    args.iter().any(|a| a == TRAY_ARG)
}

/// 등록할 명령. 경로에 빈칸이 있어도 되게 따옴표로 감싼다 (Windows 경로에는 "가 올 수 없다).
#[cfg_attr(not(windows), allow(dead_code))]
fn command(exe: &std::path::Path) -> String {
    format!("\"{}\" {TRAY_ARG}", exe.display())
}

/// 시작할 때 켜기를 넣거나 뺀다. 시험용 실행(디버그 빌드)은 레지스트리를 건드리지 않는다.
pub fn set(on: bool) -> Result<(), String> {
    #[cfg(windows)]
    if !cfg!(debug_assertions) {
        let exe = std::env::current_exe().map_err(|e| format!("시작 설정을 바꾸지 못했어요: {e}"))?;
        return imp::set(NAME, on.then(|| command(&exe)).as_deref()).map_err(|e| format!("시작 설정을 바꾸지 못했어요 (오류 {e})"));
    }
    let _ = on;
    Ok(())
}

/// 켤 때마다: 앱을 옮겼으면 경로를 맞춘다. 작업 관리자에서 끈 것은 그대로 둔다.
pub fn refresh(on: bool) {
    if on {
        let _ = set(true);
    }
}

/// 켜 뒀는데 작업 관리자(시작 앱)나 Windows 설정에서 꺼져 있는지.
pub fn blocked() -> bool {
    #[cfg(windows)]
    return imp::blocked(NAME);
    #[cfg(not(windows))]
    false
}

/// 설정에서 다시 켤 때: 작업 관리자에서 꺼 둔 표시도 지운다.
pub fn unblock() {
    #[cfg(windows)]
    if !cfg!(debug_assertions) {
        imp::unblock(NAME);
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// 작업 관리자의 "시작 앱"이 켜고 끈 것을 적는 곳. 첫 바이트가 홀수면 꺼 둔 것.
    const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const NOT_FOUND: u32 = 2;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub fn set(name: &str, value: Option<&str>) -> Result<(), u32> {
        let (key, name) = (wide(RUN), wide(name));
        // SAFETY: 모두 끝에 0이 있는 UTF-16이고, 길이는 바이트 수로 준다.
        let r = unsafe {
            match value {
                Some(v) => {
                    let v = wide(v);
                    RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32)
                }
                None => match RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) {
                    NOT_FOUND => 0,
                    r => r,
                },
            }
        };
        if r == 0 { Ok(()) } else { Err(r) }
    }

    pub fn blocked(name: &str) -> bool {
        let (key, name) = (wide(APPROVED), wide(name));
        let mut buf = [0u8; 64];
        let mut len = buf.len() as u32;
        // SAFETY: 버퍼 크기를 같이 주고, 그 안에만 쓴다.
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_BINARY, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) };
        r == 0 && len > 0 && buf[0] & 1 == 1
    }

    pub fn unblock(name: &str) {
        let (key, name) = (wide(APPROVED), wide(name));
        // SAFETY: 위와 같다. 없으면 아무 일도 없다.
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
    }

    #[cfg(test)]
    pub fn read(name: &str) -> Option<String> {
        use windows_sys::Win32::System::Registry::RRF_RT_REG_SZ;
        let (key, name) = (wide(RUN), wide(name));
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: 위와 같다.
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) };
        (r == 0).then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_args() {
        assert_eq!(command(std::path::Path::new("/a b/P2PS.exe")), "\"/a b/P2PS.exe\" --tray");
        assert!(wants_tray(&["x".into(), "--tray".into()]));
        assert!(!wants_tray(&["x".into()]));
    }

    /// 진짜 Windows 레지스트리에 넣고 지운다 (시험용 이름으로).
    #[cfg(windows)]
    #[test]
    fn registry_roundtrip() {
        const T: &str = "P2PS-시험";
        imp::set(T, Some("\"C:\\a b\\P2PS.exe\" --tray")).unwrap();
        assert_eq!(imp::read(T).as_deref(), Some("\"C:\\a b\\P2PS.exe\" --tray"));
        assert!(!imp::blocked(T));
        imp::set(T, None).unwrap();
        assert_eq!(imp::read(T), None);
        imp::set(T, None).unwrap(); // 없는 것을 지워도 괜찮다
    }
}
