//! 앱 전체 상태: 기기 키, 엔드포인트, 지금 진행 중인 전송(세션), 화면 설정 파일.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::nearby::Nearby;
use crate::records::{self, Draft, LegacyItem, Record};
use crate::trust::{self, TrustEntry, TrustState};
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
    /// RP: 확인 코드 화면에서 [저장 위치 바꾸기]로 고른 폴더 (v0.7.0). 없으면 시작할 때 정한 폴더.
    pub moved_to: Option<PathBuf>,
    /// 지금 열려 있는 연결. 취소·오류·창 닫기 때 이유를 알리며 닫는다.
    pub conn: Option<Connection>,
    /// SP: 보낼 파일 경로. 받는 PC를 허용하기 전까지는 더하거나 뺄 수 있다.
    pub files: Vec<PathBuf>,
    /// 데이터를 주고받는 중인지 (창을 닫을 때 확인을 받는다).
    pub busy: bool,
    /// 기록 재료 (상대·파일·경로·진행률).
    pub draft: Draft,
    /// SP: 밀어 보내기 요청(받는 기기 ID). 화면의 주변 기기·신뢰하는 기기 클릭.
    pub push: Option<mpsc::Sender<String>>,
    /// SP: 밀어 보내기 연결을 시도하는 중 (그동안 들어오는 끌어 받기 연결은 "busy"로 거절).
    pub pushing: bool,
    /// RP: 밀어 받기 세션인지.
    pub pushed_in: bool,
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

/// `ui-state.json`: 첫 실행 안내를 봤는지, 별명, 최근 기록(성공·실패), 마지막 저장 폴더.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    #[serde(default)]
    pub notice_ack: bool,
    /// 튜토리얼을 봤거나 건너뜀 (v0.7.0).
    #[serde(default)]
    pub tutorial_seen: bool,
    /// 기기 별명 (정리한 뒤, 비면 `P2PS@…`로 보임).
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub records_ok: Vec<Record>,
    #[serde(default)]
    pub records_fail: Vec<Record>,
    /// v0.2.0·v0.2.1의 최근 전송. 읽을 때 `records_ok`·`records_fail`로 옮기고 비운다.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<LegacyItem>,
    #[serde(default)]
    pub out_dir: Option<String>,
    /// 신뢰하는 기기 (만료된 것도 "만료됨"으로 남긴다).
    #[serde(default)]
    pub trusted: Vec<TrustEntry>,
    /// 설정 (v0.4.0): 신뢰 기본 기간·트레이·알림·전송 방식·메인 화면.
    #[serde(default)]
    pub prefs: crate::prefs::Prefs,
    /// 만난 기기의 그림·색 (v0.7.1). 전체 기기 ID → 마지막으로 알려 온 것.
    #[serde(default)]
    pub looks: std::collections::BTreeMap<String, crate::profile::Look>,
    /// 작은 창 (v0.7.1): 켜져 있는지, 맨 위에 고정, 마지막 자리.
    #[serde(default)]
    pub mini: crate::mini::Mini,
    /// 속도 시험 결과 (최근 30개, 최신이 앞).
    #[serde(default)]
    pub bench: Vec<crate::bench::BenchResult>,
}

impl UiState {
    /// 예전 `recent`를 새 목록으로 옮긴다. 옮겼으면 true.
    fn migrate(&mut self) -> bool {
        if self.recent.is_empty() {
            return false;
        }
        let old = std::mem::take(&mut self.recent);
        let mut id = self.max_record_id();
        // 예전 목록은 최신이 앞에 있으므로 뒤에서부터 넣어 순서를 지킨다.
        for item in old.into_iter().rev() {
            id += 1;
            let r = item.into_record(id);
            if r.ok {
                records::push_front(&mut self.records_ok, r);
            } else {
                records::push_front(&mut self.records_fail, r);
            }
        }
        true
    }

    pub fn max_record_id(&self) -> u64 {
        self.records_ok.iter().chain(&self.records_fail).map(|r| r.id).max().unwrap_or(0)
    }
}

