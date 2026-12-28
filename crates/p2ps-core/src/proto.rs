//! 프레이밍과 메시지 (D3, D8, D50, §9.3·§9.4).
//!
//! 프레임: `u32 length(BE) | u8 type | payload` — length는 type + payload 바이트 수.
//! 메시지 페이로드는 CBOR. 모르는 필드는 무시한다(serde 기본 동작).
//! CHUNK 페이로드만 예외: `u16 header_len(BE) | CBOR 헤더 | 데이터`. 데이터는 원본, 또는 헤더 `codec`의 형식으로 압축한 것.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 프레임 최대 크기. 청크 16 MiB + 헤더 여유.
pub const MAX_FRAME: u32 = 17 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Hello = 1,
    Offer = 2,
    Accept = 3,
    Chunk = 4,
    Nack = 5,
    Progress = 6,
    Cancel = 7,
    Error = 8,
    Done = 9,
    Verified = 10,
    /// 신뢰하는 기기 메시지 (`ALPN_TRUST`).
    Trust = 11,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            1 => Self::Hello,
            2 => Self::Offer,
            3 => Self::Accept,
            4 => Self::Chunk,
            5 => Self::Nack,
            6 => Self::Progress,
            7 => Self::Cancel,
            11 => Self::Trust,
            8 => Self::Error,
            9 => Self::Done,
            10 => Self::Verified,
            _ => bail!("알 수 없는 프레임 종류: {v}"),
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hello {
    pub minor: u32,
    #[serde(default)]
    pub caps: Vec<String>,
    /// 사람이 읽는 앱 이름·버전 (로그용). `p2ps-cli 0.2.2` / `p2ps-desktop 0.2.2`.
    #[serde(default)]
    pub app: String,
    /// 기기 별명 (v0.2.2~, 없으면 빈 문자열). 받는 쪽은 `sanitize::sanitize_display_name`으로 다시 정리한다.
    /// CBOR라 이 칸을 모르는 v0.1.x·v0.2.0·v0.2.1은 그냥 무시한다.
    #[serde(default)]
    pub name: String,
    /// (v0.6.1, C10) 받는 쪽만: 코덱별 풀기 속도 (이름 `lz4`·`zstd`·`xz` → 원본 MB/s, 코어 1개). 보내는 쪽은 비움.
    /// 비어 있으면 CBOR에 안 씀 → 옛 버전과 바이트까지 같다.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub dec: std::collections::BTreeMap<String, u32>,
    /// (v0.6.1, C10) 받는 쪽만: 논리 코어 수 (최대 16). 0이면 안 씀.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub cores: u32,
    /// (v0.7.1) 화면에 보일 그림과 색 (`laptop,#4a6fb5`처럼, 뜻은 앱이 정함). 비어 있으면 안 쓴다 → 옛 버전과 바이트까지 같다.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub look: String,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// 신뢰하는 기기 메시지. `kind` = `request` · `accept` · `reject` · `revoke`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrustMsg {
    pub kind: String,
    /// 보내는 쪽 별명.
    #[serde(default)]
    pub name: String,
    /// 보내는 쪽 앱.
    #[serde(default)]
    pub app: String,
    /// 거절 이유 등.
    #[serde(default)]
    pub reason: String,
    /// (v0.7.0) `request`만: 신뢰 티켓의 무작위 값. 없으면 칸을 쓰지 않아 v0.6.4와 바이트까지 같다.
    /// 옛 앱은 모르는 칸이라 무시하고 티켓 없는 신청으로 받는다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub file_id: u32,
    /// UTF-8, `/` 구분 상대 경로.
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub chunk_size: u32,
    /// (v0.6.3) 예상 회선 비율 (천분율, 1000 = 안 줄어듦, 0 = 모름 → 칸을 쓰지 않아 v0.6.2와 바이트까지 같음).
    /// 받는 쪽 **화면의 남은 시간 계산에만** 쓴다. 코덱 선택·검증에는 쓰지 않는다. 옛 받는 쪽은 모르는 칸이라 무시한다.
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub est: u16,
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Offer {
    #[serde(with = "serde_bytes_16")]
    pub transfer_id: [u8; 16],
    pub files: Vec<FileEntry>,
    /// SP가 열 데이터 스트림 개수. RP는 정확히 이만큼 받는다.
    pub data_streams: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Accept {
    pub accepted_ids: Vec<u32>,
    /// 이어받기용. 부스 빌드에서는 항상 비어 있다.
    #[serde(default)]
    pub have_ranges: BTreeMap<u32, Vec<(u64, u64)>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkHeader {
    pub file_id: u32,
    pub chunk_index: u64,
    pub offset: u64,
    /// 원본 길이 (압축했어도 원본 기준).
    pub len: u32,
    /// 원본의 BLAKE3 (압축했어도 원본 기준).
    #[serde(with = "serde_bytes_32")]
    pub blake3: [u8; 32],
    /// 데이터 형식 (v0.5.0~): 0 = 원본, 1 = lz4-block, 2 = zstd (`compress::ID_*`).
    /// 0이면 아예 쓰지 않아서 원본 청크는 옛 버전과 바이트까지 같다. 상대 HELLO caps에 있는 코덱만 쓴다.
    /// v0.6.0: 5 = zstd 스트림 문맥 (`compress::ID_ZSTD_STREAM`, caps `zstd-stream`). v0.6.1: 4 = xz 스트림 문맥
    /// (`compress::ID_XZ_STREAM`, caps `xz-stream`). 3(brotli)은 예약.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub codec: u8,
    /// (v0.6.0) 스트림 문맥 코덱에서 "이 청크부터 새 문맥(새 풀기 객체)". 처음 청크와 레벨을 바꿀 때 `true`.
    /// `false`면 아예 쓰지 않는다 → 옛 코덱 청크 헤더는 v0.5와 바이트까지 같다.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fresh: bool,
    /// (v0.6.2) 압축 전에 씌운 필터: 0 = 없음, 1 = x86 BCJ (`bcj::FILTER_X86`, caps `bcj-x86`). 받는 쪽은 풀고 나서
    /// 되돌린 뒤 해시를 본다. 0이면 아예 쓰지 않는다 → v0.6.1 이하와 바이트까지 같다. 원본(codec 0) 청크에는 쓰지 않는다.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub filter: u8,
}

fn is_zero(v: &u8) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// (v0.6.0) HELLO caps 이름: "PROGRESS 프레임을 받아 처리할 수 있다". v0.6.0부터 양쪽이 늘 넣는다.
/// 받는 쪽은 **보내는 쪽** caps에 이게 있을 때만 PROGRESS를 보낸다 — v0.5 이하 보내는 쪽은 VERIFIED만 기다려서
/// 그 사이 다른 프레임이 오면 전송이 깨진다.
pub const CAP_RX_PROGRESS: &str = "rx-progress";

/// (v0.6.0) PROGRESS 프레임: 받는 쪽 → 보내는 쪽, 제어 스트림, 약 250 ms마다 (설계 C30·C29).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressMsg {
    /// 지금까지 풀어서 디스크에 쓴 원본 바이트.
    pub written: u64,
    /// 지금까지 받은 회선 바이트 (CHUNK 데이터 기준, 압축된 크기).
    pub wire: u64,
    /// ACCEPT를 보낸 때부터 지난 시간 (ms).
    #[serde(default)]
    pub ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cancel {
    #[serde(with = "serde_bytes_16")]
    pub transfer_id: [u8; 16],
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorMsg {
    pub code: String,
    pub reason: String,
}

/// 확정 에러 코드 (§9.9).
pub const ERR_FILE_CHANGED: &str = "FILE_CHANGED";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Done {
    pub file_id: u32,
    #[serde(with = "serde_bytes_32")]
    pub root_hash: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verified {
    pub file_id: u32,
    pub ok: bool,
    #[serde(default)]
    pub failed_chunks: Vec<u64>,
}

/// 받은 프레임 하나.
pub struct Frame {
    pub ty: FrameType,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        ciborium::from_reader(self.payload.as_slice()).with_context(|| format!("{:?} 메시지를 해석하지 못했어요", self.ty))
    }
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    ciborium::into_writer(msg, &mut buf).context("CBOR 인코딩 실패")?;
    Ok(buf)
}

async fn write_raw<W: AsyncWrite + Unpin>(w: &mut W, ty: FrameType, parts: &[&[u8]]) -> Result<()> {
    let len: usize = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    if len > MAX_FRAME as usize {
        bail!("프레임이 너무 커요: {len}");
    }
    w.write_all(&(len as u32).to_be_bytes()).await?;
    w.write_all(&[ty as u8]).await?;
    for p in parts {
        w.write_all(p).await?;
    }
    Ok(())
}

/// 메시지 프레임 하나를 쓴다.
pub async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, ty: FrameType, msg: &T) -> Result<()> {
    let body = encode(msg)?;
    write_raw(w, ty, &[&body]).await
}

/// CHUNK 프레임을 쓴다.
pub async fn write_chunk<W: AsyncWrite + Unpin>(w: &mut W, header: &ChunkHeader, data: &[u8]) -> Result<()> {
    let h = encode(header)?;
    let hlen = u16::try_from(h.len()).context("청크 헤더가 너무 커요")?;
    write_raw(w, FrameType::Chunk, &[&hlen.to_be_bytes(), &h, data]).await
}

/// 프레임 하나를 읽는다. 스트림이 깨끗하게 끝났으면 `None`.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len);
    if len == 0 || len > MAX_FRAME {
        bail!("프레임 길이가 이상해요: {len}");
    }
    let mut ty = [0u8; 1];
    r.read_exact(&mut ty).await?;
    let ty = FrameType::from_u8(ty[0])?;
    let mut payload = vec![0u8; (len - 1) as usize];
    r.read_exact(&mut payload).await?;
    Ok(Some(Frame { ty, payload }))
}

/// 특정 종류의 메시지를 기다린다. ERROR·CANCEL이 오면 에러로 바꾼다.
pub async fn expect<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R, ty: FrameType) -> Result<T> {
    let f = read_frame(r).await?.with_context(|| format!("{ty:?}를 기다리는데 상대가 스트림을 닫았어요"))?;
    expect_frame(f, ty)
}

/// 이미 읽은 프레임이 기다리던 종류인지 본다 ([`expect`]와 같은 규칙).
pub fn expect_frame<T: DeserializeOwned>(f: Frame, ty: FrameType) -> Result<T> {
    match f.ty {
        t if t == ty => f.decode(),
        FrameType::Error => {
            let e: ErrorMsg = f.decode()?;
            bail!("상대가 에러를 보냈어요: {} ({})", e.reason, e.code)
        }
        FrameType::Cancel => {
            let c: Cancel = f.decode()?;
            bail!("상대가 전송을 취소했어요: {}", c.reason)
        }
        other => bail!("{ty:?}를 기다렸는데 {other:?}가 왔어요"),
    }
}

/// CHUNK 페이로드를 헤더와 데이터로 나눈다.
pub fn split_chunk(payload: &[u8]) -> Result<(ChunkHeader, &[u8])> {
    if payload.len() < 2 {
        bail!("CHUNK가 너무 짧아요");
    }
    let hlen = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if payload.len() < 2 + hlen {
        bail!("CHUNK 헤더 길이가 이상해요");
    }
    let header: ChunkHeader = ciborium::from_reader(&payload[2..2 + hlen]).context("CHUNK 헤더 해석 실패")?;
    Ok((header, &payload[2 + hlen..]))
}

macro_rules! fixed_bytes {
    ($name:ident, $n:expr) => {
        mod $name {
            use serde::{Deserialize, Deserializer, Serializer, de::Error};
            pub fn serialize<S: Serializer>(v: &[u8; $n], s: S) -> Result<S::Ok, S::Error> {
                s.serialize_bytes(v)
            }
            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; $n], D::Error> {
                let v: super::serde_bytes_buf::Buf = Deserialize::deserialize(d)?;
                v.0.as_slice().try_into().map_err(|_| D::Error::custom(concat!("expected ", $n, " bytes")))
            }
        }
    };
}

