//! 창 밖 동작 (v0.4.0): 시스템 트레이, Windows 알림, 창 다시 띄우기.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

use crate::state::App;

const TRAY_ID: &str = "p2ps-tray";

/// 이번 실행에서 "트레이에서 계속 실행 중" 안내를 했는지.
static TRAY_HINT: AtomicBool = AtomicBool::new(false);

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// [지금 다시 시작] 표시 파일. 안에는 다시 시작한 때(유닉스 초).
const RESTART_MARK: &str = "restarted";
/// 이보다 오래된 표시는 무시한다 (다시 켜지지 못했다가 나중에 직접 켠 경우).
const RESTART_FRESH_SECS: i64 = 30;

/// 다시 시작하기 직전에 부른다.
pub fn mark_restart(data_dir: &Path) {
    let _ = std::fs::write(data_dir.join(RESTART_MARK), crate::trust::now().to_string());
}

/// 방금 [지금 다시 시작]으로 켜졌는지. 표시는 한 번 보고 지운다.
pub fn take_restarted(data_dir: &Path) -> bool {
    let p = data_dir.join(RESTART_MARK);
    let Ok(s) = std::fs::read_to_string(&p) else { return false };
    let _ = std::fs::remove_file(&p);
    s.trim().parse::<i64>().is_ok_and(|t| (0..=RESTART_FRESH_SECS).contains(&(crate::trust::now() - t)))
}

/// 창을 맨 앞으로 (v0.6.4). Windows는 뒤에서 켜진 프로그램이 포커스를 가져가는 것을 막기도 해서, 잠깐 "항상 위"로 올렸다가
/// 푼다 — 포커스를 못 얻어도 창은 다른 창 위에 보인다.
pub fn bring_to_front(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // 앞의 P2PS가 완전히 꺼지고 새 창이 그려진 뒤에.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let Some(w) = app.get_webview_window("main") else { return };
        let _ = w.set_always_on_top(true);
        show_main(&app);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = w.set_always_on_top(false);
        let _ = w.set_focus();
    });
}

/// 창이 보이고 앞에 있는지 (알림을 띄울지 정할 때).
pub fn window_active(app: &AppHandle) -> bool {
    app.get_webview_window("main").is_some_and(|w| {
        w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) && !w.is_minimized().unwrap_or(false)
    })
}

/// 끝내기 (트레이 메뉴). 주고받는 중이면 창을 띄우고 화면에서 묻는다.
pub fn request_quit(app: &AppHandle) {
    let busy = matches!(app.state::<App>().current(), Some((_, _, true)));
    if busy {
        show_main(app);
        let _ = app.emit("confirm-close", ());
    } else {
        tauri::async_runtime::spawn(crate::engine::shutdown(app.clone()));
    }
}

/// 트레이 아이콘 켜기·끄기 ("창을 닫으면 트레이로" 설정).
pub fn set_tray(app: &AppHandle, on: bool) -> Result<(), String> {
    let exists = app.tray_by_id(TRAY_ID).is_some();
    if !on {
        if exists {
            let _ = app.remove_tray_by_id(TRAY_ID);
        }
        return Ok(());
    }
    if exists {
        return Ok(());
    }
    let open = MenuItem::with_id(app, "open", "P2PS 열기", true, None::<&str>).map_err(|e| e.to_string())?;
    let quit = MenuItem::with_id(app, "quit", "끝내기", true, None::<&str>).map_err(|e| e.to_string())?;
    let menu = Menu::with_items(app, &[&open, &quit]).map_err(|e| e.to_string())?;
    let mut b = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("P2PS")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "open" => show_main(app),
            "quit" => request_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        b = b.icon(icon.clone());
    }
    b.build(app).map_err(|e| format!("트레이 아이콘을 만들지 못했어요: {e}"))?;
    Ok(())
}

