//! 속도 시험 (v0.4.0, ALPN `p2ps/bench/0`).
//!
//! 파일 없이 메모리의 무작위 데이터를 보내고, 받는 쪽은 디스크에 쓰지 않고 버린다.
//! 그래서 디스크·해시를 빼고 **네트워크 + QUIC 설정(혼잡 제어·창·속도 상한)**만 잰다.
//!
//! ```text
//! 보내는 쪽                               받는 쪽
//!  ├ bi 스트림: "P2PSBNC1" + 최대 크기(u64 LE) + 스트림 수(u8)
//!  ├ uni 스트림 N개: 무작위 데이터 (크기를 채우거나 시간이 다 되면 끝)
//!  │                                     └ 다 읽으면 bi로 JSON {bytes, secs, cc, window}
//!  └ 결과를 받으면 닫음
//! ```
//! 받는 쪽은 밀어 받기와 같은 조건(신뢰하는 기기이거나 "주변에 이 PC 보이기"가 켜져 있음)에서만 받는다.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, Endpoint};
use iroh::{EndpointAddr, EndpointId, TransportAddr};
use p2ps_core::net::{self, PathKind};
use p2ps_core::transfer::Pacer;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::connect::{self, Fail};
use crate::prefs::{self, Cc, Xfer};
use crate::state::{self, App};

const MAGIC: &[u8; 8] = b"P2PSBNC1";
/// 한 번에 보낼 수 있는 최대 크기 (받는 쪽이 거절하는 기준).
pub const MAX_BYTES: u64 = 4 << 30;
pub const STREAMS: u8 = 4;
const BUF: usize = 1 << 20;
const KEEP: usize = 30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
/// 보내는 쪽이 정한 시간이 지나도 받는 쪽은 이만큼은 기다린다.
const RECV_TIMEOUT: Duration = Duration::from_secs(180);

static BUSY: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

/// 속도 시험 중이면 다른 전송은 받지 않는다 (재는 값이 섞이지 않게).
pub fn busy() -> bool {
    BUSY.load(Ordering::Relaxed)
}

