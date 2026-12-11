//! 사용자 설정 (v0.4.0): 신뢰 기본 기간, 트레이, 알림, 전송 방식, 메인 화면 배치.
//! `ui-state.json`의 `prefs`에 들어간다. 빠진 칸은 기본값으로 채운다(옛 파일과 호환).

use std::sync::Arc;

use iroh::EndpointAddr;
use iroh::endpoint::{ConnectError, ConnectOptions, Connection, Endpoint, QuicTransportConfig, ServerConfig, VarInt};
use noq_proto::congestion::{Bbr3Config, ControllerFactory, CubicConfig, NewRenoConfig};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::state::App;

/// 새로 신뢰할 때 기본 기간(일). 0 = 무제한.
pub const TRUST_DAY_CHOICES: [u32; 4] = [1, 7, 30, 0];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Prefs {
    /// 새로 신뢰하는 기기의 기간(일). 0 = 무제한.
    pub trust_days: u32,
    /// 창을 닫으면 트레이로 (기본 꺼짐).
    pub tray: bool,
    pub notify: Notify,
    pub xfer: Xfer,
    /// 메인 화면 배치. 화면 쪽이 모양을 정한다 (프리셋 이름 + 칸 목록).
    pub layout: Option<serde_json::Value>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { trust_days: 7, tray: false, notify: Notify::default(), xfer: Xfer::default(), layout: None }
    }
}

/// 시스템 알림. 기본: 켜짐, 창이 앞에 있을 때는 안 띄움.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Notify {
    pub enabled: bool,
    /// 다른 기기가 바로 보내 옴 (주변 기기·신뢰하는 기기)
    pub incoming: bool,
    /// 티켓으로 연결 요청이 옴 (보내는 PC가 허용해야 함)
    pub request: bool,
    /// 신뢰하는 기기 신청이 옴
    pub trust: bool,
    /// 전송이 끝남
    pub done: bool,
    /// 전송이 멈춤
    pub failed: bool,
    /// 창이 앞에 있어도 알림
    pub when_focused: bool,
}

