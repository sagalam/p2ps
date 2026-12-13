//! 전송 한 번마다 남기는 로그 파일 (`%LOCALAPPDATA%\P2PS\logs`).
//!
//! CLI 로그와 같은 내용(경로 변화, 주소, 결과, iroh 진단)을 남긴다. **IP 주소가 들어 있으므로**
//! 공개 저장소·보고서에 그대로 올리지 않는다 (실측 기록 B안).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 남겨 둘 로그 파일 수. 넘으면 오래된 것부터 지운다.
const KEEP: usize = 30;

#[derive(Clone)]
pub struct SessionLog {
    inner: Arc<Mutex<Option<File>>>,
    path: Option<PathBuf>,
}

impl SessionLog {
    pub fn open(dir: &Path, role: &str) -> Self {
        let _ = std::fs::create_dir_all(dir);
        prune(dir);
        // 1초 안에 두 번 시작해도 파일이 섞이지 않게 밀리초까지 넣는다.
        let name = format!("p2ps-app-{}-{role}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S-%3f"));
        let path = dir.join(name);
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => Self { inner: Arc::new(Mutex::new(Some(f))), path: Some(path) },
            Err(_) => Self { inner: Arc::new(Mutex::new(None)), path: None },
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn line(&self, s: &str) {
        self.lines(&[s]);
    }

    /// 여러 줄을 한 번에 쓴다 (v0.5.5). 전에는 줄마다 쓰기·flush라, 결과 289줄을 쓰는 동안 백신 검사와 CPU를 다투면
    /// 0.2~0.5초가 걸렸다(12/13 실측). 이제 모아서 한 번에 쓴다.
    pub fn lines<S: AsRef<str>>(&self, ls: &[S]) {
        let mut g = self.inner.lock().expect("log lock");
        if let Some(f) = g.as_mut() {
            let t = chrono::Local::now().format("%H:%M:%S%.3f");
            let mut buf = String::new();
            for s in ls {
                for l in s.as_ref().lines() {
                    buf.push_str(&format!("[{t}] {l}\n"));
                }
            }
            let _ = f.write_all(buf.as_bytes());
            let _ = f.flush();
        }
    }
}

fn prune(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("p2ps-app-") && n.ends_with(".txt")))
        .collect();
    if logs.len() < KEEP {
        return;
    }
    logs.sort(); // 이름에 날짜·시각이 들어 있어서 이름순 = 시간순
    let extra = logs.len() + 1 - KEEP;
    for p in logs.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}
