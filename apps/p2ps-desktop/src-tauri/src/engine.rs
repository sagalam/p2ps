//! 엔드포인트 수명: 처음 한 번 열고(첫 실행 안내를 본 뒤), 들어오는 연결을 지금 세션에 넘기고,
//! 상태 표시를 갱신하고, 창을 닫을 때 상대에게 알린 뒤 닫는다.
//!
//! CLI는 명령마다 엔드포인트를 새로 열었지만, 앱은 켜져 있는 동안 하나를 계속 쓴다.
//! 그래서 보내는 중이 아닐 때 들어온 연결(지난 티켓)은 이유와 함께 거절한다.

use std::time::{Duration, Instant};

use anyhow::Result;
use iroh::endpoint::Connection;
use iroh::{Endpoint, Watcher};
use p2ps_core::net::{self, NetMode};
use p2ps_core::relays;
use tauri::{AppHandle, Emitter, Manager};

use crate::state::{App, NetStatus, Role};

/// 엔드포인트를 연다 (이미 열려 있으면 그대로). Windows 방화벽 창은 이때 뜰 수 있다 (D29).
pub async fn ensure_endpoint(app: &AppHandle) -> Result<Endpoint, String> {
    let st = app.state::<App>();
    let ep = st
        .ep
        .get_or_try_init(|| async {
            st.set_net(NetStatus { state: "starting".into(), ..NetStatus::off() });
            let _ = app.emit("net-status", st.net.lock().expect("net").clone());
            let relays = if st.mode == NetMode::LocalOnly {
                relays::RelayChoice::Builtin { why: "같은 네트워크만: 릴레이 사용 안 함".into() }
            } else {
                relays::fetch(Duration::from_secs(3)).await
            };
            *st.relays_desc.lock().expect("relays") = relays.describe();
            // 끌어 받기(티켓) + 밀어 받기 + 신뢰하는 기기
            // 끌어 받기(티켓) + 밀어 받기 + 신뢰하는 기기 + 속도 시험
            let ep = net::bind_with_alpns(st.key.clone(), st.mode, &relays, crate::prefs::alpns()).await.map_err(|e| format!("{e:#}"))?;
            crate::nearby::start(app, &ep);
            tauri::async_runtime::spawn(accept_loop(app.clone(), ep.clone()));
            tauri::async_runtime::spawn(watch_status(app.clone(), ep.clone()));
            Ok::<_, String>(ep)
        })
        .await;
    match ep {
        Ok(ep) => Ok(ep.clone()),
        Err(e) => {
            st.set_net(NetStatus { state: "error".into(), message: Some(e.clone()), ..NetStatus::off() });
            let _ = app.emit("net-status", st.net.lock().expect("net").clone());
            Err(e)
        }
    }
}

/// 들어오는 연결을 ALPN에 따라 나눈다.
/// - 끌어 받기(티켓): 받는 PC를 기다리는 SP 세션이 있으면 넘기고, 아니면 이유와 함께 거절
/// - 밀어 받기: 신뢰하는 기기이거나 "주변 기기로 탐색"이 켜져 있을 때만 받는다
/// - 신뢰: 신청·해제
async fn accept_loop(app: AppHandle, ep: Endpoint) {
    while let Some(incoming) = ep.accept().await {
        let app = app.clone();
        let ep = ep.clone();
        tauri::async_runtime::spawn(async move {
            // 지금 전송 방식(혼잡 제어·창)으로 받는다. 설정을 바꾸면 다음 연결부터 바로 적용된다.
            let accepting = match incoming.accept_with(crate::prefs::server_config(&app, &ep)) {
                Ok(a) => a,
                Err(_) => return,
            };
            let conn: Connection = match accepting.await {
                Ok(c) => c,
                Err(_) => return,
            };
            if conn.alpn() == p2ps_core::ALPN_TRUST {
                crate::trust::handle_incoming(app, ep, conn).await;
                return;
            }
            if conn.alpn() == p2ps_core::ALPN_BENCH {
                crate::bench::handle_incoming(app, conn).await;
                return;
            }
            if conn.alpn() == p2ps_core::ALPN_PUSH {
                accept_push(app, ep, conn);
                return;
            }
            let st = app.state::<App>();
            if crate::bench::busy() {
                conn.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
                return;
            }
            if matches!(st.current(), Some((sid, Role::Send, _)) if st.with(sid, |s| s.pushing).unwrap_or(false)) {
                conn.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
                return;
            }
            let tx = st.inbox.lock().expect("inbox").clone();
            let rejected = match tx {
                Some(tx) => tx.try_send(conn.clone()).is_err(),
                None => true,
            };
            if rejected {
                let busy = matches!(st.current(), Some((_, Role::Send, true)));
                let why = if busy { net::REJECT_BUSY } else { net::REJECT_NOT_SENDING };
                conn.close(net::CLOSE_REJECTED, why);
            }
        });
    }
}

