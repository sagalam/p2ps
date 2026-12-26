//! (v0.6.2) x86 BCJ 필터 — 실행 파일(PE)의 `call`/`jmp`(E8/E9) 상대 주소를 절대 주소로 바꿔 압축이 더 잘 되게 한다.
//!
//! - 알고리즘은 LZMA SDK `Bra86.c`의 `x86_Convert`를 그대로 옮겼다 (**퍼블릭 도메인**, 이 저장소의 MIT OR Apache-2.0과
//!   문제없음). 상태(`prev_mask`)를 들고 다녀서 되돌리기가 정확하다. 더 단순한 "E8/E9 + 25비트 감기" 방식은 앞 변환의
//!   피연산자 바이트가 다음 판단에 섞여 되돌리기가 틀렸다(12/17 시험, 121,886번째 바이트).
//! - **청크마다 독립**: 청크마다 상태 0에서 시작하고 `ip` = 파일 안에서 청크 시작 위치(u32로 감김). 청크 끝 4바이트에
//!   걸친 명령은 바꾸지 않는다 — 보내는 쪽과 받는 쪽이 같은 규칙이라 맞는다.
//! - 길이를 바꾸지 않고 메모리도 더 쓰지 않는다. 해시는 원본 기준이라 되돌리기가 틀리면 해시 검사에서 걸린다.
//! - 쓰는 곳: 보내는 쪽은 원본 청크 → [`encode`] → 압축, 받는 쪽은 풀기 → [`decode`] → 해시 검사 (`transfer.rs`).

/// HELLO caps 이름: "x86 필터를 거친 청크(CHUNK `filter` = 1)를 되돌릴 수 있다".
pub const CAP_BCJ_X86: &str = "bcj-x86";

/// CHUNK `filter` 칸 값.
pub const FILTER_NONE: u8 = 0;
pub const FILTER_X86: u8 = 1;

/// PE 판정에 읽는 파일 앞부분 크기.
pub const PE_HEAD_BYTES: usize = 4096;

const MASK_ALLOWED: [bool; 8] = [true, true, true, false, true, false, false, false];
const MASK_BIT: [u32; 8] = [0, 1, 2, 2, 3, 3, 3, 3];

#[inline]
fn ms_byte(b: u8) -> bool {
    b == 0 || b == 0xFF
}

/// `Bra86.c` `x86_Convert` (상태 0에서 시작). 바꾼 범위의 끝 위치를 돌려준다.
fn convert(data: &mut [u8], ip: u32, encoding: bool) -> usize {
    let size = data.len();
    if size < 5 {
        return 0;
    }
    let ip = ip.wrapping_add(5);
    let limit = size - 4;
    let mut prev_mask: u32 = 0;
    // C: prevPosT = (SizeT)0 - 1 (빼기는 감기는 값으로)
    let mut prev_pos: usize = usize::MAX;
    let mut pos: usize = 0;
    loop {
        while pos < limit && (data[pos] & 0xFE) != 0xE8 {
            pos += 1;
        }
        if pos >= limit {
            break;
        }
        let d = pos.wrapping_sub(prev_pos);
        if d > 3 {
            prev_mask = 0;
        } else {
            prev_mask = (prev_mask << (d - 1)) & 0x7;
            if prev_mask != 0 {
                let b = data[pos + 4 - MASK_BIT[prev_mask as usize] as usize];
                if !MASK_ALLOWED[prev_mask as usize] || ms_byte(b) {
                    prev_pos = pos;
                    prev_mask = ((prev_mask << 1) & 0x7) | 1;
                    pos += 1;
                    continue;
                }
            }
        }
        prev_pos = pos;
        if ms_byte(data[pos + 4]) {
            let mut src = u32::from_le_bytes([data[pos + 1], data[pos + 2], data[pos + 3], data[pos + 4]]);
            let mut dest;
            loop {
                let here = ip.wrapping_add(pos as u32);
                dest = if encoding { here.wrapping_add(src) } else { src.wrapping_sub(here) };
                if prev_mask == 0 {
                    break;
                }
                let index = MASK_BIT[prev_mask as usize] * 8;
                let b = (dest >> (24 - index)) as u8;
                if !ms_byte(b) {
                    break;
                }
                src = dest ^ ((1u32 << (32 - index)) - 1);
            }
            data[pos + 4] = !(((dest >> 24) & 1).wrapping_sub(1)) as u8;
            data[pos + 3] = (dest >> 16) as u8;
            data[pos + 2] = (dest >> 8) as u8;
            data[pos + 1] = dest as u8;
            pos += 5;
        } else {
            prev_mask = ((prev_mask << 1) & 0x7) | 1;
            pos += 1;
        }
    }
    pos
}

