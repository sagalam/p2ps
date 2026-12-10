//! TS 원격 설정 파일 (D47, §7).
//!
//! `https://sagalam.github.io/p2ps/relays.json`을 받아 TS 주소 목록을 정한다.
//! 받지 못하거나, 형식이 틀리거나, 목록이 비어 있으면 앱에 내장된 목록(n0 공용)을 쓴다.
//! 파일 자체 서명은 하지 않는다(HTTPS만). 조작돼도 TS는 내용을 볼 수 없다.
//!
//! 형식 (version 1) [제안]:
//! ```json
//! { "version": 1, "relays": [ { "url": "https://relay.example/", "kind": "dts" } ] }
//! ```

use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::RelayUrl;
use serde::Deserialize;

pub const RELAYS_URL: &str = "https://sagalam.github.io/p2ps/relays.json";

#[derive(Debug, Clone)]
pub enum RelayChoice {
    /// 앱 내장 목록 (1~2단계: n0 공용 릴레이).
    Builtin { why: String },
    /// 원격 설정 파일의 목록.
    Remote { urls: Vec<RelayUrl> },
}

impl RelayChoice {
    pub fn describe(&self) -> String {
        match self {
            RelayChoice::Builtin { why } => format!("내장 목록(n0 공용 릴레이) — {why}"),
            RelayChoice::Remote { urls } => {
                let list: Vec<String> = urls.iter().map(|u| u.to_string()).collect();
                format!("원격 설정 파일 — {}", list.join(", "))
            }
        }
    }
}

#[derive(Deserialize)]
struct RelaysFile {
    version: u32,
    #[serde(default)]
    relays: Vec<RelayEntry>,
}

#[derive(Deserialize)]
struct RelayEntry {
    url: String,
}

/// 문자열(JSON)을 해석한다.
pub fn parse(json: &str) -> Result<Vec<RelayUrl>> {
    let f: RelaysFile = serde_json::from_str(json).context("relays.json 형식이 틀려요")?;
    if f.version != 1 {
        bail!("모르는 relays.json 버전: {}", f.version);
    }
    f.relays
        .iter()
        .map(|r| r.url.parse::<RelayUrl>().with_context(|| format!("릴레이 주소가 이상해요: {}", r.url)))
        .collect()
}

/// 원격 설정 파일을 받아 TS 목록을 정한다. 실패해도 에러를 내지 않고 내장 목록을 고른다.
pub async fn fetch(timeout: Duration) -> RelayChoice {
    match fetch_inner(timeout).await {
        Ok(urls) if !urls.is_empty() => RelayChoice::Remote { urls },
        Ok(_) => RelayChoice::Builtin { why: "원격 목록이 비어 있음".into() },
        Err(e) => RelayChoice::Builtin { why: format!("원격 설정을 못 받음: {e:#}") },
    }
}

async fn fetch_inner(timeout: Duration) -> Result<Vec<RelayUrl>> {
    let tls = iroh::tls::CaTlsConfig::embedded()
        .client_config(iroh::tls::default_provider())
        .context("TLS 설정 실패")?;
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .timeout(timeout)
        .user_agent(concat!("p2ps/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("HTTP 클라이언트를 만들지 못했어요")?;
    let resp = client.get(RELAYS_URL).send().await?.error_for_status()?;
    let text = resp.text().await?;
    parse(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_formats() {
        assert!(parse(r#"{"version":1,"relays":[]}"#).unwrap().is_empty());
        let v = parse(r#"{"version":1,"relays":[{"url":"https://r.example.com/","kind":"dts","extra":1}]}"#).unwrap();
        assert_eq!(v.len(), 1);
        assert!(parse(r#"{"version":2,"relays":[]}"#).is_err());
        assert!(parse("not json").is_err());
    }
}
