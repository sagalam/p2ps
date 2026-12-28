//! 주변 기기 (같은 LAN, mDNS) — 2026-12-11 사용자 결정 U8·U9.
//!
//! - **찾기**는 앱이 켜져 있는 동안 늘 한다(알리지 않는 mDNS 인스턴스, 엔드포인트 주소 찾기에도 등록).
//! - **알리기**는 "주변에 이 PC 보이기"를 켰을 때만 한다(따로 만든 인스턴스, 끄면 없앤다).
//!   알리는 내용: P2PS 전용 서비스 이름 + **같은 LAN 주소만**(공인 IP·중계 서버 주소 빼기) + 별명.
//!   handoff D34가 걱정한 "공인 IP 노출", "모든 iroh 앱이 같은 서비스 이름"을 둘 다 피한다.
//! - (v0.6.4) 찾기·알리기 모두 **LAN에 연결된 어댑터 전부**로 한다([`net::lan_v4`]). 어댑터가 바뀌면 켜진 채로 따라간다.
//!   앱을 켤 때마다 `logs`에 `p2ps-nearby-….txt`를 하나 남긴다(어댑터, 켬·끔, 발견·사라짐, 방화벽 상태).
//! - 별명은 엔드포인트의 주소 찾기용 사용자 데이터(n0 DNS에도 올라감)에 넣지 않고, mDNS 알림에만 넣는다.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use iroh::address_lookup::{AddressLookup, EndpointData, UserData};
use iroh::{Endpoint, EndpointId, TransportAddr, Watcher};
use iroh_mdns_address_lookup::{DiscoveryEvent, InterfaceStatus, MdnsAddressLookup};
use n0_future::StreamExt;
use p2ps_core::net;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::profile::Look;
use crate::slog::SessionLog;
use crate::state::{self, App};

/// P2PS 전용 mDNS 서비스 이름 (`_p2ps0._udp.local`).
pub const SERVICE: &str = "p2ps0";
/// 알림의 사용자 데이터 머리말: `p2ps1;<그림[,색]>;<별명>`. 가운데 칸은 [`crate::profile`]. v0.6.4까지는 이 칸을 안 보고,
/// v0.7.0은 `laptop`과 똑같을 때만 노트북, 나머지는 모니터로 본다.
const UD_PREFIX: &str = "p2ps1;";
/// 주변 기기 로그의 줄 수 상한 (오래 켜 두어도 파일이 끝없이 커지지 않게).
const LOG_MAX_LINES: u64 = 5000;
/// 어댑터 상태를 다시 보는 간격. 달라졌을 때만 로그에 적는다.
const STATUS_EVERY: Duration = Duration::from_secs(5);
/// "10분 동안".
const TEN_MINUTES: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscoverMode {
    Off,
    TenMinutes,
    WhileOpen,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NearbyDevice {
    pub id: String,
    pub name: String,
    pub handle: String,
    pub trusted: bool,
    /// 그 PC가 알려 온 그림·색 (v0.7.1, 옛 버전은 모니터·색 없음).
    pub look: Look,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeInfo {
    pub mode: DiscoverMode,
    /// "10분 동안"이면 남은 초.
    pub remaining: Option<u64>,
}

struct Found {
    name: String,
    look: Look,
    addrs: Vec<SocketAddr>,
}

pub struct Nearby {
    browse: Mutex<Option<MdnsAddressLookup>>,
    adv: Mutex<Option<MdnsAddressLookup>>,
    mode: Mutex<DiscoverMode>,
    until: Mutex<Option<Instant>>,
    found: Mutex<HashMap<EndpointId, Found>>,
    generation: AtomicU64,
    /// 지금 쓰는 LAN 어댑터 (v0.6.4).
    interfaces: Mutex<Vec<Ipv4Addr>>,
    log: Mutex<Option<SessionLog>>,
    log_lines: AtomicU64,
}

impl Default for Nearby {
    fn default() -> Self {
        Self {
            browse: Mutex::new(None),
            adv: Mutex::new(None),
            mode: Mutex::new(DiscoverMode::Off),
            until: Mutex::new(None),
            found: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            interfaces: Mutex::new(Vec::new()),
            log: Mutex::new(None),
            log_lines: AtomicU64::new(0),
        }
    }
}

fn ten_minutes() -> Duration {
    // 시험용: P2PS_TEST_DISCOVER_SECS로 줄일 수 있다.
    std::env::var("P2PS_TEST_DISCOVER_SECS").ok().and_then(|v| v.parse().ok()).map(Duration::from_secs).unwrap_or(TEN_MINUTES)
}

/// mDNS 인스턴스 하나를 연다. 찾기와 알리기가 같은 어댑터를 쓴다.
fn open_mdns(id: EndpointId, advertise: bool, interfaces: Vec<Ipv4Addr>) -> Result<MdnsAddressLookup, String> {
    MdnsAddressLookup::builder()
        .service_name(SERVICE)
        .advertise(advertise)
        .multicast_interfaces_v4(interfaces)
        .build(id)
        .map_err(|e| e.to_string())
}

/// 운영체제가 멀티캐스트에 고르는 어댑터의 주소. 패킷은 보내지 않는다(연결만 정함). 모르면 None.
fn default_multicast_v4() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(224, 0, 0, 251), 5353)).ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v) => Some(v),
        _ => None,
    }
}

