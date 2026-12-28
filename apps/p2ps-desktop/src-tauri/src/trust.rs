//! 신뢰하는 기기 — 2026-12-11 사용자 결정 U13~U17.
//!
//! - 등록: 한쪽이 신청 → 상대 화면에 확인 코드 + [수락] → **양쪽 모두** 서로를 등록. 상대 앱이 켜져 있을 때만.
//! - 기간: 기기마다 1·7·30일 또는 무제한 (v0.4.0, 기본 7일). 기간이 있으면 그 기기와 전송에 성공할 때마다 다시 그만큼.
//! - 신뢰하는 기기끼리는 티켓 없이 밀어 보낼 수 있다. 받는 방식은 기기마다 "수락 후 받기"(기본) / "바로 받기".
//! - 신뢰 티켓 (v0.7.0, U49·U62): 처음 보는 기기는 상대가 만든 티켓으로 신청한다. 10분 동안, 한 번만, 한 PC에 하나.
//!   앱을 끄면 무효. 티켓이 있어도 확인 코드를 보고 [수락]하는 단계는 그대로다.
//! - 해제: 내 목록에서 지우면 그 즉시 효과(받을 때 내 목록을 본다). 상대가 켜져 있으면 알려서 상대 목록에서도 지운다.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId, TransportAddr};
use p2ps_core::proto::{self, FrameType, TrustMsg};
use p2ps_core::trust_ticket::{self, NONCE_LEN, TrustTicket};
use p2ps_core::{ALPN_TRUST, confirm};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::oneshot;

use crate::connect::{self, Fail};
use crate::state::{self, App};

/// 신뢰 기간 (U16).
/// 기본 신뢰 기간(일). 기기마다 1·7·30일 또는 무제한(0)으로 바꿀 수 있다 (v0.4.0).
pub const TRUST_DAYS: u32 = 7;
/// "무제한"의 끝나는 때: 9999-12-31 23:59:59 UTC (JS 숫자로도 정확히 표현됨).
pub const UNLIMITED: i64 = 253_402_300_799;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
/// 상대가 [수락]을 누르기를 기다리는 시간.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(90);
/// 거절한 기기의 신청을 다시 받지 않는 시간.
const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrustEntry {
    /// 전체 기기 ID.
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub app: String,
    /// 처음 등록한 때 (유닉스 초).
    pub since: i64,
    /// 끝나는 때 (유닉스 초). 지나면 "만료됨".
    pub expires: i64,
    /// 이 기기에서 오면 바로 받기 (기본 false = 수락 후 받기).
    #[serde(default)]
    pub auto_accept: bool,
    /// 신뢰 기간(일). 0 = 무제한. 전송에 성공할 때마다 이만큼 다시 늘어난다. v0.3.0 기록은 7일.
    #[serde(default = "default_days")]
    pub days: u32,
}

fn default_days() -> u32 {
    TRUST_DAYS
}

/// "7일" / "무제한"
pub fn days_label(days: u32) -> String {
    if days == 0 { "무제한".into() } else { format!("{days}일") }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn expiry_from(t: i64, days: u32) -> i64 {
    if days == 0 { UNLIMITED } else { t + days as i64 * 24 * 3600 }
}

/// 살아 있는 내 신뢰 티켓. 메모리에만 둔다.
struct LiveTicket {
    text: String,
    n: [u8; NONCE_LEN],
    until: Instant,
}

impl LiveTicket {
    fn alive(&self) -> bool {
        Instant::now() < self.until
    }
}

/// 화면에 보일 내 신뢰 티켓.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketInfo {
    pub ticket: String,
    /// 남은 초.
    pub remaining: u64,
}

/// 붙여 넣은 신뢰 티켓의 주인.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketPeer {
    pub id: String,
    pub name: String,
    pub handle: String,
    /// 이 PC의 시계로는 시간이 지남 (안내용. 시계가 틀릴 수 있어 신청은 막지 않는다).
    pub expired: bool,
}

