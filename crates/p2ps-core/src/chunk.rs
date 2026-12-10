//! 청크 크기 공식(D14, §9.5)과 루트 해시 방식 A(D50, §9.6).

/// 최소 청크 크기 128 KiB.
pub const MIN_CHUNK: u64 = 128 * 1024;
/// 최대 청크 크기 16 MiB. 이 크기에 도달한 뒤에는 청크 개수 제한이 없다.
pub const MAX_CHUNK: u64 = 16 * 1024 * 1024;
/// 목표 청크 개수.
pub const TARGET_COUNT: u64 = 2000;

/// 루트 해시용 BLAKE3 derive_key 문맥 문자열 [제안].
pub const ROOT_HASH_CONTEXT: &str = "p2ps 2026 root hash v0";

/// `chunk_size = min(16 MiB, max(128 KiB, next_pow2(ceil(file_size / 2000))))`
pub fn chunk_size(file_size: u64) -> u32 {
    let want = file_size.div_ceil(TARGET_COUNT).max(1);
    let pow2 = want.checked_next_power_of_two().unwrap_or(MAX_CHUNK);
    pow2.clamp(MIN_CHUNK, MAX_CHUNK) as u32
}

/// `chunk_count = ceil(file_size / chunk_size)`. 0바이트 파일은 0개.
pub fn chunk_count(file_size: u64, chunk_size: u32) -> u64 {
    file_size.div_ceil(chunk_size as u64)
}

/// `index`번째 청크의 길이.
pub fn chunk_len(file_size: u64, chunk_size: u32, index: u64) -> u64 {
    let start = index * chunk_size as u64;
    if start >= file_size {
        return 0;
    }
    (file_size - start).min(chunk_size as u64)
}

/// 청크 하나의 BLAKE3 해시.
pub fn chunk_hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// 루트 해시 방식 A: `chunk_size(u32 BE) ‖ file_size(u64 BE) ‖ 청크 해시들`을
/// BLAKE3 derive_key 모드로 해싱한다. 0바이트 파일은 빈 목록의 해시.
pub fn root_hash(chunk_size: u32, file_size: u64, chunk_hashes: &[[u8; 32]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key(ROOT_HASH_CONTEXT);
    h.update(&chunk_size.to_be_bytes());
    h.update(&file_size.to_be_bytes());
    for c in chunk_hashes {
        h.update(c);
    }
    *h.finalize().as_bytes()
}

/// 해시를 짧은 16진수 문자열로 (화면 표시용).
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn table_from_handoff_9_5() {
        // §9.5 표의 경계값
        assert_eq!(chunk_size(0), 128 * 1024);
        assert_eq!(chunk_size(250 * MIB), 128 * 1024);
        assert_eq!(chunk_size(250 * MIB + 1), 256 * 1024);
        assert_eq!(chunk_size(500 * MIB), 256 * 1024);
        assert_eq!(chunk_size(1000 * MIB), 512 * 1024);
        assert_eq!(chunk_size(2000 * MIB), MIB as u32);
        assert_eq!(chunk_size(4000 * MIB), 2 * MIB as u32);
        assert_eq!(chunk_size(8000 * MIB), 4 * MIB as u32);
        assert_eq!(chunk_size(16000 * MIB), 8 * MIB as u32);
        assert_eq!(chunk_size(32000 * MIB), 16 * MIB as u32);
        // 31.25 GiB 초과: 16 MiB 유지, 2000개 초과 허용
        let big = 100 * 1024 * MIB;
        assert_eq!(chunk_size(big), 16 * MIB as u32);
        assert_eq!(chunk_count(big, chunk_size(big)), 6400);
        assert!(chunk_count(32000 * MIB, chunk_size(32000 * MIB)) <= 2000);
        assert_eq!(chunk_size(u64::MAX), 16 * MIB as u32);
    }

    #[test]
    fn lengths() {
        let cs = 128 * 1024;
        assert_eq!(chunk_count(0, cs), 0);
        assert_eq!(chunk_count(1, cs), 1);
        assert_eq!(chunk_len(300_000, cs, 0), 131_072);
        assert_eq!(chunk_len(300_000, cs, 2), 300_000 - 2 * 131_072);
        assert_eq!(chunk_len(300_000, cs, 3), 0);
    }

    #[test]
    fn root_hash_depends_on_everything() {
        let a = root_hash(131072, 10, &[[1; 32]]);
        assert_ne!(a, root_hash(131072, 11, &[[1; 32]]));
        assert_ne!(a, root_hash(262144, 10, &[[1; 32]]));
        assert_ne!(a, root_hash(131072, 10, &[[2; 32]]));
        assert_eq!(a, root_hash(131072, 10, &[[1; 32]]));
    }
}
