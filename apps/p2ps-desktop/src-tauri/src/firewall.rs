//! Windows 방화벽 (v0.7.0): 이 앱으로 들어오는 연결이 막혀 있는지 읽고, 허용 규칙을 넣고, 지운다.
//!
//! 왜 필요한가: Windows는 허용 규칙이 없으면 먼저 요청하지 않은 들어오는 연결을 막고, 차단 규칙은 허용 규칙보다 우선한다.
//! 보통은 중계 서버에서 먼저 만나 길이 열려서 티가 안 나지만, 같은 공유기 안에서 바로 걸어오는 연결은 그대로 막힌다
//! (12/27 실측: 막힌 채 25초 시간 초과 → 고친 뒤 0.005초).
//!
//! - **읽기**는 관리자 권한이 필요 없다. 규칙은 레지스트리에서, 지금 네트워크 종류와 정책은 방화벽 API(`INetFwPolicy2`)에서.
//! - **고치기·지우기**는 관리자 확인 창(UAC)을 한 번 띄운다. 앱을 관리자로 다시 켜지 않고 `System32`의 PowerShell을 쓴다 —
//!   앱 폴더에 있는 DLL이 관리자 권한으로 읽히는 일이 없게. 명령에 들어가는 값은 지금 켜진 exe의 경로뿐이고, 화면에서 받은 값은 쓰지 않는다.
//! - 규칙은 exe 경로 단위라 늘 **지금 켜진 exe**로 본다. 설치 위치를 짐작하지 않는다.

use serde::Serialize;

/// 규칙 이름과 그룹. 그룹으로 지우므로 그룹 이름은 바꾸지 않는다.
#[cfg_attr(not(windows), allow(dead_code))]
const RULE: &str = "P2PS 기기 연결 (UDP)";
#[cfg_attr(not(windows), allow(dead_code))]
const GROUP: &str = "P2PS";

/// 네트워크 종류 비트 (`NET_FW_PROFILE_TYPE2`).
const DOMAIN: i32 = 1;
const PRIVATE: i32 = 2;
const PUBLIC: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum State {
    /// 지금 네트워크에서 들어오는 UDP가 허용돼 있고 차단 규칙이 없음.
    Ok,
    /// 차단 규칙이 있거나 허용 규칙이 없음.
    Blocked,
    /// 알 수 없음 (읽지 못함, 방화벽이 꺼져 있거나 다른 백신이 맡음, 연결된 네트워크 없음). 안내를 띄우지 않는다.
    Unknown,
    /// 회사·학교 정책이 정해서 이 PC에서 바꿀 수 없음. 안내를 띄우지 않는다.
    Managed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub state: State,
    /// 이 앱에 걸린, 켜져 있는 들어오는 규칙 수 (UDP).
    pub allows: usize,
    pub blocks: usize,
    /// 지금 연결된 네트워크 종류: `private` · `public` · `domain`.
    pub networks: Vec<&'static str>,
    /// 우리가 넣은 규칙(그룹 `P2PS`) 수. 경로와 상관없이 센다.
    pub ours: usize,
}

impl Status {
    fn unknown() -> Self {
        Self { state: State::Unknown, allows: 0, blocks: 0, networks: Vec::new(), ours: 0 }
    }

    /// 로그 한 줄.
    pub fn line(&self) -> String {
        let nets = if self.networks.is_empty() { "모름".to_string() } else { self.networks.join("+") };
        format!("방화벽 {:?} · 이 앱의 들어오는 규칙: 허용 {}개 · 차단 {}개 · 지금 네트워크 {nets} · P2PS가 넣은 규칙 {}개", self.state, self.allows, self.blocks, self.ours)
    }
}

/// 고치기·지우기의 결과.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Outcome {
    Done,
    /// 관리자 확인 창에서 [아니요].
    Canceled,
    Managed,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Changed {
    pub outcome: Outcome,
    /// 다시 읽은 상태.
    pub status: Status,
}

// ───────────────────────── 규칙 한 줄 읽기 (레지스트리 글자) ─────────────────────────

/// `v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|Profile=Private|App=C:\…|Name=…|` 한 줄.
struct Rule<'a>(&'a str);

