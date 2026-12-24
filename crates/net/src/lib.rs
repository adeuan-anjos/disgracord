//! Transporte de voz do Disgraçord: `str0m` em modo RTP ↔ Cloudflare Realtime SFU.
//!
//! - [`sfu_client`]: HTTP com o Worker (contas, publish/subscribe/renegotiate).
//! - [`signaling`]: WebSocket de presença, com reconexão independente da mídia.
//! - [`negotiation`]: fila serial de renegociação (lógica pura).
//! - [`rtp`]: relógio de envio Opus/DTX e classificação de recepção (lógica pura).
//! - [`screen`]: publicação e recepção do vídeo do compartilhamento de tela.
//! - [`rtc_session`]: uma sessão WebRTC (socket UDP + `str0m`).
//! - [`voice_client`]: junta tudo em uma chamada resistente a quedas.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Instant;

pub mod negotiation;
pub mod rtc_session;
pub mod rtp;
pub mod screen;
pub mod sfu_client;
pub mod signaling;
pub mod voice_client;

#[derive(Debug, thiserror::Error)]
pub enum LocalIpError {
    #[error("falha ao consultar a rota de saída: {0}")]
    Io(#[from] std::io::Error),
    #[error("o sistema devolveu {0}, que não serve como candidato ICE host")]
    Unusable(IpAddr),
}

/// Descobre o IP local usado na rota padrão de saída.
///
/// `connect` em UDP apenas fixa a rota no kernel; nenhum pacote é enviado.
pub fn discover_local_ip() -> Result<IpAddr, LocalIpError> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(SocketAddr::from(([1, 1, 1, 1], 443)))?;
    validate_host_ip(socket.local_addr()?.ip())
}

/// Rejeita endereços que o SFU nunca conseguiria alcançar como candidato host.
pub fn validate_host_ip(ip: IpAddr) -> Result<IpAddr, LocalIpError> {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return Err(LocalIpError::Unusable(ip));
    }
    Ok(ip)
}

/// Pacote Opus de 20 ms produzido pela engine de áudio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedAudioFrame {
    pub payload: Vec<u8>,
    /// Posição na linha do tempo da captura, em amostras de 48 kHz. A base é
    /// livre: a sessão a converte para a sua própria linha do tempo RTP.
    pub timestamp: u32,
    /// Atualização enviada durante silêncio.
    pub is_dtx: bool,
}

/// Pacote de voz recebido, já associado a quem falou.
#[derive(Clone, Debug)]
pub struct IncomingRtp {
    pub user_id: String,
    pub mid: String,
    pub seq: u16,
    pub timestamp: u32,
    pub payload: Arc<[u8]>,
    pub arrival: Instant,
}

/// Chamado na task de rede a cada pacote: não pode bloquear.
pub type IncomingSink = Arc<dyn Fn(IncomingRtp) + Send + Sync>;

/// Métricas acumuladas da chamada (sobrevivem a reconexões do SFU).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Total de pacotes RTP enviados (fala + DTX).
    pub tx_packets: u64,
    /// Subconjunto de `tx_packets` enviado como keepalive de silêncio.
    pub tx_dtx_packets: u64,
    /// Bytes de Opus enviados, sem cabeçalhos.
    pub tx_bytes: u64,
    pub rx_packets: u64,
    /// Pacotes recebidos por `mid` na sessão SFU atual.
    pub rx_by_mid: BTreeMap<String, u64>,
    pub ice_connected: bool,
    /// Renegociações SDP concluídas com sucesso.
    pub renegotiations: u64,
    pub ws_reconnects: u64,
    /// Sessões SFU recriadas após a primeira.
    pub sfu_reconnects: u64,
    /// Ocorrências de salto em `seq` (perda ou reordenação).
    pub seq_gaps: u64,
    /// Pacotes ainda faltando (um pacote atrasado desconta daqui).
    pub lost_packets: u64,
    pub late_packets: u64,
    /// Saltos de timestamp com `seq` contínua: silêncio do emissor, não perda.
    pub dtx_jumps: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_usable_local_ip() {
        let ip = discover_local_ip().expect("máquina de teste precisa de rota IPv4");
        assert!(!ip.is_unspecified());
        assert!(!ip.is_loopback());
    }

    #[test]
    fn rejects_unusable_host_candidates() {
        for ip in ["0.0.0.0", "127.0.0.1", "::", "::1"] {
            assert!(validate_host_ip(ip.parse().unwrap()).is_err(), "{ip}");
        }
        assert!(validate_host_ip("192.168.0.10".parse().unwrap()).is_ok());
    }
}