/// 로그 한 줄: 열린 어댑터와 안 되는 어댑터.
fn status_line(what: &str, open: &[Ipv4Addr], failing: &[(Ipv4Addr, String)]) -> String {
    let list = |v: &[Ipv4Addr]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
    let mut s = format!("{what} 어댑터 {}개 열림 [{}]", open.len(), list(open));
    if !failing.is_empty() {
        let why = failing.iter().map(|(a, e)| format!("{a} ({e})")).collect::<Vec<_>>().join(", ");
        s.push_str(&format!(" · 안 됨 {}개: {why}", failing.len()));
    }
    s
}

/// 알려도 되는 주소: 같은 LAN 주소만 (시험용 `--local-only`는 루프백만 빼고 다).
fn publishable(addr: &SocketAddr, test_local: bool) -> bool {
    let ip = addr.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return false;
    }
    test_local || net::is_lan_ip(ip)
}

fn user_data(name: &str, look: &str) -> Option<UserData> {
    format!("{UD_PREFIX}{look};{name}").parse().ok()
}

/// 알림의 사용자 데이터에서 별명과 그림·색을 꺼낸다. P2PS 알림이 아니면 None.
fn parse_user_data(ud: Option<&UserData>) -> Option<(String, Look)> {
    let s = ud?.as_ref();
    let rest = s.strip_prefix(UD_PREFIX)?;
    let (kind, name) = rest.split_once(';').unwrap_or((rest, ""));
    Some((p2ps_core::sanitize::sanitize_display_name(name), Look::parse(kind)))
}

impl Nearby {
    pub fn mode_info(&self) -> ModeInfo {
        let mode = *self.mode.lock().expect("mode");
        let remaining = match mode {
            DiscoverMode::TenMinutes => self.until.lock().expect("until").map(|u| u.saturating_duration_since(Instant::now()).as_secs()),
            _ => None,
        };
        ModeInfo { mode, remaining }
    }

    /// 주변 기기 로그에 한 줄. 전송 로그가 없는 일(신뢰 신청·속도 시험)의 연결 오류도 여기에 남긴다.
    pub fn log(&self, s: &str) {
        if self.log_lines.fetch_add(1, Ordering::Relaxed) < LOG_MAX_LINES
            && let Some(l) = self.log.lock().expect("nearby log").as_ref()
        {
            l.line(s);
        }
    }

    /// 로그 파일을 놓는다 (완전 초기화에서 지우기 전에).
    pub fn close_log(&self) {
        *self.log.lock().expect("nearby log") = None;
    }

    /// 찾기에 쓰는, 실제로 열린 LAN 어댑터 수 (전송 로그용).
    pub fn open_interfaces(&self) -> usize {
        self.browse.lock().expect("browse").as_ref().map_or(0, |b| b.interface_status().open_v4().len())
    }

    pub fn is_discoverable(&self) -> bool {
        *self.mode.lock().expect("mode") != DiscoverMode::Off
    }

    /// 주변 기기에서 본 주소 (밀어 보내기·신뢰 신청 때 연결 주소로 쓴다).
    pub fn addrs_of(&self, id: &EndpointId) -> Vec<SocketAddr> {
        self.found.lock().expect("found").get(id).map(|f| f.addrs.clone()).unwrap_or_default()
    }