/// 이 조건이 붙은 허용 규칙은 "이 앱에 오는 모든 UDP"가 아니라서 허용으로 세지 않는다.
const NARROW: [&str; 18] = [
    "LPort", "LPort2_10", "LPort2_24", "RPort", "RPort2_10", "LA4", "LA42", "LA6", "LA62", "IF", "IFType", "Security", "Security2", "RUAuth", "RMAuth", "LUAuth",
    "Svc", "AppPkgId",
];

impl<'a> Rule<'a> {
    fn values(&self, key: &'a str) -> impl Iterator<Item = &'a str> + '_ {
        self.0.split('|').filter_map(move |f| f.split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v))
    }
    fn is(&self, key: &'a str, want: &str) -> bool {
        self.values(key).any(|v| v.eq_ignore_ascii_case(want))
    }
    fn inbound(&self) -> bool {
        self.is("Active", "TRUE") && self.is("Dir", "In")
    }
    /// 이 exe에 걸린 규칙인지. 경로는 대소문자를 가리지 않는다.
    fn for_exe(&self, exe: &str, expand: impl Fn(&str) -> String) -> bool {
        self.values("App").any(|a| expand(a).to_lowercase() == exe.to_lowercase())
    }
    /// UDP에도 걸리는지 (프로토콜이 없으면 모두). P2PS는 UDP만 쓰므로 TCP 규칙은 상관없다.
    fn udp(&self) -> bool {
        self.values("Protocol").next().is_none_or(|p| p == "17")
    }
    /// 걸리는 네트워크 종류. 안 적혀 있으면 모두.
    fn profiles(&self) -> i32 {
        let bits = self.values("Profile").fold(0, |b, v| {
            b | match v.to_ascii_lowercase().as_str() {
                "domain" => DOMAIN,
                "private" => PRIVATE,
                "public" => PUBLIC,
                _ => 0,
            }
        });
        if self.values("Profile").next().is_none() { DOMAIN | PRIVATE | PUBLIC } else { bits }
    }
    /// 같은 공유기의 PC에서 오는 것을 다 받는 규칙인지: 상대 주소를 안 정했거나 `LocalSubnet`이 들어 있음.
    fn open_to_lan(&self) -> bool {
        let mut any = false;
        for f in self.0.split('|') {
            let Some((k, v)) = f.split_once('=') else { continue };
            if NARROW.iter().any(|n| n.eq_ignore_ascii_case(k)) {
                return false;
            }
            if ["RA4", "RA42", "RA6", "RA62"].iter().any(|n| n.eq_ignore_ascii_case(k)) {
                any = true;
                if v.eq_ignore_ascii_case("LocalSubnet") {
                    return true;
                }
            }
        }
        !any
    }
    fn ours(&self) -> bool {
        self.is("EmbedCtxt", GROUP)
    }
}

/// 규칙들과 지금 네트워크 종류로 판단한다. `active`: 지금 연결된 네트워크 종류 비트.
fn judge<S: AsRef<str>>(rules: &[S], exe: &str, active: i32, expand: impl Fn(&str) -> String) -> Status {
    let (mut allow, mut block, mut allows, mut blocks, mut ours) = (0, 0, 0, 0, 0);
    for r in rules {
        let r = Rule(r.as_ref());
        ours += r.ours() as usize;
        if !r.inbound() || !r.udp() || !r.for_exe(exe, &expand) {
            continue;
        }
        if r.is("Action", "Block") {
            blocks += 1;
            block |= r.profiles();
        } else if r.is("Action", "Allow") {
            allows += 1;
            if r.open_to_lan() {
                allow |= r.profiles();
            }
        }
    }
    let networks = [(PRIVATE, "private"), (PUBLIC, "public"), (DOMAIN, "domain")].into_iter().filter(|(b, _)| active & b != 0).map(|(_, n)| n).collect();
    // 회사 도메인 네트워크는 우리가 열지 않으므로 판단에서 뺀다.
    let mine = active & (PRIVATE | PUBLIC);
    let state = if mine == 0 {
        State::Unknown
    } else if block & mine != 0 || allow & mine != mine {
        State::Blocked
    } else {
        State::Ok
    };
    Status { state, allows, blocks, networks, ours }
}

// ───────────────────────── 관리자 명령 ─────────────────────────

