//! 작은 창 (v0.7.1): 보내기·받기만 남긴 세로 창을 화면 한쪽에 띄워 둔다. 창을 하나 더 만들지 않고 지금 창을 작게 바꾼다 —
//! 고른 파일과 전송 중인 세션이 창 하나에 있어서, 전송하는 중에 바꿔도 그대로 이어진다.
//!
//! 압정(`pin`)을 켜 두면 다른 창을 눌러도 맨 위에 보인다. 모드·압정·자리는 `ui-state.json`에 남아 다음에 켤 때도 같다.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WebviewWindow};

use crate::state::App;

/// 작은 창의 크기 (논리 픽셀). 화면(`ui/mini.js`)의 자리와 같다.
const SIZE: LogicalSize<f64> = LogicalSize::new(280.0, 420.0);
/// 큰 창의 가장 작은 크기와 처음 크기. `tauri.conf.json`과 같다.
const BIG_MIN: LogicalSize<f64> = LogicalSize::new(760.0, 580.0);
const BIG: LogicalSize<f64> = LogicalSize::new(1000.0, 700.0);
/// 처음 띄울 때 화면 끝에서 띄우는 거리 (논리 픽셀).
const MARGIN: f64 = 24.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Mini {
    pub on: bool,
    /// 맨 위에 고정.
    pub pin: bool,
    /// 마지막 자리 (물리 픽셀). 없으면 화면 오른쪽 아래.
    pub at: Option<(i32, i32)>,
}

impl Default for Mini {
    fn default() -> Self {
        Self { on: false, pin: true, at: None }
    }
}

/// 작은 창으로 바꾸기 전 큰 창의 모습. 이번 실행에서만 기억한다.
struct Big {
    at: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    maximized: bool,
}
static BACK: Mutex<Option<Big>> = Mutex::new(None);

pub fn get(app: &AppHandle) -> Mini {
    app.state::<App>().ui.lock().expect("ui").mini.clone()
}

/// 지금 맨 위에 고정되어 있어야 하는지.
pub fn pinned(app: &AppHandle) -> bool {
    let m = get(app);
    m.on && m.pin
}

/// 켜고 끈다. 이미 그 모습이면 아무것도 안 한다.
pub fn set(app: &AppHandle, on: bool) -> Result<Mini, String> {
    let w = app.get_webview_window("main").ok_or("창을 찾지 못했어요")?;
    let mut m = get(app);
    if m.on == on {
        return Ok(m);
    }
    if on {
        let maximized = w.is_maximized().unwrap_or(false);
        if maximized {
            let _ = w.unmaximize();
        }
        if let (Ok(at), Ok(size)) = (w.outer_position(), w.inner_size()) {
            *BACK.lock().expect("back") = Some(Big { at, size, maximized });
        }
    }
    m.on = on;
    app.state::<App>().update_ui(|u| u.mini = m.clone());
    if on { shrink(&w, &m) } else { grow(&w) }.map_err(|e| format!("창을 바꾸지 못했어요: {e}"))?;
    let _ = w.set_focus();
    Ok(m)
}

pub fn set_pin(app: &AppHandle, pin: bool) -> Result<Mini, String> {
    app.state::<App>().update_ui(|u| u.mini.pin = pin);
    if let Some(w) = app.get_webview_window("main") {
        w.set_always_on_top(pinned(app)).map_err(|e| format!("고정하지 못했어요: {e}"))?;
    }
    Ok(get(app))
}

/// 켤 때: 지난번에 작은 창이었으면 보이기 전에 작게 만든다.
pub fn restore(app: &AppHandle) {
    let m = get(app);
    if m.on
        && let Some(w) = app.get_webview_window("main")
        && let Err(e) = shrink(&w, &m)
    {
        eprintln!("작은 창: {e}");
    }
}

fn shrink(w: &WebviewWindow, m: &Mini) -> tauri::Result<()> {
    w.set_min_size(Some(SIZE))?;
    w.set_decorations(false)?;
    if let Some(at) = m.at.filter(|at| on_screen(&areas(w), *at)).or_else(|| corner(w)) {
        w.set_position(PhysicalPosition::new(at.0, at.1))?;
    }
    w.set_size(SIZE)?;
    w.set_max_size(Some(SIZE))?;
    // 두 번 눌러 최대화되지 않게. GTK에서는 크기를 못 바꾸는 창이 되면 방금 정한 크기까지 버려서 최대 크기로만 막는다.
    #[cfg(windows)]
    w.set_resizable(false)?;
    w.set_always_on_top(m.pin)
}

