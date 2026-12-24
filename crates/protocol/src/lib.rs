//! Contratos compartilhados entre servidor Cloudflare, daemon e UI.
//!
//! Todas as mensagens de WebSocket e IPC carregam versão explícita de protocolo
//! para evitar dessincronização entre cliente e servidor.

use serde::{Deserialize, Serialize};

mod chat;
pub mod ipc;
mod profile;
mod screen;
pub mod surface;

pub use chat::*;
pub use profile::*;
pub use screen::*;

/// Versão atual do protocolo cliente ↔ servidor.
pub const PROTOCOL_VERSION: u32 = 2;

/// Descrição de uma track publicada no Cloudflare Realtime SFU.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRef {
    pub user_id: String,
    pub display_name: String,
    pub session_id: String,
    pub track_name: String,
    pub muted: bool,
    pub deafened: bool,
}

/// Estado resumido de um participante na sala de voz.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantState {
    pub user_id: String,
    pub display_name: String,
    pub bio: String,
    pub avatar_id: Option<String>,
    pub role: Role,
    pub online: bool,
    pub in_voice: bool,
    pub muted: bool,
    pub deafened: bool,
    pub sfu_session_id: Option<String>,
    pub track_name: Option<String>,
    /// Compartilhamento de tela em andamento.
    #[serde(default)]
    pub screen: Option<ScreenShare>,
}

/// Payload SDP trocado com o backend (espelhando a API REST do Realtime SFU).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDescription {
    #[serde(rename = "type")]
    pub sdp_type: String,
    pub sdp: String,
}

/// Mensagens enviadas do cliente para o servidor via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientWsMessage {
    /// Identificação inicial após upgrade do WebSocket (versão + estado inicial).
    Hello {
        protocol_version: u32,
        client_version: String,
    },
    /// Atualiza estado de voz (mute/deafen) sem derrubar a sessão SFU.
    VoiceState { muted: bool, deafened: bool },
    /// Notifica que o cliente publicou sua track local no SFU e está pronto
    /// para ser puxado pelos demais participantes.
    VoicePublished {
        sfu_session_id: String,
        track_name: String,
        muted: bool,
        deafened: bool,
    },
    /// Sai da chamada de voz (mantendo a presença online no chat).
    VoiceLeave,
    /// Envia uma mensagem de texto; o servidor a devolve a todos na sala.
    ChatSend {
        body: String,
        reply_to: Option<String>,
        media_id: Option<String>,
    },
}

/// Mensagens enviadas do servidor para o cliente via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerWsMessage {
    /// Snapshot completo enviado logo após `Hello`.
    Welcome {
        protocol_version: u32,
        min_protocol_version: u32,
        self_user_id: String,
        self_display_name: String,
        participants: Vec<ParticipantState>,
    },
    /// Atualização completa da lista de participantes na sala.
    PresenceSnapshot {
        participants: Vec<ParticipantState>,
    },
    /// Um participante publicou (ou republicou após reconexão) sua track de voz.
    TrackPublished {
        track: TrackRef,
    },
    /// Um participante saiu da voz ou teve a sessão encerrada/revogada.
    TrackRemoved {
        user_id: String,
        session_id: String,
        track_name: String,
    },
    /// Erro de protocolo ou autorização (pode preceder fechamento do socket).
    Error {
        code: String,
        message: String,
    },
    ChatMessage {
        message: ChatMessage,
    },
    ChatMessageDeleted {
        id: String,
    },
    /// Pedidos de entrada pendentes. Só os administradores recebem.
    AccessRequests {
        count: u32,
    },
    /// Mensagem de um servidor mais novo, a ser ignorada.
    #[serde(other)]
    Unknown,
}

/// Requisição HTTP para criar sessão SFU + publicar track local.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublishTrackRequest {
    pub track_name: String,
    pub mid: String,
    pub offer: SessionDescription,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub deafened: bool,
}

/// Resposta HTTP de criação/publicação no SFU.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublishTrackResponse {
    pub session_id: String,
    pub track_name: String,
    pub answer: SessionDescription,
}

/// Requisição HTTP para inscrever em 1 ou mais tracks remotas na sessão ativa.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubscribeTracksRequest {
    pub session_id: String,
    pub tracks: Vec<RemoteTrackSpec>,
}

/// Identificador de uma track remota publicada por outro participante.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTrackSpec {
    pub publisher_session_id: String,
    pub track_name: String,
}

/// Resposta HTTP de inscrição em tracks remotas.
///
/// Conforme a API do Cloudflare Realtime SFU, ao adicionar tracks remotas o SFU
/// devolve uma oferta SDP (`requires_immediate_renegotiation = true`) que deve
/// ser respondida via `PUT /api/sfu/renegotiate`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubscribeTracksResponse {
    pub requires_immediate_renegotiation: bool,
    pub offer: Option<SessionDescription>,
    pub tracks: Vec<SubscribedTrackResult>,
}

