//! Assinatura offline das versões do Disgraçord.
//!
//! O formato é o que `crates/daemon/src/updater.rs` lê: `manifest.json` e, em
//! `manifest.json.sig`, os 64 bytes crus da assinatura Ed25519 sobre os bytes
//! exatos do manifesto. A chave privada é a seed de 32 bytes em hexadecimal.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MANIFEST_NAME: &str = "manifest.json";
const SIGNATURE_NAME: &str = "manifest.json.sig";
/// Limites do updater: acima deles o cliente recusa o download.
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_PACKAGE: u64 = 128 * 1024 * 1024;

#[derive(Parser)]
#[command(name = "disgracord-sign", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Gera uma chave e imprime a parte pública em hexadecimal.
    Keygen {
        /// Arquivo da chave privada. Precisa ser novo e fora de um repositório.
        #[arg(long)]
        out: PathBuf,
    },
    /// Imprime a chave pública de uma chave privada.
    Pubkey {
        #[arg(long)]
        key: PathBuf,
    },
    /// Escreve `manifest.json` e `manifest.json.sig` para um pacote.
    Sign {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        version: Version,
        #[arg(long)]
        package: PathBuf,
        /// URL HTTPS do pacote; deve terminar com o nome dele.
        #[arg(long)]
        download_url: String,
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        out_dir: PathBuf,
    },
    /// Confere a assinatura do manifesto e o SHA-256 do pacote.
    Verify {
        #[arg(long)]
        pubkey: String,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        sig: PathBuf,
        #[arg(long)]
        package: PathBuf,
    },
}

/// O updater usa `version`, `file` e `sha256`; o resto é informativo.
#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    version: Version,
    file: String,
    sha256: String,
    download_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Keygen { out } => {
            println!("{}", keygen(&out)?);
            eprintln!("Chave privada gravada. Faça um backup offline e nunca a versione.");
            eprintln!("Cole a chave pública acima em UPDATE_PUBLIC_KEY_HEX (updater.rs).");
        }
        Command::Pubkey { key } => println!("{}", public_hex(&read_key(&key)?)),
        Command::Sign {
            key,
            version,
            package,
            download_url,
            notes,
            out_dir,
        } => {
            let manifest = sign(
                &read_key(&key)?,
                version,
                &package,
                download_url,
                notes,
                &out_dir,
            )?;
            println!("{} {} assinado", manifest.file, manifest.version);
        }
        Command::Verify {
            pubkey,
            manifest,
            sig,
            package,
        } => {
            let manifest = verify(&pubkey, &manifest, &sig, &package)?;
            println!("OK: {} {}", manifest.file, manifest.version);
        }
    }
    Ok(())
}

fn keygen(out: &Path) -> Result<String> {
    let out = std::path::absolute(out)?;
    if let Some(repo) = enclosing_repo(&out) {
        bail!(
            "a chave privada não pode ficar dentro do repositório {}",
            repo.display()
        );
    }
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).context("o gerador aleatório do sistema falhou")?;
    let key = SigningKey::from_bytes(&seed);
    // `create_new`: sobrescrever uma chave em uso impediria novas atualizações.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&out)
        .with_context(|| format!("não foi possível criar {}", out.display()))?;
    writeln!(file, "{}", encode_hex(&seed))?;
    file.sync_all()?;
    Ok(public_hex(&key))
}

/// Repositório Git, ou cópia do código do Disgraçord, que contém `path`.
fn enclosing_repo(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").exists() || dir.join("scripts/audit-repo.py").exists())
}

fn read_key(path: &Path) -> Result<SigningKey> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("não foi possível ler {}", path.display()))?;
    // A mensagem não pode repetir o conteúdo do arquivo.
    let seed = decode_hex(text.trim()).context("o arquivo não contém uma chave privada válida")?;
    Ok(SigningKey::from_bytes(&seed))
}

fn sign(
    key: &SigningKey,
    version: Version,
    package: &Path,
    download_url: String,
    notes: Option<String>,
    out_dir: &Path,
) -> Result<Manifest> {
    let file = package
        .file_name()
        .and_then(|name| name.to_str())
        .context("nome de pacote inválido")?
        .to_owned();
    // O updater procura o asset por este nome, e o GitHub troca os demais
    // caracteres por pontos.
    ensure!(
        file.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "o nome do pacote só pode ter letras, números, '-', '_' e '.'"
    );
    ensure!(
        download_url.starts_with("https://")
            && download_url.rsplit_once('/').map(|(_, last)| last) == Some(file.as_str()),
        "--download-url precisa ser HTTPS e terminar com /{file}"
    );
    ensure!(
        fs::metadata(package)
            .with_context(|| format!("não foi possível ler {}", package.display()))?
            .len()
            <= MAX_PACKAGE,
        "o pacote passa do limite de 128 MiB do updater"
    );
    let manifest = Manifest {
        version,
        file,
        sha256: file_sha256(package)?,
        download_url,
        notes,
    };
    let mut bytes = serde_json::to_vec_pretty(&manifest)?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() <= MAX_MANIFEST,
        "o manifesto passa de 64 KiB; reduza --notes"
    );
    fs::create_dir_all(out_dir)?;
    fs::write(out_dir.join(MANIFEST_NAME), &bytes)?;
    fs::write(out_dir.join(SIGNATURE_NAME), key.sign(&bytes).to_bytes())?;
    Ok(manifest)
}

