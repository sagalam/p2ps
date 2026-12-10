//! 기기 키 저장 (D45, §20.1).
//!
//! - 위치: Windows `%LOCALAPPDATA%\P2PS\device.key`.
//!   (개발용 비 Windows: `$XDG_DATA_HOME/p2ps` 또는 `~/.local/share/p2ps`)
//!   환경 변수 `P2PS_HOME`이 있으면 그 폴더를 쓴다(테스트용).
//! - Windows에서는 DPAPI(현재 사용자 범위)로 암호화한다. 같은 Windows 계정에서만 풀린다.
//! - CLI와 데스크톱 앱이 같은 파일을 쓴다. Tauri identifier와 무관한 위치다.
//! - 처음 실행할 때 만든다. 설치 파일에 넣어 배포하지 않는다.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use iroh::SecretKey;

/// 파일 머리말 (형식 버전 포함).
const MAGIC: &[u8; 8] = b"P2PSKEY1";
const METHOD_PLAIN: u8 = 0;
const METHOD_DPAPI: u8 = 1;

/// 기본 키 파일 위치.
pub fn default_key_path() -> Result<PathBuf> {
    Ok(key_dir()?.join("device.key"))
}

fn key_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("P2PS_HOME") {
        return Ok(PathBuf::from(dir));
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA 환경 변수가 없어요")?;
        Ok(PathBuf::from(base).join("P2PS"))
    }
    #[cfg(not(windows))]
    {
        if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
            return Ok(PathBuf::from(x).join("p2ps"));
        }
        let home = std::env::var_os("HOME").context("HOME 환경 변수가 없어요")?;
        Ok(PathBuf::from(home).join(".local/share/p2ps"))
    }
}

/// 키를 읽고, 없으면 새로 만들어 저장한다. `(키, 새로 만들었는지)`를 돌려준다.
pub fn load_or_create(path: &Path) -> Result<(SecretKey, bool)> {
    if path.exists() {
        let raw = std::fs::read(path).with_context(|| format!("기기 키를 읽지 못했어요: {}", path.display()))?;
        return Ok((decode(&raw)?, false));
    }
    let key = SecretKey::generate();
    let parent = path.parent().context("키 파일 경로에 폴더가 없어요")?;
    std::fs::create_dir_all(parent).with_context(|| format!("폴더를 만들지 못했어요: {}", parent.display()))?;
    let data = encode(&key)?;
    let tmp = path.with_extension("key.tmp");
    write_private(&tmp, &data)?;
    std::fs::rename(&tmp, path).context("기기 키 파일 이름을 바꾸지 못했어요")?;
    Ok((key, true))
}

fn encode(key: &SecretKey) -> Result<Vec<u8>> {
    let secret = key.to_bytes();
    let mut out = MAGIC.to_vec();
    #[cfg(windows)]
    {
        out.push(METHOD_DPAPI);
        out.extend(dpapi::protect(&secret)?);
    }
    #[cfg(not(windows))]
    {
        out.push(METHOD_PLAIN);
        out.extend_from_slice(&secret);
    }
    Ok(out)
}

fn decode(raw: &[u8]) -> Result<SecretKey> {
    if raw.len() < MAGIC.len() + 1 || &raw[..MAGIC.len()] != MAGIC {
        bail!("기기 키 파일 형식이 달라요");
    }
    let method = raw[MAGIC.len()];
    let body = &raw[MAGIC.len() + 1..];
    let secret: Vec<u8> = match method {
        METHOD_PLAIN => body.to_vec(),
        METHOD_DPAPI => {
            #[cfg(windows)]
            {
                dpapi::unprotect(body)?
            }
            #[cfg(not(windows))]
            {
                bail!("이 키 파일은 Windows에서 암호화돼서 여기서는 열 수 없어요")
            }
        }
        _ => bail!("알 수 없는 키 저장 방식이에요"),
    };
    let bytes: [u8; 32] = secret.as_slice().try_into().context("기기 키 길이가 달라요")?;
    Ok(SecretKey::from_bytes(&bytes))
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
        Ok(())
    }
}

#[cfg(windows)]
mod dpapi {
    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI가 LocalAlloc으로 할당한 버퍼를 복사한 뒤 해제한다.
        unsafe {
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            v
        }
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: 입력 포인터는 이 함수 동안 유효하고, 출력은 take()에서 해제한다.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            bail!("DPAPI 암호화에 실패했어요: {}", std::io::Error::last_os_error());
        }
        Ok(unsafe { take(out) })
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: 위와 같음.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            bail!(
                "기기 키를 풀지 못했어요(다른 Windows 계정에서 만든 키일 수 있어요): {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(unsafe { take(out) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_then_load_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/device.key");
        let (k1, new1) = load_or_create(&p).unwrap();
        let (k2, new2) = load_or_create(&p).unwrap();
        assert!(new1 && !new2);
        assert_eq!(k1.public(), k2.public());
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(b"nope").is_err());
        assert!(decode(b"P2PSKEY1\x00short").is_err());
    }
}
