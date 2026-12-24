//! Arquivos em `%LOCALAPPDATA%\Disgracord`: credencial, preferências e estado.

use std::io;
use std::path::{Path, PathBuf};

use disgracord_protocol::SelfProfile;
use disgracord_protocol::ipc::{UiState, UserSettings};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("a variável LOCALAPPDATA não está definida")]
    NoLocalAppData,
    #[error("falha ao acessar os dados locais: {0}")]
    Io(#[from] io::Error),
    #[error("a credencial salva não pôde ser lida; entre de novo")]
    Undecryptable,
    #[error("o Windows não conseguiu cifrar a credencial: {0}")]
    Encrypt(windows::core::Error),
    #[error("falha ao gerar o arquivo: {0}")]
    Serialize(String),
}

/// Pasta de dados. Nunca em `%APPDATA%`, que pode ser copiada pela rede.
#[derive(Clone, Debug)]
pub struct Storage {
    root: PathBuf,
}

/// Conta salva. Só existe em disco cifrada com DPAPI.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredentials {
    pub server_url: String,
    pub token: String,
    /// O último recebido, para a primeira tela não esperar a rede.
    pub profile: SelfProfile,
}

/// O que há em `credentials.dpapi`.
#[derive(PartialEq, Eq)]
pub enum SavedAccount {
    None,
    Current(StoredCredentials),
    /// De quando se entrava com convite. O token não vale mais; o endereço, sim.
    Outdated {
        server_url: String,
    },
}

/// Leitura e rascunho, atualizados com mais frequência que as preferências.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatState {
    pub ui: UiState,
    pub last_read_seq: i64,
}

impl Storage {
    /// `profile` separa os dados de instâncias de teste.
    pub fn open(profile: Option<&str>) -> Result<Self, StorageError> {
        let base = std::env::var_os("LOCALAPPDATA").ok_or(StorageError::NoLocalAppData)?;
        let folder = match profile {
            Some(profile) => format!("Disgracord-{profile}"),
            None => "Disgracord".to_owned(),
        };
        Self::at(Path::new(&base).join(folder))
    }

    pub fn at(root: PathBuf) -> Result<Self, StorageError> {
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn media_cache_dir(&self) -> PathBuf {
        self.root.join("media-cache")
    }

    /// Última versão cujo instalador foi executado.
    pub fn update_attempt(&self) -> Option<String> {
        std::fs::read_to_string(self.root.join("update-attempt")).ok()
    }

    pub fn save_update_attempt(&self, version: &str) -> io::Result<()> {
        write_atomic(&self.root.join("update-attempt"), version.as_bytes())
    }

    fn credentials_path(&self) -> PathBuf {
        self.root.join("credentials.dpapi")
    }

    pub fn load_credentials(&self) -> Result<SavedAccount, StorageError> {
        #[derive(Deserialize)]
        struct Outdated {
            server_url: String,
        }
        let encrypted = match std::fs::read(self.credentials_path()) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SavedAccount::None);
            }
            Err(error) => return Err(error.into()),
        };
        let json = unprotect(&encrypted).map_err(|_| StorageError::Undecryptable)?;
        if let Ok(account) = serde_json::from_slice(&json) {
            return Ok(SavedAccount::Current(account));
        }
        serde_json::from_slice(&json)
            .map(|Outdated { server_url }| SavedAccount::Outdated { server_url })
            .map_err(|_| StorageError::Undecryptable)
    }

    pub fn save_credentials(&self, credentials: &StoredCredentials) -> Result<(), StorageError> {
        let json = serde_json::to_vec(credentials)
            .map_err(|error| StorageError::Serialize(error.to_string()))?;
        let encrypted = protect(&json).map_err(StorageError::Encrypt)?;
        Ok(write_atomic(&self.credentials_path(), &encrypted)?)
    }

    pub fn delete_credentials(&self) -> Result<(), StorageError> {
        match std::fs::remove_file(self.credentials_path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    pub fn load_settings(&self) -> UserSettings {
        let mut settings: UserSettings =
            self.load("config.toml", |text| toml::from_str(text).map_err(drop));
        sanitize(&mut settings);
        settings
    }

    pub fn save_settings(&self, settings: &UserSettings) -> Result<(), StorageError> {
        let text = toml::to_string_pretty(settings)
            .map_err(|error| StorageError::Serialize(error.to_string()))?;
        Ok(write_atomic(
            &self.root.join("config.toml"),
            text.as_bytes(),
        )?)
    }

    pub fn load_chat_state(&self) -> ChatState {
        self.load("chat-state.json", |text| {
            serde_json::from_str(text).map_err(drop)
        })
    }

    pub fn save_chat_state(&self, state: &ChatState) -> Result<(), StorageError> {
        let json = serde_json::to_vec(state)
            .map_err(|error| StorageError::Serialize(error.to_string()))?;
        Ok(write_atomic(&self.root.join("chat-state.json"), &json)?)
    }

    /// Arquivo ausente vira o padrão; um ilegível é guardado como `.bak` para
    /// que a próxima gravação não apague o que a pessoa editou à mão.
    fn load<T: Default + DeserializeOwned>(
        &self,
        name: &str,
        parse: impl Fn(&str) -> Result<T, ()>,
    ) -> T {
        let path = self.root.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return T::default();
        };
        parse(&text).unwrap_or_else(|()| {
            tracing::warn!(name, "arquivo inválido; usando o padrão");
            let _ = std::fs::rename(&path, path.with_extension("bak"));
            T::default()
        })
    }
}

