//! 사용자 설정 (v0.4.0~): 신뢰 기본 기간·받는 방식, 테마·색(v0.7.0), 트레이, 알림, 전송 방식(v0.5.0~ 압축 포함), 메인 화면 배치.
//! `ui-state.json`의 `prefs`에 들어간다. 빠진 칸은 기본값으로 채운다(옛 파일과 호환).

use std::sync::Arc;

use iroh::EndpointAddr;
use iroh::endpoint::{ConnectError, ConnectOptions, Connection, Endpoint, QuicTransportConfig, ServerConfig, VarInt};
use noq_proto::congestion::{Bbr3Config, ControllerFactory, CubicConfig, NewRenoConfig};
use p2ps_core::compress::{Codec, Mode as CompressMode};
use p2ps_core::net::NetMode;
use p2ps_core::transfer::{FinishMode, MotwWhen};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::hotkey::HotkeyPref;
use crate::profile::{Profile, hex_color};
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
    /// 새로 신뢰하는 기기를 "바로 받기"로 시작할지 (v0.7.0, 기본은 받을 때 묻기).
    pub trust_auto: bool,
    /// 밝게·어둡게·Windows와 같게 (v0.7.0).
    #[serde(deserialize_with = "or_default")]
    pub theme: ThemePref,
    /// 설정의 "화면" (v0.7.0): 색, 체크 표시, 움직임.
    #[serde(deserialize_with = "or_default")]
    pub look: Look,
    /// 이 PC의 그림·색 (v0.7.1).
    #[serde(deserialize_with = "or_default")]
    pub me: Profile,
    /// Windows에 로그인하면 트레이로 시작 (v0.7.1, 기본 꺼짐).
    pub startup: bool,
    /// 창을 부르는 단축키 (v0.7.1).
    #[serde(deserialize_with = "or_default")]
    pub hotkey: HotkeyPref,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { trust_days: 7, tray: false, notify: Notify::default(), xfer: Xfer::default(), trust_auto: false, theme: ThemePref::default(), look: Look::default(), me: Profile::default(), startup: false, hotkey: HotkeyPref::default() }
    }
}

/// 모르는 값이면 기본값으로 읽는다. 더 새 버전이 쓴 값 하나 때문에 설정 파일 전체(기록·신뢰하는 기기 포함)를 못 읽게 되지 않도록.
fn or_default<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(d: D) -> Result<T, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    /// 창에 고정할 테마. `None` = Windows 설정을 따름.
    pub fn window(self) -> Option<tauri::Theme> {
        match self {
            ThemePref::System => None,
            ThemePref::Light => Some(tauri::Theme::Light),
            ThemePref::Dark => Some(tauri::Theme::Dark),
        }
    }
}

/// 보내는 쪽 / 받는 쪽 색 짝.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Colors {
    #[default]
    Default,
    VioletPink,
    GreenYellow,
    OrangeSky,
    /// 기기 색 (v0.7.1): 이 PC와 상대가 각자 고른 색.
    Device,
    /// v0.7.0의 "직접 고르기". 읽을 때 [`Prefs::migrate`]가 `Device`로 옮긴다.
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Motion {
    #[default]
    Line,
    Shot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Look {
    pub colors: Colors,
    /// v0.7.0에서 직접 고른 보내는 쪽 색 (옮길 때만 읽는다).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub send: String,
    /// 다 보내거나 받으면 체크 표시 (기본 켬).
    pub check: bool,
    pub motion: Motion,
    /// 화면 움직임 (기본 켬, UI-22). 끄면 바로 끝 모습. Windows에서 애니메이션을 꺼 뒀으면 이 값과 상관없이 안 움직인다.
    pub animate: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self { colors: Colors::Default, send: String::new(), check: true, motion: Motion::Line, animate: true }
    }
}

