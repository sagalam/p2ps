//! 받은 파일 안전 규칙 (D17, §12). PC↔PC로 받은 모든 파일에 적용한다.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use unicode_normalization::UnicodeNormalization;

/// Windows 예약 이름 (확장자가 붙어도 예약이다: `CON.txt`).
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// 보이지 않거나 빈칸처럼 보이는 글자 (이름 속이기에 쓰인다).
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{115F}' | '\u{1160}' | '\u{180E}' | '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2064}' | '\u{2800}' | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}'
    )
}

/// 기기 별명 최대 길이 (글자 수).
pub const NAME_MAX_CHARS: usize = 20;

/// 사람이 보는 기기 별명을 정리한다 (내가 정할 때와 상대에게서 받을 때 모두).
///
/// NFC 정규화 → 제어·방향 제어·보이지 않는 글자 제거 → `@` 제거(핸들 `별명@ID`와 헷갈리지 않게) →
/// 공백 여러 개는 하나로, 앞뒤 공백 제거 → 최대 20자. 결과가 비면 "별명 없음".
pub fn sanitize_display_name(name: &str) -> String {
    let cleaned: String = name
        .nfc()
        .filter(|c| !c.is_control() && !is_bidi_control(*c) && !is_invisible(*c) && *c != '@' && *c != '＠')
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(NAME_MAX_CHARS).collect::<String>().trim_end().to_string()
}

/// 경로 구성 요소(파일·폴더 이름) 하나를 정리한다.
///
/// NFC 정규화 → 제어 문자·방향 제어 문자 제거 → Windows 금지 문자 치환 →
/// 끝의 점·공백 제거 → 예약 이름 앞에 `_` → 빈 이름은 `_`.
pub fn sanitize_component(name: &str) -> String {
    let mut s: String = name
        .nfc()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    let stem = s.split('.').next().unwrap_or("").trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        s.insert(0, '_');
    }
    if s.is_empty() {
        s.push('_');
    }
    s
}

/// 보내는 쪽이 준 상대 경로(UTF-8, `/` 구분)를 검사하고 정리한다.
///
/// 경로 탈출(`..`), 절대 경로, 드라이브 문자, UNC는 거부한다.
pub fn sanitize_rel_path(rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        bail!("파일 이름이 비어 있어요");
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        bail!("절대 경로는 받을 수 없어요: {rel}");
    }
    let parts: Vec<&str> = rel.split(['/', '\\']).collect();
    if let Some(first) = parts.first() {
        let b = first.as_bytes();
        if b.len() >= 2 && b[1] == b':' {
            bail!("드라이브 문자가 들어간 경로는 받을 수 없어요: {rel}");
        }
    }
    let mut out = PathBuf::new();
    for p in parts {
        if p.is_empty() || p == "." {
            continue;
        }
        if p == ".." {
            bail!("폴더 밖으로 나가는 경로는 받을 수 없어요: {rel}");
        }
        out.push(sanitize_component(p));
    }
    if out.as_os_str().is_empty() {
        bail!("파일 이름이 비어 있어요");
    }
    Ok(out)
}

/// `dir/name`이 이미 있으면 `이름 (1).확장자`, `이름 (2).확장자` … 를 찾는다.
/// `reserved`에 들어 있는 경로도 피한다(같은 전송 안의 중복).
pub fn unique_path(target: &Path, reserved: &[PathBuf]) -> PathBuf {
    let taken = |p: &Path| p.exists() || part_path(p).exists() || reserved.iter().any(|r| eq_ci(r, p));
    if !taken(target) {
        return target.to_path_buf();
    }
    let parent = target.parent().unwrap_or(Path::new(""));
    let stem = target.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = target.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for i in 1.. {
        let cand = parent.join(format!("{stem} ({i}){ext}"));
        if !taken(&cand) {
            return cand;
        }
    }
    unreachable!()
}

