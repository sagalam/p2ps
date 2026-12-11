//! 주변 기기 (같은 LAN, mDNS) — 2026-12-11 사용자 결정 U8·U9.
//!
//! - **찾기**는 앱이 켜져 있는 동안 늘 한다(알리지 않는 mDNS 인스턴스, 엔드포인트 주소 찾기에도 등록).
//! - **알리기**는 "주변 기기로 탐색"을 켰을 때만 한다(따로 만든 인스턴스, 끄면 없앤다).
//!   알리는 내용: P2PS 전용 서비스 이름 + **같은 LAN 주소만**(공인 IP·중계 서버 주소 빼기) + 별명.
//!   handoff D34가 걱정한 "공인 IP 노출", "모든 iroh 앱이 같은 서비스 이름"을 둘 다 피한다.
//! - 별명은 엔드포인트의 주소 찾기용 사용자 데이터(n0 DNS에도 올라감)에 넣지 않고, mDNS 알림에만 넣는다.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use iroh::address_lookup::{AddressLookup, EndpointData, UserData};
use iroh::{Endpoint, EndpointId, TransportAddr, Watcher};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use p2ps_core::net::{self, NetMode};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::state::{self, App};

/// P2PS 전용 mDNS 서비스 이름 (`_p2ps0._udp.local`).
pub const SERVICE: &str = "p2ps0";
/// 알림의 사용자 데이터 머리말: `p2ps1;desktop;<별명>`.
const UD_PREFIX: &str = "p2ps1;";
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
    addrs: Vec<SocketAddr>,
}

pub struct Nearby {
    browse: Mutex<Option<MdnsAddressLookup>>,
    adv: Mutex<Option<MdnsAddressLookup>>,
    mode: Mutex<DiscoverMode>,
    until: Mutex<Option<Instant>>,
    found: Mutex<HashMap<EndpointId, Found>>,
    generation: AtomicU64,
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
        }
    }
}

fn ten_minutes() -> Duration {
    // 시험용: P2PS_TEST_DISCOVER_SECS로 줄일 수 있다.
    std::env::var("P2PS_TEST_DISCOVER_SECS").ok().and_then(|v| v.parse().ok()).map(Duration::from_secs).unwrap_or(TEN_MINUTES)
}

/// 알려도 되는 주소: 같은 LAN 주소만 (시험용 `--local-only`는 루프백만 빼고 다).
fn publishable(addr: &SocketAddr, local_only: bool) -> bool {
    let ip = addr.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return false;
    }
    local_only || net::is_lan_ip(ip)
}

fn user_data(name: &str) -> Option<UserData> {
    format!("{UD_PREFIX}desktop;{name}").parse().ok()
}

/// 알림의 사용자 데이터에서 별명을 꺼낸다. P2PS 알림이 아니면 None.
fn parse_user_data(ud: Option<&UserData>) -> Option<String> {
    let s = ud?.as_ref();
    let rest = s.strip_prefix(UD_PREFIX)?;
    let name = rest.split_once(';').map(|(_, n)| n).unwrap_or("");
    Some(p2ps_core::sanitize::sanitize_display_name(name))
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
    let found: Vec<(EndpointId, String)> = st.nearby.found.lock().expect("found").iter().map(|(k, v)| (*k, v.name.clone())).collect();
    let mut out: Vec<NearbyDevice> = found
        .into_iter()
        .map(|(id, name)| {
            let id = id.to_string();
            NearbyDevice { handle: state::handle(&name, &id), trusted: st.trusted_valid(&id).is_some(), id, name }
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
    let browse = match MdnsAddressLookup::builder().service_name(SERVICE).advertise(false).build(ep.id()) {
        Ok(m) => m,
        Err(e) => {
            tracing_line(app, &format!("주변 기기 찾기를 시작하지 못했어요: {e}"));
            return;
        }
    };
    if let Ok(lookup) = ep.address_lookup() {
        lookup.add(browse.clone());
    }
    *st.nearby.browse.lock().expect("browse") = Some(browse.clone());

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
                    let Some(name) = parse_user_data(endpoint_info.data.user_data()) else { continue };
                    let addrs: Vec<SocketAddr> = endpoint_info.data.ip_addrs().copied().collect();
                    if addrs.is_empty() {
                        st.nearby.found.lock().expect("found").remove(&endpoint_info.endpoint_id);
                    } else {
                        st.nearby.found.lock().expect("found").insert(endpoint_info.endpoint_id, Found { name, addrs });
                    }
                    emit_list(&app2);
                }
                DiscoveryEvent::Expired { endpoint_id } if st.nearby.found.lock().expect("found").remove(&endpoint_id).is_some() => {
                    emit_list(&app2);
                }
                _ => {}
            }
        }
    });

    // 주소가 바뀌면(와이파이를 옮김 등) 알림을 다시 낸다.
    let (app3, ep3) = (app.clone(), ep.clone());
    tauri::async_runtime::spawn(async move {
        let mut w = ep3.watch_addr();
        while w.updated().await.is_ok() {
            publish(&app3, &ep3);
        }
    });
}

fn tracing_line(app: &AppHandle, s: &str) {
    let _ = app.emit("notice-global", s.to_string());
}

/// 알리는 중이면 지금 주소·별명으로 다시 알린다.
pub fn publish(app: &AppHandle, ep: &Endpoint) {
    let st = app.state::<App>();
    let guard = st.nearby.adv.lock().expect("adv");
    let Some(adv) = guard.as_ref() else { return };
    let local_only = st.mode == NetMode::LocalOnly;
    let addrs: Vec<TransportAddr> = ep.addr().ip_addrs().filter(|a| publishable(a, local_only)).map(|a| TransportAddr::Ip(*a)).collect();
    let mut data = EndpointData::new(addrs);
    data.set_user_data(user_data(&st.nickname()));
    adv.publish(&data);
}

/// "주변 기기로 탐색" 바꾸기.
pub fn set_mode(app: &AppHandle, ep: Option<&Endpoint>, mode: DiscoverMode) -> Result<ModeInfo, String> {
    let st = app.state::<App>();
    let generation = st.nearby.generation.fetch_add(1, Ordering::Relaxed) + 1;
    *st.nearby.mode.lock().expect("mode") = mode;
    *st.nearby.until.lock().expect("until") = None;
    if mode == DiscoverMode::Off {
        // 없애면 알림이 멈추고, 다른 PC 목록에서는 잠시 뒤 사라진다.
        st.nearby.adv.lock().expect("adv").take();
    } else {
        let ep = ep.ok_or("네트워크를 아직 열지 않았어요")?;
        {
            let mut adv = st.nearby.adv.lock().expect("adv");
            if adv.is_none() {
                let m = MdnsAddressLookup::builder()
                    .service_name(SERVICE)
                    .advertise(true)
                    .build(ep.id())
                    .map_err(|e| format!("주변 기기로 알리지 못했어요: {e}"))?;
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
        let ud = user_data("민수 노트북").unwrap();
        assert_eq!(parse_user_data(Some(&ud)).as_deref(), Some("민수 노트북"));
        let other: UserData = "something-else".parse().unwrap();
        assert_eq!(parse_user_data(Some(&other)), None);
        assert_eq!(parse_user_data(None), None);
        // 상대가 이상한 별명을 보내도 정리한다
        let bad: UserData = "p2ps1;desktop;a@b\u{202e}c".parse().unwrap();
        assert_eq!(parse_user_data(Some(&bad)).as_deref(), Some("abc"));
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
}
