//! 최근 기록: 성공·실패를 따로 각각 20개까지 (2026-12-11 사용자 결정 U19).
//!
//! 기록은 `ui-state.json`에 들어간다. 파일 이름·상대 기기 ID가 남으므로 부스 PC에서는 끝나고 지운다.

use std::sync::Arc;

use p2ps_core::progress::Progress;
use crate::prefs::Cc;
use serde::{Deserialize, Serialize};

use crate::state::Role;

/// 성공·실패 목록 각각의 최대 개수.
pub const RECORDS_MAX: usize = 20;
/// 기록 하나에 남기는 파일 줄 수 (나머지는 개수만).
pub const FILES_MAX: usize = 200;

/// 상대 기기.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Peer {
    /// 전체 기기 ID (공개키 64글자 16진수).
    pub id: String,
    /// 상대 별명 (정리한 뒤, 없으면 빈 문자열).
    #[serde(default)]
    pub name: String,
    /// 상대 앱 (`p2ps-desktop 0.2.2` 등, 모르면 빈 문자열).
    #[serde(default)]
    pub app: String,
}

/// 기록 속 파일 하나.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecFile {
    pub name: String,
    pub size: u64,
    /// 해시까지 맞았는지. 끝나기 전에 멈췄으면 false.
    #[serde(default)]
    pub ok: bool,
    /// 받은 쪽: 저장된 위치.
    #[serde(default)]
    pub saved_as: Option<String>,
    /// 보낸 쪽: 원래 파일 위치 (다시 보내기용).
    #[serde(default)]
    pub src: Option<String>,
}

/// 경로 변화 한 번.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PathStep {
    pub secs: f64,
    pub kind: String,
}

/// 기록 하나 (성공 또는 실패).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub id: u64,
    pub role: Role,
    /// 성공 목록에 있으면 true.
    pub ok: bool,
    /// 실패 이유 한 줄.
    #[serde(default)]
    pub reason: Option<String>,
    /// 실패 이유 전체 (오류 문구).
    #[serde(default)]
    pub detail: Option<String>,
    pub title: String,
    #[serde(default)]
    pub files: Vec<RecFile>,
    #[serde(default)]
    pub file_count: u32,
    /// 주고받으려던 전체 크기.
    pub bytes: u64,
    /// 실제로 주고받은 양 (실패면 멈춘 지점).
    #[serde(default)]
    pub done_bytes: u64,
    /// 시작·끝 시각 (로컬, `2026-12-11 10:48:03`).
    #[serde(default)]
    pub started: String,
    #[serde(default)]
    pub finished: String,
    /// 목록에 보이는 짧은 시각 (`12월 11일 10:48`).
    pub at: String,
    /// 걸린 시간(초). 보낸 쪽은 받는 쪽 확인까지, 받은 쪽은 v0.5.3부터 저장까지(v0.5.2까지는 데이터만).
    #[serde(default)]
    pub secs: Option<f64>,
    /// 평균 속도(Mbps). 작은 파일이면 없음.
    #[serde(default)]
    pub mbps: Option<f64>,
    /// 마지막 경로 종류 (lan / direct / relay / other).
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub paths: Vec<PathStep>,
    #[serde(default)]
    pub peer: Option<Peer>,
    /// 받은 쪽: 저장 폴더.
    #[serde(default)]
    pub folder: Option<String>,
    /// 이 전송의 로그 파일.
    #[serde(default)]
    pub log: Option<String>,
    /// v0.2.0·v0.2.1이 남긴 기록에서 옮김 (상대 정보·파일 목록 없음).
    #[serde(default)]
    pub legacy: bool,
    /// 이 PC의 전송 방식 (v0.4.0~). 예: "BBR3 · 창 크게 · 상한 없음"
    #[serde(default)]
    pub method: Option<String>,
    /// 전송 중 잰 QUIC 상태 요약 (v0.4.0~, 설정에서 켰을 때).
    #[serde(default)]
    pub quic: Option<QuicSummary>,
    /// 압축 요약 (v0.5.0~). 보낸 쪽: 압축이 켜져 있었으면 항상, 받은 쪽: 압축된 청크를 받았을 때만.
    #[serde(default)]
    pub compress: Option<p2ps_core::compress::Stats>,
    /// 걸린 시간을 둘로 나눈 것 (v0.5.3, 초): 받은 쪽 [데이터 받기, 저장], 보낸 쪽 [데이터 보내기, 도착·받는 쪽 저장(v0.5.4에서 이름 바꿈)].
    #[serde(default)]
    pub split: Option<[f64; 2]>,
    /// 보낸 쪽: 이 연결에 실제로 쓴 혼잡 제어 (v0.7.3, 설정이 "자동"이면 고른 것). 전에는 [`Record::method`]의 첫 낱말뿐.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<Cc>,
}