impl Prefs {
    /// v0.7.0의 "직접 고르기"(보내는 쪽·받는 쪽 두 색)를 기기 색으로 옮긴다. 이 PC의 색은 보내는 쪽 색. 바뀌었으면 true.
    pub fn migrate(&mut self) -> bool {
        let old = self.look.colors == Colors::Custom;
        if old {
            self.look.colors = Colors::Device;
            if self.me.color.is_empty() {
                self.me.color = hex_color(&self.look.send).unwrap_or_default();
            }
        }
        self.look.send.clear();
        // (v0.7.3) 전에는 CUBIC이 기본값이라, 저장된 CUBIC은 고른 것이 아니라 그대로 둔 것으로 본다.
        let cc = !self.xfer.cc_moved;
        if cc && self.xfer.cc == Cc::Cubic {
            self.xfer.cc = Cc::Auto;
        }
        self.xfer.cc_moved = true;
        old || cc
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
    /// (v0.7.3) 같은 PC로 보낸 지난 전송을 보고 CUBIC과 BBR3 가운데 고른다 ([`crate::autocc`]).
    #[default]
    Auto,
    Cubic,
    Bbr3,
    NewReno,
}

impl Cc {
    pub fn label(self) -> &'static str {
        match self {
            Cc::Auto => "혼잡 제어 자동",
            Cc::Cubic => "CUBIC",
            Cc::Bbr3 => "BBR3",
            Cc::NewReno => "NewReno",
        }
    }

    /// 아직 고를 근거가 없는 "자동"은 CUBIC.
    pub fn or_cubic(self) -> Self {
        if self == Cc::Auto { Cc::Cubic } else { self }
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

/// 압축 방식 (v0.5.0). `Auto` = 계산형 자동 선택, 나머지는 시험용 고정.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CodecPref {
    #[default]
    Auto,
    Lz4,
    Zstd1,
    Zstd3,
    Zstd9,
    Zstd19,
    /// (v0.6.0) zstd 스트림 문맥 고정 (시험용). 상대가 v0.5면 원본으로 보낸다.
    ZstdStream9,
    ZstdStream19,
}

impl CodecPref {
    pub fn mode(self) -> CompressMode {
        match self {
            CodecPref::Auto => CompressMode::Auto,
            CodecPref::Lz4 => CompressMode::Fixed(Codec::Lz4),
            CodecPref::Zstd1 => CompressMode::Fixed(Codec::Zstd(1)),
            CodecPref::Zstd3 => CompressMode::Fixed(Codec::Zstd(3)),
            CodecPref::Zstd9 => CompressMode::Fixed(Codec::Zstd(9)),
            CodecPref::Zstd19 => CompressMode::Fixed(Codec::Zstd(19)),
            CodecPref::ZstdStream9 => CompressMode::Fixed(Codec::ZstdStream(9)),
            CodecPref::ZstdStream19 => CompressMode::Fixed(Codec::ZstdStream(19)),
        }
    }
}

/// 받은 파일 마무리 (v0.5.3, 받는 PC에서 쓰임).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum FinishPref {
    /// 끝에서 한꺼번에 (기본): 받는 동안 닫지 않고, 끝에서 열어 둔 핸들로 이름을 바꾼 뒤 닫는다. 백신 검사는 "완료" 뒤.
    #[default]
    End,
    /// 받는 즉시 (v0.5.2): 다 받은 파일을 바로 닫는다. 백신 검사가 받는 동안 돈다.
    Early,
}

impl FinishPref {
    pub fn mode(self) -> FinishMode {
        match self {
            FinishPref::End => FinishMode::End,
            FinishPref::Early => FinishMode::Early,
        }
    }
}

/// 출처 표시 시점 (v0.5.3, 받는 PC에서 쓰임).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MotwPref {
    /// 임시 파일을 만들 때 (기본)
    #[default]
    Create,
    /// 파일을 다 받았을 때 (v0.5.2)
    Done,
}

impl MotwPref {
    pub fn when(self) -> MotwWhen {
        match self {
            MotwPref::Create => MotwWhen::Create,
            MotwPref::Done => MotwWhen::Done,
        }
    }
}

/// 연결 방식 (v0.6.3-1, 개발자 옵션). CLI의 `--force-relay`·`--local-only`와 같다. 엔드포인트를 앱을 켤 때 한 번 만들어서
/// **다시 시작해야** 적용된다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum NetPref {
    #[default]
    Normal,
    /// 중계 서버 경유만
    RelayOnly,
    /// 중계 서버·주소 조회 없이 같은 네트워크만
    LocalOnly,
}

impl NetPref {
    pub fn mode(self) -> NetMode {
        match self {
            NetPref::Normal => NetMode::Normal,
            NetPref::RelayOnly => NetMode::ForceRelay,
            NetPref::LocalOnly => NetMode::LocalOnly,
        }
    }
    pub fn from_mode(m: NetMode) -> Self {
        match m {
            NetMode::Normal => NetPref::Normal,
            NetMode::ForceRelay => NetPref::RelayOnly,
            NetMode::LocalOnly => NetPref::LocalOnly,
        }
    }
}