/// PowerShell 작은따옴표 글자. PowerShell은 둥근 작은따옴표(‘’‚‛)도 따옴표로 보므로 같이 두 번 적는다.
#[cfg_attr(not(windows), allow(dead_code))]
fn ps_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// 방화벽 API를 여는 앞부분. 모듈을 읽는 명령(`New-Object`, `Get-NetFirewallRule` …)을 쓰지 않는다 — 사용자 환경 변수
/// `PSModulePath`에 끼워 넣은 모듈이 관리자 권한으로 읽히지 않게. `$del`은 이름이 같은 다른 규칙을 지우지 않도록 이름을 새로 바꾼 뒤 지운다.
#[cfg_attr(not(windows), allow(dead_code))]
const PS_HEAD: &str = "$ErrorActionPreference='Stop';try{\
$p=[Activator]::CreateInstance([Type]::GetTypeFromCLSID([Guid]'E2B3C97F-6AE1-41AC-817A-F6F92166D7DD'));$rs=$p.Rules;\
$del={param($r)$n='P2PS-'+[Guid]::NewGuid();$r.Name=$n;$rs.Remove($n)};";
#[cfg_attr(not(windows), allow(dead_code))]
const PS_TAIL: &str = "exit 0}catch{exit 1}";

/// 고치기: ① 이 exe로 들어오는 차단 규칙과 전에 우리가 넣은 규칙을 지우고 ② 허용 규칙 하나를 넣는다.
/// 차단이 허용보다 우선이라 지우는 것이 먼저다. 개인 + 공용, UDP, 같은 서브넷만 (12/28 사용자 결정).
#[cfg_attr(not(windows), allow(dead_code))]
fn fix_script(exe: &str) -> String {
    format!(
        "{PS_HEAD}$e={};\
foreach($r in @($rs)){{if($r.Direction -eq 1 -and $r.ApplicationName -and [Environment]::ExpandEnvironmentVariables($r.ApplicationName) -eq $e \
-and ($r.Action -eq 0 -or $r.Grouping -eq {g})){{& $del $r}}}};\
$n=[Activator]::CreateInstance([Type]::GetTypeFromCLSID([Guid]'2C5BC43E-3369-4C33-AB0C-BE9469677AF4'));\
$n.Name={};$n.Grouping={g};$n.ApplicationName=$e;$n.Direction=1;$n.Action=1;$n.Protocol=17;$n.RemoteAddresses='LocalSubnet';$n.Profiles={};$n.Enabled=$true;\
$rs.Add($n);{PS_TAIL}",
        ps_quote(exe),
        ps_quote(RULE),
        PRIVATE | PUBLIC,
        g = ps_quote(GROUP),
    )
}

/// 지우기: 그룹 `P2PS`의 들어오는 규칙 모두 (앱을 옮기기 전 위치의 것도).
#[cfg_attr(not(windows), allow(dead_code))]
fn remove_script() -> String {
    format!("{PS_HEAD}foreach($r in @($rs)){{if($r.Direction -eq 1 -and $r.Grouping -eq {}){{& $del $r}}}};{PS_TAIL}", ps_quote(GROUP))
}

/// 지금 상태. 규칙이 수백 개라 수십 ms 걸릴 수 있으니 화면을 막지 않는 곳에서 부른다.
pub fn status() -> Status {
    #[cfg(windows)]
    {
        win::status().unwrap_or_else(Status::unknown)
    }
    #[cfg(not(windows))]
    {
        Status::unknown()
    }
}

/// 허용 규칙을 넣는다. 관리자 확인 창이 뜨고, 답할 때까지 기다린다.
pub fn fix() -> Changed {
    #[cfg(windows)]
    {
        let Ok(exe) = std::env::current_exe() else { return Changed { outcome: Outcome::Failed, status: status() } };
        change(&fix_script(&exe.display().to_string()), |s| s.state == State::Ok || (s.ours > 0 && s.blocks == 0))
    }
    #[cfg(not(windows))]
    Changed { outcome: Outcome::Failed, status: status() }
}

/// 우리가 넣은 규칙을 지운다.
pub fn remove() -> Changed {
    #[cfg(windows)]
    {
        change(&remove_script(), |s| s.ours == 0)
    }
    #[cfg(not(windows))]
    Changed { outcome: Outcome::Failed, status: status() }
}