/// 진행 중인 신뢰 신청 질문 (받는 쪽) 하나.
#[derive(Default)]
pub struct TrustState {
    prompt: Mutex<Option<(u64, oneshot::Sender<bool>)>>,
    next: Mutex<u64>,
    cooldown: Mutex<HashMap<String, Instant>>,
    /// 내가 보낸 신청이 진행 중인지 (한 번에 하나).
    pub requesting: Mutex<bool>,
    ticket: Mutex<Option<LiveTicket>>,
}

impl TrustState {
    /// 새 티켓을 살린다. 앞 티켓은 무효가 된다. 등록할 뜻이 분명하니 "방금 거절한 기기" 제한도 푼다.
    fn put_ticket(&self, text: String, n: [u8; NONCE_LEN], life: Duration) {
        *self.ticket.lock().expect("ticket") = Some(LiveTicket { text, n, until: Instant::now() + life });
        self.cooldown.lock().expect("cd").clear();
    }

    fn ticket_matches(&self, got: &[u8]) -> bool {
        self.ticket.lock().expect("ticket").as_ref().is_some_and(|t| t.alive() && t.n == got)
    }

    /// 수락이든 거절이든 답했으면 그 티켓은 끝.
    fn use_up(&self, got: &[u8]) {
        let mut g = self.ticket.lock().expect("ticket");
        if g.as_ref().is_some_and(|t| t.n == got) {
            *g = None;
        }
    }

    /// 살아 있는 내 티켓.
    pub fn my_ticket(&self) -> Option<TicketInfo> {
        let g = self.ticket.lock().expect("ticket");
        g.as_ref().filter(|t| t.alive()).map(|t| TicketInfo { ticket: t.text.clone(), remaining: t.until.saturating_duration_since(Instant::now()).as_secs() })
    }
}

