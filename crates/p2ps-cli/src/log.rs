//! 화면 출력 + 로그 파일.
//!
//! 로그 파일 이름: `p2ps-log-<send|receive>-YYYYMMDD-HHMMSS.txt` (실측 기록 §25.6에 첨부).
//! 공인 IP가 들어 있으므로 저장소에 올리지 않는다(.gitignore).

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};

#[derive(Clone)]
pub struct Log {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    file: Option<File>,
    path: Option<PathBuf>,
    start: Instant,
    /// 진행률 줄이 화면에 떠 있는지 (다음 출력 전에 줄을 바꿔야 함)
    progress_shown: bool,
    last_progress: String,
    /// 질문(y/n)이 떠 있는 동안 화면 출력을 모아 둔다. 로그 파일에는 바로 쓴다.
    held: Option<Vec<String>>,
    /// 진행률 줄을 마지막으로 로그 파일에 쓴 때 (2초마다 한 줄).
    last_file_progress: Option<Instant>,
}

impl Log {
    pub fn open(role: &str, dir: &Path, enabled: bool) -> Result<Self> {
        let (file, path) = if enabled {
            std::fs::create_dir_all(dir).with_context(|| format!("로그 폴더를 만들 수 없어요: {}", dir.display()))?;
            let name = format!("p2ps-log-{role}-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S"));
            let p = dir.join(name);
            let f = File::create(&p).with_context(|| format!("로그 파일을 만들 수 없어요: {}", p.display()))?;
            (Some(f), Some(p))
        } else {
            (None, None)
        };
        let log = Self {
            inner: Arc::new(Mutex::new(Inner {
                file,
                path,
                start: Instant::now(),
                progress_shown: false,
                last_progress: String::new(),
                held: None,
                last_file_progress: None,
            })),
        };
        log.header(&format!("시작: {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S %z")));
        Ok(log)
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.inner.lock().expect("lock").path.clone()
    }

    fn write_file(inner: &mut Inner, line: &str) {
        let t = inner.start.elapsed().as_secs_f64();
        if let Some(f) = inner.file.as_mut() {
            for l in line.lines() {
                let _ = writeln!(f, "[{t:>8.3}] {l}");
            }
            if line.is_empty() {
                let _ = writeln!(f);
            }
        }
    }

    /// 로그 파일에만 쓴다.
    pub fn header(&self, line: &str) {
        let mut g = self.inner.lock().expect("lock");
        Self::write_file(&mut g, line);
    }

    /// 화면과 로그 파일에 쓴다.
    pub fn say(&self, line: &str) {
        let mut g = self.inner.lock().expect("lock");
        if g.progress_shown {
            println!();
            g.progress_shown = false;
        }
        println!("{line}");
        Self::write_file(&mut g, line);
    }

    /// 질문을 띄우기 직전에 부른다. 그동안 들어오는 알림은 화면에 바로 찍지 않고 모아 둔다.
    pub fn hold(&self) {
        self.inner.lock().expect("lock").held = Some(Vec::new());
    }

    /// 질문이 끝나면 부른다. 모아 둔 알림을 화면에 찍는다.
    pub fn release(&self) {
        let held = self.inner.lock().expect("lock").held.take();
        for line in held.unwrap_or_default() {
            println!("{line}");
        }
    }

    /// 진행률 줄을 덮어쓰고 있었다면 지우고 한 줄 쓴다 (경로 변경 알림용).
    pub fn say_clear(&self, line: &str) {
        let mut g = self.inner.lock().expect("lock");
        if let Some(h) = g.held.as_mut() {
            h.push(line.to_string());
            Self::write_file(&mut g, line);
            return;
        }
        if g.progress_shown {
            print!("\r{}\r", " ".repeat(g.last_progress.chars().count() + 4));
            g.progress_shown = false;
        }
        println!("{line}");
        Self::write_file(&mut g, line);
        if !g.last_progress.is_empty() {
            print!("{}", g.last_progress);
            let _ = std::io::stdout().flush();
            g.progress_shown = true;
        }
    }

    /// 화면에만 상태 한 줄 (같은 줄에 덮어쓴다, 로그 파일에는 안 남김). `bench`용.
    pub fn status(&self, line: &str) {
        let mut g = self.inner.lock().expect("lock");
        let pad = g.last_progress.chars().count().saturating_sub(line.chars().count());
        print!("\r{line}{}", " ".repeat(pad));
        let _ = std::io::stdout().flush();
        g.progress_shown = true;
        g.last_progress = line.to_string();
    }

    /// 상태 줄을 지우고 그 자리에 한 줄 쓴다(화면·로그 파일). 상태 줄은 다시 띄우지 않는다. `bench`용.
    pub fn say_over(&self, line: &str) {
        let mut g = self.inner.lock().expect("lock");
        if g.progress_shown {
            print!("\r{}\r", " ".repeat(g.last_progress.chars().count() + 4));
            g.progress_shown = false;
        }
        g.last_progress.clear();
        println!("{line}");
        Self::write_file(&mut g, line);
    }

    /// 진행률 한 줄 (같은 줄에 덮어쓴다). 로그 파일에는 2초마다 남는다.
    pub fn progress(&self, line: &str) {
        let mut g = self.inner.lock().expect("lock");
        if g.held.is_some() {
            return;
        }
        let pad = g.last_progress.chars().count().saturating_sub(line.chars().count());
        print!("\r{line}{}", " ".repeat(pad));
        let _ = std::io::stdout().flush();
        g.progress_shown = true;
        g.last_progress = line.to_string();
        let now = Instant::now();
        if g.last_file_progress.is_none_or(|t| now.duration_since(t).as_secs_f64() >= 1.95) {
            g.last_file_progress = Some(now);
            Self::write_file(&mut g, line.trim());
        }
    }

    /// 진행률 줄을 끝낸다. 마지막 진행률은 로그 파일에도 남긴다.
    pub fn end_progress(&self) {
        let mut g = self.inner.lock().expect("lock");
        if g.progress_shown {
            println!();
            g.progress_shown = false;
        }
        if !g.last_progress.is_empty() {
            let last = g.last_progress.trim().to_string();
            Self::write_file(&mut g, &last);
        }
        g.last_progress.clear();
        g.last_file_progress = None;
    }
}
