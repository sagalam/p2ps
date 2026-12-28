//! 초기화 두 가지 (v0.7.0, 사용자 결정 U53·U59). 받은 파일은 어느 쪽도 건드리지 않는다.
//!
//! | | 설정 초기화 | 완전 초기화 |
//! |---|---|---|
//! | 설정(시작할 때 켜기·단축키 포함), 저장 위치, 주변에 보이기 | 처음으로 | 처음으로 |
//! | 이 PC 이름·그림·색, 기록, 속도 시험, 신뢰하는 기기, 첫 실행 안내, 로그 | 그대로 | 지움 |
//! | 기기 키 | 그대로 | 고른 때만 새로 |

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::nearby::{self, DiscoverMode};
use crate::prefs::{NetPref, Prefs};
use crate::state::{App, UiState};
use crate::{bench, engine, folder, shell, slog, trust};

/// 켜져 있는 상대에게 해제를 알리느라 기다리는 시간 (모두 합쳐서).
const REVOKE_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsReset {
    pub prefs: Prefs,
    pub out_dir: String,
    /// 이번 실행의 연결 방식이 보통이 아니어서, 다시 시작해야 처음으로 돌아감.
    pub restart_needed: bool,
}

fn not_busy(app: &AppHandle) -> Result<(), String> {
    if app.state::<App>().current().is_some() || bench::busy() {
        return Err("전송이 끝난 뒤에 해 주세요".into());
    }
    Ok(())
}

/// 설정만 처음으로.
fn clear_settings(u: &mut UiState) {
    // 그림과 색은 이 PC 이름처럼 사용자가 정한 이 PC의 모습이라 남긴다.
    u.prefs = Prefs { me: std::mem::take(&mut u.prefs.me), ..Prefs::default() };
    u.out_dir = None;
}

pub fn settings(app: &AppHandle) -> Result<SettingsReset, String> {
    not_busy(app)?;
    let st = app.state::<App>();
    st.update_ui(clear_settings);
    let _ = nearby::set_mode(app, None, DiscoverMode::Off);
    let prefs = crate::prefs::get(app);
    crate::apply_prefs(app, &prefs)?;
    if !st.temp_key {
        crate::startup::set(false)?;
    }
    let _ = crate::apply_hotkey(app, &prefs.hotkey);
    st.nearby.log("설정 초기화");
    Ok(SettingsReset { prefs, out_dir: folder::current(app).0.display().to_string(), restart_needed: !st.test_local && NetPref::from_mode(st.mode) != NetPref::Normal })
}

/// 모두 지우고 다시 시작한다. 성공하면 앱이 곧 꺼졌다 켜진다.
pub async fn all(app: AppHandle, new_key: bool) -> Result<(), String> {
    not_busy(&app)?;
    let st = app.state::<App>();
    // 실패할 수 있는 일을 먼저 한다. 키를 못 지웠으면 아무것도 지우지 않고 끝낸다.
    if new_key && !st.temp_key {
        remove_if_there(&st.data_dir.join("desktop.key")).map_err(|e| format!("기기 키를 지우지 못했어요: {e}"))?;
    }
    let _ = nearby::set_mode(&app, None, DiscoverMode::Off);
    if let Some(ep) = st.ep.get() {
        let peers: Vec<String> = st.ui.lock().expect("ui").trusted.iter().filter(|t| t.expires > trust::now()).map(|t| t.id.clone()).collect();
        trust::tell_revoked(&app, ep, &peers, REVOKE_WAIT).await;
    }
    // 네트워크를 닫은 뒤에 지워야, 그사이 온 신청이나 기록이 다시 저장되지 않는다.
    engine::close_network(&app).await;
    st.update_ui(|u| *u = UiState::default());
    if !st.temp_key {
        let _ = crate::startup::set(false);
    }
    st.nearby.close_log();
    slog::remove_all(&st.log_dir());
    shell::mark_restart(&st.data_dir);
    app.request_restart();
    Ok(())
}

fn remove_if_there(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_reset_keeps_what_the_user_made() {
        let mut u: UiState = serde_json::from_str(
            r##"{"noticeAck":true,"nickname":"서재","outDir":"D:\\받은 것","trusted":[{"id":"a","since":1,"expires":2}],
                "prefs":{"trustDays":30,"trustAuto":true,"theme":"dark","tray":true,"startup":true,"me":{"icon":"tower","color":"#112233"},"hotkey":{"on":false,"keys":"Ctrl+Alt+Q"},"look":{"check":false,"motion":"shot"},"xfer":{"net":"relay-only"}}}"##,
        )
        .unwrap();
        clear_settings(&mut u);
        assert_eq!(u.prefs.me.color, "#112233");
        let want = Prefs { me: u.prefs.me.clone(), ..Prefs::default() };
        assert_eq!(serde_json::to_value(&u.prefs).unwrap(), serde_json::to_value(want).unwrap());
        assert_eq!((u.out_dir, u.nickname.as_str(), u.trusted.len(), u.notice_ack), (None, "서재", 1, true));
    }

    #[test]
    fn missing_key_file_is_fine() {
        assert!(remove_if_there(&std::env::temp_dir().join("p2ps-없는-파일")).is_ok());
    }
}
