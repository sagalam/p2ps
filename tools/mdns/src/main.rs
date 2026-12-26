//! 앱의 주변 기기(`nearby.rs`)와 같은 방법으로 알리고 찾는다. 양쪽 다 "같은 네트워크만".
//!   recv <파일>       알리기 + 연결 받기. 기기 ID를 파일에 쓴다.
//!   send <파일>       3초 찾은 뒤 기기 ID만으로 연결하고 걸린 시간을 찍는다.
//!   watch <파일> <초>  그 기기의 발견·사라짐을 때와 함께 찍는다.
//! `ONE=1`이면 v0.6.3처럼 운영체제가 고른 어댑터 하나만 쓴다.
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use iroh::address_lookup::{AddressLookup, EndpointData};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr, Watcher};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use p2ps_core::net::{self, NetMode};
use p2ps_core::relays::RelayChoice;

fn adapters(ep: &Endpoint) -> Vec<Ipv4Addr> {
    if std::env::var("ONE").is_ok() { vec![] } else { net::lan_v4(ep) }
}

fn publish(ep: &Endpoint, m: &MdnsAddressLookup) {
    let lan = ep.addr().ip_addrs().filter(|a| net::is_lan_ip(a.ip()) && !a.ip().is_loopback()).map(|a| TransportAddr::Ip(*a)).collect();
    let mut d = EndpointData::new(lan);
    d.set_user_data("p2ps1;desktop;sim".parse().ok());
    m.publish(&d);
}

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (what, file) = (a[1].as_str(), &a[2]);
    let relays = RelayChoice::Builtin { why: "흉내".into() };
    let ep = net::bind_with_alpns(SecretKey::generate(), NetMode::LocalOnly, &relays, vec![b"t".to_vec()]).await.unwrap();
    net::wait_ready(&ep, NetMode::LocalOnly).await;
    let advertise = what == "recv";
    let m = MdnsAddressLookup::builder()
        .service_name("p2ps0")
        .advertise(advertise)
        .multicast_interfaces_v4(adapters(&ep))
        .build(ep.id())
        .unwrap();
    // 앱의 follow_interfaces와 같다: 주소가 바뀌면 어댑터를 맞추고 다시 알린다.
    let (ep2, m2) = (ep.clone(), m.clone());
    tokio::spawn(async move {
        let mut w = ep2.watch_addr();
        while w.updated().await.is_ok() {
            m2.set_multicast_interfaces_v4(adapters(&ep2));
            publish(&ep2, &m2);
        }
    });
    if advertise {
        publish(&ep, &m);
        std::fs::write(file, ep.id().to_string()).unwrap();
        while let Some(i) = ep.accept().await {
            tokio::spawn(async move {
                if let Ok(c) = i.await {
                    c.closed().await;
                }
            });
        }
        return;
    }
    let id: EndpointId = std::fs::read_to_string(file).unwrap().trim().parse().unwrap();
    if what == "watch" {
        let (t, secs) = (Instant::now(), a[3].parse().unwrap());
        let mut ev = m.subscribe().await;
        while let Ok(Some(e)) = tokio::time::timeout(Duration::from_secs(secs).saturating_sub(t.elapsed()), ev.next()).await {
            let at = t.elapsed().as_secs_f64();
            match e {
                DiscoveryEvent::Discovered { endpoint_info, .. } if endpoint_info.endpoint_id == id => {
                    println!("  {at:5.1}초 발견 (주소 {}개)", endpoint_info.data.ip_addrs().count())
                }
                DiscoveryEvent::Expired { endpoint_id } if endpoint_id == id => println!("  {at:5.1}초 사라짐"),
                _ => {}
            }
        }
        return;
    }
    ep.address_lookup().unwrap().add(m);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let t = Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(25), ep.connect(EndpointAddr::new(id), b"t")).await;
    let how = match r {
        Err(_) => "25초 시간 초과".into(),
        Ok(Err(e)) => format!("실패 ({e})"),
        Ok(Ok(_)) => "연결됨".to_string(),
    };
    println!("{:.2}초 → {how}", t.elapsed().as_secs_f64());
}