impl Default for Notify {
    fn default() -> Self {
        Self { enabled: true, incoming: true, request: true, trust: true, done: true, failed: true, when_focused: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Cc {
    #[default]
    Cubic,
    Bbr3,
    NewReno,
}

impl Cc {
    pub fn label(self) -> &'static str {
        match self {
            Cc::Cubic => "CUBIC",
            Cc::Bbr3 => "BBR3",
            Cc::NewReno => "NewReno",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Win {
    /// noq 기본: 스트림당 받기 1.25 MB, 보내기 10 MB
    #[default]
    Default,
    /// 스트림당 8 MB, 보내기 64 MB
    Large,
    /// 스트림당 16 MB, 보내기 128 MB
    Huge,
}

impl Win {
    pub fn label(self) -> &'static str {
        match self {
            Win::Default => "창 기본",
            Win::Large => "창 크게",
            Win::Huge => "창 아주 크게",
        }
    }
    /// (스트림당 받기 창, 보내기 창) 바이트. None = noq 기본값.
    fn sizes(self) -> Option<(u32, u64)> {
        match self {
            Win::Default => None,
            Win::Large => Some((8 << 20, 64 << 20)),
            Win::Huge => Some((16 << 20, 128 << 20)),
        }
    }
}

/// 전송 방식 (실험): 혼잡 제어, QUIC 창, 보내는 속도 상한, QUIC 통계 기록.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Xfer {
    pub cc: Cc,
    pub window: Win,
    /// 보내는 속도 상한 (Mbps). 0 = 제한 없음.
    pub limit_mbps: u32,
    /// 전송 중 RTT·혼잡 창·잃은 패킷을 로그와 기록에 남김.
    pub quic_log: bool,
}

impl Default for Xfer {
    fn default() -> Self {
        Self { cc: Cc::Cubic, window: Win::Default, limit_mbps: 0, quic_log: true }
    }
}

impl Xfer {
    /// 기록·로그에 남길 한 줄. 예: "BBR3 · 창 크게 · 상한 50 Mbps"
    pub fn label(&self) -> String {
        let limit = if self.limit_mbps == 0 { "상한 없음".to_string() } else { format!("상한 {} Mbps", self.limit_mbps) };
        format!("{} · {} · {limit}", self.cc.label(), self.window.label())
    }

    pub fn limit_bytes_per_sec(&self) -> u64 {
        self.limit_mbps as u64 * 1_000_000 / 8
    }

    /// 이 설정의 QUIC 설정. iroh 기본값(keep-alive·멀티패스 등) 위에 창과 혼잡 제어만 바꾼다.
    pub fn transport(&self) -> QuicTransportConfig {
        let mut b = QuicTransportConfig::builder();
        if let Some((stream, send)) = self.window.sizes() {
            b = b.stream_receive_window(VarInt::from_u32(stream)).send_window(send);
        }
        let f: Arc<dyn ControllerFactory + Send + Sync> = match self.cc {
            Cc::Cubic => Arc::new(CubicConfig::default()),
            Cc::Bbr3 => Arc::new(Bbr3Config::default()),
            Cc::NewReno => Arc::new(NewRenoConfig::default()),
        };
        b.congestion_controller_factory(f).build()
    }
}

pub fn get(app: &AppHandle) -> Prefs {
    app.state::<App>().ui.lock().expect("ui").prefs.clone()
}

pub fn xfer(app: &AppHandle) -> Xfer {
    app.state::<App>().ui.lock().expect("ui").prefs.xfer
}

/// 이 앱이 받는 ALPN 전부 (끌어 받기·밀어 받기·신뢰·속도 시험).
pub fn alpns() -> Vec<Vec<u8>> {
    vec![p2ps_core::ALPN.to_vec(), p2ps_core::ALPN_PUSH.to_vec(), p2ps_core::ALPN_TRUST.to_vec(), p2ps_core::ALPN_BENCH.to_vec()]
}

/// 지금 전송 방식으로 연결한다 (`Endpoint::connect`와 같고 QUIC 설정만 다름).
pub async fn connect_with(ep: &Endpoint, addr: impl Into<EndpointAddr>, alpn: &[u8], x: Xfer) -> Result<Connection, ConnectError> {
    let opts = ConnectOptions::new().with_transport_config(x.transport());
    let connecting = ep.connect_with_opts(addr, alpn, opts).await?;
    Ok(connecting.await?)
}

pub async fn connect(app: &AppHandle, ep: &Endpoint, addr: impl Into<EndpointAddr>, alpn: &[u8]) -> Result<Connection, ConnectError> {
    connect_with(ep, addr, alpn, xfer(app)).await
}

/// 들어오는 연결에 쓸 서버 설정 (지금 전송 방식). 연결마다 만들어서 설정을 바꾸면 다음 연결부터 바로 적용된다.
pub fn server_config(app: &AppHandle, ep: &Endpoint) -> Arc<ServerConfig> {
    Arc::new(ep.create_server_config_builder(alpns()).set_transport_config(xfer(app).transport()).build())
}

/// 전송 방식이 바뀌었을 때 코어에 알린다 (속도 상한).
pub fn apply_xfer(x: &Xfer) {
    p2ps_core::transfer::set_rate_limit(x.limit_bytes_per_sec());
}

/// 화면에서 받은 값을 정리한다 (잘못된 값은 기본값으로).
pub fn sanitize(mut p: Prefs) -> Prefs {
    if !TRUST_DAY_CHOICES.contains(&p.trust_days) {
        p.trust_days = 7;
    }
    p.xfer.limit_mbps = p.xfer.limit_mbps.min(10_000);
    if let Some(v) = &p.layout
        && serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0) > 16 * 1024
    {
        p.layout = None;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_state_gets_defaults() {
        let p: Prefs = serde_json::from_str("{}").unwrap();
        assert_eq!(p.trust_days, 7);
        assert!(!p.tray);
        assert!(p.notify.enabled && p.notify.incoming && !p.notify.when_focused);
        assert_eq!(p.xfer, Xfer::default());
        let p: Prefs = serde_json::from_str(r#"{"xfer":{"cc":"bbr3"},"notify":{"done":false}}"#).unwrap();
        assert_eq!(p.xfer.cc, Cc::Bbr3);
        assert!(p.xfer.quic_log);
        assert!(!p.notify.done && p.notify.trust);
    }

    #[test]
    fn labels_and_limits() {
        let x = Xfer { cc: Cc::Bbr3, window: Win::Large, limit_mbps: 50, quic_log: true };
        assert_eq!(x.label(), "BBR3 · 창 크게 · 상한 50 Mbps");
        assert_eq!(x.limit_bytes_per_sec(), 6_250_000);
        assert_eq!(Xfer::default().label(), "CUBIC · 창 기본 · 상한 없음");
        let _ = x.transport();
        let p = sanitize(Prefs { trust_days: 3, ..Default::default() });
        assert_eq!(p.trust_days, 7);
    }
}
