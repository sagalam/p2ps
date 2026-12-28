//! 받은 파일을 저장할 폴더 (v0.7.0). 기본 폴더, 폴더 고르기, 티켓으로 받기, 밀어 받기가 모두 이 모듈로 정한다.
//!
//! **앱이 있는 폴더에는 저장하지 않는다.** Windows는 DLL을 앱이 있는 폴더에서 먼저 찾는 경우가 있어서, 상대가 보낸 DLL이
//! 거기에 저장되면 다음에 앱을 켤 때 읽힐 수 있다. 기본 폴더가 `다운로드\P2PS`라, 거기에 앱을 풀어 둔 PC에서는 저절로 겹쳤다.

use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::state::App;

/// 앱 폴더를 골랐을 때 화면에 보일 말.
pub const NOT_HERE: &str = "앱이 있는 폴더에는 저장할 수 없어요. 다른 폴더를 고르세요.";

/// 기본 폴더 이름 후보 (다운로드 폴더 안). 앞의 것이 앱 폴더면 다음 것.
const NAMES: [&str; 3] = ["P2PS", "P2PS 받은 파일", "P2PS 받은 파일 2"];

/// 저장 폴더를 앱이 스스로 바꿨을 때 화면에 알리는 이벤트 `out-dir:moved`.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Moved {
    pub to: String,
}

fn app_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// 두 폴더가 같은 곳인지. 대소문자·짧은 이름(8.3)·링크·`..`이 달라도 알아본다. 아래 폴더는 다른 곳이다.
fn same_dir(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (a.canonicalize(), b.canonicalize()) {
        return x == y;
    }
    // 아직 없는 폴더는 이미 있는 앱 폴더와 같을 수 없지만, 읽지 못해서 실패했을 수도 있으니 글자로도 본다.
    let text = |p: &Path| {
        let s = p.components().as_path().display().to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    text(a) == text(b)
}

/// 앱이 있는 폴더인지 (바로 그 폴더만. 그 아래 폴더는 괜찮다).
pub fn is_app_dir(dir: &Path) -> bool {
    app_dir().is_some_and(|a| same_dir(&a, dir))
}

fn default_in(downloads: &Path, is_app: impl Fn(&Path) -> bool) -> PathBuf {
    let mut all = NAMES.iter().map(|n| downloads.join(n));
    all.clone().find(|p| !is_app(p)).or_else(|| all.next_back()).expect("후보가 있음")
}

/// 기본 저장 폴더: `다운로드\P2PS`, 거기에 앱이 있으면 `다운로드\P2PS 받은 파일`.
pub fn default_dir(app: &AppHandle) -> PathBuf {
    let base = app.path().download_dir().unwrap_or_else(|_| std::env::temp_dir());
    default_in(&base, is_app_dir)
}

/// 쓸 폴더를 정한다. `wanted`가 앱 폴더면 기본 폴더로 바꾸고 `true`.
fn choose(wanted: Option<PathBuf>, default: impl Fn() -> PathBuf, is_app: impl Fn(&Path) -> bool) -> (PathBuf, bool) {
    match wanted.filter(|p| !p.as_os_str().is_empty()) {
        Some(p) if is_app(&p) => (default(), true),
        Some(p) => (p, false),
        None => (default(), false),
    }
}

/// 설정에 저장된 폴더 (없으면 기본). 옛 버전이 앱 폴더를 저장해 뒀으면 기본 폴더로 바꿔 저장하고 `true`.
/// 이미 받아 둔 파일은 옮기거나 지우지 않는다.
pub fn current(app: &AppHandle) -> (PathBuf, bool) {
    let st = app.state::<App>();
    let saved = st.ui.lock().expect("ui").out_dir.clone().map(PathBuf::from);
    let (dir, moved) = choose(saved, || default_dir(app), is_app_dir);
    if moved {
        st.update_ui(|u| u.out_dir = Some(dir.display().to_string()));
    }
    (dir, moved)
}

/// 받기 시작할 때 쓸 폴더. 바꿨으면 화면에도 알린다. `asked`: 화면이 보낸 폴더 (밀어 받기는 없음).
pub fn for_receive(app: &AppHandle, asked: Option<PathBuf>) -> PathBuf {
    let (dir, moved) = match asked.filter(|p| !p.as_os_str().is_empty()) {
        Some(p) if !is_app_dir(&p) => (p, false),
        Some(_) => (current(app).0, true),
        None => current(app),
    };
    if moved {
        let _ = app.emit("out-dir:moved", Moved { to: dir.display().to_string() });
    }
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("p2ps-folder-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn app_folder_is_found_however_it_is_written() {
        let root = temp("same");
        let app = root.join("P2PS");
        std::fs::create_dir_all(app.join("받은 파일")).unwrap();
        assert!(same_dir(&app, &app));
        assert!(same_dir(&app, &app.join(".")));
        assert!(same_dir(&app, &app.join("받은 파일").join("..")));
        assert!(!same_dir(&app, &app.join("받은 파일")), "아래 폴더는 괜찮다");
        assert!(!same_dir(&app, &root), "위 폴더도 다른 곳");
        assert!(!same_dir(&app, &root.join("아직 없는 폴더")));
        #[cfg(windows)]
        {
            assert!(same_dir(&app, &root.join("p2ps")), "대소문자만 다름");
            assert!(same_dir(&app, Path::new(&format!("{}\\", app.display()))), "끝에 \\");
            assert!(same_dir(&root.join("없음").join("P2PS"), &root.join("없음").join("p2ps")), "읽지 못할 때는 글자로");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&app, root.join("링크")).unwrap();
            assert!(same_dir(&app, &root.join("링크")), "링크");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn this_exe_folder_is_the_app_folder() {
        let here = app_dir().unwrap();
        assert!(is_app_dir(&here));
        assert!(!is_app_dir(&here.join("received")));
    }

    #[test]
    fn default_steps_aside_when_the_app_is_there() {
        let d = Path::new("dl");
        assert_eq!(default_in(d, |_| false), d.join("P2PS"));
        assert_eq!(default_in(d, |p| p.ends_with("P2PS")), d.join("P2PS 받은 파일"));
        assert_eq!(default_in(d, |p| p.ends_with("P2PS 받은 파일")), d.join("P2PS"));
    }

    #[test]
    fn old_setting_in_the_app_folder_moves_to_the_default() {
        let (app, other, def) = (PathBuf::from("app"), PathBuf::from("other"), || PathBuf::from("def"));
        let is_app = |p: &Path| p == Path::new("app");
        assert_eq!(choose(Some(app), def, is_app), (def(), true));
        assert_eq!(choose(Some(other.clone()), def, is_app), (other, false));
        assert_eq!(choose(None, def, is_app), (def(), false));
        assert_eq!(choose(Some(PathBuf::new()), def, is_app), (def(), false), "빈 값");
    }
}
