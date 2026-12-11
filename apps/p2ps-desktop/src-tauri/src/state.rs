//! 앱 전체 상태: 기기 키, 엔드포인트, 지금 진행 중인 전송(세션), 화면 설정 파일.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use iroh::endpoint::Connection;
use iroh::{Endpoint, SecretKey};
use p2ps_core::net::NetMode;
use serde::{Deserialize, Serialize};
use tokio::sync::{OnceCell, mpsc, oneshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Send,
    Receive,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Send => "send",
            Role::Receive => "receive",
        }
    }
}

/// 지금 진행 중인 전송 하나. 앱은 한 번에 하나만 주고받는다(부스 빌드).
pub struct Session {
    pub id: u64,
    pub role: Role,
    /// 보내면 세션 작업이 멈추고 상대에게 "그만뒀어요"를 알린다.
    pub cancel: Option<oneshot::Sender<()>>,
    /// SP: "새 기기가 연결을 요청했어요"에 대한 답.
    pub approve: Option<oneshot::Sender<bool>>,
    /// RP: "받을까요?"에 대한 답.
    pub offer: Option<oneshot::Sender<bool>>,
    /// 지금 열려 있는 연결. 취소·오류·창 닫기 때 이유를 알리며 닫는다.
    pub conn: Option<Connection>,
    /// SP: 보낼 파일 경로. 받는 PC를 허용하기 전까지는 더하거나 뺄 수 있다.
    pub files: Vec<PathBuf>,
    /// 데이터를 주고받는 중인지 (창을 닫을 때 확인을 받는다).
    pub busy: bool,
}

/// 메인 화면 위 상태 표시.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetStatus {
    /// off(아직 시작 전) · starting · ready · no-relay · error
    pub state: String,
    pub relay_ms: Option<u64>,
    pub relay_region: Option<String>,
    pub udp: Option<bool>,
    pub vpn: bool,
    pub message: Option<String>,
}

impl NetStatus {
    pub fn off() -> Self {
        Self { state: "off".into(), relay_ms: None, relay_region: None, udp: None, vpn: false, message: None }
    }
}

/// 최근 전송 한 줄 (메인 화면).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentItem {
    /// 한 줄씩 지울 때 쓰는 번호 (v0.2.0 첫 빌드의 기록에는 없어서 읽을 때 채운다).
    #[serde(default)]
    pub id: u64,
    pub role: Role,
    pub title: String,
    pub bytes: u64,
    pub path: Option<String>,
    pub mbps: Option<f64>,
    pub at: String,
    pub ok: bool,
}

/// `ui-state.json`: 첫 실행 안내를 봤는지, 최근 전송, 마지막 저장 폴더.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    #[serde(default)]
    pub notice_ack: bool,
    #[serde(default)]
    pub recent: Vec<RecentItem>,
    #[serde(default)]
    pub out_dir: Option<String>,
}

const RECENT_MAX: usize = 8;

pub struct App {
    pub key: SecretKey,
    pub temp_key: bool,
    /// 보통은 Normal. `--local-only`(개발·시험용)면 중계 서버 없이 같은 네트워크만.
    pub mode: NetMode,
    pub data_dir: PathBuf,
    pub ep: OnceCell<Endpoint>,
    pub relays_desc: Mutex<String>,
    pub net: Mutex<NetStatus>,
    pub session: Mutex<Option<Session>>,
    /// SP가 받는 PC를 기다리는 동안만 Some. 그 밖의 연결은 이유와 함께 거절한다.
    pub inbox: Mutex<Option<mpsc::Sender<Connection>>>,
    pub ui: Mutex<UiState>,
    next_id: AtomicU64,
}