impl Record {
    /// 이 전송에 쓴 혼잡 제어 (모르면 `None`).
    pub fn used_cc(&self) -> Option<Cc> {
        let first = self.method.as_deref().and_then(|m| m.split(' ').next());
        self.cc.or_else(|| [Cc::Cubic, Cc::Bbr3, Cc::NewReno].into_iter().find(|c| Some(c.label()) == first))
    }
}

/// QUIC 상태 요약: RTT·혼잡 창·잃은 패킷.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuicSummary {
    pub rtt_ms: f64,
    pub rtt_min_ms: f64,
    pub rtt_max_ms: f64,
    pub cwnd_max: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub loss_pct: f64,
    pub samples: u32,
}

/// 전송 중에 QUIC 상태를 모은다.
#[derive(Default, Clone)]
pub struct QuicAgg {
    n: u32,
    rtt_sum: f64,
    rtt_min: f64,
    rtt_max: f64,
    cwnd_max: u64,
    sent: u64,
    lost: u64,
}

impl QuicAgg {
    pub fn add(&mut self, rtt_ms: f64, cwnd: u64, sent: u64, lost: u64) {
        if rtt_ms > 0.0 {
            self.n += 1;
            self.rtt_sum += rtt_ms;
            self.rtt_min = if self.rtt_min == 0.0 { rtt_ms } else { self.rtt_min.min(rtt_ms) };
            self.rtt_max = self.rtt_max.max(rtt_ms);
        }
        self.cwnd_max = self.cwnd_max.max(cwnd);
        self.sent = self.sent.max(sent);
        self.lost = self.lost.max(lost);
    }

    pub fn summary(&self) -> Option<QuicSummary> {
        (self.n > 0).then(|| QuicSummary {
            rtt_ms: self.rtt_sum / self.n as f64,
            rtt_min_ms: self.rtt_min,
            rtt_max_ms: self.rtt_max,
            cwnd_max: self.cwnd_max,
            sent_packets: self.sent,
            lost_packets: self.lost,
            loss_pct: if self.sent > 0 { self.lost as f64 * 100.0 / self.sent as f64 } else { 0.0 },
            samples: self.n,
        })
    }
}

/// v0.2.0·v0.2.1의 최근 전송 한 줄 (옮기기용).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyItem {
    #[serde(default)]
    pub id: u64,
    pub role: Role,
    pub title: String,
    pub bytes: u64,
    pub path: Option<String>,
    pub mbps: Option<f64>,
    pub at: String,
    pub ok: bool,
}

impl LegacyItem {
    pub fn into_record(self, id: u64) -> Record {
        Record {
            id,
            role: self.role,
            ok: self.ok,
            reason: (!self.ok).then(|| "일부 파일이 실패했어요".to_string()),
            detail: None,
            title: self.title,
            files: Vec::new(),
            file_count: 0,
            bytes: self.bytes,
            done_bytes: self.bytes,
            started: String::new(),
            finished: String::new(),
            at: self.at,
            secs: None,
            mbps: self.mbps,
            path: self.path,
            paths: Vec::new(),
            peer: None,
            folder: None,
            log: None,
            legacy: true,
            method: None,
            quic: None,
            compress: None,
            split: None,
            cc: None,
        }
    }
}

/// 진행 중인 전송에서 모으는 기록 재료. 끝나는 방식(성공·실패·취소)과 상관없이 기록을 만들 수 있게.
#[derive(Default)]
pub struct Draft {
    /// 상대와 연결된 시각 (연결되기 전에 끝나면 기록하지 않는다).
    pub started: Option<String>,
    pub peer: Option<Peer>,
    pub files: Vec<RecFile>,
    pub total: u64,
    pub folder: Option<String>,
    pub paths: Vec<PathStep>,
    pub progress: Option<Arc<Progress>>,
    pub log: Option<String>,
    /// 실패 기록에서 "다시 보내기"로 시작했으면 그 기록 번호 (성공하면 그 실패 기록을 지운다).
    pub resend_of: Option<u64>,
    /// 이 PC의 전송 방식 (시작할 때 정해짐).
    pub method: Option<String>,
    pub quic: QuicAgg,
    /// 보낼 때: 이 연결에 쓴 혼잡 제어 (v0.7.3).
    pub cc: Option<Cc>,
}

pub fn now_full() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn now_short() -> String {
    chrono::Local::now().format("%-m월 %-d일 %H:%M").to_string()
}

/// 파일 목록으로 기록 제목 (`a.pptx 외 2개`).
pub fn title_of(names: &[String]) -> String {
    match names {
        [] => "(파일 없음)".to_string(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} 외 {}개", rest.len()),
    }
}