/// 개발자 옵션 (v0.6.3까지 "전송 방식"): 압축(v0.5.0), 혼잡 제어, QUIC 창, 보내는 속도 상한, QUIC 통계 기록,
/// 받은 파일 마무리(v0.5.3), 연결 방식·시험 스위치(v0.6.3-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Xfer {
    pub cc: Cc,
    /// (v0.7.3) 옛 기본값 CUBIC을 "자동"으로 옮겼는지. 옮긴 뒤에 직접 고른 CUBIC은 그대로 둔다.
    #[serde(default)]
    pub cc_moved: bool,
    pub window: Win,
    /// 보내는 속도 상한 (Mbps). 0 = 제한 없음.
    pub limit_mbps: u32,
    /// 전송 중 RTT·혼잡 창·잃은 패킷을 로그와 기록에 남김.
    pub quic_log: bool,
    /// 압축 켜기·끄기 (기본 켜짐). 끄면 보내지도 받지도 않는다 (HELLO caps를 비움).
    pub compress: bool,
    /// 압축 방식. 기본 자동, 나머지는 시험용 고정.
    pub codec: CodecPref,
    /// 받은 파일 마무리 (v0.5.3). 기본 끝에서 한꺼번에.
    pub finish: FinishPref,
    /// 출처 표시 시점 (v0.5.3). 기본 만들 때.
    pub motw: MotwPref,
    /// 연결 방식 (v0.6.3-1). 다시 시작해야 적용된다.
    pub net: NetPref,
    /// 시험 스위치 (v0.6.3-1). 이 PC가 보낼 때, 다음 전송부터.
    pub lan_xz: bool,
    pub no_bcj: bool,
    pub no_fast_switch: bool,
}

impl Default for Xfer {
    fn default() -> Self {
        Self {
            cc: Cc::Auto,
            cc_moved: true,
            window: Win::Default,
            limit_mbps: 0,
            quic_log: true,
            compress: true,
            codec: CodecPref::Auto,
            finish: FinishPref::End,
            motw: MotwPref::Create,
            net: NetPref::Normal,
            lan_xz: false,
            no_bcj: false,
            no_fast_switch: false,
        }
    }
}

impl Xfer {
    /// 기록·로그에 남길 한 줄. 예: "BBR3 · 창 크게 · 상한 50 Mbps · 압축 자동 · 마무리 끝에서 한꺼번에 · 출처 표시 만들 때"
    pub fn label(&self) -> String {
        let limit = if self.limit_mbps == 0 { "상한 없음".to_string() } else { format!("상한 {} Mbps", self.limit_mbps) };
        format!(
            "{} · {} · {limit} · {} · 마무리 {} · 출처 표시 {}",
            self.cc.label(),
            self.window.label(),
            self.compress_mode().label(),
            self.finish.mode().label(),
            self.motw.when().label()
        )
    }