fn eq_ci(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// 받는 중인 임시 파일 이름: `<원래이름>.p2ps-part`
pub fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_os_string();
    s.push(".p2ps-part");
    PathBuf::from(s)
}

/// Mark-of-the-Web(`Zone.Identifier`, ZoneId=3)을 붙인다. NTFS가 아니면 조용히 넘어간다.
/// 돌려주는 값: 붙였거나 붙일 필요가 없으면(Windows가 아님) `true`, 못 붙였으면(FAT32 등) `false`.
/// v0.5.2: 받는 쪽은 임시 파일(`.p2ps-part`)에 미리 붙인다 — NTFS는 같은 볼륨 안 이름 바꾸기에서
/// 대체 데이터 스트림을 그대로 유지한다.
pub fn mark_of_the_web(path: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut ads = path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        std::fs::write(PathBuf::from(ads), b"[ZoneTransfer]\r\nZoneId=3\r\n").is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names() {
        assert_eq!(sanitize_display_name("  민수   노트북 "), "민수 노트북");
        assert_eq!(sanitize_display_name("a@b"), "ab");
        assert_eq!(sanitize_display_name("선생님\u{202E}CP"), "선생님CP");
        assert_eq!(sanitize_display_name("\u{3164}\u{200B}"), "");
        assert_eq!(sanitize_display_name("줄\n바꿈"), "줄바꿈");
        assert_eq!(sanitize_display_name(&"가".repeat(30)).chars().count(), NAME_MAX_CHARS);
        assert_eq!(sanitize_display_name("abcdefghijklmnopqrs tu"), "abcdefghijklmnopqrs");
    }

    #[test]
    fn components() {
        assert_eq!(sanitize_component("photo.jpg"), "photo.jpg");
        assert_eq!(sanitize_component("a<b>c:d\"e|f?g*h"), "a_b_c_d_e_f_g_h");
        assert_eq!(sanitize_component("CON"), "_CON");
        assert_eq!(sanitize_component("con.txt"), "_con.txt");
        assert_eq!(sanitize_component("Lpt9.tar.gz"), "_Lpt9.tar.gz");
        assert_eq!(sanitize_component("console.txt"), "console.txt");
        assert_eq!(sanitize_component("name. . "), "name");
        assert_eq!(sanitize_component("..."), "_");
        assert_eq!(sanitize_component("bad\u{0007}bell"), "badbell");
        // RTLO 위장: "invoice" + U+202E + "gpj.exe" → 방향 제어 문자 제거
        assert_eq!(sanitize_component("invoice\u{202E}gpj.exe"), "invoicegpj.exe");
        // NFD 한글 → NFC
        let nfd = "\u{1112}\u{1161}\u{11AB}";
        assert_eq!(sanitize_component(nfd), "한");
    }

    #[test]
    fn rel_paths() {
        assert_eq!(sanitize_rel_path("a/b/c.txt").unwrap(), PathBuf::from("a").join("b").join("c.txt"));
        assert!(sanitize_rel_path("../etc/passwd").is_err());
        assert!(sanitize_rel_path("a/../../x").is_err());
        assert!(sanitize_rel_path("/etc/passwd").is_err());
        assert!(sanitize_rel_path("\\\\server\\share\\x").is_err());
        assert!(sanitize_rel_path("C:/Windows/x").is_err());
        assert!(sanitize_rel_path("c:x").is_err());
        assert!(sanitize_rel_path("").is_err());
        assert!(sanitize_rel_path("./").is_err());
        assert_eq!(sanitize_rel_path("a\\b").unwrap(), PathBuf::from("a").join("b"));
    }

    #[test]
    fn unique_names() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("x.txt");
        assert_eq!(unique_path(&t, &[]), t);
        std::fs::write(&t, b"1").unwrap();
        assert_eq!(unique_path(&t, &[]), dir.path().join("x (1).txt"));
        let r = vec![dir.path().join("x (1).txt")];
        assert_eq!(unique_path(&t, &r), dir.path().join("x (2).txt"));
    }
}