    pub fn name_of(&self, id: &EndpointId) -> Option<String> {
        self.found.lock().expect("found").get(id).map(|f| f.name.clone()).filter(|n| !n.is_empty())
    }
}

pub fn list(app: &AppHandle) -> Vec<NearbyDevice> {
    let st = app.state::<App>();
    let found: Vec<(EndpointId, String, Look)> = st.nearby.found.lock().expect("found").iter().map(|(k, v)| (*k, v.name.clone(), v.look.clone())).collect();
    let mut out: Vec<NearbyDevice> = found
        .into_iter()
        .map(|(id, name, look)| {
            let id = id.to_string();
            NearbyDevice { handle: state::handle(&name, &id), trusted: st.trusted_valid(&id).is_some(), id, name, look }
        })
        .collect();
    out.sort_by(|a, b| b.trusted.cmp(&a.trusted).then(a.handle.cmp(&b.handle)));
    out
}

fn emit_list(app: &AppHandle) {
    let _ = app.emit("nearby", list(app));
}

fn emit_mode(app: &AppHandle) {
    let _ = app.emit("discover-mode", app.state::<App>().nearby.mode_info());
}

/// 엔드포인트를 연 뒤 한 번: 찾기 시작 + 내 주소가 바뀌면 다시 알리기.
pub fn start(app: &AppHandle, ep: &Endpoint) {
    let st = app.state::<App>();
    *st.nearby.log.lock().expect("nearby log") = Some(SessionLog::open_nearby(&st.log_dir()));
    let interfaces = net::lan_v4(ep);
    st.nearby.log(&format!("P2PS 앱 {} / 주변 기기 (mDNS)", p2ps_core::VERSION));
    st.nearby.log(&format!(
        "LAN 어댑터 {}개 {interfaces:?} · 운영체제가 고르는 어댑터 {}",
        interfaces.len(),
        default_multicast_v4().map_or("모름".into(), |a| a.to_string())
    ));
    *st.nearby.interfaces.lock().expect("interfaces") = interfaces.clone();
    let app4 = app.clone();
    // 규칙이 수백 개라 화면을 막지 않게 따로 읽는다.
    std::thread::spawn(move || {
        app4.state::<App>().nearby.log(&crate::firewall::status().line());
    });
    let browse = match open_mdns(ep.id(), false, interfaces) {
        Ok(m) => m,
        Err(e) => {
            st.nearby.log(&format!("찾기를 시작하지 못함: {e}"));
            tracing_line(app, &format!("주변 기기 찾기를 시작하지 못했어요: {e}"));
            return;
        }
    };
    if let Ok(lookup) = ep.address_lookup() {
        lookup.add(browse.clone());
    }
    *st.nearby.browse.lock().expect("browse") = Some(browse.clone());
    tauri::async_runtime::spawn(watch_interfaces(app.clone(), ep.clone(), browse.interface_status()));

    let (app2, me) = (app.clone(), ep.id());
    tauri::async_runtime::spawn(async move {
        let mut events = browse.subscribe().await;
        while let Some(ev) = events.next().await {
            let st = app2.state::<App>();
            match ev {
                DiscoveryEvent::Discovered { endpoint_info, .. } => {
                    if endpoint_info.endpoint_id == me {
                        continue;
                    }
                    let Some((name, look)) = parse_user_data(endpoint_info.data.user_data()) else { continue };
                    crate::profile::remember(&app2, endpoint_info.endpoint_id, look.clone());
                    let addrs: Vec<SocketAddr> = endpoint_info.data.ip_addrs().copied().collect();
                    st.nearby.log(&format!("발견: {} {addrs:?}", state::handle(&name, &endpoint_info.endpoint_id.to_string())));
                    if addrs.is_empty() {
                        st.nearby.found.lock().expect("found").remove(&endpoint_info.endpoint_id);
                    } else {
                        st.nearby.found.lock().expect("found").insert(endpoint_info.endpoint_id, Found { name, look, addrs });
                    }
                    emit_list(&app2);
                }
                DiscoveryEvent::Expired { endpoint_id } => {
                    let gone = st.nearby.found.lock().expect("found").remove(&endpoint_id);
                    if let Some(f) = gone {
                        st.nearby.log(&format!("사라짐: {}", state::handle(&f.name, &endpoint_id.to_string())));
                        emit_list(&app2);
                    }
                }
                _ => {}
            }
        }
    });

    // 주소가 바뀌면(와이파이를 옮김, 핫스팟·랜선 등) 쓰는 어댑터를 맞추고 알림을 다시 낸다.
    let (app3, ep3) = (app.clone(), ep.clone());
    tauri::async_runtime::spawn(async move {
        let mut w = ep3.watch_addr();
        follow_interfaces(&app3, &ep3); // 찾기를 여는 사이에 바뀌었을 수 있다
        while w.updated().await.is_ok() {
            follow_interfaces(&app3, &ep3);
            publish(&app3, &ep3);
        }
    });
}