/// 보내는 쪽: 원본 청크에 필터를 씌운다. `ip` = 파일 안에서 이 청크의 시작 위치 (u32로 감김).
pub fn encode(data: &mut [u8], ip: u64) {
    convert(data, ip as u32, true);
}

/// 받는 쪽: 풀어 낸 청크에서 필터를 벗긴다 ([`encode`]의 정확한 역).
pub fn decode(data: &mut [u8], ip: u64) {
    convert(data, ip as u32, false);
}

/// 앞부분만 보고 판정할 때 이만큼이면 된다.
pub fn head_len() -> usize {
    PE_HEAD_BYTES
}

/// 파일 앞부분이 x86·x64 PE(Windows 실행 파일·DLL)인지: `MZ` → `e_lfanew`(0x3C) → `PE\0\0` → machine
/// `0x8664`(x64) 또는 `0x14c`(x86). ARM64(`0xAA64`) 등은 x86 필터로 이득이 없어 뺀다.
pub fn is_x86_pe(head: &[u8]) -> bool {
    if head.len() < 0x40 || &head[..2] != b"MZ" {
        return false;
    }
    let lfanew = u32::from_le_bytes([head[0x3C], head[0x3D], head[0x3E], head[0x3F]]) as usize;
    let Some(end) = lfanew.checked_add(6) else { return false };
    if end > head.len() || &head[lfanew..lfanew + 4] != b"PE\0\0" {
        return false;
    }
    matches!(u16::from_le_bytes([head[lfanew + 4], head[lfanew + 5]]), 0x8664 | 0x014c)
}

/// 파일을 열어 앞부분으로 [`is_x86_pe`]를 판정한다. 못 읽으면 `false`.
pub fn file_is_x86_pe(path: &std::path::Path) -> bool {
    crate::testsw::open_source(path).is_ok_and(open_file_is_x86_pe)
}

/// 이미 연 파일로 판정한다 (v0.6.4). 읽는 위치를 처음으로 옮긴다. 못 읽으면 `false`.
pub fn open_file_is_x86_pe(mut f: impl std::io::Read + std::io::Seek) -> bool {
    use std::io::Read;
    if f.rewind().is_err() {
        return false;
    }
    let mut head = Vec::with_capacity(PE_HEAD_BYTES);
    if f.take(PE_HEAD_BYTES as u64).read_to_end(&mut head).is_err() {
        return false;
    }
    is_x86_pe(&head)
}

