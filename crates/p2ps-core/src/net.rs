//! iroh 엔드포인트, 티켓, 현재 연결 경로 판별.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use iroh::endpoint::{Connection, ConnectionError, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, TransportAddr, Watcher};
use iroh_tickets::{Ticket, endpoint::EndpointTicket};
use tokio::sync::mpsc;

use crate::ALPN;
use crate::relays::RelayChoice;

/// 정상 종료.
pub const CLOSE_OK: VarInt = VarInt::from_u32(0);
/// SP가 첫 연결 승인을 거절함 (D20).
pub const CLOSE_REJECTED: VarInt = VarInt::from_u32(2);
/// 오류로 종료.
pub const CLOSE_ERROR: VarInt = VarInt::from_u32(3);
/// 사용자가 그만둠 (Ctrl+C, 나중 UI의 [취소]). 상대에게 바로 알린다 (v0.1.2~).
pub const CLOSE_CANCELED: VarInt = VarInt::from_u32(4);
/// `CLOSE_REJECTED`의 이유: 보내는 쪽이 지금 보내는 중이 아님 (지난 티켓).
pub const REJECT_NOT_SENDING: &[u8] = b"not-sending";
/// `CLOSE_REJECTED`의 이유: 보내는 쪽이 이미 다른 PC와 주고받는 중.
pub const REJECT_BUSY: &[u8] = b"busy";
/// `CLOSE_REJECTED`의 이유: 받는 쪽이 밀어 받기를 받지 않는 상태 (주변 기기로 탐색 꺼짐 + 신뢰하는 기기 아님).
pub const REJECT_NOT_ACCEPTING: &[u8] = b"not-accepting";

/// 네트워크 동작 방식.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetMode {
    /// 기본: n0 프리셋(공용 릴레이 + 주소 조회). 직통이 되면 직통으로 옮겨 간다.
    Normal,
    /// 이 기기의 IP 전송을 꺼서 **중계 서버 경유만** 쓴다 (시연·T4 보조용).
    ForceRelay,
    /// 릴레이·주소 조회 없이 같은 네트워크 직통만 쓴다 (인터넷 없는 LAN·개발 테스트용).
    LocalOnly,
}

/// 엔드포인트를 만든다. `listen`이면 P2PS ALPN으로 들어오는 연결을 받는다 (SP).
///
/// mDNS(LAN 기기 발견)는 켜지 않는다 (D34).
pub async fn bind(secret: SecretKey, mode: NetMode, relays: &RelayChoice, listen: bool) -> Result<Endpoint> {
    let alpns = if listen { vec![ALPN.to_vec()] } else { Vec::new() };
    bind_with_alpns(secret, mode, relays, alpns).await
}

/// `bind`와 같지만 받을 ALPN 목록을 직접 정한다 (데스크톱 앱: 끌어 받기 + 밀어 받기 + 신뢰).
pub async fn bind_with_alpns(secret: SecretKey, mode: NetMode, relays: &RelayChoice, alpns: Vec<Vec<u8>>) -> Result<Endpoint> {
    let mut b = match mode {
        NetMode::LocalOnly => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
        NetMode::Normal | NetMode::ForceRelay => {
            let mut b = Endpoint::builder(presets::N0);
            if let RelayChoice::Remote { urls } = relays {
                b = b.relay_mode(RelayMode::custom(urls.clone()));
            }
            b
        }
    };
    if mode == NetMode::ForceRelay {
        b = b.clear_ip_transports();
    }
    b = b.secret_key(secret);
    if !alpns.is_empty() {
        b = b.alpns(alpns);
    }
    b.bind().await.context("iroh 엔드포인트를 열지 못했어요")
}