struct BusyGuard;
impl BusyGuard {
    fn take() -> Option<Self> {
        BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| BusyGuard)
    }
}
impl Drop for BusyGuard {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchResult {
    pub id: u64,
    pub at: String,
    /// 상대 핸들 (별명@6글자)
    pub peer: String,
    /// 경로 종류 키: lan / direct / relay / other
    pub path: String,
    /// 이 PC(보내는 쪽) 설정
    pub cc: String,
    pub window: String,
    pub limit_mbps: u32,
    /// 받는 쪽 창 설정 (받는 창은 받는 쪽이 정한다)
    pub peer_window: String,
    pub bytes: u64,
    pub secs: f64,
    pub mbps: f64,
    pub rtt_ms: f64,
    pub rtt_min_ms: f64,
    pub cwnd_max: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub loss_pct: f64,
    /// 시간 제한으로 크기를 다 못 채우고 끝냄
    pub time_capped: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Reply {
    bytes: u64,
    secs: f64,
    cc: String,
    window: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressEv {
    sent: u64,
    total: u64,
    secs: f64,
    mbps: f64,
    path: &'static str,
    rtt_ms: f64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingEv {
    handle: String,
    max_bytes: u64,
}

/// 재현 가능한 무작위 데이터 1 MiB (xorshift). 압축이 안 되는 데이터라 실제 영상·압축 파일과 비슷하다.
fn noise() -> Arc<Vec<u8>> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut v = Vec::with_capacity(BUF);
    while v.len() < BUF {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    Arc::new(v)
}

fn friendly_connect_error(e: &str, why: Fail, mode: net::NetMode) -> String {
    let l = e.to_lowercase();
    if l.contains("alpn") || l.contains("application protocol") || l.contains("no_application_protocol") {
        "상대 P2PS가 속도 시험을 지원하지 않아요 (데스크톱 앱 v0.4.0 이상끼리만 돼요).".into()
    } else {
        connect::message(why, mode, false)
    }
}

#[derive(Default)]
struct Agg {
    n: u32,
    rtt_sum: f64,
    rtt_min: f64,
    cwnd_max: u64,
    last: Option<net::QuicSample>,
    path: Option<PathKind>,
}

impl Agg {
    fn add(&mut self, s: net::QuicSample, path: Option<PathKind>) {
        if s.rtt_ms > 0.0 {
            self.n += 1;
            self.rtt_sum += s.rtt_ms;
            self.rtt_min = if self.rtt_min == 0.0 { s.rtt_ms } else { self.rtt_min.min(s.rtt_ms) };
        }
        self.cwnd_max = self.cwnd_max.max(s.cwnd);
        self.last = Some(s);
        if path.is_some() {
            self.path = path;
        }
    }
}

pub fn cancel() {
    CANCEL.store(true, Ordering::Relaxed);
}

/// 속도 시험 보내기. `cc`를 주면 이번 시험만 그 혼잡 제어로 (세 가지 비교용).
pub async fn run(app: &AppHandle, ep: &Endpoint, peer_hex: &str, max_bytes: u64, max_secs: u64, cc: Option<Cc>) -> Result<BenchResult, String> {
    let st = app.state::<App>();
    if st.current().is_some() {
        return Err("주고받는 중에는 속도 시험을 할 수 없어요.".into());
    }
    let Some(_guard) = BusyGuard::take() else {
        return Err("이미 속도 시험 중이에요.".into());
    };
    CANCEL.store(false, Ordering::Relaxed);
    let id: EndpointId = peer_hex.parse().map_err(|_| "기기 ID가 올바르지 않아요.".to_string())?;
    let max_bytes = max_bytes.clamp(1 << 20, MAX_BYTES);
    let max_secs = max_secs.clamp(3, 120);
    let mut x: Xfer = prefs::xfer(app);
    // 속도 시험은 무엇으로 쟀는지가 분명해야 하므로 "자동"이면 CUBIC.
    x.cc = cc.unwrap_or(x.cc).or_cubic();
    let addr = EndpointAddr::new(id).with_addrs(st.nearby.addrs_of(&id).into_iter().map(TransportAddr::Ip));
    let name = st
        .trusted_valid(peer_hex)
        .map(|t| t.name)
        .filter(|n| !n.is_empty())
        .or_else(|| st.nearby.name_of(&id))
        .or_else(|| st.known_name(peer_hex))
        .unwrap_or_default();
    let handle = state::handle(&name, peer_hex);

    let conn = match tokio::time::timeout(CONNECT_TIMEOUT, prefs::connect_with(ep, addr, p2ps_core::ALPN_BENCH, x)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            st.nearby.log(&format!("속도 시험: 연결 오류 원문: {e:#}"));
            return Err(friendly_connect_error(&e.to_string(), (&e).into(), st.mode));
        }
        Err(_) => return Err(connect::message(Fail::Timeout, st.mode, false)),
    };
    let r = run_on(app, &conn, &handle, max_bytes, max_secs, x).await;
    conn.close(net::CLOSE_OK, b"bench done");
    let result = r?;
    st.update_ui(|u| {
        u.bench.insert(0, result.clone());
        u.bench.truncate(KEEP);
    });
    Ok(result)
}

async fn run_on(app: &AppHandle, conn: &Connection, handle: &str, max_bytes: u64, max_secs: u64, x: Xfer) -> Result<BenchResult, String> {
    let (mut ctl_tx, mut ctl_rx) = conn.open_bi().await.map_err(|e| net::explain_close(&e))?;
    let mut hdr = Vec::with_capacity(17);
    hdr.extend_from_slice(MAGIC);
    hdr.extend_from_slice(&max_bytes.to_le_bytes());
    hdr.push(STREAMS);
    ctl_tx.write_all(&hdr).await.map_err(|e| e.to_string())?;

    let data = noise();
    let sent = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let deadline = start + Duration::from_secs(max_secs);
    let pacer = Arc::new(Pacer::default());
    let capped = Arc::new(AtomicBool::new(false));
    let per = max_bytes / STREAMS as u64;
    let mut workers = tokio::task::JoinSet::new();
    for i in 0..STREAMS {
        let (conn, data, sent, pacer, capped) = (conn.clone(), data.clone(), sent.clone(), pacer.clone(), capped.clone());
        let mut left = if i == 0 { per + max_bytes % STREAMS as u64 } else { per };
        workers.spawn(async move {
            let mut s = conn.open_uni().await.map_err(|e| net::explain_close(&e))?;
            while left > 0 {
                if Instant::now() >= deadline || CANCEL.load(Ordering::Relaxed) {
                    capped.store(true, Ordering::Relaxed);
                    break;
                }
                let n = left.min(BUF as u64) as usize;
                pacer.wait(n as u64).await;
                s.write_all(&data[..n]).await.map_err(|e| e.to_string())?;
                sent.fetch_add(n as u64, Ordering::Relaxed);
                left -= n as u64;
            }
            s.finish().map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        });
    }

    // 0.25초마다 QUIC 상태를 재고 화면에 진행률을 보낸다.
    let agg = Arc::new(Mutex::new(Agg::default()));
    let sampler = {
        let (conn, agg, sent, app) = (conn.clone(), agg.clone(), sent.clone(), app.clone());
        tokio::spawn(async move {
            let mut last = (Instant::now(), 0u64);
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let path = net::selected_path(&conn).map(|p| p.0);
                if let Some(s) = net::quic_sample(&conn) {
                    agg.lock().expect("agg").add(s, path);
                }
                let now_sent = sent.load(Ordering::Relaxed);
                let dt = last.0.elapsed().as_secs_f64().max(0.001);
                let mbps = (now_sent - last.1) as f64 * 8.0 / dt / 1e6;
                last = (Instant::now(), now_sent);
                let rtt = agg.lock().expect("agg").last.map(|s| s.rtt_ms).unwrap_or(0.0);
                let _ = app.emit(
                    "bench:progress",
                    ProgressEv { sent: now_sent, total: max_bytes, secs: start.elapsed().as_secs_f64(), mbps, path: path.map(crate::session::kind_key).unwrap_or("other"), rtt_ms: rtt },
                );
            }
        })
    };

    let mut err = None;
    while let Some(r) = workers.join_next().await {
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => err = err.or(Some(e)),
            Err(e) => err = err.or(Some(e.to_string())),
        }
    }
    if let Some(e) = err {
        sampler.abort();
        return Err(format!("속도 시험이 멈췄어요: {e}"));
    }
    let _ = ctl_tx.finish();
    // 받는 쪽이 다 받았다고 답할 때 = 끝 (마지막 ACK 왕복 포함).
    let reply = tokio::time::timeout(RECV_TIMEOUT, ctl_rx.read_to_end(4096)).await;
    sampler.abort();
    let secs = start.elapsed().as_secs_f64();
    let reply: Reply = match reply {
        Ok(Ok(b)) => serde_json::from_slice(&b).map_err(|_| "받는 쪽 답을 읽지 못했어요.".to_string())?,
        Ok(Err(e)) => return Err(format!("받는 쪽이 답하지 않았어요: {e}")),
        Err(_) => return Err("받는 쪽 답을 기다리다 시간이 지났어요.".into()),
    };
    if let Some(s) = net::quic_sample(conn) {
        let path = net::selected_path(conn).map(|p| p.0);
        agg.lock().expect("agg").add(s, path);
    }
    let a = agg.lock().expect("agg");
    let last = a.last.unwrap_or_default();
    let bytes = reply.bytes;
    let loss_pct = if last.sent_packets > 0 { last.lost_packets as f64 * 100.0 / last.sent_packets as f64 } else { 0.0 };
    Ok(BenchResult {
        id: chrono::Utc::now().timestamp_millis() as u64,
        at: crate::records::now_full(),
        peer: handle.to_string(),
        path: a.path.map(crate::session::kind_key).unwrap_or("other").to_string(),
        cc: x.cc.label().to_string(),
        window: x.window.label().to_string(),
        limit_mbps: x.limit_mbps,
        peer_window: reply.window,
        bytes,
        secs,
        mbps: bytes as f64 * 8.0 / secs.max(0.001) / 1e6,
        rtt_ms: if a.n > 0 { a.rtt_sum / a.n as f64 } else { last.rtt_ms },
        rtt_min_ms: a.rtt_min,
        cwnd_max: a.cwnd_max,
        sent_packets: last.sent_packets,
        lost_packets: last.lost_packets,
        loss_pct,
        time_capped: capped.load(Ordering::Relaxed),
    })
}

/// 받는 쪽: 문 앞 검사 → 읽고 버리기 → 결과 답하기.
pub async fn handle_incoming(app: AppHandle, conn: Connection) {
    let st = app.state::<App>();
    let peer_hex = conn.remote_id().to_string();
    if st.current().is_some() {
        conn.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
        return;
    }
    if st.trusted_valid(&peer_hex).is_none() && !st.nearby.is_discoverable() {
        conn.close(net::CLOSE_REJECTED, net::REJECT_NOT_ACCEPTING);
        return;
    }
    let Some(_guard) = BusyGuard::take() else {
        conn.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
        return;
    };
    let name = st
        .trusted_valid(&peer_hex)
        .map(|t| t.name)
        .filter(|n| !n.is_empty())
        .or_else(|| st.nearby.name_of(&conn.remote_id()))
        .or_else(|| st.known_name(&peer_hex))
        .unwrap_or_default();
    let handle = state::handle(&name, &peer_hex);
    let r = tokio::time::timeout(RECV_TIMEOUT, receive(&app, &conn, &handle)).await;
    let _ = app.emit("bench:incoming-done", handle.clone());
    match r {
        Ok(Ok(())) => {
            let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
        }
        _ => conn.close(net::CLOSE_OK, b"bench end"),
    }
}

async fn receive(app: &AppHandle, conn: &Connection, handle: &str) -> Result<(), String> {
    let (mut ctl_tx, mut ctl_rx) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi())
        .await
        .map_err(|_| "시작 신호가 오지 않았어요".to_string())?
        .map_err(|e| e.to_string())?;
    let mut hdr = [0u8; 17];
    ctl_rx.read_exact(&mut hdr).await.map_err(|e| e.to_string())?;
    if &hdr[..8] != MAGIC {
        return Err("속도 시험 신호가 아니에요".into());
    }
    let max = u64::from_le_bytes(hdr[8..16].try_into().expect("8 bytes"));
    let streams = hdr[16];
    if max > MAX_BYTES || streams == 0 || streams > 16 {
        return Err("속도 시험 크기가 너무 커요".into());
    }
    let _ = app.emit("bench:incoming", IncomingEv { handle: handle.to_string(), max_bytes: max });
    let total = Arc::new(AtomicU64::new(0));
    let mut first: Option<Instant> = None;
    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..streams {
        let mut s = conn.accept_uni().await.map_err(|e| e.to_string())?;
        first.get_or_insert_with(Instant::now);
        let total = total.clone();
        readers.spawn(async move {
            loop {
                match s.read_chunk(BUF).await {
                    Ok(Some(c)) => {
                        let n = total.fetch_add(c.len() as u64, Ordering::Relaxed) + c.len() as u64;
                        if n > max {
                            return Err("약속한 크기보다 많이 왔어요".to_string());
                        }
                    }
                    Ok(None) => return Ok(()),
                    Err(e) => return Err(e.to_string()),
                }
            }
        });
    }
    while let Some(r) = readers.join_next().await {
        r.map_err(|e| e.to_string())??;
    }
    let x = prefs::xfer(app);
    let reply = Reply {
        bytes: total.load(Ordering::Relaxed),
        secs: first.map(|f| f.elapsed().as_secs_f64()).unwrap_or(0.0),
        cc: x.cc.label().into(),
        window: x.window.label().into(),
    };
    let b = serde_json::to_vec(&reply).map_err(|e| e.to_string())?;
    ctl_tx.write_all(&b).await.map_err(|e| e.to_string())?;
    ctl_tx.finish().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_is_not_compressible_looking() {
        let d = noise();
        assert_eq!(d.len(), BUF);
        // 바이트 값이 고르게 나오는지 (0만 있는 파일처럼 압축되지 않게)
        let mut seen = [0u32; 256];
        for b in d.iter() {
            seen[*b as usize] += 1;
        }
        assert!(seen.iter().all(|&c| c > 3000 && c < 5200), "{:?}", &seen[..8]);
    }

    #[test]
    fn friendly_errors() {
        assert!(friendly_connect_error("peer doesn't support any known protocol: no application protocol", Fail::Other, net::NetMode::Normal).contains("v0.4.0"));
        assert!(friendly_connect_error("timed out", Fail::Other, net::NetMode::Normal).contains("연결하지 못했어요"));
    }
}