/// 시험 전용 스위치 `P2PS_TEST_NO_BCJ=1`: 보내는 쪽이 x86 필터를 쓰지 않는다 (같은 빌드로 필터 켬·끔 비교용).
pub fn test_disabled() -> bool {
    crate::testsw::on("NO_BCJ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 결정적인 의사 난수 (xorshift).
    fn rng(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed | 1;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    /// E8/E9과 0x00·0xFF가 아주 많은 "기계어 같은" 데이터 — 상태(prev_mask) 경로를 골고루 지나게.
    fn code_like(n: usize, seed: u64) -> Vec<u8> {
        let mut r = rng(seed);
        (0..n)
            .map(|_| match r() % 8 {
                0 => 0xE8,
                1 => 0xE9,
                2 => 0x00,
                3 => 0xFF,
                _ => r() as u8,
            })
            .collect()
    }

    fn roundtrip(orig: &[u8], ip: u64) {
        let mut d = orig.to_vec();
        encode(&mut d, ip);
        decode(&mut d, ip);
        assert_eq!(d, orig, "ip {ip} 길이 {}", orig.len());
    }

    #[test]
    fn short_chunks_are_untouched() {
        for n in 0..=4 {
            let orig = vec![0xE8; n];
            let mut d = orig.clone();
            encode(&mut d, 0);
            assert_eq!(d, orig, "{n}바이트는 그대로");
        }
    }

    #[test]
    fn five_bytes_convert_and_return() {
        // call +0x10 at 0 → 절대 주소 0x10 + 5 = 0x15
        let orig = [0xE8, 0x10, 0x00, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90];
        let mut d = orig;
        encode(&mut d, 0);
        assert_eq!(&d[..5], &[0xE8, 0x15, 0x00, 0x00, 0x00]);
        decode(&mut d, 0);
        assert_eq!(d, orig);
        // 5바이트 딱(끝 4바이트 규칙 → 바꿀 자리 없음)
        let mut e = [0xE8, 0x10, 0x00, 0x00, 0x00];
        encode(&mut e, 0);
        assert_eq!(e[1], 0x15, "limit = size - 4 = 1 → 0번 자리는 바뀜");
    }

    #[test]
    fn roundtrips_many_shapes() {
        for (i, n) in [5usize, 6, 7, 8, 9, 31, 4096, 131_072, 1 << 20].into_iter().enumerate() {
            let d = code_like(n, 0x51 + i as u64);
            for ip in [0u64, 1, 4, 131_072, 1 << 20, (1u64 << 32) - 3, (1u64 << 32) + 7, 0xFFFF_FFF0, 5 << 30] {
                roundtrip(&d, ip);
            }
        }
    }

    #[test]
    fn roundtrips_random_bytes_and_chunk_edges() {
        let mut r = rng(0x1234);
        let data: Vec<u8> = (0..(3 << 20) + 17).map(|_| r() as u8).collect();
        // 청크 경계에 E8이 걸치게 일부러 심는다
        let mut data = data;
        for cs in [131_072usize, 1 << 20] {
            for k in 1..3 {
                let at = k * cs - 2;
                if at + 5 < data.len() {
                    data[at] = 0xE8;
                    data[at + 4] = 0x00;
                }
            }
        }
        for cs in [131_072usize, 1 << 20] {
            for (i, c) in data.chunks(cs).enumerate() {
                roundtrip(c, (i * cs) as u64);
            }
        }
    }

    /// C 원본(`Bra86.c` 방식, compression 문서 부록 B.6 `bcj.c`)과 같은 출력인지. 시험 파일이 있을 때만:
    /// `P2PS_BCJ_IN`(원본) · `P2PS_BCJ_REF`(`bcj enc <청크> < 원본`) · `P2PS_BCJ_CHUNK`(청크 바이트).
    #[test]
    fn matches_c_reference_when_given() {
        let (Ok(inp), Ok(refp), Ok(cs)) =
            (std::env::var("P2PS_BCJ_IN"), std::env::var("P2PS_BCJ_REF"), std::env::var("P2PS_BCJ_CHUNK"))
        else {
            return;
        };
        let cs: usize = cs.parse().unwrap();
        let orig = std::fs::read(inp).unwrap();
        let want = std::fs::read(refp).unwrap();
        let mut got = orig.clone();
        for (i, c) in got.chunks_mut(cs).enumerate() {
            encode(c, (i * cs) as u64);
        }
        let first_diff = got.iter().zip(&want).position(|(a, b)| a != b);
        assert_eq!(first_diff, None, "C와 다른 첫 바이트");
        assert_eq!(got.len(), want.len());
        assert_ne!(got, orig, "실행 파일이면 무언가 바뀌어야 함");
        for (i, c) in got.chunks_mut(cs).enumerate() {
            decode(c, (i * cs) as u64);
        }
        assert!(got == orig, "되돌리기");
    }

    #[test]
    fn pe_detection() {
        let mut h = vec![0u8; 0x200];
        h[..2].copy_from_slice(b"MZ");
        h[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        h[0x80..0x84].copy_from_slice(b"PE\0\0");
        h[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        assert!(is_x86_pe(&h));
        h[0x84..0x86].copy_from_slice(&0x014cu16.to_le_bytes());
        assert!(is_x86_pe(&h));
        h[0x84..0x86].copy_from_slice(&0xAA64u16.to_le_bytes());
        assert!(!is_x86_pe(&h), "ARM64는 빼기");
        h[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        h[0x3C..0x40].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        assert!(!is_x86_pe(&h), "e_lfanew가 앞부분 밖");
        assert!(!is_x86_pe(b"MZ"));
        assert!(!is_x86_pe(&[0u8; 0x100]));
    }
}