fn ticket_life() -> Duration {
    // 시험용: P2PS_TEST_TRUST_SECS로 줄일 수 있다.
    let secs = std::env::var("P2PS_TEST_TRUST_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(trust_ticket::LIFE_SECS as u64);
    Duration::from_secs(secs)
}

/// 신뢰 티켓 만들기.
pub async fn make_ticket(app: &AppHandle, ep: &Endpoint) -> Result<TicketInfo, String> {
    let st = app.state::<App>();
    p2ps_core::net::wait_ready(ep, st.mode).await;
    let life = ticket_life();
    // 새 비밀키의 앞부분을 무작위 값으로 쓴다 (기기 키와 상관없는 한 번 쓰는 값).
    let mut n = [0u8; NONCE_LEN];
    n.copy_from_slice(&iroh::SecretKey::generate().to_bytes()[..NONCE_LEN]);
    let text = TrustTicket::new(ep.addr(), n, now() + life.as_secs() as i64, st.nickname()).text();
    st.trust.put_ticket(text, n, life);
    st.trust.my_ticket().ok_or_else(|| "신뢰 티켓을 만들지 못했어요.".into())
}

/// 붙여 넣은 글을 신뢰 티켓으로 읽는다.
fn read(text: &str, me: EndpointId) -> Result<TrustTicket, String> {
    if trust_ticket::find(text).is_none() && crate::session::extract_ticket(text).is_some() {
        return Err("파일 티켓이에요. 받기에 넣으세요.".into());
    }
    let t = trust_ticket::parse(text).map_err(|e| format!("{e:#}. 다시 복사해 주세요."))?;
    if t.addr.id == me {
        return Err("이 PC에서 만든 신뢰 티켓이에요. 등록할 PC에 붙여 넣으세요.".into());
    }
    Ok(t)
}

pub fn read_ticket(app: &AppHandle, text: &str) -> Result<TicketPeer, String> {
    let t = read(text, app.state::<App>().key.public())?;
    let id = t.addr.id.to_string();
    Ok(TicketPeer { handle: state::handle(&t.name, &id), id, name: t.name, expired: t.exp < now() })
}

/// 티켓으로 신청 보내기.
pub async fn request_by_ticket(app: &AppHandle, ep: &Endpoint, text: &str) -> Result<TrustResult, String> {
    let t = read(text, ep.id())?;
    let (id, name) = (t.addr.id.to_string(), t.name.clone());
    request(app, ep, &id, &name, Some(t)).await
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingEv {
    rid: u64,
    handle: String,
    code: String,
    app: String,
    /// 내가 만든 신뢰 티켓으로 온 신청 (v0.7.0).
    via_ticket: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingEv {
    handle: String,
    code: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustResult {
    pub accepted: bool,
    pub message: String,
    pub handle: String,
}

fn emit_changed(app: &AppHandle) {
    let list = app.state::<App>().ui.lock().expect("ui").trusted.clone();
    let _ = app.emit("trust:changed", list);
}

fn peer_addr(app: &AppHandle, id: EndpointId) -> EndpointAddr {
    let st = app.state::<App>();
    EndpointAddr::new(id).with_addrs(st.nearby.addrs_of(&id).into_iter().map(TransportAddr::Ip))
}

fn my_hello() -> (String, String) {
    (String::new(), format!("p2ps-desktop {}", p2ps_core::VERSION))
}

/// 신뢰 신청 보내기 (보내는 쪽). 상대가 수락하면 내 목록에도 넣는다.
pub async fn request(app: &AppHandle, ep: &Endpoint, peer_hex: &str, name_hint: &str, ticket: Option<TrustTicket>) -> Result<TrustResult, String> {
    let st = app.state::<App>();
    let id: EndpointId = peer_hex.trim().parse().map_err(|_| "기기 ID가 올바르지 않아요. 64글자 기기 ID를 통째로 넣어 주세요.".to_string())?;
    if id == ep.id() {
        return Err("이 PC 자신은 등록할 수 없어요.".into());
    }
    {
        let mut r = st.trust.requesting.lock().expect("req");
        if *r {
            return Err("이미 다른 신청을 보내는 중이에요.".into());
        }
        *r = true;
    }
    let result = request_inner(app, ep, id, name_hint, ticket).await;
    *st.trust.requesting.lock().expect("req") = false;
    result
}

async fn request_inner(app: &AppHandle, ep: &Endpoint, id: EndpointId, name_hint: &str, ticket: Option<TrustTicket>) -> Result<TrustResult, String> {
    let st = app.state::<App>();
    let peer_hex = id.to_string();
    let hint = if name_hint.is_empty() { st.nearby.name_of(&id).or_else(|| st.known_name(&peer_hex)).unwrap_or_default() } else { name_hint.to_string() };
    let code = confirm::format_code(confirm::confirm_code(ep.id().as_bytes(), id.as_bytes()));
    let _ = app.emit("trust:pending", PendingEv { handle: state::handle(&hint, &peer_hex), code });

    // 티켓에 든 주소와 주변에서 본 주소를 함께 쓴다.
    let mut addr = peer_addr(app, id);
    if let Some(t) = &ticket {
        addr.addrs.extend(t.addr.addrs.iter().cloned());
    }
    let conn = match tokio::time::timeout(CONNECT_TIMEOUT, ep.connect(addr, ALPN_TRUST)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            st.nearby.log(&format!("신뢰 신청: 연결 오류 원문: {e:#}"));
            return Err(connect::message((&e).into(), st.mode, false));
        }
        Err(_) => return Err(connect::message(Fail::Timeout, st.mode, false)),
    };
    let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| format!("연결이 끊겼어요: {e}"))?;
    let (_, app_name) = my_hello();
    proto::write_msg(&mut tx, FrameType::Trust, &TrustMsg { kind: "request".into(), name: st.nickname(), app: app_name, ticket: ticket.map(|t| t.n.to_vec()), ..Default::default() })
        .await
        .map_err(|e| format!("신청을 보내지 못했어요: {e:#}"))?;
    let reply: TrustMsg = match tokio::time::timeout(ANSWER_TIMEOUT + Duration::from_secs(5), proto::expect(&mut rx, FrameType::Trust)).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => return Err(format!("상대 PC가 답하지 않았어요: {e:#}")),
        Err(_) => return Err("상대 PC가 답하지 않았어요 (시간 초과).".into()),
    };
    let _ = tx.finish();
    conn.close(p2ps_core::net::CLOSE_OK, b"done");
    let name = p2ps_core::sanitize::sanitize_display_name(&reply.name);
    let handle = state::handle(&name, &peer_hex);
    if reply.kind == "accept" {
        st.trust_upsert(&peer_hex, &name, &reply.app);
        emit_changed(app);
        let days = app.state::<App>().ui.lock().expect("ui").trusted.iter().find(|t| t.id == peer_hex).map(|t| t.days).unwrap_or(TRUST_DAYS);
        Ok(TrustResult { accepted: true, message: format!("{handle}과(와) 서로 신뢰하는 기기가 됐어요 ({}).", days_label(days)), handle })
    } else {
        let why = if reply.reason.is_empty() { "상대가 거절했어요.".to_string() } else { reply.reason };
        Ok(TrustResult { accepted: false, message: why, handle })
    }
}

/// 신뢰 연결 받기 (받는 쪽): 신청이면 묻고, 해제면 내 목록에서 지운다.
pub async fn handle_incoming(app: AppHandle, ep: Endpoint, conn: Connection) {
    let st = app.state::<App>();
    let peer = conn.remote_id();
    let peer_hex = peer.to_string();
    let Ok((mut tx, mut rx)) = conn.accept_bi().await else { return };
    let Ok(msg) = tokio::time::timeout(Duration::from_secs(10), proto::expect::<_, TrustMsg>(&mut rx, FrameType::Trust)).await else { return };
    let Ok(msg) = msg else { return };
    let name = p2ps_core::sanitize::sanitize_display_name(&msg.name);

    match msg.kind.as_str() {
        "revoke" => {
            if st.trust_remove(&peer_hex) {
                let _ = app.emit("trust:revoked", state::handle(&name, &peer_hex));
                emit_changed(&app);
            }
            let _ = tx.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
        }
        "request" => {
            let reply = answer_request(&app, &ep, &conn, &peer_hex, &name, &msg).await;
            let _ = proto::write_msg(&mut tx, FrameType::Trust, &reply).await;
            let _ = tx.finish();
            let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
        }
        _ => {}
    }
}

async fn answer_request(app: &AppHandle, ep: &Endpoint, conn: &Connection, peer_hex: &str, name: &str, msg: &TrustMsg) -> TrustMsg {
    let st = app.state::<App>();
    let reject = |reason: &str| TrustMsg { kind: "reject".into(), name: st.nickname(), app: my_hello().1, reason: reason.into(), ..Default::default() };
    // 티켓이 있는데 맞지 않으면 "티켓 없는 신청"으로 낮춰 받지 않고 돌려보낸다. 새 티켓을 받으면 되기 때문이다.
    let ticket = msg.ticket.as_deref();
    if ticket.is_some_and(|n| !st.trust.ticket_matches(n)) {
        return reject("지난 신뢰 티켓이에요. 새 티켓을 받아 주세요.");
    }
    if st.trust.cooldown.lock().expect("cd").get(peer_hex).is_some_and(|t| t.elapsed() < COOLDOWN) {
        return reject("조금 전에 거절한 기기예요. 잠시 뒤에 다시 신청해 주세요.");
    }
    let (rid, rx) = {
        let mut p = st.trust.prompt.lock().expect("prompt");
        if p.is_some() {
            return reject("상대 PC가 다른 신청에 답하는 중이에요. 잠시 뒤에 다시 해 주세요.");
        }
        let mut n = st.trust.next.lock().expect("next");
        *n += 1;
        let (otx, orx) = oneshot::channel();
        *p = Some((*n, otx));
        (*n, orx)
    };
    let code = confirm::format_code(confirm::confirm_code(conn.remote_id().as_bytes(), ep.id().as_bytes()));
    let handle = state::handle(name, peer_hex);
    crate::shell::notify(app, crate::shell::Kind::Trust, "신뢰하는 기기 신청이 왔어요", &format!("{handle} · 확인 코드 {code} · P2PS에서 수락하거나 거절해 주세요"));
    let _ = app.emit("trust:incoming", IncomingEv { rid, handle, code: code.clone(), app: msg.app.clone(), via_ticket: ticket.is_some() });
    crate::engine::attention(app);

    let answer = tokio::select! {
        a = rx => a.ok(),
        _ = conn.closed() => None,
        _ = tokio::time::sleep(ANSWER_TIMEOUT) => None,
    };
    if let (Some(_), Some(n)) = (answer, ticket) {
        st.trust.use_up(n);
        let _ = app.emit("trust:ticket", st.trust.my_ticket());
    }
    // 창이 아직 떠 있으면 닫으라고 알린다 (시간 초과·상대가 취소).
    let left = st.trust.prompt.lock().expect("prompt").take();
    if left.is_some() {
        let _ = app.emit("trust:incoming-gone", rid);
    }
    if answer == Some(true) {
        st.trust_upsert(peer_hex, name, &msg.app);
        emit_changed(app);
        TrustMsg { kind: "accept".into(), name: st.nickname(), app: my_hello().1, ..Default::default() }
    } else {
        st.trust.cooldown.lock().expect("cd").insert(peer_hex.to_string(), Instant::now());
        reject("상대가 거절했어요.")
    }
}

/// 화면의 [수락]/[거절].
pub fn answer(app: &AppHandle, rid: u64, yes: bool) {
    let st = app.state::<App>();
    let mut p = st.trust.prompt.lock().expect("prompt");
    if p.as_ref().is_some_and(|(r, _)| *r == rid)
        && let Some((_, tx)) = p.take()
    {
        let _ = tx.send(yes);
    }
}

/// 해제: 내 목록에서 지우고, 상대가 켜져 있으면 알린다 (실패해도 괜찮다).
pub fn remove(app: &AppHandle, ep: Option<Endpoint>, peer_hex: &str) {
    let st = app.state::<App>();
    st.trust_remove(peer_hex);
    emit_changed(app);
    if let Some(ep) = ep {
        tauri::async_runtime::spawn(tell_one_revoked(app.clone(), ep, peer_hex.to_string()));
    }
}

/// 켜져 있는 상대들에게 해제를 알린다. 모두 합쳐 `wait`까지만 기다린다 (완전 초기화, v0.7.0).
pub async fn tell_revoked(app: &AppHandle, ep: &Endpoint, peers: &[String], wait: Duration) {
    let mut all = tokio::task::JoinSet::new();
    for p in peers {
        all.spawn(tell_one_revoked(app.clone(), ep.clone(), p.clone()));
    }
    let _ = tokio::time::timeout(wait, async { while all.join_next().await.is_some() {} }).await;
}

async fn tell_one_revoked(app: AppHandle, ep: Endpoint, peer_hex: String) {
    let Ok(id) = peer_hex.parse::<EndpointId>() else { return };
    let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(10), ep.connect(peer_addr(&app, id), ALPN_TRUST)).await else { return };
    if let Ok((mut tx, mut rx)) = conn.open_bi().await {
        let msg = TrustMsg { kind: "revoke".into(), name: app.state::<App>().nickname(), app: my_hello().1, ..Default::default() };
        let _ = proto::write_msg(&mut tx, FrameType::Trust, &msg).await;
        let _ = tx.finish();
        // 상대는 목록에서 지운 뒤 자기 쪽 스트림을 끝낸다. 그것을 보고 닫는다 (전에는 양쪽이 서로 닫기를 3초씩 기다렸다).
        let _ = tokio::time::timeout(Duration::from_secs(3), rx.read_to_end(16)).await;
    }
    conn.close(p2ps_core::net::CLOSE_OK, b"done");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_works_once_and_only_the_newest() {
        let t = TrustState::default();
        let life = Duration::from_secs(600);
        assert!(!t.ticket_matches(&[1; NONCE_LEN]) && t.my_ticket().is_none());
        t.cooldown.lock().unwrap().insert("x".into(), Instant::now());
        t.put_ticket("하나".into(), [1; NONCE_LEN], life);
        assert!(t.cooldown.lock().unwrap().is_empty(), "새 티켓을 만들면 방금 거절한 기기도 다시 신청할 수 있다");
        assert!(t.ticket_matches(&[1; NONCE_LEN]));
        assert!(!t.ticket_matches(&[1; 3]) && !t.ticket_matches(&[]));
        t.put_ticket("둘".into(), [2; NONCE_LEN], life);
        assert!(!t.ticket_matches(&[1; NONCE_LEN]), "앞 티켓은 무효");
        t.use_up(&[1; NONCE_LEN]);
        assert_eq!(t.my_ticket().unwrap().ticket, "둘", "앞 티켓의 답이 새 티켓을 끝내지 않는다");
        t.use_up(&[2; NONCE_LEN]);
        assert!(!t.ticket_matches(&[2; NONCE_LEN]) && t.my_ticket().is_none(), "한 번만");
        t.put_ticket("셋".into(), [3; NONCE_LEN], Duration::ZERO);
        assert!(!t.ticket_matches(&[3; NONCE_LEN]) && t.my_ticket().is_none(), "시간이 지남");
    }

    /// 신뢰 신청 메시지: 티켓이 없으면 v0.6.4와 바이트까지 같고, v0.6.4는 티켓 칸을 무시한다.
    #[test]
    fn trust_message_is_compatible() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Old {
            kind: String,
            #[serde(default)]
            name: String,
            #[serde(default)]
            app: String,
            #[serde(default)]
            reason: String,
        }
        let json = |v: &TrustMsg| serde_json::to_string(v).unwrap();
        let plain = TrustMsg { kind: "request".into(), name: "가".into(), app: "a".into(), ..Default::default() };
        let old = Old { kind: "request".into(), name: "가".into(), app: "a".into(), reason: String::new() };
        assert_eq!(json(&plain), serde_json::to_string(&old).unwrap());
        let with = TrustMsg { ticket: Some(vec![9; NONCE_LEN]), ..plain };
        assert_eq!(serde_json::from_str::<Old>(&json(&with)).unwrap().name, "가");
    }

    #[test]
    fn pasted_text_says_where_it_belongs() {
        let (me, other) = (iroh::SecretKey::generate().public(), iroh::SecretKey::generate().public());
        let t = |id| TrustTicket::new(EndpointAddr::new(id), [1; NONCE_LEN], now() + 60, "가".into()).text();
        assert_eq!(read(&t(other), me).unwrap().addr.id, other);
        assert!(read(&t(me), me).unwrap_err().starts_with("이 PC에서 만든"));
        let file = "endpointaalddi4gr5fcl32xp2dulfwhp55qpjzjefugicl7pjt6bohvwxda6ayaenuhi5dqom5c6l3bobztcljrfzzgk3dbpexg4mbon";
        assert!(read(file, me).unwrap_err().starts_with("파일 티켓이에요"));
        assert!(read("안녕", me).unwrap_err().ends_with("다시 복사해 주세요."));
    }

    #[test]
    fn seven_days() {
        assert_eq!(expiry_from(1_000, 7), 1_000 + 7 * 86_400);
        assert_eq!(expiry_from(1_000, 1), 1_000 + 86_400);
        assert_eq!(expiry_from(1_000, 0), UNLIMITED);
        assert_eq!(days_label(0), "무제한");
        assert_eq!(days_label(30), "30일");
        // v0.3.0에서 저장한 항목은 7일
        let t: TrustEntry = serde_json::from_str(r#"{"id":"a","since":1,"expires":2}"#).unwrap();
        assert_eq!(t.days, 7);
    }
}