/// Resultado individual por track (a API da Cloudflare pode retornar HTTP 200
/// com erro em uma track específica dentro do lote).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubscribedTrackResult {
    pub publisher_session_id: String,
    pub track_name: String,
    pub mid: Option<String>,
    pub error_code: Option<String>,
    pub error_description: Option<String>,
}

/// Requisição HTTP para concluir renegociação (`PUT /api/sfu/renegotiate`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RenegotiateRequest {
    pub session_id: String,
    pub answer: SessionDescription,
}

/// Requisição HTTP para fechar tracks específicas em uma sessão SFU.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloseTracksRequest {
    pub session_id: String,
    pub mids: Vec<String>,
    pub force: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_request_defaults_to_unmuted() {
        let mut value = serde_json::json!({
            "track_name": "voice",
            "mid": "0",
            "offer": { "type": "offer", "sdp": "v=0" },
        });
        let req: PublishTrackRequest = serde_json::from_value(value.clone()).unwrap();
        assert!(!req.muted && !req.deafened);

        value["muted"] = true.into();
        value["deafened"] = true.into();
        let req: PublishTrackRequest = serde_json::from_value(value).unwrap();
        assert!(req.muted && req.deafened);
    }

    #[test]
    fn participants_match_the_server_json() {
        // `screen` ainda não é lido aqui; campos a mais não podem derrubar a presença.
        let json = r#"{"user_id":"u_1","display_name":"Ana","bio":"","avatar_id":null,
            "role":"admin","online":true,"in_voice":false,"muted":false,"deafened":false,
            "sfu_session_id":null,"track_name":null,"screen":null}"#;
        let person: ParticipantState = serde_json::from_str(json).unwrap();
        assert_eq!((person.role, person.avatar_id), (Role::Admin, None));
    }

    #[test]
    fn roundtrip_client_and_server_ws_messages() {
        let hello = ClientWsMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_version: "0.1.0".into(),
        };
        let encoded = serde_json::to_string(&hello).unwrap();
        let decoded: ClientWsMessage = serde_json::from_str(&encoded).unwrap();
        match decoded {
            ClientWsMessage::Hello {
                protocol_version, ..
            } => assert_eq!(protocol_version, PROTOCOL_VERSION),
            other => panic!("unexpected variant: {other:?}"),
        }

        let removed = ServerWsMessage::TrackRemoved {
            user_id: "u1".into(),
            session_id: "s1".into(),
            track_name: "voice".into(),
        };
        let encoded = serde_json::to_string(&removed).unwrap();
        let decoded: ServerWsMessage = serde_json::from_str(&encoded).unwrap();
        match decoded {
            ServerWsMessage::TrackRemoved {
                user_id,
                session_id,
                track_name,
            } => {
                assert_eq!(user_id, "u1");
                assert_eq!(session_id, "s1");
                assert_eq!(track_name, "voice");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn chat_messages_match_the_server_json() {
        let json = r#"{"type":"chat_message","message":{"id":"m_1","seq":7,"user_id":"u_1",
            "display_name":"Ana","body":"oi","reply_to":null,"media_id":"abc","media_width":10,
            "media_height":20,"media_mime":"image/jpeg","created_at":1700000000000,
            "deleted_at":null}}"#;
        let Ok(ServerWsMessage::ChatMessage { mut message }) = serde_json::from_str(json) else {
            panic!("não decodificou")
        };
        assert_eq!((message.seq, message.media_height), (7, Some(20)));
        message.mark_deleted(5);
        assert_eq!((&*message.body, &message.media_id), ("", &None));

        let send = ClientWsMessage::ChatSend {
            body: "oi".into(),
            reply_to: None,
            media_id: None,
        };
        assert_eq!(
            serde_json::to_value(&send).unwrap(),
            serde_json::json!({"type": "chat_send", "body": "oi", "reply_to": null, "media_id": null})
        );
    }

    #[test]
    fn access_requests_match_the_server_json() {
        let message = serde_json::from_str(r#"{"type":"access_requests","count":2}"#).unwrap();
        assert!(matches!(
            message,
            ServerWsMessage::AccessRequests { count: 2 }
        ));

        let json = r#"{"requests":[
            {"email":"ana@example.com","name":"Ana","requested_at":1,"approved_at":null},
            {"email":"bia@example.com","name":"Bia","requested_at":2,"approved_at":3}]}"#;
        let AccessRequestsResponse { requests } = serde_json::from_str(json).unwrap();
        assert_eq!((&*requests[0].name, requests[0].approved_at), ("Ana", None));
        assert_eq!(requests[1].approved_at, Some(3));
    }

    #[test]
    fn unknown_server_messages_do_not_fail() {
        let message = serde_json::from_str(r#"{"type":"novidade","x":[1]}"#).unwrap();
        assert!(matches!(message, ServerWsMessage::Unknown));
    }
}