/// CBOR byte string으로 직렬화되는 바이트 버퍼 (serde_bytes 없이).
mod serde_bytes_buf {
    use serde::{Deserialize, Deserializer, de::Visitor};
    pub struct Buf(pub Vec<u8>);
    impl<'de> Deserialize<'de> for Buf {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Buf;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("byte string")
                }
                fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Buf, E> {
                    Ok(Buf(v.to_vec()))
                }
                fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Buf, E> {
                    Ok(Buf(v))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Buf, A::Error> {
                    let mut out = Vec::new();
                    while let Some(b) = seq.next_element::<u8>()? {
                        out.push(b);
                    }
                    Ok(Buf(out))
                }
            }
            d.deserialize_bytes(V)
        }
    }
}

fixed_bytes!(serde_bytes_16, 16);
fixed_bytes!(serde_bytes_32, 32);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip_and_unknown_fields() {
        let mut buf = Vec::new();
        let offer = Offer {
            transfer_id: [7; 16],
            files: vec![FileEntry { file_id: 1, rel_path: "a/b.txt".into(), size: 10, mtime_ns: 5, chunk_size: 131072, est: 0 }],
            data_streams: 4,
        };
        write_msg(&mut buf, FrameType::Offer, &offer).await.unwrap();
        let hdr = ChunkHeader { file_id: 1, chunk_index: 0, offset: 0, len: 3, blake3: [9; 32], codec: 0, fresh: false, filter: 0 };
        write_chunk(&mut buf, &hdr, b"abc").await.unwrap();

        let mut r = buf.as_slice();
        let got: Offer = expect(&mut r, FrameType::Offer).await.unwrap();
        assert_eq!(got.transfer_id, [7; 16]);
        assert_eq!(got.files[0].rel_path, "a/b.txt");
        let f = read_frame(&mut r).await.unwrap().unwrap();
        assert_eq!(f.ty, FrameType::Chunk);
        let (h, data) = split_chunk(&f.payload).unwrap();
        assert_eq!((h.len, h.blake3, data), (3, [9; 32], &b"abc"[..]));
        assert!(read_frame(&mut r).await.unwrap().is_none());

        // 미래 버전이 필드를 더해도 구버전이 읽을 수 있어야 한다 (D50).
        #[derive(Serialize)]
        struct HelloV1 {
            minor: u32,
            caps: Vec<String>,
            app: String,
            future_field: u64,
        }
        let bytes = encode(&HelloV1 { minor: 3, caps: vec![], app: "x".into(), future_field: 42 }).unwrap();
        let h: Hello = ciborium::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(h.minor, 3);
    }

    /// (v0.6.3) 파일 칸 `est`: 0이면 v0.6.2와 바이트까지 같고, 옛 받는 쪽은 모르는 칸이라 무시한다.
    #[test]
    fn file_entry_est_is_backward_compatible() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Old {
            file_id: u32,
            rel_path: String,
            size: u64,
            mtime_ns: i64,
            chunk_size: u32,
        }
        let old = Old { file_id: 1, rel_path: "a.txt".into(), size: 10, mtime_ns: 5, chunk_size: 131072 };
        let new = FileEntry { file_id: 1, rel_path: "a.txt".into(), size: 10, mtime_ns: 5, chunk_size: 131072, est: 0 };
        assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
        let with = FileEntry { est: 265, ..new };
        assert_eq!(ciborium::from_reader::<Old, _>(encode(&with).unwrap().as_slice()).unwrap(), old);
        assert_eq!(ciborium::from_reader::<FileEntry, _>(encode(&with).unwrap().as_slice()).unwrap().est, 265);
        assert_eq!(ciborium::from_reader::<FileEntry, _>(encode(&old).unwrap().as_slice()).unwrap().est, 0);
    }

    /// v0.5.0 압축: 원본 청크 헤더는 옛 버전과 바이트까지 같고, 압축 청크 헤더도 옛 버전이 읽을 수는 있다
    /// (그래서 옛 버전은 길이 검사에서 멈춘다 → 보내는 쪽이 caps로 미리 걸러야 한다).
    #[test]
    fn chunk_header_codec_is_backward_compatible() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct ChunkHeaderOld {
            file_id: u32,
            chunk_index: u64,
            offset: u64,
            len: u32,
            #[serde(with = "serde_bytes_32")]
            blake3: [u8; 32],
        }
        let old = ChunkHeaderOld { file_id: 3, chunk_index: 7, offset: 917504, len: 131072, blake3: [5; 32] };
        let raw = ChunkHeader { file_id: 3, chunk_index: 7, offset: 917504, len: 131072, blake3: [5; 32], codec: 0, fresh: false, filter: 0 };
        assert_eq!(encode(&raw).unwrap(), encode(&old).unwrap(), "원본 청크 헤더는 옛 형식과 같은 바이트");
        let from_old: ChunkHeader = ciborium::from_reader(encode(&old).unwrap().as_slice()).unwrap();
        assert_eq!(from_old.codec, 0);
        let zstd = ChunkHeader { codec: crate::compress::ID_ZSTD, ..raw };
        let seen_by_old: ChunkHeaderOld = ciborium::from_reader(encode(&zstd).unwrap().as_slice()).unwrap();
        assert_eq!(seen_by_old, old, "옛 버전은 codec 칸을 무시");
        let back: ChunkHeader = ciborium::from_reader(encode(&zstd).unwrap().as_slice()).unwrap();
        assert_eq!(back.codec, crate::compress::ID_ZSTD);
        assert!(!back.fresh);
        // v0.6.0 스트림 청크: fresh 칸이 있어도 옛 버전은 무시하고, 새 버전은 왕복한다.
        let st = ChunkHeader { codec: crate::compress::ID_ZSTD_STREAM, fresh: true, ..raw };
        let seen_by_old: ChunkHeaderOld = ciborium::from_reader(encode(&st).unwrap().as_slice()).unwrap();
        assert_eq!(seen_by_old, old);
        let back: ChunkHeader = ciborium::from_reader(encode(&st).unwrap().as_slice()).unwrap();
        assert_eq!((back.codec, back.fresh), (crate::compress::ID_ZSTD_STREAM, true));
        // fresh=false는 칸 자체를 안 쓴다
        let nf = ChunkHeader { codec: crate::compress::ID_ZSTD, fresh: false, ..raw };
        assert_eq!(encode(&nf).unwrap(), encode(&zstd).unwrap());
        // v0.6.2 x86 필터: filter 칸도 옛 버전은 무시하고(보내는 쪽이 caps로 거름), 새 버전은 왕복. 0이면 칸을 안 쓴다.
        let fx = ChunkHeader { codec: crate::compress::ID_XZ_STREAM, fresh: true, filter: crate::bcj::FILTER_X86, ..raw };
        let seen_by_old: ChunkHeaderOld = ciborium::from_reader(encode(&fx).unwrap().as_slice()).unwrap();
        assert_eq!(seen_by_old, old);
        let back: ChunkHeader = ciborium::from_reader(encode(&fx).unwrap().as_slice()).unwrap();
        assert_eq!((back.codec, back.fresh, back.filter), (crate::compress::ID_XZ_STREAM, true, 1));
        let f0 = ChunkHeader { filter: 0, ..st.clone() };
        assert_eq!(encode(&f0).unwrap(), encode(&st).unwrap());
        let st61 = ChunkHeader { codec: crate::compress::ID_ZSTD_STREAM, fresh: true, ..raw };
        assert_eq!(encode(&st61).unwrap(), encode(&f0).unwrap(), "filter 0 = v0.6.1 바이트 그대로");
    }

    #[tokio::test]
    async fn progress_frame_roundtrip() {
        let mut buf = Vec::new();
        let m = ProgressMsg { written: 123_456_789, wire: 9_876, ms: 250 };
        write_msg(&mut buf, FrameType::Progress, &m).await.unwrap();
        let mut r = buf.as_slice();
        let got: ProgressMsg = expect(&mut r, FrameType::Progress).await.unwrap();
        assert_eq!(got, m);
        // 옛 보내는 쪽처럼 VERIFIED만 기다리면 PROGRESS는 오류 → 받는 쪽이 caps를 보고 막아야 하는 이유.
        let mut r = buf.as_slice();
        assert!(expect::<_, Verified>(&mut r, FrameType::Verified).await.is_err());
    }

    #[test]
    fn hello_name_is_optional() {
        // v0.2.1 이하가 보낸 HELLO(이름 칸 없음)도 읽힌다.
        #[derive(Serialize)]
        struct HelloOld {
            minor: u32,
            caps: Vec<String>,
            app: String,
        }
        let old = encode(&HelloOld { minor: 0, caps: vec![], app: "p2ps-cli 0.1.2".into() }).unwrap();
        let h: Hello = ciborium::from_reader(old.as_slice()).unwrap();
        assert_eq!(h.name, "");
        // 새 HELLO는 이름까지 왕복한다.
        let new = encode(&Hello { minor: 0, caps: vec![], app: "p2ps-desktop 0.2.2".into(), name: "민수 노트북".into(), ..Default::default() }).unwrap();
        let h: Hello = ciborium::from_reader(new.as_slice()).unwrap();
        assert_eq!(h.name, "민수 노트북");
    }

    #[tokio::test]
    async fn error_frame_becomes_error() {
        let mut buf = Vec::new();
        write_msg(&mut buf, FrameType::Error, &ErrorMsg { code: ERR_FILE_CHANGED.into(), reason: "바뀜".into() })
            .await
            .unwrap();
        let mut r = buf.as_slice();
        let e = expect::<_, Done>(&mut r, FrameType::Done).await.unwrap_err();
        assert!(e.to_string().contains("FILE_CHANGED"));
    }

    /// (v0.7.1) HELLO `look`: 정하지 않으면(CLI) 옛 버전과 바이트까지 같고, 있으면 옛 버전은 무시한다.
    #[test]
    fn hello_look_is_optional_both_ways() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Old {
            minor: u32,
            caps: Vec<String>,
            app: String,
            name: String,
        }
        let old = Old { minor: 2, caps: vec!["zstd".into()], app: "p2ps-desktop 0.7.0".into(), name: "서재".into() };
        let new = Hello { minor: 2, caps: vec!["zstd".into()], app: "p2ps-desktop 0.7.0".into(), name: "서재".into(), ..Default::default() };
        assert_eq!(encode(&new).unwrap(), encode(&old).unwrap());
        assert_eq!(ciborium::from_reader::<Hello, _>(encode(&old).unwrap().as_slice()).unwrap().look, "");
        let with = Hello { look: "laptop,#4a6fb5".into(), ..new };
        assert_eq!(ciborium::from_reader::<Old, _>(encode(&with).unwrap().as_slice()).unwrap(), old);
        assert_eq!(ciborium::from_reader::<Hello, _>(encode(&with).unwrap().as_slice()).unwrap().look, "laptop,#4a6fb5");
    }

    /// (v0.6.1, C10) HELLO `dec`·`cores`: 비어 있으면 CBOR에 안 들어가고(옛 버전과 같은 바이트), 있으면 새 버전이 읽고
    /// 옛 버전(칸을 모름)은 무시한다.
    #[test]
    fn hello_dec_is_optional_both_ways() {
        #[derive(Serialize, Deserialize)]
        struct OldHello {
            minor: u32,
            #[serde(default)]
            caps: Vec<String>,
            #[serde(default)]
            app: String,
            #[serde(default)]
            name: String,
        }
        let plain = Hello { minor: 2, caps: vec!["zstd".into()], app: "p2ps-cli 0.6.1".into(), ..Default::default() };
        let old = OldHello { minor: 2, caps: vec!["zstd".into()], app: "p2ps-cli 0.6.1".into(), name: String::new() };
        assert_eq!(encode(&plain).unwrap(), encode(&old).unwrap(), "dec·cores가 없으면 바이트까지 같음");
        let mut rx = plain.clone();
        rx.dec.insert("xz".into(), 120);
        rx.cores = 8;
        let b = encode(&rx).unwrap();
        let back: Hello = ciborium::from_reader(b.as_slice()).unwrap();
        assert_eq!((back.dec.get("xz").copied(), back.cores), (Some(120), 8));
        let o: OldHello = ciborium::from_reader(b.as_slice()).unwrap();
        assert_eq!(o.minor, 2);
        let n: Hello = ciborium::from_reader(encode(&old).unwrap().as_slice()).unwrap();
        assert!(n.dec.is_empty() && n.cores == 0);
    }
}