/// 창 닫기 버튼: 트레이 설정이 켜져 있으면 숨긴다. 숨겼으면 true.
pub fn hide_to_tray(app: &AppHandle) -> bool {
    if !crate::prefs::get(app).tray || app.tray_by_id(TRAY_ID).is_none() {
        return false;
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    if !TRAY_HINT.swap(true, Ordering::Relaxed) {
        notify_now(app, "P2PS는 알림 영역에서 계속 실행 중이에요", "파일을 받을 수 있어요. 끝내려면 알림 영역의 P2PS 아이콘 → 끝내기.");
    }
    true
}

/// 알림 종류 (설정에서 하나씩 끌 수 있다).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Incoming,
    Request,
    Trust,
    Done,
    Failed,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NotifyEv {
    kind: Kind,
    title: String,
    body: String,
    shown: bool,
}

/// 설정을 보고 알림을 띄운다. 창이 앞에 있으면(설정에서 "창이 앞에 있어도"를 켜지 않았으면) 띄우지 않는다.
/// 띄웠는지와 상관없이 `notify` 이벤트를 보내 둔다 (시험·디버그용, 화면은 보여 주지 않음).
pub fn notify(app: &AppHandle, kind: Kind, title: &str, body: &str) {
    let n = crate::prefs::get(app).notify;
    let on = n.enabled
        && match kind {
            Kind::Incoming => n.incoming,
            Kind::Request => n.request,
            Kind::Trust => n.trust,
            Kind::Done => n.done,
            Kind::Failed => n.failed,
        };
    let shown = on && (n.when_focused || !window_active(app));
    if shown {
        notify_now(app, title, body);
    }
    let _ = app.emit("notify", NotifyEv { kind, title: title.into(), body: body.into(), shown });
}

pub fn notify_test(app: &AppHandle) {
    notify_now(app, "P2PS 알림 시험", "이렇게 알려 줘요. 누르면 P2PS 창이 열려요.");
    let _ = app.emit("notify", NotifyEv { kind: Kind::Done, title: "P2PS 알림 시험".into(), body: String::new(), shown: true });
}

/// Windows 토스트 알림. 누르면 창을 띄운다.
#[cfg(windows)]
fn notify_now(app: &AppHandle, title: &str, body: &str) {
    use tauri_winrt_notification::{Duration, Toast};
    // 설치한 앱(NSIS·MSI)은 바로 가기에 앱 ID(identifier)가 등록돼 있다. 포터블 실행 파일은 등록이 없어서
    // 그 ID로는 알림이 안 뜨므로 PowerShell ID를 빌려 쓴다 (알림 머리에 "Windows PowerShell"로 보임).
    let installed = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().eq_ignore_ascii_case("P2PS")))
        .unwrap_or(false);
    let app_id = if installed { app.config().identifier.clone() } else { Toast::POWERSHELL_APP_ID.to_string() };
    let app2 = app.clone();
    let r = Toast::new(&app_id)
        .title(title)
        .text1(body)
        .duration(Duration::Short)
        .on_activated(move |_| {
            let a = app2.clone();
            let _ = app2.run_on_main_thread(move || show_main(&a));
            Ok(())
        })
        .show();
    if let Err(e) = r {
        eprintln!("알림을 띄우지 못했어요: {e}");
    }
}

#[cfg(not(windows))]
fn notify_now(_app: &AppHandle, _title: &str, _body: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_mark_is_used_once_and_expires() {
        let dir = std::env::temp_dir().join(format!("p2ps-mark-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!take_restarted(&dir), "표시 없음");
        mark_restart(&dir);
        assert!(take_restarted(&dir));
        assert!(!take_restarted(&dir), "한 번만");
        std::fs::write(dir.join(RESTART_MARK), (crate::trust::now() - 120).to_string()).unwrap();
        assert!(!take_restarted(&dir), "오래된 표시");
        assert!(!dir.join(RESTART_MARK).exists());
        std::fs::write(dir.join(RESTART_MARK), "깨진 값").unwrap();
        assert!(!take_restarted(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