fn grow(w: &WebviewWindow) -> tauri::Result<()> {
    w.set_always_on_top(false)?;
    #[cfg(windows)]
    w.set_resizable(true)?;
    w.set_max_size(None::<LogicalSize<f64>>)?;
    w.set_decorations(true)?;
    match BACK.lock().expect("back").take() {
        Some(b) => {
            w.set_position(b.at)?;
            w.set_size(b.size)?;
            w.set_min_size(Some(BIG_MIN))?;
            if b.maximized {
                w.maximize()?;
            }
        }
        // 작은 창으로 켜졌던 것이면 처음 크기로, 가운데에.
        None => {
            w.set_size(BIG)?;
            w.set_min_size(Some(BIG_MIN))?;
            w.center()?;
        }
    }
    Ok(())
}

/// 모니터마다 작업 표시줄을 뺀 자리: (x, y, 폭, 높이).
fn areas(w: &WebviewWindow) -> Vec<(i32, i32, i32, i32)> {
    let all = w.available_monitors().unwrap_or_default();
    all.iter().map(|m| { let a = m.work_area(); (a.position.x, a.position.y, a.size.width as i32, a.size.height as i32) }).collect()
}

/// 머리 줄을 잡을 수 있게 창의 왼쪽 위가 어느 모니터 안에 있는지. 모니터를 뺐거나 해상도를 바꿨으면 거짓이 될 수 있다.
fn on_screen(areas: &[(i32, i32, i32, i32)], at: (i32, i32)) -> bool {
    areas.iter().any(|&(x, y, w, h)| at.0 >= x - 200 && at.0 <= x + w - 80 && at.1 >= y - 8 && at.1 <= y + h - 40)
}

/// 지금 모니터의 오른쪽 아래.
fn corner(w: &WebviewWindow) -> Option<(i32, i32)> {
    let m = w.current_monitor().ok().flatten().or_else(|| w.primary_monitor().ok().flatten())?;
    let (a, s) = (m.work_area(), m.scale_factor());
    let x = a.position.x + a.size.width as i32 - ((SIZE.width + MARGIN) * s) as i32;
    let y = a.position.y + a.size.height as i32 - ((SIZE.height + MARGIN) * s) as i32;
    Some((x.max(a.position.x), y.max(a.position.y)))
}

/// 창을 옮겼다. 끄는 동안 계속 불리므로, 멈추고 잠시 뒤에 한 번만 적는다.
pub fn moved(app: &AppHandle, at: PhysicalPosition<i32>) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    // 작업 표시줄로 내리면 Windows가 (-32000, -32000)을 알려 온다.
    if at.x <= -30000 || !get(app).on {
        return;
    }
    let n = LAST.fetch_add(1, Ordering::Relaxed) + 1;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if LAST.load(Ordering::Relaxed) != n || !get(&app).on {
            return;
        }
        app.state::<App>().update_ui(|u| u.mini.at = Some((at.x, at.y)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_big_and_pinned() {
        let m: Mini = serde_json::from_str("{}").unwrap();
        assert_eq!(m, Mini { on: false, pin: true, at: None });
        // 옛 버전의 ui-state.json에는 이 칸이 없다
        let u: crate::state::UiState = serde_json::from_str("{}").unwrap();
        assert_eq!(u.mini, m);
    }

    #[test]
    fn a_place_off_every_screen_is_not_used() {
        let two = [(0, 0, 1920, 1040), (1920, 0, 2560, 1400)];
        assert!(on_screen(&two, (1600, 600)));
        assert!(on_screen(&two, (4000, 900)));
        assert!(!on_screen(&two[..1], (4000, 900)), "둘째 모니터를 뺐음");
        assert!(!on_screen(&two, (1600, 1039)), "머리 줄이 작업 표시줄 뒤");
        assert!(!on_screen(&two, (-32000, -32000)));
        assert!(!on_screen(&[], (0, 0)));
    }
}