/// 티켓을 만들기 전에 주소가 모일 때까지 잠깐 기다린다.
pub async fn wait_ready(ep: &Endpoint, mode: NetMode) {
    if mode != NetMode::LocalOnly {
        // 홈 릴레이 연결 (중계 경로와 홀 펀칭 조율에 필요)
        let _ = tokio::time::timeout(Duration::from_secs(8), ep.online()).await;
    }
    if mode != NetMode::ForceRelay {
        let deadline = Instant::now() + Duration::from_secs(3);
        while ep.addr().ip_addrs().next().is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// 이 엔드포인트의 티켓 (D51: `iroh-tickets`의 엔드포인트 티켓 그대로).
pub fn make_ticket(ep: &Endpoint) -> String {
    EndpointTicket::new(ep.addr()).encode_string()
}

fn strip_quotes(s: &str) -> &str {
    s.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`')
}

/// 티켓처럼 보이는 문자열인지 (해석까지는 안 한다). 명령 입력 실수 안내·UI 붙여넣기 확인용.
///
/// iroh-tickets 엔드포인트 티켓은 `endpoint` + 소문자 base32 문자열이다.
pub fn looks_like_ticket(s: &str) -> bool {
    let s = strip_quotes(s);
    s.len() >= 40 && s.starts_with("endpoint") && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// 티켓 문자열을 해석한다. 앞뒤 공백·따옴표는 무시한다.
pub fn parse_ticket(s: &str) -> Result<EndpointAddr> {
    let s = strip_quotes(s);
    let t = EndpointTicket::decode_string(s).context("티켓 형식이 틀려요. 보내는 PC에 나온 문자열을 통째로 복사했는지 확인해 주세요")?;
    Ok(t.endpoint_addr().clone())
}

/// 연결 경로 종류 (§2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// 같은 LAN에서 TS 없이.
    Lan,
    /// 같은 LAN이 아닌 환경에서 TS 없이 (공인 주소 직접 / 홀 펀칭).
    Direct,
    /// TS를 거쳐서.
    Relay,
    Other,
}

impl PathKind {
    pub fn label(self) -> &'static str {
        match self {
            PathKind::Lan => "LAN 직통 연결",
            PathKind::Direct => "기기 간 직통",
            PathKind::Relay => "중계 서버 경유",
            PathKind::Other => "기타 경로",
        }
    }
}

/// 같은 LAN 안에서만 쓰는 주소인지 (사설·링크 로컬·루프백·ULA). 주변 기기 알림에 이 주소만 넣는다.
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_lan_ip(IpAddr::V4(v4));
            }
            let s0 = v.segments()[0];
            v.is_loopback() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80
        }
    }
}

/// 주소들 가운데 사설 LAN IPv4만, 겹치지 않게 순서대로 (v0.6.4). 루프백·VPN(100.64/10)·공인 주소는 뺀다.
pub fn lan_v4_of(addrs: impl IntoIterator<Item = IpAddr>) -> Vec<std::net::Ipv4Addr> {
    let mut v: Vec<std::net::Ipv4Addr> = addrs
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(v6) => v6.to_ipv4_mapped(),
        })
        .filter(|v4| is_lan_ip(IpAddr::V4(*v4)) && !v4.is_loopback())
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 이 PC가 LAN에 붙어 있는 IPv4 주소들 = 주변 기기 알림(mDNS)을 보내고 들을 어댑터 (v0.6.4).
///
/// 운영체제가 고른 어댑터 하나만 쓰면, 모바일 핫스팟을 켠 노트북은 알림이 핫스팟 쪽으로만 나가 같은 공유기의 PC가 못 본다.
///
/// (v0.7.0) "중계 서버만"이면 IP 전송을 꺼서 엔드포인트에 주소가 없다. 그때는 운영체제에 직접 묻는다(iroh가 쓰는 것과 같은 함수).
pub fn lan_v4(ep: &Endpoint) -> Vec<std::net::Ipv4Addr> {
    let of_ep = lan_v4_of(ep.addr().ip_addrs().map(|a| a.ip()));
    if of_ep.is_empty() { lan_v4_of(netwatch::ip::LocalAddresses::new().regular) } else { of_ep }
}

/// `100.64.0.0/10` (통신사 공유 주소 CGNAT). Tailscale, Cloudflare WARP(Zero Trust) 같은
/// VPN도 이 대역을 가상 주소로 쓴다.
pub fn is_shared_or_vpn_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v) => v.to_ipv4_mapped().is_some_and(|v4| is_shared_or_vpn_ip(IpAddr::V4(v4))),
    }
}

/// 엔드포인트 주소 중 VPN으로 보이는 게 있는지 (측정 전에 경고하려고).
pub fn looks_like_vpn(ep: &Endpoint) -> bool {
    ep.addr().ip_addrs().any(|sa| is_shared_or_vpn_ip(sa.ip()))
}

/// 주소 하나를 경로 종류로 분류한다.
pub fn classify(addr: &TransportAddr) -> (PathKind, String) {
    match addr {
        TransportAddr::Relay(url) => (PathKind::Relay, url.to_string()),
        TransportAddr::Ip(sa) => {
            let kind = if is_lan_ip(sa.ip()) { PathKind::Lan } else { PathKind::Direct };
            let note = if is_shared_or_vpn_ip(sa.ip()) { " · VPN 또는 통신사 공유 주소" } else { "" };
            (kind, format!("{sa}{note}"))
        }
        other => (PathKind::Other, format!("{other:?}")),
    }
}

/// 지금 데이터가 오가는(선택된) 경로.
pub fn selected_path(conn: &Connection) -> Option<(PathKind, String)> {
    let paths = conn.paths();
    let p = paths.iter().find(|p| p.is_selected())?;
    Some(classify(p.remote_addr()))
}

/// 지금 경로의 QUIC 상태 한 번 재기 (RTT·혼잡 창·보낸·잃은 패킷). 전송 방식 비교용.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuicSample {
    pub rtt_ms: f64,
    pub cwnd: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub lost_bytes: u64,
    /// 혼잡 제어가 추정한 회선 대역폭 (비트/초). BBR3만 알려 준다 (v0.5.1).
    pub bw_est_bps: Option<u64>,
}

pub fn quic_sample(conn: &Connection) -> Option<QuicSample> {
    let paths = conn.paths();
    let p = paths.iter().find(|p| p.is_selected())?;
    let cwnd = conn.congestion_state(p.id()).map(|c| c.window()).unwrap_or(0);
    let ps = p.stats();
    let st = conn.stats();
    Some(QuicSample {
        rtt_ms: ps.rtt.as_secs_f64() * 1000.0,
        cwnd,
        sent_packets: st.sent_packets,
        lost_packets: st.lost_packets,
        lost_bytes: st.lost_bytes,
        bw_est_bps: ps.bandwidth_estimate,
    })
}

/// 압축 조절기가 쓰는 형태로 (v0.5.1).
pub fn net_sample(conn: &Connection) -> Option<crate::compress::NetSample> {
    let q = quic_sample(conn)?;
    Some(crate::compress::NetSample {
        rtt: q.rtt_ms / 1000.0,
        cwnd: q.cwnd,
        bw_est: q.bw_est_bps.map(|b| b as f64 / 8.0),
        sent_packets: q.sent_packets,
        lost_packets: q.lost_packets,
    })
}

/// 경로가 바뀔 때마다 알려 준다. `elapsed`는 연결 시작부터의 시간.
#[derive(Debug, Clone)]
pub struct PathChange {
    pub elapsed: Duration,
    pub kind: PathKind,
    pub addr: String,
}

/// 연결의 선택 경로를 200ms마다 확인해, 바뀌면 `tx`로 보낸다. 연결이 닫히면 끝난다.
pub fn spawn_path_monitor(conn: Connection, start: Instant, tx: mpsc::UnboundedSender<PathChange>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last: Option<(PathKind, String)> = None;
        loop {
            if conn.close_reason().is_some() {
                break;
            }
            let cur = selected_path(&conn);
            if cur.is_some() && cur != last {
                let (kind, addr) = cur.clone().expect("checked");
                if tx.send(PathChange { elapsed: start.elapsed(), kind, addr }).is_err() {
                    break;
                }
                last = cur;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
}

/// iroh 진단 리포트(NAT 종류, UDP 가능 여부, 릴레이 지연 등)를 글자로. 최대 `wait`만큼 기다린다.
pub async fn net_report_text(ep: &Endpoint, wait: Duration) -> Option<String> {
    let mut w = ep.net_report();
    let deadline = Instant::now() + wait;
    loop {
        if let Some(r) = w.get() {
            return Some(format!("{r:#?}"));
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 중계 서버가 "속도 제한 중"(RateLimited)이라고 알린 적이 있는지.
///
/// iroh 1.6.0은 릴레이가 보낸 `Status::RateLimited`를 연결마다 한 번 세어
/// `relay_conns_ratelimited` 지표에 남긴다(경고 로그도 남김). n0 공용 릴레이는 속도 제한이 있다(실측 약 1 Mbps, L4 — 12/25에는 약 0.39 Mbps).
pub fn relay_rate_limited(ep: &Endpoint) -> u64 {
    ep.metrics().socket.relay_conns_ratelimited.get()
}

/// 연결 종료 이유를 사람이 읽을 문장으로.
pub fn explain_close(err: &ConnectionError) -> String {
    match err {
        // 데스크톱 앱(v0.2.0~)은 보내는 중이 아닐 때·다른 PC와 주고받는 중일 때 들어온 연결을 이유와 함께 거절한다.
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_REJECTED && &c.reason[..] == REJECT_NOT_SENDING => {
            "보내는 PC가 지금은 보내는 중이 아니에요. 보내는 PC에서 파일을 고른 뒤 새로 나온 티켓을 받아 주세요".into()
        }
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_REJECTED && &c.reason[..] == REJECT_BUSY => {
            "상대 PC가 다른 PC와 주고받는 중이에요. 끝난 뒤에 다시 해 주세요".into()
        }
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_REJECTED && &c.reason[..] == REJECT_NOT_ACCEPTING => {
            "상대 PC가 지금은 받지 않아요. 상대가 설정 → 주변 기기에서 \"주변 기기로 탐색\"을 켜거나, 서로 신뢰하는 기기여야 해요".into()
        }
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_REJECTED => "보내는 PC가 연결을 거절했어요".into(),
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_CANCELED => "상대가 전송을 그만뒀어요 (Ctrl+C 또는 취소)".into(),
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_ERROR => {
            format!("상대 쪽에서 오류가 나서 연결을 닫았어요 ({})", String::from_utf8_lossy(&c.reason))
        }
        ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_OK => "상대가 연결을 닫았어요 (정상 종료)".into(),
        ConnectionError::ApplicationClosed(c) => {
            format!("상대가 연결을 닫았어요 (코드 {}, {})", c.error_code, String::from_utf8_lossy(&c.reason))
        }
        ConnectionError::TimedOut => "응답이 없어 연결이 끊겼어요 (시간 초과 — 상대 창이 꺼졌거나 네트워크가 끊겼을 수 있어요)".into(),
        ConnectionError::LocallyClosed => "이쪽에서 연결을 닫았어요".into(),
        other => format!("연결이 끊겼어요: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_classification() {
        for ip in ["192.168.0.10", "10.1.2.3", "172.16.5.5", "127.0.0.1", "169.254.1.1", "::1", "fe80::1", "fd00::5"] {
            assert!(is_lan_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.64.1.1", "2001:db8::1", "1.1.1.1"] {
            assert!(!is_lan_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(is_lan_ip("::ffff:192.168.1.1".parse().unwrap()));
    }

    #[test]
    fn lan_v4_keeps_every_lan_adapter_once() {
        let ips = ["192.168.137.1", "127.0.0.1", "192.168.0.7", "100.101.1.2", "8.8.8.8", "fe80::1", "192.168.0.7", "10.0.0.2", "169.254.3.4"];
        let got = lan_v4_of(ips.iter().map(|s| s.parse().unwrap()));
        let want: Vec<std::net::Ipv4Addr> =
            ["10.0.0.2", "169.254.3.4", "192.168.0.7", "192.168.137.1"].iter().map(|s| s.parse().unwrap()).collect();
        assert_eq!(got, want, "핫스팟과 Wi-Fi 둘 다, 루프백·VPN·공인·IPv6는 빼고, 한 번씩");
        assert!(lan_v4_of([]).is_empty());
    }

    /// "중계 서버만"이어도 LAN 어댑터를 안다 (v0.6.4에서는 0개로 나와 주변 기기 찾기가 기본 어댑터만 썼다).
    #[tokio::test]
    async fn relay_only_still_knows_lan_adapters() {
        let relays = RelayChoice::Builtin { why: "시험".into() };
        let ep = bind_with_alpns(SecretKey::generate(), NetMode::ForceRelay, &relays, vec![b"t".to_vec()]).await.unwrap();
        assert_eq!(ep.addr().ip_addrs().count(), 0);
        assert_eq!(lan_v4(&ep), lan_v4_of(netwatch::ip::LocalAddresses::new().regular));
    }

    #[test]
    fn ticket_shape() {
        let t = "endpointaalddi4gr5fcl32xp2dulfwhp55qpjzjefugicl7pjt6bohvwxda6ayaenuhi5dqom5c6l3bobztcljrfzzgk3dbpexg4mbon";
        assert!(looks_like_ticket(t));
        assert!(looks_like_ticket(&format!("\"{t}\"")));
        assert!(!looks_like_ticket("receive"));
        assert!(!looks_like_ticket("endpoint"));
        assert!(!looks_like_ticket("C:\\Users\\endpoint-file-name-that-is-long-enough-to-pass.txt"));
    }

    #[test]
    fn vpn_range() {
        for ip in ["100.64.0.1", "100.108.117.33", "100.127.255.255"] {
            assert!(is_shared_or_vpn_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["100.63.255.255", "100.128.0.0", "192.168.0.1", "8.8.8.8"] {
            assert!(!is_shared_or_vpn_ip(ip.parse().unwrap()), "{ip}");
        }
        let (k, s) = classify(&TransportAddr::Ip("100.108.117.33:60492".parse().unwrap()));
        assert_eq!(k, PathKind::Direct);
        assert!(s.contains("VPN"));
    }
}
