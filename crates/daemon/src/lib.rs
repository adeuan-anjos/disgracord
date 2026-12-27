//! Motor headless do Disgraçord: voz, rede, credenciais, cache e atualização.
//!
//! O daemon é o único dono do estado. A interface conecta pelo Named Pipe
//! ([`ipc`]), recebe um snapshot e envia comandos; nada aqui desenha janelas
//! além do ícone da bandeja ([`tray`]) e dos avisos do Windows ([`notify`]).

pub mod app;
pub mod game_mode;
pub mod ipc;
pub mod login;
pub mod media;
pub mod notify;
pub mod screen;
pub mod security;
pub mod storage;
pub mod tray;
pub mod updater;
pub mod voice_bridge;