/// Traz valores editados à mão (ou vindos do IPC) para as faixas aceitas.
pub fn sanitize(settings: &mut UserSettings) {
    let defaults = UserSettings::default();
    let bounded = |value: f32, max: f32, default: f32| {
        if value.is_finite() {
            value.clamp(0.0, max)
        } else {
            default
        }
    };
    settings.input_gain = bounded(settings.input_gain, 2.0, defaults.input_gain);
    settings.vad_threshold = bounded(settings.vad_threshold, 1.0, defaults.vad_threshold);
    for volume in settings.user_volumes.values_mut() {
        *volume = bounded(*volume, 2.0, 1.0);
    }
}

/// Grava num temporário e renomeia: uma queda não deixa o arquivo pela metade.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    std::fs::write(&temporary, data)?;
    std::fs::rename(&temporary, path)
}

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    }
}

/// Cifra com a chave do usuário do Windows.
pub fn protect(data: &[u8]) -> windows::core::Result<Vec<u8>> {
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: a entrada só é lida; `take_blob` assume a posse da saída.
    unsafe {
        CryptProtectData(
            &blob(data),
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        Ok(take_blob(output))
    }
}

fn unprotect(data: &[u8]) -> windows::core::Result<Vec<u8>> {
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: a entrada só é lida; `take_blob` assume a posse da saída.
    unsafe {
        CryptUnprotectData(
            &blob(data),
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        Ok(take_blob(output))
    }
}

/// # Safety
/// `blob` deve ter sido preenchido pela DPAPI e não pode ser usado depois.
unsafe fn take_blob(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: a DPAPI devolve `cbData` bytes alocados com `LocalAlloc`. São
    // zerados antes de liberar porque podem conter o token em claro.
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(blob.pbData, blob.cbData as usize);
        let owned = bytes.to_vec();
        bytes.fill(0);
        LocalFree(Some(HLOCAL(blob.pbData.cast())));
        owned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use disgracord_protocol::Role;

    fn storage() -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::at(dir.path().join("dados")).unwrap();
        (dir, storage)
    }

    #[test]
    fn credentials_roundtrip_through_real_dpapi() {
        let (_dir, storage) = storage();
        assert!(storage.load_credentials().unwrap() == SavedAccount::None);
        let credentials = StoredCredentials {
            server_url: "https://voz.example".into(),
            token: "valor-sensivel".into(),
            profile: SelfProfile {
                user_id: "u_1".into(),
                display_name: "Ana Ação".into(),
                bio: String::new(),
                avatar_id: None,
                role: Role::Admin,
            },
        };
        storage.save_credentials(&credentials).unwrap();
        assert!(storage.load_credentials().unwrap() == SavedAccount::Current(credentials));

        // Nada legível em nenhum arquivo da pasta.
        for entry in std::fs::read_dir(storage.root()).unwrap() {
            let data = std::fs::read(entry.unwrap().path()).unwrap();
            for secret in ["valor-sensivel", "voz.example"] {
                assert!(!data.windows(secret.len()).any(|w| w == secret.as_bytes()));
            }
        }

        let path = storage.credentials_path();
        let mut tampered = std::fs::read(&path).unwrap();
        *tampered.last_mut().unwrap() ^= 1;
        std::fs::write(&path, tampered).unwrap();
        assert!(matches!(
            storage.load_credentials(),
            Err(StorageError::Undecryptable)
        ));
        storage.delete_credentials().unwrap();
        storage.delete_credentials().unwrap();
        assert!(storage.load_credentials().unwrap() == SavedAccount::None);
    }

    #[test]
    fn invite_era_credentials_only_give_the_server() {
        let (_dir, storage) = storage();
        let json = br#"{"server_url":"https://voz.example","user_id":"u_1","display_name":"Ana",
            "is_admin":true,"token":"antigo"}"#;
        std::fs::write(storage.credentials_path(), protect(json).unwrap()).unwrap();
        let server_url = "https://voz.example".to_owned();
        assert!(storage.load_credentials().unwrap() == SavedAccount::Outdated { server_url });
    }

    #[test]
    fn settings_roundtrip_and_are_sanitized() {
        let (_dir, storage) = storage();
        let mut settings = storage.load_settings();
        assert_eq!(settings, UserSettings::default());
        settings.input_device = Some("{0.0.1}.{abc}".into());
        settings.user_volumes.insert("u_1".into(), 1.5);
        settings.local_mutes.insert("u_2".into());
        settings.hotkeys.mute = Some("F9".into());
        storage.save_settings(&settings).unwrap();
        assert_eq!(storage.load_settings(), settings);

        let path = storage.root().join("config.toml");
        std::fs::write(&path, "input_gain = 99.0\nvad_threshold = nan\n").unwrap();
        let settings = storage.load_settings();
        assert_eq!((settings.input_gain, settings.vad_threshold), (2.0, 0.5));
        // Um arquivo de antes dos avisos os deixa ligados.
        assert!(settings.notifications_enabled);

        std::fs::write(&path, "isto não é toml").unwrap();
        assert_eq!(storage.load_settings(), UserSettings::default());
        assert!(storage.root().join("config.bak").exists());
    }
}