#[cfg(windows)]
fn change(script: &str, good: impl Fn(&Status) -> bool) -> Changed {
    if status().state == State::Managed {
        return Changed { outcome: Outcome::Managed, status: status() };
    }
    let ran = win::run_as_admin(script);
    // 명령이 됐다고 해도 믿지 않고 다시 읽어서 확인한다.
    let now = status();
    let outcome = match ran {
        win::Ran::Canceled => Outcome::Canceled,
        win::Ran::Exit(0) if good(&now) => Outcome::Done,
        _ if now.state == State::Managed => Outcome::Managed,
        _ => Outcome::Failed,
    };
    Changed { outcome, status: now }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, NET_FW_ACTION_ALLOW, NET_FW_MODIFY_STATE_GP_OVERRIDE, NET_FW_MODIFY_STATE_INBOUND_BLOCKED, NET_FW_PROFILE_TYPE2, NetFwPolicy2,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_MORE_DATA, ERROR_SUCCESS, GetLastError, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumValueW, RegOpenKeyExW};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};

    use super::{DOMAIN, PRIVATE, PUBLIC, State, Status, judge};

    const LOCAL_RULES: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";
    /// 그룹 정책이 넣은 규칙.
    const POLICY_RULES: &str = r"SOFTWARE\Policies\Microsoft\WindowsFirewall\FirewallRules";
    /// 관리자 확인 창에 답한 뒤 명령이 끝나기를 기다리는 시간.
    const RUN_MS: u32 = 60_000;

    fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }

    /// 레지스트리의 규칙 줄 전부. 키가 없거나 못 읽으면 `None`.
    fn rules(path: &str) -> Option<Vec<String>> {
        let key = wide(path);
        let mut h: HKEY = null_mut();
        // SAFETY: key는 0으로 끝나는 UTF-16, h는 유효한 출력 포인터.
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS {
            return None;
        }
        let mut out = Vec::new();
        let mut name = vec![0u16; 16_384]; // 값 이름의 상한 16,383자
        let mut data = vec![0u16; 32_768];
        for i in 0.. {
            let (mut name_len, mut bytes) = (name.len() as u32, (data.len() * 2) as u32);
            // SAFETY: 두 버퍼의 길이를 그대로 넘긴다(name은 글자 수, data는 바이트 수).
            let r = unsafe { RegEnumValueW(h, i, name.as_mut_ptr(), &mut name_len, null_mut(), null_mut(), data.as_mut_ptr().cast(), &mut bytes) };
            match r {
                ERROR_SUCCESS => {
                    let len = (bytes as usize / 2).min(data.len());
                    out.push(String::from_utf16_lossy(&data[..len]).trim_end_matches('\0').to_string());
                }
                ERROR_MORE_DATA => continue, // 지나치게 긴 규칙은 건너뛴다
                _ => break,
            }
        }
        // SAFETY: 위에서 연 키.
        unsafe { RegCloseKey(h) };
        Some(out)
    }

    /// 규칙 안의 경로는 `%ProgramFiles%\…`처럼 적혀 있을 수 있다.
    fn expand(s: &str) -> String {
        let mut out = s.to_string();
        if !out.contains('%') {
            return out;
        }
        for (k, v) in std::env::vars() {
            let tag = format!("%{}%", k.to_lowercase());
            if let Some(i) = out.to_lowercase().find(&tag)
                && out.is_char_boundary(i)
                && out.is_char_boundary(i + tag.len())
            {
                out.replace_range(i..i + tag.len(), &v);
            }
        }
        out
    }

    /// 이 스레드에서 COM을 쓰는 동안.
    struct Com(bool);
    impl Com {
        fn new() -> Self {
            // SAFETY: 짝이 되는 CoUninitialize는 Drop에서, 성공했을 때만.
            Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok())
        }
    }
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: new에서 성공한 초기화의 짝.
                unsafe { CoUninitialize() };
            }
        }
    }

    enum Policy {
        /// 지금 연결된 네트워크 종류 비트.
        Active(i32),
        Managed,
        /// 방화벽이 꺼져 있거나 모두 허용이거나 모두 막기라서 규칙으로 판단할 수 없음.
        Moot,
    }

    fn policy() -> Option<Policy> {
        let _com = Com::new();
        // SAFETY: COM 호출. 포인터는 모두 windows 크레이트가 다룬다.
        unsafe {
            let p: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER).ok()?;
            let active = p.CurrentProfileTypes().ok()?;
            if let Ok(m) = p.LocalPolicyModifyState() {
                if m == NET_FW_MODIFY_STATE_GP_OVERRIDE {
                    return Some(Policy::Managed);
                }
                if m == NET_FW_MODIFY_STATE_INBOUND_BLOCKED {
                    return Some(Policy::Moot); // "들어오는 연결 모두 차단"을 켜 둠: 규칙을 넣어도 소용없다
                }
            }
            for bit in [PRIVATE, PUBLIC, DOMAIN] {
                if active & bit != 0 {
                    let t = NET_FW_PROFILE_TYPE2(bit);
                    if !p.get_FirewallEnabled(t).ok()?.as_bool() || p.get_DefaultInboundAction(t).ok()? == NET_FW_ACTION_ALLOW {
                        return Some(Policy::Moot);
                    }
                }
            }
            Some(Policy::Active(active))
        }
    }

    pub fn status() -> Option<Status> {
        let exe = std::env::current_exe().ok()?.display().to_string();
        let mut all = rules(LOCAL_RULES)?;
        all.extend(rules(POLICY_RULES).unwrap_or_default());
        let (active, forced) = match policy() {
            Some(Policy::Active(a)) => (a, None),
            Some(Policy::Managed) => (0, Some(State::Managed)),
            Some(Policy::Moot) | None => (0, Some(State::Unknown)),
        };
        let mut s = judge(&all, &exe, active, expand);
        if let Some(f) = forced {
            s.state = f;
        }
        Some(s)
    }

    pub enum Ran {
        Exit(u32),
        Canceled,
        Failed,
    }

    /// `System32`의 PowerShell을 관리자로 실행하고 끝나기를 기다린다.
    pub fn run_as_admin(script: &str) -> Ran {
        let mut sys = [0u16; 300];
        // SAFETY: 버퍼 길이를 그대로 넘긴다.
        let n = unsafe { GetSystemDirectoryW(sys.as_mut_ptr(), sys.len() as u32) } as usize;
        if n == 0 || n >= sys.len() {
            return Ran::Failed;
        }
        let dir = String::from_utf16_lossy(&sys[..n]);
        let file = wide(format!(r"{dir}\WindowsPowerShell\v1.0\powershell.exe"));
        debug_assert!(!script.contains('"'), "명령줄 따옴표가 깨진다");
        let args = wide(format!("-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -Command \"{script}\""));
        let (verb, cwd) = (wide("runas"), wide(&dir));
        let _com = Com::new();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: verb.as_ptr(),
            lpFile: file.as_ptr(),
            lpParameters: args.as_ptr(),
            lpDirectory: cwd.as_ptr(),
            nShow: 0, // SW_HIDE
            ..Default::default()
        };
        // SAFETY: 모든 글자 버퍼는 호출이 끝날 때까지 살아 있고 0으로 끝난다.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            // SAFETY: 바로 앞 호출의 오류 번호.
            return if unsafe { GetLastError() } == ERROR_CANCELLED { Ran::Canceled } else { Ran::Failed };
        }
        if info.hProcess.is_null() {
            return Ran::Failed;
        }
        let mut code = u32::MAX;
        // SAFETY: 위에서 받은 프로세스 핸들. 한 번만 닫는다.
        unsafe {
            let ended = WaitForSingleObject(info.hProcess, RUN_MS) == WAIT_OBJECT_0;
            let got = ended && GetExitCodeProcess(info.hProcess, &mut code) != 0;
            CloseHandle(info.hProcess);
            if got { Ran::Exit(code) } else { Ran::Failed }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Users\u\Downloads\P2PS\P2PS.exe";

    fn rule(action: &str, profile: &str, more: &str) -> String {
        let p: String = profile.split(',').filter(|s| !s.is_empty()).map(|s| format!("Profile={s}|")).collect();
        format!("v2.32|Action={action}|Active=TRUE|Dir=In|Protocol=17|{p}App={EXE}|Name=p2ps|{more}")
    }

    fn state(rules: &[String], active: i32) -> State {
        judge(rules, EXE, active, |s| s.replace("%USERPROFILE%", r"C:\Users\u")).state
    }

    #[test]
    fn no_rule_means_blocked() {
        assert_eq!(state(&[], PRIVATE), State::Blocked, "차단 규칙이 0개여도 막혀 있다");
        assert_eq!(state(&[], 0), State::Unknown, "연결된 네트워크 없음");
        assert_eq!(state(&[], DOMAIN), State::Unknown, "회사 도메인은 우리가 열지 않음");
    }

    /// 12/27 노트북: 공용만 허용하고 개인은 차단된 상태.
    #[test]
    fn the_laptop_of_dec_27() {
        let r = [rule("Allow", "Public", ""), rule("Allow", "Public", ""), rule("Block", "Private", ""), rule("Block", "Private", "")];
        assert_eq!(state(&r, PRIVATE), State::Blocked);
        assert_eq!(state(&r, PUBLIC), State::Ok);
        assert_eq!(state(&r, PRIVATE | PUBLIC), State::Blocked, "둘 다 붙어 있으면 하나라도 막히면 막힘");
        let s = judge(&r, EXE, PRIVATE, str::to_string);
        assert_eq!((s.allows, s.blocks, s.networks.as_slice()), (2, 2, ["private"].as_slice()));
    }

    #[test]
    fn block_wins_over_allow() {
        let ours = rule("Allow", "Private,Public", "RA4=LocalSubnet|RA6=LocalSubnet|EmbedCtxt=P2PS|");
        assert_eq!(state(std::slice::from_ref(&ours), PRIVATE | PUBLIC), State::Ok);
        assert_eq!(state(&[ours.clone(), rule("Block", "", "")], PRIVATE), State::Blocked, "종류를 안 적은 규칙은 모두에 걸림");
        assert_eq!(judge(&[ours], EXE, PRIVATE, str::to_string).ours, 1);
    }

    #[test]
    fn only_rules_that_really_open_the_lan_count() {
        let ok = |more: &str| state(&[rule("Allow", "Private", more)], PRIVATE) == State::Ok;
        assert!(ok(""));
        assert!(ok("Defer=User|Edge=TRUE|"));
        assert!(ok("RA4=10.0.0.1|RA4=LocalSubnet|"));
        assert!(ok("RA42=LocalSubnet|"));
        assert!(!ok("RA4=10.0.0.1|"), "특정 주소만");
        assert!(!ok("LPort=5353|"), "특정 포트만");
        assert!(!ok("IFType=Wireless|"));
        let r = |s: String| state(&[s], PRIVATE);
        assert_eq!(r(rule("Allow", "Private", "").replace("Protocol=17", "Protocol=6")), State::Blocked, "TCP만 허용");
        assert_eq!(r(rule("Allow", "Private", "").replace("Protocol=17|", "")), State::Ok, "프로토콜 모두");
        assert_eq!(r(rule("Allow", "Private", "").replace("TRUE", "FALSE")), State::Blocked, "꺼진 규칙");
        assert_eq!(r(rule("Allow", "Private", "").replace("Dir=In", "Dir=Out")), State::Blocked);
    }

    #[test]
    fn exe_path_is_matched_without_case_and_with_variables() {
        assert_eq!(state(&[rule("Allow", "Private", "").replace(EXE, &EXE.to_lowercase())], PRIVATE), State::Ok);
        assert_eq!(state(&[rule("Allow", "Private", "").replace(EXE, r"%USERPROFILE%\Downloads\P2PS\P2PS.exe")], PRIVATE), State::Ok);
        assert_eq!(state(&[rule("Allow", "Private", "").replace(EXE, r"C:\Users\u\AppData\Local\P2PS\P2PS.exe")], PRIVATE), State::Blocked, "다른 폴더의 P2PS");
        let ok = rule("Allow", "Private", "");
        let tcp_block = rule("Block", "Private", "").replace("Protocol=17", "Protocol=6");
        assert_eq!(state(&[ok, tcp_block], PRIVATE), State::Ok, "TCP 차단은 P2PS와 상관없음");
    }

    #[test]
    fn scripts_are_safe_to_put_on_a_command_line() {
        assert_eq!(ps_quote(r"C:\a b\P2PS.exe"), r"'C:\a b\P2PS.exe'");
        assert_eq!(ps_quote("it's $x `n %TEMP% & ’"), "'it''s $x `n %TEMP% & ’’'");
        for s in [fix_script(r"C:\it's\100% & $(x)\P2PS.exe"), remove_script()] {
            assert!(!s.contains('"') && !s.contains('\n') && !s.ends_with('\\'), "{s}");
            assert!(s.len() < 1900, "{}자", s.len());
            assert_eq!(s.matches('{').count(), s.matches('}').count());
        }
        assert!(fix_script(EXE).contains("$n.Profiles=6;") && fix_script(EXE).contains("'LocalSubnet'"));
    }

    /// 진짜 Windows 방화벽에 넣고, 막고, 고치고, 지운다. 규칙을 바꾸므로 CI에서만 (`P2PS_TEST_FIREWALL=1`, 관리자).
    #[cfg(windows)]
    #[test]
    fn real_firewall_is_fixed_and_cleaned() {
        if std::env::var_os("P2PS_TEST_FIREWALL").is_none() {
            return;
        }
        let exe = std::env::current_exe().unwrap().display().to_string();
        let read = || judge(&[] as &[&str], &exe, 0, str::to_string).ours + status().ours;
        let before = status();
        println!("처음: {}", before.line());
        assert_eq!((before.allows, before.blocks), (0, 0), "시험 전에는 이 exe의 규칙이 없어야 함");

        // 12/27 노트북처럼: 이름이 같은 규칙 여러 개, 개인은 차단 · 공용은 허용. 이름이 같은 **다른 프로그램** 규칙은 남아야 한다.
        let mk = |app: &str, action: i32, profiles: i32| {
            format!(
                "$n=[Activator]::CreateInstance([Type]::GetTypeFromCLSID([Guid]'2C5BC43E-3369-4C33-AB0C-BE9469677AF4'));$n.Name='p2ps.exe';\
$n.ApplicationName={};$n.Direction=1;$n.Action={action};$n.Protocol=17;$n.Profiles={profiles};$n.Enabled=$true;$rs.Add($n);",
                ps_quote(app)
            )
        };
        let other = r"C:\Windows\System32\p2ps-other-app.exe";
        let setup = format!("{PS_HEAD}{}{}{}{PS_TAIL}", mk(&exe, 0, PRIVATE), mk(&exe, 1, PUBLIC), mk(other, 0, PRIVATE));
        assert!(matches!(win::run_as_admin(&setup), win::Ran::Exit(0)), "준비 명령");
        let s = status();
        println!("막은 뒤: {}", s.line());
        assert_eq!((s.allows, s.blocks), (1, 1));

        let c = fix();
        println!("고친 뒤: {:?} {}", c.outcome, c.status.line());
        assert_eq!((c.status.allows, c.status.blocks, c.status.ours), (2, 0, 1), "차단은 지우고 원래 허용은 남김");
        assert_eq!(c.outcome, Outcome::Done);
        assert_eq!(fix().status.ours, 1, "두 번 눌러도 규칙은 하나");
        assert!(read() == 1);

        let c = remove();
        println!("지운 뒤: {:?} {}", c.outcome, c.status.line());
        assert_eq!((c.outcome, c.status.ours, c.status.allows), (Outcome::Done, 0, 1));

        let clean = |app: &str| format!("foreach($r in @($rs)){{if($r.ApplicationName -eq {}){{$k++;& $del $r}}}};", ps_quote(app));
        // 다른 프로그램의 같은 이름 규칙이 아직 있어야 한다 (종료 코드 = 지운 수).
        let code = win::run_as_admin(&format!("{PS_HEAD}$k=0;{}exit $k}}catch{{exit 99}}", clean(other)));
        assert!(matches!(code, win::Ran::Exit(1)), "같은 이름의 다른 규칙은 건드리지 않음");
        assert!(matches!(win::run_as_admin(&format!("{PS_HEAD}{}{PS_TAIL}", clean(&exe))), win::Ran::Exit(0)));
        assert_eq!((status().allows, status().blocks), (0, 0));
    }
}