/// 화면에 보일 실패 이유 (v0.7.0). 오류 사슬에서 가장 안쪽의 우리말 한 줄만 고르고, 경로·영어 원문은 뺀다(로그에는 다 남는다).
/// 첫 문장이 이유, 뒤 문장이 할 일이다. 화면이 둘로 나눠 보여 준다.
pub fn plain_reason(e: &anyhow::Error) -> String {
    use std::io::ErrorKind as K;
    // 운영체제 오류는 글이 영어이거나 Windows 말투라서, 뜻이 분명한 것만 우리 말로 바꾼다.
    let os = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).map(|x| x.kind());
    if os == Some(K::StorageFull) {
        return "저장 공간이 모자라요".into();
    }
    let hangul = |s: &str| s.chars().any(|c| ('가'..='힣').contains(&c));
    let ours = e.chain().filter(|c| c.downcast_ref::<std::io::Error>().is_none()).map(|c| c.to_string()).filter(|s| hangul(s)).last();
    let Some(text) = ours else { return "알 수 없는 문제가 생겼어요. 로그를 확인해 주세요.".into() };
    // "문장: 경로"면 문장만. 문장 하나가 아주 길면 자른다.
    let line = text.lines().next().unwrap_or_default();
    let line = line.split_once(": ").map_or(line, |(a, _)| a).trim();
    if os == Some(K::PermissionDenied) && line.starts_with("파일을 열 수 없어요") {
        return "이 파일을 읽을 권한이 없어요".into();
    }
    let mut out: String = line.chars().take(90).collect();
    if line.chars().count() > 90 {
        out.push('…');
    }
    out
}

/// 목록 맨 앞에 넣고 20개로 자른다.
pub fn push_front(list: &mut Vec<Record>, r: Record) {
    list.insert(0, r);
    list.truncate(RECORDS_MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_summary() {
        let mut a = QuicAgg::default();
        assert!(a.summary().is_none());
        a.add(10.0, 100_000, 1000, 0);
        a.add(30.0, 300_000, 3000, 30);
        let q = a.summary().unwrap();
        assert_eq!(q.rtt_ms, 20.0);
        assert_eq!((q.rtt_min_ms, q.rtt_max_ms), (10.0, 30.0));
        assert_eq!(q.cwnd_max, 300_000);
        assert!((q.loss_pct - 1.0).abs() < 1e-9);
    }

    #[test]
    fn titles() {
        assert_eq!(title_of(&[]), "(파일 없음)");
        assert_eq!(title_of(&["a".into()]), "a");
        assert_eq!(title_of(&["a".into(), "b".into(), "c".into()]), "a 외 2개");
    }

    #[test]
    fn reasons() {
        use anyhow::{Context, anyhow};
        let io = |k| std::io::Error::new(k, "원문 os error 5");
        assert_eq!(plain_reason(&anyhow!("상대가 그만뒀어요").context("보내지 못했어요")), "상대가 그만뒀어요");
        let gone = Err::<(), _>(io(std::io::ErrorKind::NotFound)).context("파일이 없어요. 옮기거나 지웠는지 확인해 주세요: C:\\Users\\나\\비밀.txt").unwrap_err();
        assert_eq!(plain_reason(&gone), "파일이 없어요. 옮기거나 지웠는지 확인해 주세요", "경로와 원문은 화면에 안 나온다");
        let open = |k| plain_reason(&Err::<(), _>(io(k)).context("파일을 열 수 없어요. 다른 프로그램에서 닫아 주세요: a").unwrap_err());
        assert_eq!(open(std::io::ErrorKind::PermissionDenied), "이 파일을 읽을 권한이 없어요");
        assert_eq!(open(std::io::ErrorKind::Other), "파일을 열 수 없어요. 다른 프로그램에서 닫아 주세요");
        assert_eq!(plain_reason(&anyhow::Error::new(io(std::io::ErrorKind::StorageFull)).context("쓰지 못함")), "저장 공간이 모자라요");
        assert_eq!(plain_reason(&anyhow!("sending stopped by peer: error 0")), "알 수 없는 문제가 생겼어요. 로그를 확인해 주세요.");
        assert!(plain_reason(&anyhow!("가".repeat(100))).ends_with('…'));
    }

    #[test]
    fn caps_at_twenty() {
        let mut v = Vec::new();
        for i in 0..25 {
            push_front(&mut v, LegacyItem { id: 0, role: Role::Send, title: "x".into(), bytes: 1, path: None, mbps: None, at: String::new(), ok: true }.into_record(i));
        }
        assert_eq!(v.len(), RECORDS_MAX);
        assert_eq!(v[0].id, 24);
    }
}
