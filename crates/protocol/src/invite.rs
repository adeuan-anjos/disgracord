//! Convite autocontido: `DG1-<base64url(json)>` com a URL do servidor e o código.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

const PREFIX: &str = "DG1-";
const SCHEME: &str = "https://";
/// Folga generosa: um convite real tem perto de 120 caracteres.
const MAX_INVITE_LEN: usize = 1024;
const MAX_CODE_LEN: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InviteError {
    #[error("convite inválido: ele deve começar com DG1-")]
    MissingPrefix,
    #[error("convite corrompido ou incompleto; copie-o de novo")]
    Malformed,
    #[error("o servidor do convite deve usar https://")]
    NotHttps,
    #[error("o endereço do servidor no convite é inválido")]
    InvalidUrl,
    #[error("o código do convite é inválido")]
    InvalidCode,
}

/// Conteúdo já validado de um convite.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePayload {
    pub url: String,
    pub code: String,
}

impl InvitePayload {
    fn validate(self) -> Result<Self, InviteError> {
        validate_url(&self.url)?;
        let code_ok = !self.code.is_empty()
            && self.code.len() <= MAX_CODE_LEN
            && self
                .code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
        if !code_ok {
            return Err(InviteError::InvalidCode);
        }
        Ok(self)
    }

    /// Domínio (e porta, se houver) a mostrar antes de a pessoa confirmar.
    pub fn display_domain(&self) -> &str {
        authority(self.url.strip_prefix(SCHEME).unwrap_or(&self.url))
    }
}

/// O código dá acesso à sala, então não aparece em `Debug`.
impl fmt::Debug for InvitePayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InvitePayload")
            .field("url", &self.url)
            .field("code", &"***")
            .finish()
    }
}

fn authority(rest: &str) -> &str {
    rest.split_once('/').map_or(rest, |(host, _)| host)
}

/// Aceita só `https://host[:porta][/caminho]` em ASCII simples. Uma lista do que
/// é permitido evita divergências entre o domínio exibido e o que será acessado
/// (userinfo, `\`, caracteres Unicode parecidos etc.).
fn validate_url(url: &str) -> Result<(), InviteError> {
    let rest = url.strip_prefix(SCHEME).ok_or(InviteError::NotHttps)?;
    let authority = authority(rest);
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let host_ok = !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    let port_ok = port.is_none_or(|p| {
        p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|p| p != 0)
    });
    let path = &rest[authority.len()..];
    let path_ok = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b))
        && !path.split('/').any(|part| part == "." || part == "..");
    (host_ok && port_ok && path_ok)
        .then_some(())
        .ok_or(InviteError::InvalidUrl)
}

pub fn encode_invite(url: &str, code: &str) -> Result<String, InviteError> {
    let payload = InvitePayload {
        url: url.to_owned(),
        code: code.to_owned(),
    }
    .validate()?;
    let json = serde_json::to_vec(&payload).map_err(|_| InviteError::Malformed)?;
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
}

pub fn decode_invite(raw: &str) -> Result<InvitePayload, InviteError> {
    let encoded = raw
        .trim()
        .strip_prefix(PREFIX)
        .ok_or(InviteError::MissingPrefix)?;
    if encoded.len() > MAX_INVITE_LEN {
        return Err(InviteError::Malformed);
    }
    let json = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| InviteError::Malformed)?;
    serde_json::from_slice::<InvitePayload>(&json)
        .map_err(|_| InviteError::Malformed)?
        .validate()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Codifica sem validar, como faria um convite malicioso.
    fn forge(url: &str, code: &str) -> String {
        let json = serde_json::json!({ "url": url, "code": code }).to_string();
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    #[test]
    fn roundtrip_and_domain() {
        for (url, domain) in [
            ("https://voz.example", "voz.example"),
            ("https://voz.example:8443/base/", "voz.example:8443"),
        ] {
            let raw = encode_invite(url, "abc_DEF-123").unwrap();
            let invite = decode_invite(&format!("  {raw}\n")).unwrap();
            assert_eq!((&*invite.url, &*invite.code), (url, "abc_DEF-123"));
            assert_eq!(invite.display_domain(), domain);
            assert!(!format!("{invite:?}").contains("abc_DEF"));
        }
    }

    #[test]
    fn rejects_anything_but_plain_https() {
        for url in [
            "http://voz.example",
            "HTTPS://voz.example",
            "ftp://voz.example",
            "javascript:alert(1)",
            "voz.example",
            "",
        ] {
            assert_eq!(encode_invite(url, "c"), Err(InviteError::NotHttps), "{url}");
            assert_eq!(
                decode_invite(&forge(url, "c")),
                Err(InviteError::NotHttps),
                "{url}"
            );
        }
        for url in [
            "https://",
            "https:///x",
            "https://bom.example@mau.example",
            "https://a:b@mau.example",
            "https://bom.example\\@mau.example",
            "https://voz.example?x=1",
            "https://voz.example/#x",
            "https://voz.example/../x",
            "https://voz.example:0",
            "https://voz.example:+1",
            "https://voz.example:99999",
            "https://voz..example",
            "https://vоz.example", // "о" cirílico
            "https://voz.example\n",
        ] {
            assert_eq!(
                decode_invite(&forge(url, "c")),
                Err(InviteError::InvalidUrl),
                "{url}"
            );
        }
    }

    #[test]
    fn rejects_broken_tokens() {
        assert_eq!(decode_invite("abc"), Err(InviteError::MissingPrefix));
        assert_eq!(decode_invite("DG1-***"), Err(InviteError::Malformed));
        assert_eq!(decode_invite("DG1-e30"), Err(InviteError::Malformed));
        for code in ["", "a b", "a/b"] {
            assert_eq!(
                decode_invite(&forge("https://voz.example", code)),
                Err(InviteError::InvalidCode)
            );
        }
    }
}
