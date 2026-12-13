//! 터미널 입출력 도우미.

use std::io::{BufRead, Write};
use std::sync::OnceLock;

use p2ps_core::net;
use tokio::sync::{Mutex, mpsc};

/// 받는 PC에 안내할 실행 명령 앞부분 (PowerShell·명령 프롬프트 모두 `.\p2ps.exe`로 실행된다).
pub fn exe_cmd() -> &'static str {
    if cfg!(windows) { r".\p2ps.exe" } else { "./p2ps" }
}

/// 표준 입력을 한 줄씩 읽는 스레드 하나와 그 줄을 받는 통로.
///
/// v0.1.1은 질문할 때마다 입력을 직접 읽어서, 질문 도중 상대가 끊겨도 질문을 거둘 수 없었다(실측 L9).
/// 이제 질문은 이 통로를 기다리기만 하므로 언제든 취소할 수 있고, 취소된 뒤 친 줄은 다음 질문 전에 버린다.
fn lines() -> &'static Mutex<mpsc::UnboundedReceiver<String>> {
    static LINES: OnceLock<Mutex<mpsc::UnboundedReceiver<String>>> = OnceLock::new();
    LINES.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            loop {
                let mut line = String::new();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Mutex::new(rx)
    })
}

/// y/n을 묻는다. 그냥 엔터면 `default`. 입력이 닫혀 있으면 `false`.
///
/// 취소해도 안전하다(`tokio::select!`로 다른 일과 같이 기다려도 된다).
pub async fn ask_yes_no(prompt: &str, default: bool) -> bool {
    let mut rx = lines().lock().await;
    // 질문이 뜨기 전에 친 줄(앞 질문이 취소된 뒤 친 y 등)은 이 질문의 답으로 쓰지 않는다.
    while rx.try_recv().is_ok() {}
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    match rx.recv().await {
        None => false,
        Some(line) => match line.trim().to_lowercase().as_str() {
            "" => default,
            "y" | "yes" | "ㅛ" | "예" | "네" | "응" => true,
            _ => false,
        },
    }
}

fn is_exe_word(a: &str) -> bool {
    let a = a.to_ascii_lowercase();
    let a = a.trim_start_matches(".\\").trim_start_matches("./");
    a == "p2ps" || a == "p2ps.exe"
}

fn quote_if_needed(a: &str) -> String {
    if a.chars().any(char::is_whitespace) { format!("\"{a}\"") } else { a.to_string() }
}

/// 자주 하는 명령 입력 실수를 알아채고 (안내 문구, 고친 명령)을 돌려준다 (실측 L12).
///
/// - `p2ps.exe endpoint… -o recv -y` — `receive`가 빠짐 (T6 첫 시도)
/// - `p2ps.exe p2ps receive endpoint…` — 화면의 `p2ps receive …`를 붙이면서 `p2ps`가 두 번 들어감
pub fn command_fix_hint(args: &[String]) -> Option<(&'static str, String)> {
    let first = args.get(1)?;
    if matches!(first.as_str(), "send" | "receive" | "id" | "bench" | "help") || first.starts_with('-') {
        return None;
    }
    let ticket_pos = args.iter().skip(1).position(|a| net::looks_like_ticket(a))? + 1;
    let ticket = args[ticket_pos].trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
    let rest: Vec<String> = args
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(i, a)| *i != ticket_pos && a.as_str() != "receive" && !is_exe_word(a))
        .map(|(_, a)| quote_if_needed(a))
        .collect();
    let why = if is_exe_word(first) {
        "명령 앞의 p2ps가 두 번 들어간 것 같아요."
    } else {
        "명령에 receive가 빠진 것 같아요. 티켓 앞에 receive를 넣어야 해요."
    };
    let mut fixed = format!("{} receive {ticket}", exe_cmd());
    for r in rest {
        fixed.push(' ');
        fixed.push_str(&r);
    }
    Some((why, fixed))
}

/// 탐색기에서 더블클릭했을 때(인자 없음) 보여 주는 안내.
pub fn print_double_click_help() {
    let exe = exe_cmd();
    println!("P2PS {} — 부스 테스트 빌드\n", p2ps_core::VERSION);
    println!("이 프로그램은 PowerShell이나 명령 프롬프트에서 실행해요.\n");
    println!("  보내기:  {exe} send 파일이름");
    println!("  받기  :  보내는 PC 화면에 나온 \"{exe} receive …\" 한 줄을 통째로 붙여 넣기");
    println!("  압축 속도 재기:  {exe} bench 시험세트폴더");
    println!("  도움말:  {exe} --help\n");
    println!("이 폴더에서 PowerShell을 열려면: 탐색기 주소창에 powershell 입력 후 엔터\n");
    print!("엔터를 누르면 닫혀요...");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "endpointaalddi4gr5fcl32xp2dulfwhp55qpjzjefugicl7pjt6bohvwxda6ayaenuhi5dqom5c6l3bobztcljrfzzgk3dbpexg4mbon";

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn missing_receive() {
        let (why, fixed) = command_fix_hint(&a(&[r".\p2ps.exe", T, "-o", "recv", "-y"])).unwrap();
        assert!(why.contains("receive"));
        assert_eq!(fixed, format!("{} receive {T} -o recv -y", exe_cmd()));
    }

    #[test]
    fn doubled_exe_word() {
        let (why, fixed) = command_fix_hint(&a(&["p2ps.exe", "p2ps", "receive", T])).unwrap();
        assert!(why.contains("두 번"));
        assert_eq!(fixed, format!("{} receive {T}", exe_cmd()));
    }

    #[test]
    fn keeps_spaced_args_quoted() {
        let (_, fixed) = command_fix_hint(&a(&["p2ps", T, "-o", "받은 파일"])).unwrap();
        assert!(fixed.ends_with("-o \"받은 파일\""));
    }

    #[test]
    fn correct_commands_untouched() {
        assert!(command_fix_hint(&a(&["p2ps", "receive", T])).is_none());
        assert!(command_fix_hint(&a(&["p2ps", "send", "a.zip"])).is_none());
        assert!(command_fix_hint(&a(&["p2ps", "--version"])).is_none());
        assert!(command_fix_hint(&a(&["p2ps", "sned", "a.zip"])).is_none());
    }
}