/// LAN 어댑터가 달라졌으면 찾기·알리기에 반영한다. 이미 찾은 기기 목록은 그대로 둔다.
fn follow_interfaces(app: &AppHandle, ep: &Endpoint) {
    let st = app.state::<App>();
    let now = net::lan_v4(ep);
    {
        let mut cur = st.nearby.interfaces.lock().expect("interfaces");
        if *cur == now {
            return;
        }
        *cur = now.clone();
    }
    st.nearby.log(&format!("LAN 어댑터가 바뀜: {}개 {now:?}", now.len()));
    for m in [&st.nearby.browse, &st.nearby.adv] {
        if let Some(m) = m.lock().expect("mdns").as_ref() {
            m.set_multicast_interfaces_v4(now.clone());
        }
    }
}

/// 어댑터가 실제로 열렸는지 보고, 달라질 때마다 로그에 적는다 (Windows에서 어댑터마다 5353을 여는지 확인하는 용도).
async fn watch_interfaces(app: AppHandle, ep: Endpoint, browse: InterfaceStatus) {
    let mut last = (String::new(), String::new());
    let mut heard_logged = false;
    let begin = Instant::now();
    loop {
        let st = app.state::<App>();
        // "중계 서버만"이면 엔드포인트가 IP 주소 변화를 알려 주지 않으므로 여기서 살핀다 (v0.7.0).
        if st.mode == net::NetMode::ForceRelay {
            follow_interfaces(&app, &ep);
        }
        let b = status_line("찾기", &browse.open_v4(), &browse.failing_v4());
        let a = st.nearby.adv.lock().expect("adv").as_ref().map(|m| m.interface_status());
        let a = a.map_or("알리기 꺼짐".to_string(), |s| status_line("알리기", &s.open_v4(), &s.failing_v4()));
        if b != last.0 {
            st.nearby.log(&b);
        }
        if a != last.1 {
            st.nearby.log(&a);
        }
        last = (b, a);
        // 알림이 하나라도 들리는지 (같은 네트워크의 다른 P2PS가 보낸 물음 포함, 이 PC가 보낸 것도 들린다).
        if !heard_logged && begin.elapsed() >= Duration::from_secs(20) {
            heard_logged = true;
            st.nearby.log(&format!("20초 동안 들은 P2PS 알림 {}개 (이 PC 것 포함)", browse.heard()));
        }
        tokio::time::sleep(STATUS_EVERY).await;
    }
}

fn tracing_line(app: &AppHandle, s: &str) {
    let _ = app.emit("notice-global", s.to_string());
}

/// 알리는 중이면 지금 주소·별명으로 다시 알린다.
pub fn publish(app: &AppHandle, ep: &Endpoint) {
    let st = app.state::<App>();
    let guard = st.nearby.adv.lock().expect("adv");
    let Some(adv) = guard.as_ref() else { return };
    let test_local = st.test_local;
    let addrs: Vec<TransportAddr> = ep.addr().ip_addrs().filter(|a| publishable(a, test_local)).map(|a| TransportAddr::Ip(*a)).collect();
    st.nearby.log(&format!("알리는 주소 {}개", addrs.len()));
    let mut data = EndpointData::new(addrs);
    data.set_user_data(user_data(&st.nickname(), &crate::prefs::get(app).me.wire()));
    adv.publish(&data);
}