/// 창이 뒤에 있으면 작업 표시줄 아이콘을 깜빡여 알린다 (밀어 받기·신뢰 신청).
pub fn attention(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main")
        && !w.is_focused().unwrap_or(true)
    {
        let _ = w.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
}

/// 밀어 받기 문 앞 검사 → 받기 세션 시작.
fn accept_push(app: AppHandle, ep: Endpoint, conn: Connection) {
    let st = app.state::<App>();
    let peer_hex = conn.remote_id().to_string();
    if st.current().is_some() || crate::bench::busy() {
        conn.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
        return;
    }
    let trusted = st.trusted_valid(&peer_hex).is_some();
    if !trusted && !st.nearby.is_discoverable() {
        conn.close(net::CLOSE_REJECTED, net::REJECT_NOT_ACCEPTING);
        return;
    }
    let Ok((id, cancel)) = st.begin(Role::Receive, Vec::new()) else {
        conn.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
        return;
    };
    let out = st
        .ui
        .lock()
        .expect("ui")
        .out_dir
        .clone()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::default_out_dir(&app));
    let log = crate::slog::SessionLog::open(&st.log_dir(), "receive");
    let log_path = log.path().map(|p| p.display().to_string());
    st.with(id, |s| s.draft.log = log_path);
    crate::session::log_header(&app, &log, Role::Receive);
    let body = crate::session::receive_push_body(app.clone(), id, ep.clone(), conn, out, log.clone());
    crate::session::spawn_session(app.clone(), id, Role::Receive, cancel, ep, log, body);
    attention(&app);
}

/// n0 릴레이 주소 앞부분 → 지역 이름.
fn relay_region(url: &str) -> Option<String> {
    let host = url.split("://").nth(1)?.split(['/', ':']).next()?;
    let first = host.split('.').next()?;
    let region = match first.split('-').next()? {
        "aps1" => "싱가포르",
        "apn1" => "도쿄",
        "use1" => "미국 동부",
        "usw1" => "미국 서부",
        "euc1" => "유럽",
        "euw1" => "유럽",
        _ => return Some(host.trim_end_matches('.').to_string()),
    };
    Some(region.to_string())
}

/// 상태 표시: 홈 릴레이 연결 여부 + 마지막 iroh 진단(지연, UDP).
async fn watch_status(app: AppHandle, ep: Endpoint) {
    let started = Instant::now();
    let local_only = app.state::<App>().mode == NetMode::LocalOnly;
    let mut relay = ep.home_relay_status();
    let mut report = ep.net_report();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        let connected = relay.get().iter().any(|s| s.is_connected());
        let (relay_ms, relay_region, udp) = match report.get() {
            Some(r) => {
                let pref = r.preferred_relay.clone();
                let ms = r
                    .relay_latency
                    .iter()
                    .filter(|(_, u, _)| pref.as_ref().is_none_or(|p| p == *u))
                    .map(|(_, _, d)| d.as_millis() as u64)
                    .min();
                let region = pref.as_ref().and_then(|u| relay_region(u.as_str()));
                (ms, region, Some(r.udp_v4 || r.udp_v6))
            }
            None => (None, None, None),
        };
        let state = if local_only {
            "local"
        } else if connected {
            "ready"
        } else if started.elapsed() < Duration::from_secs(10) {
            "starting"
        } else {
            "no-relay"
        };
        let st = NetStatus {
            state: state.into(),
            relay_ms,
            relay_region,
            udp,
            vpn: net::looks_like_vpn(&ep),
            message: None,
        };
        let s = app.state::<App>();
        if s.set_net(st.clone()) {
            let _ = app.emit("net-status", st);
        }
        tokio::select! {
            r = relay.updated() => if r.is_err() { break },
            _ = tick.tick() => {}
            _ = ep.closed() => break,
        }
    }
}

/// 개발자 옵션의 [지금 다시 시작] (v0.6.3-1): 엔드포인트를 닫고 같은 인자로 다시 켠다.
pub async fn restart(app: AppHandle) {
    close_network(&app).await;
    // 다시 켜진 P2PS가 창을 맨 앞으로 부르게 표시를 남긴다 (v0.6.4).
    crate::shell::mark_restart(&app.state::<App>().data_dir);
    // 이벤트 루프가 끝난 뒤 다시 켜야 "앱은 하나만" 잠금이 먼저 풀린다.
    app.request_restart();
}

/// 창을 닫을 때: 진행 중인 전송을 그만두고(상대에게 알림, 받다 만 파일 정리), 엔드포인트를 닫고, 끝낸다.
pub async fn shutdown(app: AppHandle) {
    close_network(&app).await;
    app.exit(0);
}

async fn close_network(app: &AppHandle) {
    let st = app.state::<App>();
    if st.cancel_current() {
        // 세션 작업이 상대에게 알리고 .p2ps-part를 지울 시간을 조금 준다.
        let deadline = Instant::now() + Duration::from_millis(1500);
        while st.current().is_some() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    if let Some(ep) = st.ep.get() {
        let _ = tokio::time::timeout(Duration::from_secs(2), ep.close()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::relay_region;

    #[test]
    fn regions() {
        assert_eq!(relay_region("https://aps1-1.relay.n0.iroh.iroh.link./").as_deref(), Some("싱가포르"));
        assert_eq!(relay_region("https://use1-1.relay.n0.iroh.iroh.link.").as_deref(), Some("미국 동부"));
        assert_eq!(relay_region("https://relay.example.com:443/").as_deref(), Some("relay.example.com"));
    }
}