impl App {
    pub fn new(key: SecretKey, temp_key: bool, mode: NetMode, data_dir: PathBuf) -> Self {
        let ui = load_ui(&data_dir);
        Self {
            key,
            temp_key,
            mode,
            data_dir,
            ep: OnceCell::new(),
            relays_desc: Mutex::new(String::new()),
            net: Mutex::new(NetStatus::off()),
            session: Mutex::new(None),
            inbox: Mutex::new(None),
            ui: Mutex::new(ui),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// 새 세션을 연다. 이미 주고받는 중이면 거절.
    pub fn begin(&self, role: Role, files: Vec<PathBuf>) -> Result<(u64, oneshot::Receiver<()>), String> {
        let mut g = self.session.lock().expect("session lock");
        if g.is_some() {
            return Err("이미 다른 전송이 진행 중이에요. 끝내거나 그만둔 뒤에 다시 해 주세요.".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        *g = Some(Session { id, role, cancel: Some(tx), approve: None, offer: None, conn: None, files, busy: false });
        Ok((id, rx))
    }

    /// 세션 `id`가 아직 살아 있으면 `f`를 적용한다.
    pub fn with<R>(&self, id: u64, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        let mut g = self.session.lock().expect("session lock");
        match g.as_mut() {
            Some(s) if s.id == id => Some(f(s)),
            _ => None,
        }
    }

    pub fn end(&self, id: u64) {
        let mut g = self.session.lock().expect("session lock");
        if g.as_ref().is_some_and(|s| s.id == id) {
            *g = None;
            *self.inbox.lock().expect("inbox lock") = None;
        }
    }

    pub fn current(&self) -> Option<(u64, Role, bool)> {
        self.session.lock().expect("session lock").as_ref().map(|s| (s.id, s.role, s.busy))
    }

    pub fn cancel_current(&self) -> bool {
        let mut g = self.session.lock().expect("session lock");
        match g.as_mut().and_then(|s| s.cancel.take()) {
            Some(tx) => tx.send(()).is_ok(),
            None => false,
        }
    }

    pub fn set_net(&self, st: NetStatus) -> bool {
        let mut g = self.net.lock().expect("net lock");
        if *g == st {
            return false;
        }
        *g = st;
        true
    }

    pub fn update_ui(&self, f: impl FnOnce(&mut UiState)) {
        let mut g = self.ui.lock().expect("ui lock");
        f(&mut g);
        save_ui(&self.data_dir, &g);
    }

    pub fn push_recent(&self, mut item: RecentItem) {
        self.update_ui(|u| {
            item.id = u.recent.iter().map(|r| r.id).max().unwrap_or(0) + 1;
            u.recent.insert(0, item);
            u.recent.truncate(RECENT_MAX);
        });
    }

    /// 최근 전송 한 줄 지우기. 지웠으면 true.
    pub fn remove_recent(&self, id: u64) -> bool {
        let mut removed = false;
        self.update_ui(|u| {
            let before = u.recent.len();
            u.recent.retain(|r| r.id != id);
            removed = u.recent.len() != before;
        });
        removed
    }
}

fn ui_path(dir: &Path) -> PathBuf {
    dir.join("ui-state.json")
}

fn load_ui(dir: &Path) -> UiState {
    let mut ui: UiState = std::fs::read(ui_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    fill_recent_ids(&mut ui.recent);
    ui
}

/// 번호가 없거나 겹치는 기록에 번호를 새로 붙인다 (최신 줄이 가장 큰 번호).
fn fill_recent_ids(recent: &mut [RecentItem]) {
    let mut seen = std::collections::HashSet::new();
    if recent.iter().all(|r| r.id != 0 && seen.insert(r.id)) {
        return;
    }
    let n = recent.len() as u64;
    for (i, r) in recent.iter_mut().enumerate() {
        r.id = n - i as u64;
    }
}

fn save_ui(dir: &Path, ui: &UiState) {
    let _ = std::fs::create_dir_all(dir);
    if let Ok(b) = serde_json::to_vec_pretty(ui) {
        // 쓰다가 꺼져도 깨지지 않게 임시 파일에 쓰고 바꾼다.
        let tmp = dir.join("ui-state.json.tmp");
        if std::fs::write(&tmp, b).is_ok() {
            let _ = std::fs::rename(&tmp, ui_path(dir));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64) -> RecentItem {
        RecentItem { id, role: Role::Send, title: "a".into(), bytes: 1, path: None, mbps: None, at: String::new(), ok: true }
    }

    #[test]
    fn old_records_get_ids() {
        let mut v = vec![item(0), item(0), item(0)];
        fill_recent_ids(&mut v);
        assert_eq!(v.iter().map(|r| r.id).collect::<Vec<_>>(), vec![3, 2, 1]);
        let mut w = vec![item(5), item(5)];
        fill_recent_ids(&mut w);
        assert_eq!(w.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 1]);
        let mut ok = vec![item(9), item(4)];
        fill_recent_ids(&mut ok);
        assert_eq!(ok.iter().map(|r| r.id).collect::<Vec<_>>(), vec![9, 4]);
    }

    #[test]
    fn old_json_without_id_parses() {
        let j = r#"{"noticeAck":true,"recent":[{"role":"send","title":"x","bytes":5,"path":"lan","mbps":1.0,"at":"12월 11일 10:48","ok":true}]}"#;
        let ui: UiState = serde_json::from_str(j).unwrap();
        assert_eq!(ui.recent[0].id, 0);
    }
}