/// "주변에 이 PC 보이기" 바꾸기.
pub fn set_mode(app: &AppHandle, ep: Option<&Endpoint>, mode: DiscoverMode) -> Result<ModeInfo, String> {
    let st = app.state::<App>();
    let generation = st.nearby.generation.fetch_add(1, Ordering::Relaxed) + 1;
    *st.nearby.mode.lock().expect("mode") = mode;
    *st.nearby.until.lock().expect("until") = None;
    if mode == DiscoverMode::Off {
        // 없애면 알림이 멈추고, 다른 PC 목록에서는 잠시 뒤 사라진다.
        if st.nearby.adv.lock().expect("adv").take().is_some() {
            st.nearby.log("탐색 끔 (알리기 멈춤)");
        }
    } else {
        let ep = ep.ok_or("네트워크를 아직 열지 않았어요")?;
        {
            let mut adv = st.nearby.adv.lock().expect("adv");
            if adv.is_none() {
                let m = open_mdns(ep.id(), true, net::lan_v4(ep)).map_err(|e| {
                    st.nearby.log(&format!("알리기를 시작하지 못함: {e}"));
                    format!("주변 기기로 알리지 못했어요: {e}")
                })?;
                st.nearby.log(&format!("탐색 켬 ({mode:?})"));
                *adv = Some(m);
            }
        }
        publish(app, ep);
        if mode == DiscoverMode::TenMinutes {
            let d = ten_minutes();
            *st.nearby.until.lock().expect("until") = Some(Instant::now() + d);
            let app2 = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(d).await;
                let st = app2.state::<App>();
                if st.nearby.generation.load(Ordering::Relaxed) == generation {
                    let _ = set_mode(&app2, None, DiscoverMode::Off);
                    emit_mode(&app2);
                }
            });
        }
    }
    emit_mode(app);
    Ok(st.nearby.mode_info())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_data_roundtrip() {
        let ud = user_data("민수 노트북", "tower,#4a6fb5").unwrap();
        assert_eq!(parse_user_data(Some(&ud)).unwrap().1, Look::parse("tower,#4a6fb5"));
        assert_eq!(parse_user_data(Some(&ud)).map(|x| x.0).as_deref(), Some("민수 노트북"));
        let other: UserData = "something-else".parse().unwrap();
        assert_eq!(parse_user_data(Some(&other)), None);
        assert_eq!(parse_user_data(None), None);
        // 상대가 이상한 별명을 보내도 정리한다
        let bad: UserData = "p2ps1;desktop;a@b\u{202e}c".parse().unwrap();
        assert_eq!(parse_user_data(Some(&bad)), Some(("abc".into(), Look::parse(""))));
        let laptop: UserData = "p2ps1;laptop;a;b".parse().unwrap();
        assert_eq!(parse_user_data(Some(&laptop)), Some(("a;b".into(), Look::parse("laptop"))));
    }

    #[test]
    fn only_lan_addresses() {
        let lan: SocketAddr = "192.168.0.5:1234".parse().unwrap();
        let public: SocketAddr = "8.8.8.8:1234".parse().unwrap();
        let lo: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        assert!(publishable(&lan, false));
        assert!(!publishable(&public, false));
        assert!(!publishable(&lo, false));
        assert!(publishable(&public, true));
        assert!(!publishable(&lo, true));
    }

    #[test]
    fn status_lines() {
        let (a, b): (Ipv4Addr, Ipv4Addr) = ("192.168.0.5".parse().unwrap(), "192.168.137.1".parse().unwrap());
        assert_eq!(status_line("찾기", &[a, b], &[]), "찾기 어댑터 2개 열림 [192.168.0.5, 192.168.137.1]");
        assert_eq!(status_line("찾기", &[a], &[(b, "open: x".into())]), "찾기 어댑터 1개 열림 [192.168.0.5] · 안 됨 1개: 192.168.137.1 (open: x)");
    }

    /// 이 PC의 LAN 어댑터 주소. 시험용으로 진짜 엔드포인트를 열어 앱과 같은 방법으로 얻는다.
    async fn local_ep() -> Endpoint {
        let relays = p2ps_core::relays::RelayChoice::Builtin { why: "시험".into() };
        let key = iroh::SecretKey::generate();
        let ep = net::bind_with_alpns(key, p2ps_core::net::NetMode::LocalOnly, &relays, vec![b"t".to_vec()]).await.unwrap();
        net::wait_ready(&ep, p2ps_core::net::NetMode::LocalOnly).await;
        ep
    }

    /// 어댑터마다 5353을 열 수 있고, 앱처럼 한 프로세스에서 찾기와 알리기를 같이 켜도 서로 찾는지.
    /// CI에서는 진짜 Windows에서 돈다 (v0.6.4, handoff v3.15 §3.8의 2). LAN 주소가 없는 PC에서는 건너뛴다.
    #[tokio::test(flavor = "multi_thread")]
    async fn finds_a_device_through_every_lan_adapter() {
        let ep = local_ep().await;
        let lan = net::lan_v4(&ep);
        println!("LAN 어댑터 {lan:?} · 운영체제가 고르는 어댑터 {:?}", default_multicast_v4());
        if lan.is_empty() {
            return;
        }
        let browse = open_mdns(ep.id(), false, lan.clone()).unwrap();
        assert_eq!(browse.interface_status().open_v4(), lan, "안 되는 어댑터 {:?}", browse.interface_status().failing_v4());
        let mut events = browse.subscribe().await;

        let peer = iroh::SecretKey::generate().public();
        let adv = open_mdns(peer, true, lan.clone()).unwrap();
        assert_eq!(adv.interface_status().open_v4(), lan, "같은 프로세스에서 두 번째로 열기: {:?}", adv.interface_status().failing_v4());
        let mut data = EndpointData::new(vec![TransportAddr::Ip(SocketAddr::new(lan[0].into(), 4242))]);
        data.set_user_data(user_data("시험", "desktop"));
        adv.publish(&data);
        wait_for(&mut events, peer, true).await;

        // 버퍼보다 큰 패킷(Windows에서는 받기 오류)이 와도 계속 찾아야 한다. 원본은 여기서 찾기가 통째로 멈췄다.
        let s = std::net::UdpSocket::bind((lan[0], 0)).unwrap();
        for _ in 0..5 {
            let _ = s.send_to(&[0u8; 20_000], (lan[0], 5353));
            let _ = s.send_to(&[0u8; 20_000], (Ipv4Addr::new(224, 0, 0, 251), 5353));
        }
        // 어댑터를 모두 뺐다가 다시 넣어도(핫스팟·랜선) 살아 있어야 한다.
        browse.set_multicast_interfaces_v4(vec![]);
        wait_open(&browse, &[]).await;
        browse.set_multicast_interfaces_v4(lan.clone());
        wait_open(&browse, &lan).await;

        let peer2 = iroh::SecretKey::generate().public();
        let adv2 = open_mdns(peer2, true, lan.clone()).unwrap();
        adv2.publish(&data);
        wait_for(&mut events, peer2, true).await;
        assert!(browse.interface_status().heard() > 0);
        // 탐색을 끄면 목록에서 사라진다.
        drop(adv2);
        wait_for(&mut events, peer2, false).await;
        assert!(browse.interface_status().failing_v4().is_empty(), "{:?}", browse.interface_status().failing_v4());
    }

    async fn wait_open(m: &MdnsAddressLookup, want: &[Ipv4Addr]) {
        for _ in 0..100 {
            if m.interface_status().open_v4() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("열린 어댑터 {:?}, 바란 것 {want:?}, 안 됨 {:?}", m.interface_status().open_v4(), m.interface_status().failing_v4());
    }

    async fn wait_for(events: &mut (impl n0_future::Stream<Item = DiscoveryEvent> + Unpin), who: EndpointId, found: bool) {
        let look = async {
            while let Some(ev) = events.next().await {
                match ev {
                    DiscoveryEvent::Discovered { endpoint_info, .. } if found && endpoint_info.endpoint_id == who => return,
                    DiscoveryEvent::Expired { endpoint_id } if !found && endpoint_id == who => return,
                    _ => {}
                }
            }
            panic!("찾기가 멈췄어요");
        };
        tokio::time::timeout(Duration::from_secs(30), look).await.unwrap_or_else(|_| panic!("30초 안에 {} 못 봄", if found { "발견을" } else { "사라짐을" }));
    }
}
