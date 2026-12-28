//! 창을 부르는 단축키 (v0.7.1). Windows의 `RegisterHotKey`를 쓴다: P2PS가 켜져 있는 동안 어느 프로그램에서나 먹고,
//! 다른 프로그램이 이미 등록한 키면 실패한다. 키 입력을 엿보는 방식(훅)이 아니라서 정한 조합을 눌렀을 때만 안다.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

pub const DEFAULT_KEYS: &str = "Ctrl+Shift+P";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HotkeyPref {
    pub on: bool,
    /// `Ctrl+Shift+P`처럼. 순서는 Ctrl, Alt, Shift, 글자.
    pub keys: String,
}

impl Default for HotkeyPref {
    fn default() -> Self {
        Self { on: true, keys: DEFAULT_KEYS.into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Combo {
    ctrl: bool,
    alt: bool,
    shift: bool,
    /// Windows 가상 키 번호.
    vk: u32,
}

/// 글자를 읽는다. Ctrl+C 같은 흔한 단축키를 온 Windows에서 가로채지 않게, 글자·숫자는 Ctrl·Alt·Shift 가운데 둘 이상
/// (하나는 Ctrl이나 Alt), F1~F12는 하나 이상과 같이 써야 한다.
pub fn parse(s: &str) -> Option<Combo> {
    let mut c = Combo { ctrl: false, alt: false, shift: false, vk: 0 };
    for part in s.split('+') {
        match part {
            "Ctrl" => c.ctrl = true,
            "Alt" => c.alt = true,
            "Shift" => c.shift = true,
            _ if c.vk != 0 => return None,
            k => c.vk = key_code(k)?,
        }
    }
    let mods = [c.ctrl, c.alt, c.shift].iter().filter(|b| **b).count();
    let f_key = (0x70..=0x7B).contains(&c.vk);
    (c.vk != 0 && (c.ctrl || c.alt) && mods >= if f_key { 1 } else { 2 }).then_some(c)
}

fn key_code(k: &str) -> Option<u32> {
    let b = k.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit()) {
        return Some(b[0] as u32);
    }
    let n: u32 = k.strip_prefix('F')?.parse().ok()?;
    (1..=12).contains(&n).then(|| 0x6F + n)
}

static LIVE: Mutex<Option<imp::Live>> = Mutex::new(None);

/// 지금 단축키가 등록되어 있는지.
pub fn active() -> bool {
    LIVE.lock().expect("hotkey").is_some()
}

/// 앞의 등록을 풀고 새로 등록한다. `None`이면 풀기만.
pub fn set(app: &AppHandle, keys: Option<&str>) -> Result<(), String> {
    let combo = match keys {
        Some(k) => Some(parse(k).ok_or("Ctrl이나 Alt를 넣어 세 개를 같이 눌러 주세요. 예: Ctrl+Shift+P")?),
        None => None,
    };
    let mut live = LIVE.lock().expect("hotkey");
    *live = None; // 앞의 등록이 여기서 풀린다
    if let Some(c) = combo {
        let app = app.clone();
        *live = Some(imp::register(c, move || crate::shell::toggle(&app)).map_err(|_| "다른 프로그램이 쓰고 있는 단축키예요. 다른 키를 골라 주세요.")?);
    }
    Ok(())
}

#[cfg(windows)]
mod imp {
    use super::Combo;
    use std::sync::mpsc;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_HOTKEY, WM_QUIT};

    /// 살아 있는 동안 단축키가 등록되어 있다. 버리면 풀린다.
    pub struct Live {
        tid: u32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Live {
        fn drop(&mut self) {
            // SAFETY: 스레드 번호로 끝내라는 메시지만 보낸다. 스레드는 이 메시지를 받아야만 끝나므로 번호가 다시 쓰이지 않는다.
            unsafe { PostThreadMessageW(self.tid, WM_QUIT, 0, 0) };
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// 단축키는 등록한 스레드의 메시지로만 온다 → 전용 스레드 하나.
    pub fn register(c: Combo, pressed: impl Fn() + Send + 'static) -> Result<Live, ()> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("p2ps-hotkey".into())
            .spawn(move || {
                let mut mods = MOD_NOREPEAT;
                for (on, m) in [(c.ctrl, MOD_CONTROL), (c.alt, MOD_ALT), (c.shift, MOD_SHIFT)] {
                    if on {
                        mods |= m;
                    }
                }
                // SAFETY: 창 없이 이 스레드에 등록하고, 같은 스레드에서 푼다. MSG는 모두 0인 값이 올바르고 포인터는 유효하다.
                unsafe {
                    let mut m: MSG = std::mem::zeroed();
                    // 메시지 줄을 먼저 만든다 (끝내라는 메시지를 놓치지 않게).
                    PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                    if RegisterHotKey(std::ptr::null_mut(), 1, mods, c.vk) == 0 {
                        let _ = tx.send(None);
                        return;
                    }
                    let _ = tx.send(Some(GetCurrentThreadId()));
                    while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
                        if m.message == WM_HOTKEY {
                            pressed();
                        }
                    }
                    UnregisterHotKey(std::ptr::null_mut(), 1);
                }
            })
            .map_err(|_| ())?;
        match rx.recv() {
            Ok(Some(tid)) => Ok(Live { tid, thread: Some(thread) }),
            _ => Err(()),
        }
    }
}

/// 리눅스는 개발·시험용: 등록한 셈만 친다. `P2PS_TEST_HOTKEY_BUSY`와 같은 조합이면 "다른 프로그램이 쓰는 중".
#[cfg(not(windows))]
mod imp {
    use super::{Combo, parse};

    pub struct Live;

    pub fn register(c: Combo, _pressed: impl Fn() + Send + 'static) -> Result<Live, ()> {
        let busy = std::env::var("P2PS_TEST_HOTKEY_BUSY").ok().and_then(|s| parse(&s));
        if busy == Some(c) { Err(()) } else { Ok(Live) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        let c = parse(DEFAULT_KEYS).unwrap();
        assert_eq!(c, Combo { ctrl: true, alt: false, shift: true, vk: 'P' as u32 });
        assert_eq!(parse("Ctrl+Alt+7").unwrap().vk, 0x37);
        assert_eq!(parse("Alt+F12").unwrap().vk, 0x7B);
        // 흔한 단축키나 모자란 조합은 안 받는다
        for bad in ["Ctrl+C", "Shift+P", "P", "Ctrl+Shift", "Ctrl+Shift+P+Q", "Shift+F5", "F5", "Ctrl+Shift+F13", "Ctrl+Shift+p", "", "Win+Shift+P"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    /// 진짜 Windows: 한 번 등록하면 두 번째는 실패하고, 풀면 다시 된다.
    #[cfg(windows)]
    #[test]
    fn registers_once() {
        let c = parse("Ctrl+Alt+Shift+F11").unwrap();
        let first = imp::register(c, || {}).expect("첫 등록");
        assert!(imp::register(c, || {}).is_err());
        drop(first);
        assert!(imp::register(c, || {}).is_ok());
    }
}
