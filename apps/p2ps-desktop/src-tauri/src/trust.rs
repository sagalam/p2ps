//! 신뢰하는 기기 — 2026-12-11 사용자 결정 U13~U17.
//!
//! - 등록: 한쪽이 신청 → 상대 화면에 확인 코드 + [수락] → **양쪽 모두** 서로를 등록. 상대 앱이 켜져 있을 때만.
//! - 기간: 기기마다 1·7·30일 또는 무제한 (v0.4.0, 기본 7일). 기간이 있으면 그 기기와 전송에 성공할 때마다 다시 그만큼.
//! - 신뢰하는 기기끼리는 티켓 없이 밀어 보낼 수 있다. 받는 방식은 기기마다 "수락 후 받기"(기본) / "바로 받기".
//! - 해제: 내 목록에서 지우면 그 즉시 효과(받을 때 내 목록을 본다). 상대가 켜져 있으면 알려서 상대 목록에서도 지운다.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId, TransportAddr};
use p2ps_core::proto::{self, FrameType, TrustMsg};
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

/// 진행 중인 신뢰 신청 질문 (받는 쪽) 하나.
#[derive(Default)]
pub struct TrustState {
    prompt: Mutex<Option<(u64, oneshot::Sender<bool>)>>,
    next: Mutex<u64>,
    cooldown: Mutex<HashMap<String, Instant>>,
    /// 내가 보낸 신청이 진행 중인지 (한 번에 하나).
    pub requesting: Mutex<bool>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingEv {
    rid: u64,
    handle: String,
    code: String,
    app: String,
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
pub async fn request(app: &AppHandle, ep: &Endpoint, peer_hex: &str, name_hint: &str) -> Result<TrustResult, String> {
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
    let result = request_inner(app, ep, id, name_hint).await;
    *st.trust.requesting.lock().expect("req") = false;
    result
}

async fn request_inner(app: &AppHandle, ep: &Endpoint, id: EndpointId, name_hint: &str) -> Result<TrustResult, String> {
    let st = app.state::<App>();
    let peer_hex = id.to_string();
    let hint = if name_hint.is_empty() { st.nearby.name_of(&id).or_else(|| st.known_name(&peer_hex)).unwrap_or_default() } else { name_hint.to_string() };
    let code = confirm::format_code(confirm::confirm_code(ep.id().as_bytes(), id.as_bytes()));
    let _ = app.emit("trust:pending", PendingEv { handle: state::handle(&hint, &peer_hex), code });

    let conn = match tokio::time::timeout(CONNECT_TIMEOUT, ep.connect(peer_addr(app, id), ALPN_TRUST)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            st.nearby.log(&format!("신뢰 신청: 연결 오류 원문: {e:#}"));
            return Err(connect::message((&e).into(), st.mode, false));
        }
        Err(_) => return Err(connect::message(Fail::Timeout, st.mode, false)),
    };
    let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| format!("연결이 끊겼어요: {e}"))?;
    let (_, app_name) = my_hello();
    proto::write_msg(&mut tx, FrameType::Trust, &TrustMsg { kind: "request".into(), name: st.nickname(), app: app_name, reason: String::new() })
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
            let reply = answer_request(&app, &ep, &conn, &peer_hex, &name, &msg.app).await;
            let _ = proto::write_msg(&mut tx, FrameType::Trust, &reply).await;
            let _ = tx.finish();
            let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
        }
        _ => {}
    }
}

async fn answer_request(app: &AppHandle, ep: &Endpoint, conn: &Connection, peer_hex: &str, name: &str, peer_app: &str) -> TrustMsg {
    let st = app.state::<App>();
    let reject = |reason: &str| TrustMsg { kind: "reject".into(), name: st.nickname(), app: my_hello().1, reason: reason.into() };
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
    let _ = app.emit("trust:incoming", IncomingEv { rid, handle, code: code.clone(), app: peer_app.to_string() });
    crate::engine::attention(app);

    let answer = tokio::select! {
        a = rx => a.unwrap_or(false),
        _ = conn.closed() => false,
        _ = tokio::time::sleep(ANSWER_TIMEOUT) => false,
    };
    // 창이 아직 떠 있으면 닫으라고 알린다 (시간 초과·상대가 취소).
    let left = st.trust.prompt.lock().expect("prompt").take();
    if left.is_some() {
        let _ = app.emit("trust:incoming-gone", rid);
    }
    if answer {
        st.trust_upsert(peer_hex, name, peer_app);
        emit_changed(app);
        TrustMsg { kind: "accept".into(), name: st.nickname(), app: my_hello().1, reason: String::new() }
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
    let (Some(ep), Ok(id)) = (ep, peer_hex.parse::<EndpointId>()) else { return };
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(10), ep.connect(peer_addr(&app2, id), ALPN_TRUST)).await else { return };
        if let Ok((mut tx, _rx)) = conn.open_bi().await {
            let msg = TrustMsg { kind: "revoke".into(), name: app2.state::<App>().nickname(), app: my_hello().1, reason: String::new() };
            let _ = proto::write_msg(&mut tx, FrameType::Trust, &msg).await;
            let _ = tx.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
        }
        conn.close(p2ps_core::net::CLOSE_OK, b"done");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