    /// 켜 둔 시험 스위치 이름 ([`p2ps_core::testsw::APP_NAMES`]).
    pub fn switches(&self) -> Vec<&'static str> {
        [(self.lan_xz, "LAN_XZ"), (self.no_bcj, "NO_BCJ"), (self.no_fast_switch, "NO_FAST_SWITCH")]
            .into_iter()
            .filter_map(|(on, n)| on.then_some(n))
            .collect()
    }

    pub fn compress_mode(&self) -> CompressMode {
        if self.compress { self.codec.mode() } else { CompressMode::Off }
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
            Cc::Auto | Cc::Cubic => Arc::new(CubicConfig::default()),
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

/// 기록·로그에 남길 전송 방식 한 줄: [`Xfer::label`] + 보통이 아닌 연결 방식(**지금 실행에 적용된 것**) + 시험 스위치.
pub fn method(app: &AppHandle) -> String {
    method_text(&xfer(app), app.state::<App>().mode, p2ps_core::testsw::describe())
}

fn method_text(x: &Xfer, net: NetMode, switches: Option<String>) -> String {
    let mut t = x.label();
    match net {
        NetMode::Normal => {}
        NetMode::ForceRelay => t.push_str(" · 연결 중계 서버만"),
        NetMode::LocalOnly => t.push_str(" · 연결 같은 네트워크만"),
    }
    if let Some(s) = switches {
        t.push_str(&format!(" · {s}"));
    }
    t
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

/// 전송 방식이 바뀌었을 때 코어에 알린다 (속도 상한, 압축, 받은 파일 마무리). 압축·마무리는 다음 전송부터 적용된다.
pub fn apply_xfer(x: &Xfer) {
    p2ps_core::transfer::set_rate_limit(x.limit_bytes_per_sec());
    p2ps_core::compress::set_mode(x.compress_mode());
    p2ps_core::transfer::set_finish_mode(x.finish.mode());
    p2ps_core::transfer::set_motw_when(x.motw.when());
    p2ps_core::testsw::set_from_app(x.switches());
}

/// 화면에서 받은 값을 정리한다 (잘못된 값은 기본값으로).
pub fn sanitize(mut p: Prefs) -> Prefs {
    if !TRUST_DAY_CHOICES.contains(&p.trust_days) {
        p.trust_days = 7;
    }
    p.xfer.limit_mbps = p.xfer.limit_mbps.min(10_000);
    p.me.color = hex_color(&p.me.color).unwrap_or_default();
    p.migrate();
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
        // v0.4.0 설정 파일(압축 칸 없음) → 압축 켜짐·자동
        assert!(p.xfer.compress);
        assert_eq!(p.xfer.codec, CodecPref::Auto);
        assert!(!p.notify.done && p.notify.trust);
        let q: Prefs = serde_json::from_str(r#"{"xfer":{"compress":false,"codec":"zstd9"}}"#).unwrap();
        assert_eq!(q.xfer.compress_mode(), CompressMode::Off);
        assert_eq!(Xfer { compress: true, ..q.xfer }.compress_mode(), CompressMode::Fixed(Codec::Zstd(9)));
        // v0.6.0 스트림 고정 값 글자 (app.js·index.html과 같아야 함)
        let z: Prefs = serde_json::from_str(r#"{"xfer":{"codec":"zstd-stream19"}}"#).unwrap();
        assert_eq!(z.xfer.compress_mode(), CompressMode::Fixed(Codec::ZstdStream(19)));
        assert_eq!(serde_json::to_string(&CodecPref::ZstdStream9).unwrap(), r#""zstd-stream9""#);
        // v0.5.2 설정 파일(마무리 칸 없음) → 끝에서 한꺼번에 · 만들 때
        assert_eq!((q.xfer.finish, q.xfer.motw), (FinishPref::End, MotwPref::Create));
        let r: Prefs = serde_json::from_str(r#"{"xfer":{"finish":"early","motw":"done"}}"#).unwrap();
        assert_eq!((r.xfer.finish.mode(), r.xfer.motw.when()), (FinishMode::Early, MotwWhen::Done));
        // v0.6.3 설정 파일(연결 방식·시험 스위치 칸 없음) → 보통, 모두 꺼짐
        assert_eq!((r.xfer.net, r.xfer.switches().len()), (NetPref::Normal, 0));
    }

    /// (v0.7.0) 옛 설정 파일, 모르는 값, 잘못된 색.
    #[test]
    fn look_and_theme() {
        let p: Prefs = serde_json::from_str(r#"{"trustDays":30,"layout":{"preset":"simple"}}"#).unwrap();
        assert_eq!((p.theme, p.trust_auto, &p.look), (ThemePref::System, false, &Look::default()));
        assert!(p.look.check && p.look.motion == Motion::Line && p.look.animate);
        assert!(serde_json::to_value(&p).unwrap().get("layout").is_none(), "없앤 메인 화면 꾸미기 값은 다음에 저장할 때 사라진다");
        let p: Prefs = serde_json::from_str(r##"{"theme":"dark","look":{"colors":"violet-pink","check":false,"animate":false,"motion":"shot","send":"#ABCDEF"}}"##).unwrap();
        assert_eq!((p.theme.window(), p.look.colors, p.look.check, p.look.motion, p.look.animate), (Some(tauri::Theme::Dark), Colors::VioletPink, false, Motion::Shot, false));
        assert_eq!(serde_json::to_value(&p).unwrap()["look"]["colors"], "violet-pink");
        // v0.7.0의 "직접 고르기" → 기기 색. 이 PC의 색은 보내는 쪽 색이고, 한 번만 옮긴다.
        let mut p: Prefs = serde_json::from_str(r##"{"look":{"colors":"custom","send":"#ABCDEF","recv":"#112233"}}"##).unwrap();
        assert!(p.migrate() && !p.migrate());
        assert_eq!((p.look.colors, p.me.color.as_str(), p.look.send.as_str()), (Colors::Device, "#abcdef", ""));
        assert_eq!(serde_json::to_value(&p).unwrap()["look"]["colors"], "device");
        p.me.color = "url(x)".into();
        assert_eq!(sanitize(p).me.color, "");
        // 더 새 버전이 쓴 값이 있어도 나머지는 그대로 읽는다
        let p: Prefs = serde_json::from_str(r#"{"trustDays":30,"theme":"sepia","look":{"colors":"rainbow"}}"#).unwrap();
        assert_eq!((p.trust_days, p.theme, &p.look), (30, ThemePref::System, &Look::default()));
        for bad in ["red", "#12345", "#12345g", "url(x)", "#한글색"] {
            assert_eq!(hex_color(bad), None, "{bad}");
        }
    }

    /// (v0.7.3) 옛 기본값 CUBIC은 한 번만 "자동"으로. 직접 고른 BBR3와, 옮긴 뒤에 고른 CUBIC은 그대로.
    #[test]
    fn old_default_congestion_control_becomes_auto() {
        let read = |t: &str| serde_json::from_str::<Prefs>(t).unwrap();
        let mut p = read(r#"{"xfer":{"cc":"cubic"}}"#);
        assert!(p.migrate() && !p.migrate());
        assert_eq!(p.xfer.cc, Cc::Auto);
        let mut p = read(r#"{"xfer":{"cc":"bbr3"}}"#);
        p.migrate();
        assert_eq!(p.xfer.cc, Cc::Bbr3);
        p.xfer.cc = Cc::Cubic;
        let mut again = sanitize(read(&serde_json::to_string(&p).unwrap()));
        assert!(!again.migrate());
        assert_eq!(again.xfer.cc, Cc::Cubic, "직접 고른 CUBIC");
        assert_eq!((Xfer::default().cc, Cc::Auto.or_cubic(), Cc::Bbr3.or_cubic()), (Cc::Auto, Cc::Cubic, Cc::Bbr3));
        assert!(Xfer::default().label().starts_with("혼잡 제어 자동 · "));
    }

    /// (v0.6.3-1) 화면(app.js)이 보내는 글자 그대로 읽고, 보통이 아닐 때만 전송 방식 줄에 붙는다.
    #[test]
    fn developer_options() {
        let p: Prefs = serde_json::from_str(r#"{"xfer":{"net":"relay-only","lanXz":true,"noFastSwitch":true}}"#).unwrap();
        assert_eq!(p.xfer.net.mode(), NetMode::ForceRelay);
        assert_eq!(p.xfer.switches(), ["LAN_XZ", "NO_FAST_SWITCH"]);
        assert!(p.xfer.switches().iter().all(|n| p2ps_core::testsw::APP_NAMES.contains(n)));
        assert_eq!(serde_json::to_string(&NetPref::LocalOnly).unwrap(), r#""local-only""#);
        for n in [NetPref::Normal, NetPref::RelayOnly, NetPref::LocalOnly] {
            assert_eq!(NetPref::from_mode(n.mode()), n);
        }
        let x = Xfer::default();
        assert_eq!(method_text(&x, NetMode::Normal, None), x.label());
        assert_eq!(
            method_text(&x, NetMode::ForceRelay, Some("시험 스위치: LAN_XZ".into())),
            format!("{} · 연결 중계 서버만 · 시험 스위치: LAN_XZ", x.label())
        );
    }

    #[test]
    fn labels_and_limits() {
        let x = Xfer { cc: Cc::Bbr3, window: Win::Large, limit_mbps: 50, ..Default::default() };
        let tail = " · 마무리 끝에서 한꺼번에 · 출처 표시 만들 때";
        assert_eq!(x.label(), format!("BBR3 · 창 크게 · 상한 50 Mbps · 압축 자동{tail}"));
        assert_eq!(x.limit_bytes_per_sec(), 6_250_000);
        assert_eq!(Xfer::default().label(), format!("혼잡 제어 자동 · 창 기본 · 상한 없음 · 압축 자동{tail}"));
        assert_eq!(Xfer { compress: false, ..Default::default() }.label(), format!("혼잡 제어 자동 · 창 기본 · 상한 없음 · 압축 끔{tail}"));
        assert_eq!(Xfer { codec: CodecPref::Lz4, ..Default::default() }.label(), format!("혼잡 제어 자동 · 창 기본 · 상한 없음 · 압축 lz4 고정{tail}"));
        assert_eq!(
            Xfer { finish: FinishPref::Early, motw: MotwPref::Done, ..Default::default() }.label(),
            "혼잡 제어 자동 · 창 기본 · 상한 없음 · 압축 자동 · 마무리 받는 즉시 · 출처 표시 다 받았을 때"
        );
        let _ = x.transport();
        let p = sanitize(Prefs { trust_days: 3, ..Default::default() });
        assert_eq!(p.trust_days, 7);
    }
}
