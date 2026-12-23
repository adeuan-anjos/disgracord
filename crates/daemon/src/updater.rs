//! Atualização assinada: baixa o instalador da última release e o executa.
//!
//! O manifesto é conferido com Ed25519 e o instalador com o SHA-256 dele. O
//! instalador troca os arquivos no lugar e reabre o programa.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::{Url, redirect};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Chave pública que assina as versões, em hexadecimal. Uma chave zerada
/// ou malformada recusa toda atualização. A privada nunca fica no repositório.
pub const UPDATE_PUBLIC_KEY_HEX: &str =
    "06eeca4fcd7a47f82f64c619410527bbed867e0040b11d1a0ba195a323684ed1";

/// `/relaunch=1` é do nosso script: reabre o programa no fim.
const INSTALLER_ARGS: [&str; 5] = [
    "/VERYSILENT",
    "/SUPPRESSMSGBOXES",
    "/NORESTART",
    "/SP-",
    "/relaunch=1",
];
const MANIFEST_NAME: &str = "manifest.json";
const SIGNATURE_NAME: &str = "manifest.json.sig";
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_RELEASE_JSON: usize = 2 * 1024 * 1024;
const MAX_PACKAGE: usize = 128 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("atualizações não estão configuradas nesta versão")]
    NotConfigured,
    #[error("repositório de atualização inválido; use dono/repositório")]
    InvalidRepo,
    #[error("a assinatura da atualização é inválida")]
    BadSignature,
    #[error("o manifesto da atualização é inválido")]
    BadManifest,
    #[error("a versão {offered} não é mais nova que a atual ({current})")]
    NotNewer { offered: Version, current: Version },
    #[error("o pacote baixado não corresponde ao manifesto")]
    HashMismatch,
    #[error("a versão publicada não tem o arquivo {0}")]
    MissingAsset(String),
    #[error("o download passa do limite permitido")]
    TooLarge,
    #[error("falha ao baixar a atualização: {0}")]
    Http(#[from] reqwest::Error),
    #[error("falha ao gravar a atualização: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: Version,
    /// Nome do instalador na mesma release.
    pub file: String,
    /// SHA-256 do instalador em hexadecimal.
    pub sha256: String,
}

/// `None` se a chave embutida for fraca (ex.: zerada) ou malformada.
pub fn public_key() -> Option<VerifyingKey> {
    parse_key(UPDATE_PUBLIC_KEY_HEX)
}

fn parse_key(hex: &str) -> Option<VerifyingKey> {
    let mut bytes = [0u8; 32];
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    for (byte, pair) in bytes.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    // Tudo zero é um ponto válido de ordem baixa, que aceitaria assinaturas
    // forjadas: precisa ser recusado explicitamente.
    VerifyingKey::from_bytes(&bytes)
        .ok()
        .filter(|key| !key.is_weak())
}

/// Confere a assinatura sobre os bytes exatos e só então interpreta o JSON.
/// `signature` são os 64 bytes crus de `manifest.json.sig`.
pub fn verify_manifest(
    key: &VerifyingKey,
    manifest: &[u8],
    signature: &[u8],
    current: &Version,
) -> Result<Manifest, UpdateError> {
    let signature = Signature::from_slice(signature).map_err(|_| UpdateError::BadSignature)?;
    key.verify_strict(manifest, &signature)
        .map_err(|_| UpdateError::BadSignature)?;
    let manifest: Manifest =
        serde_json::from_slice(manifest).map_err(|_| UpdateError::BadManifest)?;
    if manifest.version <= *current {
        return Err(UpdateError::NotNewer {
            offered: manifest.version,
            current: current.clone(),
        });
    }
    Ok(manifest)
}

