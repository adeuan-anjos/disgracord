//! Atualização assinada: manifesto Ed25519, pastas por versão e rollback.
//!
//! `current.json` aponta a versão ativa. O daemon antigo grava o ponteiro com
//! `pending_verify`, solta o pipe, inicia o novo com `--verify-update` e só
//! confirma depois de completar um handshake IPC com ele. Se isso não acontecer
//! a tempo, encerra o novo e volta. Uma verificação interrompida (ex.: queda de
//! energia) também é desfeita na próxima inicialização.

use std::ffi::OsString;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::{Url, redirect};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep};

use crate::ipc::connect_ipc_pipe;
use crate::storage::write_atomic;

/// Chave pública que assina as versões, em hexadecimal. Uma chave zerada
/// ou malformada recusa toda atualização. A privada nunca fica no repositório.
pub const UPDATE_PUBLIC_KEY_HEX: &str =
    "06eeca4fcd7a47f82f64c619410527bbed867e0040b11d1a0ba195a323684ed1";

pub const DAEMON_EXE: &str = "disgracord-daemon.exe";
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_POLL: Duration = Duration::from_millis(200);
const MANIFEST_NAME: &str = "manifest.json";
const SIGNATURE_NAME: &str = "manifest.json.sig";
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_RELEASE_JSON: usize = 2 * 1024 * 1024;
const MAX_PACKAGE: usize = 128 * 1024 * 1024;
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;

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
    #[error("saia da chamada antes de atualizar")]
    InCall,
    #[error("o pacote baixado não corresponde ao manifesto")]
    HashMismatch,
    #[error("o pacote da atualização é inválido: {0}")]
    BadPackage(String),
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
    /// Nome do `.zip` na mesma release.
    pub file: String,
    /// SHA-256 do `.zip` em hexadecimal.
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

/// Aplicar exige reiniciar, o que derrubaria a chamada.
pub fn ensure_not_in_call(in_voice: bool) -> Result<(), UpdateError> {
    if in_voice {
        return Err(UpdateError::InCall);
    }
    Ok(())
}

