//! 기기 프로필 (v0.7.1): 이 PC의 그림과 색. 주변 알림과 HELLO로 상대에게도 알려서, 두 PC 화면에 같은 그림·색이 보인다.
//! 글자 모양은 `그림[,#rrggbb]` (예: `laptop,#4a6fb5`). 상대가 보낸 값은 [`Look::parse`]로 아는 것만 받는다.

use std::collections::BTreeMap;

use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::state::App;

/// 이 PC의 그림. `Auto`는 배터리가 있으면 노트북, 없으면 모니터.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Icon {
    #[default]
    Auto,
    Laptop,
    /// 모니터. v0.7.0까지의 "노트북이 아닌 PC" 그림이라 글자는 `desktop` 그대로 쓴다.
    #[serde(rename = "desktop")]
    Monitor,
    /// 본체가 있는 데스크톱.
    Tower,
    Tablet,
    Server,
}

impl Icon {
    fn key(self) -> &'static str {
        match self {
            Icon::Laptop => "laptop",
            Icon::Tower => "tower",
            Icon::Tablet => "tablet",
            Icon::Server => "server",
            Icon::Auto | Icon::Monitor => "desktop",
        }
    }

    /// 모르는 글자(더 새 버전)는 모니터로.
    fn from_key(s: &str) -> Self {
        [Icon::Laptop, Icon::Tower, Icon::Tablet, Icon::Server].into_iter().find(|i| i.key() == s).unwrap_or(Icon::Monitor)
    }

    pub fn resolve(self) -> Self {
        match self {
            Icon::Auto if crate::sys::is_laptop() => Icon::Laptop,
            Icon::Auto => Icon::Monitor,
            other => other,
        }
    }
}

/// 설정의 이 PC 프로필.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Profile {
    pub icon: Icon,
    /// `#rrggbb`. 비어 있으면 정하지 않음(기본 색).
    pub color: String,
}

/// 상대에게 알리거나 상대에게서 받은 그림·색.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Look {
    pub icon: Icon,
    pub color: String,
}

pub fn hex_color(s: &str) -> Option<String> {
    (s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

impl Profile {
    /// 알림·HELLO에 넣을 글자. 색을 안 정했으면 v0.7.0이 보내던 글자와 같다.
    pub fn wire(&self) -> String {
        let icon = self.icon.resolve().key();
        if self.color.is_empty() { icon.into() } else { format!("{icon},{}", self.color) }
    }
}

impl Look {
    pub fn parse(s: &str) -> Self {
        let (icon, color) = s.split_once(',').unwrap_or((s, ""));
        Self { icon: Icon::from_key(icon), color: hex_color(color).unwrap_or_default() }
    }
}

/// 기억해 두는 기기 수.
const KEEP: usize = 60;

/// 상대의 그림·색을 기억한다 (주변에 없을 때도 같은 모습으로 보이게). 달라졌을 때만 저장하고 화면에 알린다.
pub fn remember(app: &AppHandle, id: EndpointId, look: Look) {
    let (id, st) = (id.to_string(), app.state::<App>());
    if st.ui.lock().expect("ui").looks.get(&id) == Some(&look) {
        return;
    }
    st.update_ui(|u| {
        u.looks.insert(id.clone(), look.clone());
        prune(&mut u.looks, |x| x == id || u.trusted.iter().any(|t| t.id == x) || u.records_ok.iter().chain(&u.records_fail).any(|r| r.peer.as_ref().is_some_and(|p| p.id == x)));
    });
    #[derive(Clone, Serialize)]
    struct Ev {
        device: String,
        look: Look,
    }
    let _ = app.emit("peer-look", Ev { device: id, look });
}

/// 너무 많아지면 신뢰하는 기기도 아니고 기록에도 없는 것부터 버린다.
fn prune(looks: &mut BTreeMap<String, Look>, needed: impl Fn(&str) -> bool) {
    if looks.len() > KEEP {
        looks.retain(|id, _| needed(id));
    }
}

/// 이 PC의 프로필이 바뀌었다: 다음 HELLO부터, 주변에 알리는 중이면 지금 바로.
pub fn apply(app: &AppHandle, p: &Profile) {
    p2ps_core::transfer::set_local_look(&p.wire());
    if let Some(ep) = app.state::<App>().ep.get() {
        crate::nearby::publish(app, ep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip_and_bad_input() {
        let p = Profile { icon: Icon::Tower, color: "#4a6fb5".into() };
        assert_eq!(p.wire(), "tower,#4a6fb5");
        assert_eq!(Look::parse(&p.wire()), Look { icon: Icon::Tower, color: "#4a6fb5".into() });
        // 색을 안 정하면 v0.7.0이 보내던 글자 그대로
        assert_eq!(Profile { icon: Icon::Laptop, ..Default::default() }.wire(), "laptop");
        assert_eq!(Profile { icon: Icon::Monitor, ..Default::default() }.wire(), "desktop");
        // 모르는 그림, 이상한 색 (화면의 CSS로 들어가므로 #rrggbb만)
        assert_eq!(Look::parse("phone,#12345"), Look { icon: Icon::Monitor, color: String::new() });
        assert_eq!(Look::parse("laptop,red;x:url(a)"), Look { icon: Icon::Laptop, color: String::new() });
        assert_eq!(Look::parse("laptop,#ABCDEF").color, "#abcdef");
        assert_eq!(Look::parse(""), Look { icon: Icon::Monitor, color: String::new() });
    }

    #[test]
    fn prune_keeps_known_devices() {
        let mut m: BTreeMap<String, Look> = (0..=KEEP).map(|i| (format!("{i:03}"), Look::default())).collect();
        prune(&mut m, |id| id == "007");
        assert_eq!(m.keys().collect::<Vec<_>>(), ["007"]);
    }
}
