//! 터미널 입출력 도우미.

use std::io::{BufRead, Write};

/// `1234567` → `"1.23 MB"` (10^3 단위, MB/s와 맞춘다)
pub fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.2} {}", U[i]) }
}

/// y/n을 묻는다. 그냥 엔터면 `default`.
pub async fn ask_yes_no(prompt: &str, default: bool) -> bool {
    let prompt = prompt.to_string();
    tokio::task::spawn_blocking(move || {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        match line.trim().to_lowercase().as_str() {
            "" => default,
            "y" | "yes" | "ㅛ" | "예" | "네" | "응" => true,
            _ => false,
        }
    })
    .await
    .unwrap_or(false)
}

/// 탐색기에서 더블클릭했을 때(인자 없음) 보여 주는 안내.
pub fn print_double_click_help() {
    println!("P2PS {} — 부스 테스트 빌드\n", p2ps_core::VERSION);
    println!("이 프로그램은 명령 프롬프트나 PowerShell에서 실행해요.\n");
    println!("  보내기:  p2ps send 파일이름");
    println!("  받기  :  p2ps receive <보내는 PC에 나온 티켓>");
    println!("  도움말:  p2ps --help\n");
    println!("이 폴더에서 PowerShell을 열려면: 탐색기 주소창에 powershell 입력 후 엔터");
    println!("그다음 .\\p2ps.exe send 파일이름 처럼 실행하세요.\n");
    print!("엔터를 누르면 닫혀요...");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bytes() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1_500_000), "1.50 MB");
        assert_eq!(human_bytes(2_000_000_000), "2.00 GB");
    }
}
