//! PC↔PC 첫 연결 확인 코드 (D20, D50, §9.10).
//!
//! ```text
//! h    = BLAKE3.derive_key("p2ps 2026 confirm code v0", SP 공개키(32B) ‖ RP 공개키(32B))
//! code = (h 앞 8바이트를 u64 BE로) mod 1,000,000   → 6자리
//! ```
//! 두 공개키는 iroh가 인증하므로 중간자가 바꿔치기할 수 없다.

/// 확인 코드용 문맥 문자열 [제안].
pub const CONFIRM_CONTEXT: &str = "p2ps 2026 confirm code v0";

/// SP·RP 공개키로 6자리 확인 코드를 만든다.
pub fn confirm_code(sp_public: &[u8; 32], rp_public: &[u8; 32]) -> u32 {
    let mut h = blake3::Hasher::new_derive_key(CONFIRM_CONTEXT);
    h.update(sp_public);
    h.update(rp_public);
    let out = h.finalize();
    let first8: [u8; 8] = out.as_bytes()[..8].try_into().expect("8 bytes");
    (u64::from_be_bytes(first8) % 1_000_000) as u32
}

/// `42917` → `"042 917"`
pub fn format_code(code: u32) -> String {
    let s = format!("{code:06}");
    format!("{} {}", &s[..3], &s[3..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_digits_and_order_matters() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let c1 = confirm_code(&a, &b);
        let c2 = confirm_code(&b, &a);
        assert!(c1 < 1_000_000);
        assert_ne!(c1, c2, "SP/RP 순서가 바뀌면 코드도 달라야 한다");
        assert_eq!(c1, confirm_code(&a, &b), "같은 쌍이면 항상 같다");
        assert_eq!(format_code(42917), "042 917");
        assert_eq!(format_code(0), "000 000");
    }
}