pub struct App {
    pub key: SecretKey,
    pub temp_key: bool,
    /// 이번 실행의 연결 방식: 설정 → 개발자 옵션 (v0.6.3-1). `--local-only` 인자가 있으면 그게 먼저.
    pub mode: NetMode,
    /// `--local-only` 인자로 켠 시험용 실행 (주변 기기에 사설 LAN이 아닌 주소도 알린다).
    pub test_local: bool,
    pub data_dir: PathBuf,
    pub ep: OnceCell<Endpoint>,
    pub relays_desc: Mutex<String>,
    pub net: Mutex<NetStatus>,
    pub session: Mutex<Option<Session>>,
    /// SP가 받는 PC를 기다리는 동안만 Some. 그 밖의 연결은 이유와 함께 거절한다.
    pub inbox: Mutex<Option<mpsc::Sender<Connection>>>,
    pub ui: Mutex<UiState>,
    pub nearby: Nearby,
    pub trust: TrustState,
    next_id: AtomicU64,
}

impl App {
    pub fn new(key: SecretKey, temp_key: bool, test_local: bool, data_dir: PathBuf) -> Self {
        let ui = load_ui(&data_dir);
        let mode = if test_local { NetMode::LocalOnly } else { ui.prefs.xfer.net.mode() };
        Self {
            key,
            temp_key,
            mode,
            test_local,
            data_dir,
            ep: OnceCell::new(),
            relays_desc: Mutex::new(String::new()),
            net: Mutex::new(NetStatus::off()),
            session: Mutex::new(None),
            inbox: Mutex::new(None),
            ui: Mutex::new(ui),
            nearby: Nearby::default(),
            trust: TrustState::default(),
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
            return Err("전송이 끝난 뒤에 해 주세요".into());
        }
        if crate::bench::busy() {
            return Err("속도 시험이 끝난 뒤에 해 주세요".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        *g = Some(Session { id, role, cancel: Some(tx), approve: None, offer: None, moved_to: None, conn: None, files, busy: false, draft: Draft::default(), push: None, pushing: false, pushed_in: false });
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

    /// 기록을 성공·실패 목록 맨 앞에 넣는다. 번호를 붙여 돌려준다.
    pub fn push_record(&self, mut r: Record) -> u64 {
        let mut id = 0;
        self.update_ui(|u| {
            id = u.max_record_id() + 1;
            r.id = id;
            if r.ok {
                records::push_front(&mut u.records_ok, r);
            } else {
                records::push_front(&mut u.records_fail, r);
            }
        });
        id
    }

    /// 기록 하나 지우기 (어느 목록이든). 지웠으면 true.
    pub fn remove_record(&self, id: u64) -> bool {
        let mut removed = false;
        self.update_ui(|u| {
            let before = u.records_ok.len() + u.records_fail.len();
            u.records_ok.retain(|r| r.id != id);
            u.records_fail.retain(|r| r.id != id);
            removed = u.records_ok.len() + u.records_fail.len() != before;
        });
        removed
    }

    pub fn find_record(&self, id: u64) -> Option<Record> {
        let u = self.ui.lock().expect("ui lock");
        u.records_ok.iter().chain(&u.records_fail).find(|r| r.id == id).cloned()
    }

    /// 지난 기록에 남은 그 기기의 별명 (가장 최근 것).
    pub fn known_name(&self, peer_id: &str) -> Option<String> {
        let u = self.ui.lock().expect("ui lock");
        let mut all: Vec<&Record> = u.records_ok.iter().chain(&u.records_fail).collect();
        all.sort_by_key(|r| std::cmp::Reverse(r.id));
        all.into_iter()
            .filter_map(|r| r.peer.as_ref())
            .find(|p| p.id == peer_id && !p.name.is_empty())
            .map(|p| p.name.clone())
    }

    /// 기간이 남은 신뢰하는 기기.
    pub fn trusted_valid(&self, id: &str) -> Option<TrustEntry> {
        let now = trust::now();
        self.ui.lock().expect("ui lock").trusted.iter().find(|t| t.id == id && t.expires > now).cloned()
    }

    /// 신뢰하는 기기로 넣거나(새로, 기본 기간·기본 받는 방식) 그 기기의 기간만큼 다시 늘린다. 받는 방식·기간 설정은 그대로.
    pub fn trust_upsert(&self, id: &str, name: &str, app: &str) {
        let now = trust::now();
        self.update_ui(|u| {
            let (default_days, default_auto) = (u.prefs.trust_days, u.prefs.trust_auto);
            if let Some(t) = u.trusted.iter_mut().find(|t| t.id == id) {
                t.expires = trust::expiry_from(now, t.days);
                if !name.is_empty() {
                    t.name = name.to_string();
                }
                if !app.is_empty() {
                    t.app = app.to_string();
                }
            } else {
                u.trusted.insert(
                    0,
                    TrustEntry {
                        id: id.into(),
                        name: name.into(),
                        app: app.into(),
                        since: now,
                        expires: trust::expiry_from(now, default_days),
                        auto_accept: default_auto,
                        days: default_days,
                    },
                );
            }
        });
    }

    /// 전송에 성공했을 때: 기간이 남은 신뢰하는 기기면 그 기기의 기간만큼 다시 (U16, 무제한은 그대로). 만료된 기기는 다시 신청해야 한다.
    pub fn trust_renew(&self, id: &str, name: &str) -> bool {
        if self.trusted_valid(id).is_none() {
            return false;
        }
        self.trust_upsert(id, name, "");
        true
    }

    pub fn trust_remove(&self, id: &str) -> bool {
        let mut removed = false;
        self.update_ui(|u| {
            let before = u.trusted.len();
            u.trusted.retain(|t| t.id != id);
            removed = before != u.trusted.len();
        });
        removed
    }

    /// 기간 바꾸기: 지금부터 새 기간 (0 = 무제한).
    pub fn trust_set_days(&self, id: &str, days: u32) {
        let now = trust::now();
        self.update_ui(|u| {
            if let Some(t) = u.trusted.iter_mut().find(|t| t.id == id) {
                t.days = days;
                t.expires = trust::expiry_from(now, days);
            }
        });
    }

    pub fn trust_set_auto(&self, id: &str, auto: bool) {
        self.update_ui(|u| {
            if let Some(t) = u.trusted.iter_mut().find(|t| t.id == id) {
                t.auto_accept = auto;
            }
        });
    }

    pub fn nickname(&self) -> String {
        self.ui.lock().expect("ui lock").nickname.clone()
    }

    /// 이 기기의 짧은 ID (공개키 앞 6글자).
    pub fn short_id(&self) -> String {
        short_id(&self.key.public().to_string())
    }
}

/// 전체 기기 ID(16진수) → 핸들에 붙는 앞 6글자.
pub fn short_id(full: &str) -> String {
    full.chars().take(6).collect()
}

/// 핸들 `별명@앞6글자`. 별명이 없으면 `P2PS@…`.
pub fn handle(name: &str, full_id: &str) -> String {
    let n = if name.is_empty() { "P2PS" } else { name };
    format!("{n}@{}", short_id(full_id))
}

fn ui_path(dir: &Path) -> PathBuf {
    dir.join("ui-state.json")
}

fn load_ui(dir: &Path) -> UiState {
    let mut ui: UiState = std::fs::read(ui_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    // 둘 다 해야 하므로 `||`로 줄이지 않는다.
    let (old_records, old_color) = (ui.migrate(), ui.prefs.migrate());
    if old_records || old_color {
        save_ui(dir, &ui);
    }
    ui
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

    #[test]
    fn old_recent_moves_to_records() {
        // v0.2.1이 남긴 파일 모양 (id 있음/없음 섞임)
        let j = r#"{"noticeAck":true,"recent":[
            {"id":3,"role":"receive","title":"test-3GB.bin","bytes":3221225472,"path":"lan","mbps":254.0,"at":"12월 11일 10:52","ok":true},
            {"role":"send","title":"x.zip","bytes":5,"path":null,"mbps":null,"at":"12월 11일 10:49","ok":false},
            {"id":1,"role":"send","title":"g.exe","bytes":289000000,"path":"lan","mbps":798.0,"at":"12월 11일 10:48","ok":true}]}"#;
        let mut ui: UiState = serde_json::from_str(j).unwrap();
        assert!(ui.migrate());
        assert!(ui.recent.is_empty());
        assert_eq!(ui.records_ok.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), vec!["test-3GB.bin", "g.exe"]);
        assert_eq!(ui.records_fail.len(), 1);
        assert!(ui.records_ok.iter().all(|r| r.legacy));
        // 최신이 가장 큰 번호
        assert!(ui.records_ok[0].id > ui.records_ok[1].id);
        // 다시 읽어도 또 옮기지 않는다
        let again: UiState = serde_json::from_str(&serde_json::to_string(&ui).unwrap()).unwrap();
        assert!(again.recent.is_empty());
        assert_eq!(again.records_ok.len(), 2);
    }

    #[test]
    fn handles() {
        let id = "1631a3868f0123456789abcdef";
        assert_eq!(handle("민수 노트북", id), "민수 노트북@1631a3");
        assert_eq!(handle("", id), "P2PS@1631a3");
    }
}