fn verify(pubkey: &str, manifest: &Path, sig: &Path, package: &Path) -> Result<Manifest> {
    let key = decode_hex(pubkey.trim())
        .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
        // A chave zerada do marcador é fraca e aceitaria assinaturas forjadas.
        .filter(|key| !key.is_weak())
        .context("chave pública inválida")?;
    let bytes = fs::read(manifest).context("não foi possível ler o manifesto")?;
    let signature = fs::read(sig).context("não foi possível ler a assinatura")?;
    Signature::from_slice(&signature)
        .and_then(|signature| key.verify_strict(&bytes, &signature))
        .ok()
        .context("a assinatura do manifesto é inválida")?;
    let manifest: Manifest = serde_json::from_slice(&bytes).context("manifesto inválido")?;
    ensure!(
        package.file_name().and_then(|name| name.to_str()) == Some(manifest.file.as_str()),
        "o manifesto é de outro arquivo: {}",
        manifest.file
    );
    ensure!(
        file_sha256(package)?.eq_ignore_ascii_case(&manifest.sha256),
        "o SHA-256 do pacote não corresponde ao manifesto"
    );
    Ok(manifest)
}

fn file_sha256(path: &Path) -> Result<String> {
    let data =
        fs::read(path).with_context(|| format!("não foi possível ler {}", path.display()))?;
    Ok(encode_hex(&Sha256::digest(&data)))
}

fn public_hex(key: &SigningKey) -> String {
    encode_hex(key.verifying_key().as_bytes())
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(hex: &str) -> Option<[u8; 32]> {
    // `from_str_radix` aceitaria sinais, como em "+f".
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = "Disgracord-Setup-v0.2.0.exe";

    struct Release {
        dir: tempfile::TempDir,
        pubkey: String,
    }

    impl Release {
        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn verify(&self) -> Result<Manifest> {
            verify(
                &self.pubkey,
                &self.path(MANIFEST_NAME),
                &self.path(SIGNATURE_NAME),
                &self.path(PACKAGE),
            )
        }

        fn error(&self) -> String {
            self.verify().unwrap_err().to_string()
        }
    }

    fn signed_release() -> Release {
        let dir = tempfile::tempdir().unwrap();
        let (key, package) = (dir.path().join("release.key"), dir.path().join(PACKAGE));
        fs::write(&package, b"conteudo do pacote").unwrap();
        let pubkey = keygen(&key).unwrap();
        sign(
            &read_key(&key).unwrap(),
            Version::new(0, 2, 0),
            &package,
            format!("https://github.com/dono/repo/releases/download/v0.2.0/{PACKAGE}"),
            Some("Notas com acentuação".into()),
            dir.path(),
        )
        .unwrap();
        Release { dir, pubkey }
    }

    #[test]
    fn keygen_sign_verify_roundtrip() {
        let release = signed_release();
        let manifest = release.verify().unwrap();
        assert_eq!(manifest.version, Version::new(0, 2, 0));
        assert_eq!(manifest.file, PACKAGE);
        assert_eq!(fs::read(release.path(SIGNATURE_NAME)).unwrap().len(), 64);
        // Campos que o updater exige.
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(release.path(MANIFEST_NAME)).unwrap()).unwrap();
        assert_eq!(json["version"], "0.2.0");
        assert_eq!(json["file"], PACKAGE);
        assert_eq!(json["sha256"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn tampered_signature_or_manifest_is_refused() {
        for name in [SIGNATURE_NAME, MANIFEST_NAME] {
            let release = signed_release();
            let mut bytes = fs::read(release.path(name)).unwrap();
            bytes[20] ^= 1;
            fs::write(release.path(name), bytes).unwrap();
            assert!(release.error().contains("assinatura"), "{name}");
        }
        let release = signed_release();
        fs::write(release.path(SIGNATURE_NAME), [0; 63]).unwrap();
        assert!(release.error().contains("assinatura"));
    }

    #[test]
    fn modified_package_is_refused() {
        let release = signed_release();
        fs::write(release.path(PACKAGE), b"conteudo do pacotE").unwrap();
        assert!(release.error().contains("SHA-256"));
    }

    #[test]
    fn other_and_placeholder_keys_are_refused() {
        let mut release = signed_release();
        release.pubkey = signed_release().pubkey;
        assert!(release.error().contains("assinatura"));
        release.pubkey = "0".repeat(64);
        assert!(release.error().contains("chave pública"));
    }

    #[test]
    fn keygen_never_overwrites_nor_writes_inside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("release.key");
        let public = keygen(&key).unwrap();
        assert!(keygen(&key).is_err());
        assert_eq!(public_hex(&read_key(&key).unwrap()), public);

        fs::create_dir_all(dir.path().join("repo/.git")).unwrap();
        fs::create_dir_all(dir.path().join("repo/keys")).unwrap();
        let inside = dir.path().join("repo/keys/release.key");
        assert!(keygen(&inside).is_err());
        assert!(!inside.exists());
    }

    #[test]
    fn download_url_must_be_https_and_match_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join(PACKAGE);
        fs::write(&package, b"x").unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        for url in [
            format!("http://exemplo.com/{PACKAGE}"),
            "https://exemplo.com/outro.exe".into(),
        ] {
            let version = Version::new(0, 2, 0);
            assert!(sign(&key, version, &package, url, None, dir.path()).is_err());
        }
        assert!(!dir.path().join(MANIFEST_NAME).exists());
    }

    #[test]
    fn malformed_hex_is_refused() {
        assert!(decode_hex(&"0a".repeat(32)).is_some());
        for bad in ["".into(), "0a".repeat(31), "+f".repeat(32), "é".repeat(32)] {
            assert!(decode_hex(&bad).is_none(), "{bad}");
        }
    }
}