pub fn verify_package(manifest: &Manifest, package: &[u8]) -> Result<(), UpdateError> {
    let digest = Sha256::digest(package);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if !hex.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(UpdateError::HashMismatch);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentVersion {
    pub active: Version,
    pub previous: Version,
    pub pending_verify: bool,
}

/// O que fazer ao iniciar, segundo `current.json`.
#[derive(Debug, PartialEq, Eq)]
pub enum Startup {
    Continue,
    /// Uma atualização não foi confirmada e acabou de ser desfeita.
    RolledBack,
    /// Há uma versão mais nova confirmada: execute-a no lugar desta.
    Redirect(PathBuf),
}

/// Pastas `versions\<versão>\` e o ponteiro `current.json`.
#[derive(Clone, Debug)]
pub struct VersionStore {
    root: PathBuf,
}

impl VersionStore {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    fn versions_dir(&self) -> PathBuf {
        self.root.join("versions")
    }

    fn version_dir(&self, version: &Version) -> PathBuf {
        self.versions_dir().join(version.to_string())
    }

    pub fn daemon_exe(&self, version: &Version) -> PathBuf {
        self.version_dir(version).join(DAEMON_EXE)
    }

    pub fn current(&self) -> Option<CurrentVersion> {
        let data = std::fs::read(self.root.join("current.json")).ok()?;
        serde_json::from_slice(&data)
            .inspect_err(|_| tracing::warn!("current.json inválido foi ignorado"))
            .ok()
    }

    fn write(&self, current: &CurrentVersion) -> io::Result<()> {
        write_atomic(
            &self.root.join("current.json"),
            &serde_json::to_vec_pretty(current)?,
        )
    }

    /// Aponta para `new`, ainda por confirmar.
    pub fn begin(&self, new: &Version, running: &Version) -> io::Result<()> {
        self.write(&CurrentVersion {
            active: new.clone(),
            previous: running.clone(),
            pending_verify: true,
        })
    }

    pub fn confirm(&self) -> io::Result<()> {
        let Some(mut current) = self.current() else {
            return Ok(());
        };
        current.pending_verify = false;
        self.write(&current)?;
        self.prune(&current);
        Ok(())
    }

    pub fn roll_back(&self) -> io::Result<()> {
        let Some(current) = self.current() else {
            return Ok(());
        };
        self.write(&CurrentVersion {
            active: current.previous.clone(),
            previous: current.previous,
            pending_verify: false,
        })
    }

    pub fn startup(&self, own: &Version, verifying: bool) -> io::Result<Startup> {
        let Some(current) = self.current() else {
            return Ok(Startup::Continue);
        };
        if current.pending_verify {
            if verifying {
                return Ok(Startup::Continue);
            }
            self.roll_back()?;
            return Ok(Startup::RolledBack);
        }
        let exe = self.daemon_exe(&current.active);
        Ok(if current.active > *own && exe.is_file() {
            Startup::Redirect(exe)
        } else {
            Startup::Continue
        })
    }

    /// Apaga versões que não são a ativa nem a anterior.
    fn prune(&self, current: &CurrentVersion) {
        let Ok(entries) = std::fs::read_dir(self.versions_dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let version = name.to_str().and_then(|n| Version::parse(n).ok());
            if version.is_some_and(|v| v != current.active && v != current.previous) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Extrai o pacote já verificado em `versions\<versão>\`.
    pub fn install(&self, version: &Version, package: &[u8]) -> Result<(), UpdateError> {
        let bad = |error: zip::result::ZipError| UpdateError::BadPackage(error.to_string());
        let staging = self.versions_dir().join(format!(".staging-{version}"));
        remove_dir_if_exists(&staging)?;
        std::fs::create_dir_all(&staging)?;

        let mut archive = zip::ZipArchive::new(Cursor::new(package)).map_err(bad)?;
        let mut budget = MAX_UNPACKED;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(bad)?;
            let relative = entry
                .enclosed_name()
                .filter(|_| !entry.is_symlink())
                .ok_or_else(|| UpdateError::BadPackage("caminho fora da pasta".into()))?;
            let target = staging.join(relative);
            if entry.is_dir() {
                std::fs::create_dir_all(&target)?;
                continue;
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // O tamanho declarado no zip pode mentir; conta o que sai de fato.
            let mut file = std::fs::File::create(&target)?;
            let written = io::copy(&mut (&mut entry).take(budget + 1), &mut file)?;
            budget = budget.checked_sub(written).ok_or(UpdateError::TooLarge)?;
        }
        if !staging.join(DAEMON_EXE).is_file() {
            return Err(UpdateError::BadPackage(format!("falta {DAEMON_EXE}")));
        }
        let target = self.version_dir(version);
        remove_dir_if_exists(&target)?;
        std::fs::rename(&staging, &target)?;
        Ok(())
    }
}

fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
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

/// Baixa, confere o hash e extrai. Não muda a versão ativa.
pub async fn download_and_install(
    update: &AvailableUpdate,
    store: &VersionStore,
) -> Result<(), UpdateError> {
    let package = fetch(&update.http, update.package_url.clone(), MAX_PACKAGE).await?;
    let (manifest, store) = (update.manifest.clone(), store.clone());
    tokio::task::spawn_blocking(move || {
        verify_package(&manifest, &package)?;
        store.install(&manifest.version, &package)
    })
    .await
    .map_err(io::Error::other)?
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

/// Troca para `new`. Chame depois de soltar o pipe e a bandeja.
///
/// `relaunch_args` são os argumentos com que qualquer das versões deve rodar.
/// Em caso de falha, volta a iniciar `fallback`, o executável atual.
pub async fn hand_over(
    store: &VersionStore,
    new: &Version,
    running: &Version,
    pipe: &str,
    fallback: &Path,
    relaunch_args: &[OsString],
) -> io::Result<bool> {
    store.begin(new, running)?;
    let spawned = Command::new(store.daemon_exe(new))
        .args(relaunch_args)
        .arg("--verify-update")
        .spawn();
    let healthy = match spawned {
        Ok(child) => supervise(child, wait_healthy(pipe, new), VERIFY_TIMEOUT).await,
        Err(error) => {
            tracing::error!(%error, "a nova versão não iniciou");
            false
        }
    };
    if healthy {
        store.confirm()?;
    } else {
        store.roll_back()?;
        Command::new(fallback)
            .args(relaunch_args)
            .arg("--update-failed")
            .spawn()?;
    }
    Ok(healthy)
}

/// `true` se `health` terminar antes do prazo e com o processo vivo. Senão, o
/// processo é encerrado.
async fn supervise(mut child: Child, health: impl Future<Output = ()>, limit: Duration) -> bool {
    let exited = async {
        while matches!(child.try_wait(), Ok(None)) {
            sleep(HEALTH_POLL).await;
        }
    };
    let healthy = tokio::select! {
        biased;
        () = exited => false,
        () = health => true,
        () = sleep(limit) => false,
    };
    if !healthy {
        let _ = child.kill();
        let _ = child.wait();
    }
    healthy
}

/// Espera um handshake completo com a versão esperada.
async fn wait_healthy(pipe: &str, expected: &Version) {
    let expected = expected.to_string();
    let started = Instant::now();
    loop {
        match connect_ipc_pipe(pipe).await {
            Ok((_, welcome)) if welcome.daemon_version == expected => return,
            // Um IPC mais novo também prova que ela está respondendo.
            Err(crate::ipc::IpcError::VersionMismatch { daemon_version, .. })
                if daemon_version == expected =>
            {
                return;
            }
            _ => {
                tracing::debug!(elapsed = ?started.elapsed(), "aguardando a nova versão");
                sleep(HEALTH_POLL).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::io::Write;

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn signed(text: &str) -> (VerifyingKey, Vec<u8>, Vec<u8>) {
        let key = SigningKey::from_bytes(&[7; 32]);
        let manifest = format!(r#"{{"version":"{text}","file":"app.zip","sha256":"00"}}"#);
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
    fn updates_are_refused_during_a_call() {
        assert!(matches!(ensure_not_in_call(true), Err(UpdateError::InCall)));
        assert!(ensure_not_in_call(false).is_ok());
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

    fn package(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in files {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn package_is_checked_and_extracted_into_its_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = VersionStore::new(dir.path());
        let new = version("0.2.0");
        let data = package(&[(DAEMON_EXE, b"MZ"), ("assets/a.txt", b"a")]);
        let mut manifest = Manifest {
            version: new.clone(),
            file: "app.zip".into(),
            sha256: "00".repeat(32),
        };
        assert!(matches!(
            verify_package(&manifest, &data),
            Err(UpdateError::HashMismatch)
        ));
        manifest.sha256 = Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        verify_package(&manifest, &data).unwrap();

        store.install(&new, &data).unwrap();
        store.install(&new, &data).unwrap(); // repetir é inofensivo
        assert_eq!(std::fs::read(store.daemon_exe(&new)).unwrap(), b"MZ");
        // Instalar não ativa.
        assert!(store.current().is_none());

        assert!(matches!(
            store.install(&new, &package(&[("outro.exe", b"MZ")])),
            Err(UpdateError::BadPackage(_))
        ));
        let escape = package(&[("../../fora.txt", b"x"), (DAEMON_EXE, b"MZ")]);
        assert!(store.install(&new, &escape).is_err());
        assert!(!dir.path().join("fora.txt").exists());
    }

    #[test]
    fn pointer_confirms_redirects_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = VersionStore::new(dir.path());
        let (old, new) = (version("0.1.0"), version("0.2.0"));
        assert_eq!(store.startup(&old, false).unwrap(), Startup::Continue);
        for v in ["0.0.9", "0.2.0"] {
            let data = package(&[(DAEMON_EXE, b"MZ")]);
            store.install(&version(v), &data).unwrap();
        }

        // Confirmada: o executável antigo passa a chamar o novo.
        store.begin(&new, &old).unwrap();
        assert!(store.current().unwrap().pending_verify);
        assert_eq!(store.startup(&new, true).unwrap(), Startup::Continue);
        store.confirm().unwrap();
        assert_eq!(
            store.startup(&old, false).unwrap(),
            Startup::Redirect(store.daemon_exe(&new))
        );
        assert_eq!(store.startup(&new, false).unwrap(), Startup::Continue);
        assert!(!store.version_dir(&version("0.0.9")).exists());
        assert!(store.version_dir(&new).exists());

        // Interrompida antes da confirmação: desfeita na próxima inicialização.
        store.begin(&new, &old).unwrap();
        assert_eq!(store.startup(&old, false).unwrap(), Startup::RolledBack);
        let current = store.current().unwrap();
        assert_eq!(
            (current.active, current.pending_verify),
            (old.clone(), false)
        );
        assert_eq!(store.startup(&old, false).unwrap(), Startup::Continue);
    }

    fn sleeper() -> Child {
        Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn supervision_accepts_healthy_and_kills_the_rest() {
        let limit = Duration::from_millis(500);
        assert!(supervise(sleeper(), async {}, limit).await);
        assert!(!supervise(sleeper(), std::future::pending(), limit).await);
        let dead = Command::new("cmd").args(["/c", "exit 1"]).spawn().unwrap();
        let started = Instant::now();
        assert!(!supervise(dead, std::future::pending(), Duration::from_secs(30)).await);
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
