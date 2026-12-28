//! 전송 한 번마다 남기는 로그 파일 (`%LOCALAPPDATA%\P2PS\logs`). 주변 기기 로그는 앱을 켤 때마다 하나 (v0.6.4).
//!
//! CLI 로그와 같은 내용(경로 변화, 주소, 결과, iroh 진단)을 남긴다. **IP 주소가 들어 있으므로**
//! 공개 저장소·보고서에 그대로 올리지 않는다 (실측 기록 B안).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 전송 로그 이름의 앞부분과, 남겨 둘 파일 수. 넘으면 오래된 것부터 지운다.
const PREFIX: &str = "p2ps-app-";
const KEEP: usize = 30;
/// 주변 기기 로그. 이름의 앞부분이 달라서 전송 로그 30개에 같이 세지 않는다.
const NEARBY_PREFIX: &str = "p2ps-nearby-";
const NEARBY_KEEP: usize = 10;

#[derive(Clone)]
pub struct SessionLog {
    inner: Arc<Mutex<Option<File>>>,
    path: Option<PathBuf>,
}

impl SessionLog {
    pub fn open(dir: &Path, role: &str) -> Self {
        Self::create(dir, PREFIX, KEEP, &format!("-{role}"))
    }

    /// 주변 기기 로그 (앱을 켤 때 하나).
    pub fn open_nearby(dir: &Path) -> Self {
        Self::create(dir, NEARBY_PREFIX, NEARBY_KEEP, "")
    }

    fn create(dir: &Path, prefix: &str, keep: usize, suffix: &str) -> Self {
        let _ = std::fs::create_dir_all(dir);
        prune(dir, prefix, keep);
        // 1초 안에 두 번 시작해도 파일이 섞이지 않게 밀리초까지 넣는다.
        let name = format!("{prefix}{}{suffix}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S-%3f"));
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

/// 이 앱이 남긴 로그를 모두 지운다 (완전 초기화, v0.7.0). 같은 폴더의 다른 파일은 건드리지 않는다.
pub fn remove_all(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for p in rd.filter_map(|e| e.ok().map(|e| e.path())) {
        let ours = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| (n.starts_with(PREFIX) || n.starts_with(NEARBY_PREFIX)) && n.ends_with(".txt"));
        if ours {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn prune(dir: &Path, prefix: &str, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix) && n.ends_with(".txt")))
        .collect();
    if logs.len() < keep {
        return;
    }
    logs.sort(); // 이름에 날짜·시각이 들어 있어서 이름순 = 시간순
    let extra = logs.len() + 1 - keep;
    for p in logs.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path, prefix: &str) -> usize {
        std::fs::read_dir(dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(prefix)).count()
    }

    #[test]
    fn nearby_logs_do_not_push_out_transfer_logs() {
        let dir = std::env::temp_dir().join(format!("p2ps-slog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..KEEP {
            std::fs::write(dir.join(format!("{PREFIX}20260101-000000-{i:03}-send.txt")), "x").unwrap();
        }
        for i in 0..NEARBY_KEEP + 3 {
            std::fs::write(dir.join(format!("{NEARBY_PREFIX}20260101-000000-{i:03}.txt")), "x").unwrap();
        }
        let near = SessionLog::open_nearby(&dir);
        assert!(near.path().unwrap().file_name().unwrap().to_str().unwrap().starts_with(NEARBY_PREFIX));
        assert_eq!((names(&dir, PREFIX), names(&dir, NEARBY_PREFIX)), (KEEP, NEARBY_KEEP), "전송 로그는 그대로");
        let send = SessionLog::open(&dir, "send");
        assert!(send.path().unwrap().to_str().unwrap().ends_with("-send.txt"));
        assert_eq!((names(&dir, PREFIX), names(&dir, NEARBY_PREFIX)), (KEEP, NEARBY_KEEP));
        std::fs::write(dir.join("내 메모.txt"), "x").unwrap();
        remove_all(&dir);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "내 파일만 남는다");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