pub fn verify_package(manifest: &Manifest, package: &[u8]) -> Result<(), UpdateError> {
    let digest = Sha256::digest(package);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if !hex.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(UpdateError::HashMismatch);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Release {
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

impl Release {
    fn url(&self, name: &str) -> Result<Url, UpdateError> {
        self.assets
            .iter()
            .find(|a| a.name == name)
            .and_then(|a| Url::parse(&a.browser_download_url).ok())
            .filter(|url| url.scheme() == "https")
            .ok_or_else(|| UpdateError::MissingAsset(name.to_owned()))
    }
}

/// Atualização com assinatura e versão já conferidas.
pub struct AvailableUpdate {
    pub manifest: Manifest,
    package_url: Url,
    http: reqwest::Client,
}

fn is_repo(repo: &str) -> bool {
    let valid = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    repo.split_once('/')
        .is_some_and(|(owner, name)| valid(owner) && valid(name))
}

/// Há chave e repositório para procurar atualizações?
pub fn is_configured(repo: &str) -> bool {
    public_key().is_some() && is_repo(repo)
}

/// Consulta a última release. `None` se já estamos na mais nova.
pub async fn check(repo: &str, current: &Version) -> Result<Option<AvailableUpdate>, UpdateError> {
    let key = public_key()
        .filter(|_| !repo.is_empty())
        .ok_or(UpdateError::NotConfigured)?;
    if !is_repo(repo) {
        return Err(UpdateError::InvalidRepo);
    }
    let http = reqwest::Client::builder()
        .user_agent("disgracord-updater")
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .https_only(true)
        .redirect(redirect::Policy::limited(5))
        .build()?;
    let url = Url::parse(&format!(
        "https://api.github.com/repos/{repo}/releases/latest"
    ))
    .map_err(|_| UpdateError::InvalidRepo)?;
    let release: Release = serde_json::from_slice(&fetch(&http, url, MAX_RELEASE_JSON).await?)
        .map_err(|_| UpdateError::BadManifest)?;
    let manifest = fetch(&http, release.url(MANIFEST_NAME)?, MAX_MANIFEST).await?;
    let signature = fetch(&http, release.url(SIGNATURE_NAME)?, MAX_MANIFEST).await?;
    match verify_manifest(&key, &manifest, &signature, current) {
        Ok(manifest) => Ok(Some(AvailableUpdate {
            package_url: release.url(&manifest.file)?,
            manifest,
            http,
        })),
        Err(UpdateError::NotNewer { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Baixa o instalador para `dir` e devolve o caminho, já com o hash conferido.
pub async fn download(update: &AvailableUpdate, dir: &Path) -> Result<PathBuf, UpdateError> {
    let package = fetch(&update.http, update.package_url.clone(), MAX_PACKAGE).await?;
    let (manifest, dir) = (update.manifest.clone(), dir.to_owned());
    tokio::task::spawn_blocking(move || save_installer(&manifest, &package, &dir))
        .await
        .map_err(io::Error::other)?
}

fn save_installer(manifest: &Manifest, package: &[u8], dir: &Path) -> Result<PathBuf, UpdateError> {
    verify_package(manifest, package)?;
    // Sobras de atualizações anteriores. Uma delas pode ainda estar em uso.
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("Disgracord-Setup-v{}.exe", manifest.version));
    std::fs::write(&path, package)?;
    Ok(path)
}

/// Pasta temporária do instalador baixado.
pub fn download_dir() -> PathBuf {
    std::env::temp_dir().join("disgracord-update")
}

/// Inicia o instalador. Chame com tudo fechado e encerre em seguida.
pub fn launch_installer(installer: &Path) -> io::Result<()> {
    Command::new(installer)
        .args(INSTALLER_ARGS)
        .current_dir(std::env::temp_dir())
        .spawn()?;
    Ok(())
}

async fn fetch(http: &reqwest::Client, url: Url, limit: usize) -> Result<Vec<u8>, UpdateError> {
    let mut response = http.get(url).send().await?.error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if data.len() + chunk.len() > limit {
            return Err(UpdateError::TooLarge);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn signed(text: &str) -> (VerifyingKey, Vec<u8>, Vec<u8>) {
        let key = SigningKey::from_bytes(&[7; 32]);
        let manifest = format!(r#"{{"version":"{text}","file":"setup.exe","sha256":"00"}}"#);
        let signature = key.sign(manifest.as_bytes()).to_bytes().to_vec();
        (key.verifying_key(), manifest.into_bytes(), signature)
    }

    #[test]
    fn valid_manifest_is_accepted_and_tampering_is_not() {
        let (key, manifest, signature) = signed("0.2.0");
        let current = version("0.1.0");
        let accepted = verify_manifest(&key, &manifest, &signature, &current).unwrap();
        assert_eq!(accepted.version, version("0.2.0"));

        let refused = |key: &VerifyingKey, manifest: &[u8], signature: &[u8]| {
            matches!(
                verify_manifest(key, manifest, signature, &current),
                Err(UpdateError::BadSignature)
            )
        };
        let mut bad = signature.clone();
        bad[10] ^= 1;
        assert!(refused(&key, &manifest, &bad));
        assert!(refused(&key, &manifest, &signature[..63]));
        // Mesmo JSON, um espaço a mais.
        assert!(refused(&key, &[&manifest[..], b" "].concat(), &signature));
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert!(refused(&other, &manifest, &signature));
    }

    #[test]
    fn downgrades_and_the_same_version_are_refused() {
        let (key, manifest, signature) = signed("0.2.0");
        for current in ["0.2.0", "0.2.1", "0.10.0", "1.0.0"] {
            assert!(
                matches!(
                    verify_manifest(&key, &manifest, &signature, &version(current)),
                    Err(UpdateError::NotNewer { .. })
                ),
                "{current}"
            );
        }
    }

    #[test]
    fn zeroed_key_is_refused_and_the_embedded_one_is_valid() {
        assert!(parse_key(&"0".repeat(64)).is_none());
        assert!(parse_key("xyz").is_none());
        assert!(public_key().is_some());
        assert!(is_configured("dono/projeto"));
        let default = disgracord_protocol::ipc::UserSettings::default();
        assert!(is_configured(&default.update_repo));
        assert!(!is_configured(""));
        let real = SigningKey::from_bytes(&[7; 32]).verifying_key();
        let hex: String = real.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(parse_key(&hex), Some(real));
    }

    #[test]
    fn repository_names_cannot_change_the_url() {
        assert!(is_repo("dono/projeto.rs"));
        for bad in ["", "dono", "a/b/c", "../x", "a/..", "a/b?x", "a b/c"] {
            assert!(!is_repo(bad), "{bad}");
        }
    }

    #[test]
    fn installer_is_saved_only_if_the_hash_matches() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("update");
        let mut manifest = Manifest {
            version: version("0.2.0"),
            file: "setup.exe".into(),
            sha256: "00".repeat(32),
        };
        assert!(matches!(
            save_installer(&manifest, b"MZ", &target),
            Err(UpdateError::HashMismatch)
        ));
        assert!(!target.exists());

        manifest.sha256 = Sha256::digest(b"MZ")
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("antigo.exe"), b"x").unwrap();
        let path = save_installer(&manifest, b"MZ", &target).unwrap();
        assert_eq!(path, target.join("Disgracord-Setup-v0.2.0.exe"));
        assert_eq!(std::fs::read(&path).unwrap(), b"MZ");
        assert!(!target.join("antigo.exe").exists());
    }

    /// Contra a release publicada; rode com `-- --ignored`.
    #[tokio::test]
    #[ignore = "usa a rede"]
    async fn published_release_downloads_and_verifies() {
        let repo = disgracord_protocol::ipc::UserSettings::default().update_repo;
        let update = check(&repo, &version("0.0.1")).await.unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = download(&update, &dir.path().join("update")).await.unwrap();
        assert!(std::fs::read(path).unwrap().starts_with(b"MZ"));
    }
}
