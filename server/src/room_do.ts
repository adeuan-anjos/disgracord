import { DurableObject } from "cloudflare:workers";
import { randomBase64Url, sha256Hex } from "./crypto.ts";
import { closeSessionTracks } from "./sfu.ts";

export const PROTOCOL_VERSION = 1;
export const MIN_PROTOCOL_VERSION = 1;

/** Tempo de graça antes de expirar sessão de voz se o WebSocket cair (ex: deploy). */
const VOICE_GHOST_GRACE_MS = 45_000;

/** Intervalo mínimo entre backups de mensagens (ajustável pela var `BACKUP_INTERVAL_MS`). */
const DEFAULT_BACKUP_INTERVAL_MS = 6 * 60 * 60 * 1000;
/** Espera antes de tentar de novo um backup que falhou. */
const BACKUP_RETRY_MS = 15 * 60 * 1000;
const BACKUP_KEY = "backups/messages-latest.json.gz";
/** Mensagens lidas do SQLite por vez no backup (não carrega o histórico todo na memória). */
const BACKUP_PAGE_SIZE = 500;

/** Limite do texto de uma mensagem, em caracteres (code points). */
const MAX_MESSAGE_CHARS = 4_000;
/** Limite de um frame WebSocket recebido, em unidades UTF-16. */
const MAX_WS_MESSAGE_LENGTH = 64 * 1024;

export interface Env {
  ROOM_DO: DurableObjectNamespace<RoomDurableObject>;
  MEDIA_BUCKET: R2Bucket;
  SFU_APP_ID?: string;
  SFU_APP_SECRET?: string;
  BOOTSTRAP_SECRET?: string;
  /** Opcional: intervalo entre backups, em milissegundos. */
  BACKUP_INTERVAL_MS?: string;
}

export interface AuthUser {
  userId: string;
  displayName: string;
  isAdmin: boolean;
}

interface WsAttachment {
  userId: string;
  displayName: string;
  protocolVersion: number;
}

export interface ParticipantState {
  user_id: string;
  display_name: string;
  /** Tem WebSocket aberto ou sessão de voz. */
  online: boolean;
  in_voice: boolean;
  muted: boolean;
  deafened: boolean;
  sfu_session_id: string | null;
  track_name: string | null;
}

type UserRow = {
  user_id: string;
  display_name: string;
  is_admin: number;
  revoked_at: number | null;
};

type VoiceRow = {
  user_id: string;
  display_name: string;
  sfu_session_id: string;
  track_name: string;
  muted: number;
  deafened: number;
  disconnected_at: number | null;
};

type MessageRow = {
  id: string;
  seq: number;
  user_id: string;
  display_name: string;
  body: string;
  reply_to: string | null;
  media_id: string | null;
  media_width: number | null;
  media_height: number | null;
  media_mime: string | null;
  created_at: number;
  deleted_at: number | null;
};

/** Mensagem como exposta aos clientes: se deletada, `body` vem vazio e a mídia nula. */
export type ChatMessage = MessageRow;

export interface ChatInput {
  body?: unknown;
  reply_to?: unknown;
  media_id?: unknown;
}

export interface MediaUpload {
  mediaId: string;
  mime: string;
  sizeBytes: number;
  width: number;
  height: number;
}

export interface AdminUserInfo {
  user_id: string;
  display_name: string;
  is_admin: boolean;
  created_at: number;
  revoked_at: number | null;
  in_voice: boolean;
}

/** Sessão já removida do banco; o chamador deve fechar todos os `mids` no SFU. */
export interface ClosedVoiceSession {
  sfuSessionId: string;
  mid: string | null;
  /** `mid` publicado + `mid`s inscritos. */
  mids: string[];
}

export interface SubscribedTrack {
  mid: string;
  publisherSessionId: string;
  trackName: string;
}

type ClientWsMessage =
  | { type: "hello"; protocol_version: number; client_version: string }
  | { type: "voice_state"; muted: boolean; deafened: boolean }
  | {
      type: "voice_published";
      sfu_session_id: string;
      track_name: string;
      muted: boolean;
      deafened: boolean;
    }
  | { type: "voice_leave" }
  | ({ type: "chat_send" } & ChatInput);

function toPublicMessage(row: MessageRow): ChatMessage {
  if (row.deleted_at === null) return row;
  return {
    ...row,
    body: "",
    media_id: null,
    media_width: null,
    media_height: null,
    media_mime: null,
  };
}

/**
 * Durable Object único do squad (1 sala de voz + 1 canal de texto no MVP).
 *
 * Regras críticas:
 * - Todo estado durável vive no SQLite ou em `ws.serializeAttachment` (sobrevive à hibernação).
 * - Zero `setInterval` (usa `setWebSocketAutoResponse` para ping/pong).
 * - Um único `alarm()` compartilhado: sessões fantasma, convites expirados e backup no R2.
 * - Queda de WebSocket (ex: deploy do Worker) NÃO derruba a sessão de voz de imediato.
 */
export class RoomDurableObject extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
    ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS kv_meta (
          key TEXT PRIMARY KEY,
          value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS users (
          user_id TEXT PRIMARY KEY,
          display_name TEXT NOT NULL,
          token_hash TEXT NOT NULL UNIQUE,
          is_admin INTEGER NOT NULL DEFAULT 0,
          created_at INTEGER NOT NULL,
          revoked_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS invites (
          code_hash TEXT PRIMARY KEY,
          created_by TEXT NOT NULL,
          expires_at INTEGER NOT NULL,
          used_by TEXT,
          used_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS voice_sessions (
          user_id TEXT PRIMARY KEY,
          sfu_session_id TEXT NOT NULL,
          track_name TEXT NOT NULL,
          mid TEXT,
          muted INTEGER NOT NULL DEFAULT 0,
          deafened INTEGER NOT NULL DEFAULT 0,
          updated_at INTEGER NOT NULL,
          disconnected_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS voice_subscriptions (
          user_id TEXT NOT NULL,
          sfu_session_id TEXT NOT NULL,
          mid TEXT NOT NULL,
          publisher_session_id TEXT NOT NULL,
          track_name TEXT NOT NULL,
          PRIMARY KEY (user_id, sfu_session_id, mid)
        );

        CREATE TABLE IF NOT EXISTS messages (
          id TEXT PRIMARY KEY,
          seq INTEGER NOT NULL UNIQUE,
          user_id TEXT NOT NULL,
          display_name TEXT NOT NULL,
          body TEXT NOT NULL,
          reply_to TEXT,
          media_id TEXT,
          media_width INTEGER,
          media_height INTEGER,
          media_mime TEXT,
          created_at INTEGER NOT NULL,
          deleted_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_messages_seq ON messages(seq DESC);

        CREATE TABLE IF NOT EXISTS media_uploads (
          media_id TEXT PRIMARY KEY,
          user_id TEXT NOT NULL,
          mime TEXT NOT NULL,
          size_bytes INTEGER NOT NULL,
          width INTEGER NOT NULL,
          height INTEGER NOT NULL,
          created_at INTEGER NOT NULL
        );
      `);

      // Migração: bancos criados antes da coluna `mid` existir.
      const voiceColumns = this.ctx.storage.sql
        .exec<{ name: string }>("PRAGMA table_info(voice_sessions)")
        .toArray();
      if (!voiceColumns.some((column) => column.name === "mid")) {
        this.ctx.storage.sql.exec("ALTER TABLE voice_sessions ADD COLUMN mid TEXT");
      }
    });
  }

  /** Cria o primeiro admin uma única vez (protegido pelo Worker via BOOTSTRAP_SECRET). */
  async bootstrapAdmin(displayName: string): Promise<{ user_id: string; token: string } | { error: string }> {
    // Hash calculado antes da checagem: sem `await` entre SELECT e INSERT, duas
    // requisições concorrentes não conseguem passar juntas pela verificação.
    const userId = `u_${randomBase64Url(9)}`;
    const token = randomBase64Url(32);
    const tokenHash = await sha256Hex(token);

    const existing = this.ctx.storage.sql
      .exec<{ value: string }>("SELECT value FROM kv_meta WHERE key = 'bootstrapped'")
      .toArray();
    if (existing.length > 0) {
      return { error: "already_bootstrapped" };
    }

    const now = Date.now();

    this.ctx.storage.sql.exec(
      "INSERT INTO users (user_id, display_name, token_hash, is_admin, created_at) VALUES (?, ?, ?, 1, ?)",
      userId,
      displayName,
      tokenHash,
      now,
    );
    this.ctx.storage.sql.exec(
      "INSERT INTO kv_meta (key, value) VALUES ('bootstrapped', ?)",
      String(now),
    );

    return { user_id: userId, token };
  }

  async authenticateByHash(tokenHash: string): Promise<AuthUser | null> {
    const rows = this.ctx.storage.sql
      .exec<UserRow>(
        "SELECT user_id, display_name, is_admin, revoked_at FROM users WHERE token_hash = ?",
        tokenHash,
      )
      .toArray();
    const row = rows[0];
    if (!row || row.revoked_at !== null) {
      return null;
    }
    return {
      userId: row.user_id,
      displayName: row.display_name,
      isAdmin: row.is_admin === 1,
    };
  }

  async createInvite(adminUserId: string, ttlSeconds: number): Promise<{ code: string; expires_at: number }> {
    const code = randomBase64Url(18);
    const codeHash = await sha256Hex(code);
    const expiresAt = Date.now() + ttlSeconds * 1000;

    this.ctx.storage.sql.exec(
      "INSERT INTO invites (code_hash, created_by, expires_at) VALUES (?, ?, ?)",
      codeHash,
      adminUserId,
      expiresAt,
    );
    await this.syncAlarm();

    return { code, expires_at: expiresAt };
  }

  async redeemInvite(
    codeHash: string,
    displayName: string,
  ): Promise<{ user_id: string; token: string } | { error: string }> {
    // Hash calculado antes da checagem: sem `await` entre SELECT e INSERT, duas
    // requisições concorrentes não conseguem passar juntas pela verificação.
    const userId = `u_${randomBase64Url(9)}`;
    const token = randomBase64Url(32);
    const tokenHash = await sha256Hex(token);
    const now = Date.now();
    const rows = this.ctx.storage.sql
      .exec<{ code_hash: string; expires_at: number; used_at: number | null }>(
        "SELECT code_hash, expires_at, used_at FROM invites WHERE code_hash = ?",
        codeHash,
      )
      .toArray();
    const invite = rows[0];
    if (!invite) return { error: "invalid_invite" };
    if (invite.used_at !== null) return { error: "invite_already_used" };
    if (invite.expires_at < now) return { error: "invite_expired" };

    this.ctx.storage.sql.exec(
      "INSERT INTO users (user_id, display_name, token_hash, is_admin, created_at) VALUES (?, ?, ?, 0, ?)",
      userId,
      displayName,
      tokenHash,
      now,
    );
    this.ctx.storage.sql.exec(
      "UPDATE invites SET used_by = ?, used_at = ? WHERE code_hash = ?",
      userId,
      now,
      codeHash,
    );

    return { user_id: userId, token };
  }

  /** Retorna o usuário se ele existe e não foi revogado. */
  private activeUser(userId: string): UserRow | null {
    return (
      this.ctx.storage.sql
        .exec<UserRow>(
          "SELECT user_id, display_name, is_admin, revoked_at FROM users WHERE user_id = ? AND revoked_at IS NULL",
          userId,
        )
        .toArray()[0] ?? null
    );
  }

  /** Lista todos os usuários para o admin (nunca inclui `token_hash`). */
  async listUsers(): Promise<AdminUserInfo[]> {
    return this.ctx.storage.sql
      .exec<{
        user_id: string;
        display_name: string;
        is_admin: number;
        created_at: number;
        revoked_at: number | null;
        in_voice: number;
      }>(
        `SELECT u.user_id, u.display_name, u.is_admin, u.created_at, u.revoked_at,
                v.user_id IS NOT NULL AS in_voice
         FROM users u
         LEFT JOIN voice_sessions v ON v.user_id = u.user_id
         ORDER BY u.created_at, u.user_id`,
      )
      .toArray()
      .map((row) => ({ ...row, is_admin: row.is_admin === 1, in_voice: row.in_voice === 1 }));
  }

  async revokeUser(
    targetUserId: string,
  ): Promise<{ revoked: boolean; sfuSessionId: string | null; mid: string | null; mids: string[] }> {
    const now = Date.now();
    this.ctx.storage.sql.exec(
      "UPDATE users SET revoked_at = ? WHERE user_id = ? AND revoked_at IS NULL",
      now,
      targetUserId,
    );

    const voice = this.takeVoiceSession(targetUserId);

    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as WsAttachment | null;
      if (att?.userId === targetUserId) {
        try {
          ws.send(JSON.stringify({ type: "error", code: "revoked", message: "Acesso revogado." }));
        } catch {
          // ignora erro ao enviar antes de fechar
        }
        ws.close(4003, "revoked");
      }
    }

    this.broadcastPresence();
    return {
      revoked: true,
      sfuSessionId: voice?.sfuSessionId ?? null,
      mid: voice?.mid ?? null,
      mids: voice?.mids ?? [],
    };
  }

  /**
   * Remove do banco a sessão de voz do usuário e suas inscrições, avisa a sala e
   * devolve todos os `mid`s que ainda precisam ser fechados no SFU.
   */
  private takeVoiceSession(userId: string): ClosedVoiceSession | null {
    const session = this.ctx.storage.sql
      .exec<{ sfu_session_id: string; track_name: string; mid: string | null }>(
        "SELECT sfu_session_id, track_name, mid FROM voice_sessions WHERE user_id = ?",
        userId,
      )
      .toArray()[0];
    if (!session) return null;

    const mids = new Set(
      this.ctx.storage.sql
        .exec<{ mid: string }>(
          "SELECT mid FROM voice_subscriptions WHERE user_id = ? AND sfu_session_id = ?",
          userId,
          session.sfu_session_id,
        )
        .toArray()
        .map((row) => row.mid),
    );
    if (session.mid !== null) mids.add(session.mid);

    this.ctx.storage.sql.exec("DELETE FROM voice_subscriptions WHERE user_id = ?", userId);
    this.ctx.storage.sql.exec("DELETE FROM voice_sessions WHERE user_id = ?", userId);
    this.broadcast({
      type: "track_removed",
      user_id: userId,
      session_id: session.sfu_session_id,
      track_name: session.track_name,
    });

    return { sfuSessionId: session.sfu_session_id, mid: session.mid, mids: [...mids] };
  }

  /** Verifica se a `sfuSessionId` pertence ao usuário e se ele não foi revogado. */
  async ownsSfuSession(userId: string, sfuSessionId: string): Promise<boolean> {
    const rows = this.ctx.storage.sql
      .exec<{ user_id: string }>(
        `SELECT v.user_id FROM voice_sessions v
         JOIN users u ON u.user_id = v.user_id
         WHERE v.user_id = ? AND v.sfu_session_id = ? AND u.revoked_at IS NULL`,
        userId,
        sfuSessionId,
      )
      .toArray();
    return rows.length > 0;
  }

  /**
   * Registra os `mid`s inscritos para que possam ser fechados com a sessão.
   * Retorna `false` se, durante a chamada ao SFU, o usuário foi revogado ou a sessão
   * foi substituída: o chamador deve então fechar esses `mid`s.
   */
  async recordSubscriptions(
    userId: string,
    sfuSessionId: string,
    tracks: SubscribedTrack[],
  ): Promise<boolean> {
    // `ownsSfuSession` não faz I/O assíncrono: nenhuma revogação entra antes dos INSERTs.
    if (!(await this.ownsSfuSession(userId, sfuSessionId))) return false;
    for (const track of tracks) {
      this.ctx.storage.sql.exec(
        `INSERT OR REPLACE INTO voice_subscriptions
           (user_id, sfu_session_id, mid, publisher_session_id, track_name)
         VALUES (?, ?, ?, ?, ?)`,
        userId,
        sfuSessionId,
        track.mid,
        track.publisherSessionId,
        track.trackName,
      );
    }
    return true;
  }

  async removeSubscriptions(userId: string, sfuSessionId: string, mids: string[]): Promise<void> {
    for (const mid of mids) {
      this.ctx.storage.sql.exec(
        "DELETE FROM voice_subscriptions WHERE user_id = ? AND sfu_session_id = ? AND mid = ?",
        userId,
        sfuSessionId,
        mid,
      );
    }
  }

  /**
   * Registra ou substitui a sessão SFU ativa de um usuário (ex: após reconexão).
   * Com `mid` nulo (evento WS `voice_published`), mantém o `mid` já salvo da mesma sessão.
   * Recusa (`accepted: false`) se o usuário foi revogado, mesmo que a requisição tenha
   * sido autenticada antes. `replaced` é a sessão substituída, a fechar no SFU.
   */
  async registerVoiceSession(
    userId: string,
    displayName: string,
    sfuSessionId: string,
    trackName: string,
    mid: string | null,
    muted: boolean,
    deafened: boolean,
  ): Promise<{ accepted: boolean; replaced: ClosedVoiceSession | null }> {
    if (!this.activeUser(userId)) return { accepted: false, replaced: null };

    const prev = this.ctx.storage.sql
      .exec<{ sfu_session_id: string; track_name: string }>(
        "SELECT sfu_session_id, track_name FROM voice_sessions WHERE user_id = ?",
        userId,
      )
      .toArray()[0];

    let replaced: ClosedVoiceSession | null = null;
    if (prev && prev.sfu_session_id !== sfuSessionId) {
      replaced = this.takeVoiceSession(userId);
    } else if (prev && prev.track_name !== trackName) {
      this.broadcast({
        type: "track_removed",
        user_id: userId,
        session_id: prev.sfu_session_id,
        track_name: prev.track_name,
      });
    }

    this.ctx.storage.sql.exec(
      `INSERT INTO voice_sessions (user_id, sfu_session_id, track_name, mid, muted, deafened, updated_at, disconnected_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, NULL)
       ON CONFLICT(user_id) DO UPDATE SET
         mid = CASE
           WHEN excluded.mid IS NULL AND voice_sessions.sfu_session_id = excluded.sfu_session_id
             THEN voice_sessions.mid
           ELSE excluded.mid
         END,
         sfu_session_id = excluded.sfu_session_id,
         track_name = excluded.track_name,
         muted = excluded.muted,
         deafened = excluded.deafened,
         updated_at = excluded.updated_at,
         disconnected_at = NULL`,
      userId,
      sfuSessionId,
      trackName,
      mid,
      muted ? 1 : 0,
      deafened ? 1 : 0,
      Date.now(),
    );

    this.broadcast({
      type: "track_published",
      track: {
        user_id: userId,
        display_name: displayName,
        session_id: sfuSessionId,
        track_name: trackName,
        muted,
        deafened,
      },
    });
    this.broadcastPresence();

    return { accepted: true, replaced };
  }

  async clearVoiceSession(userId: string): Promise<void> {
    const closed = this.takeVoiceSession(userId);
    if (!closed) return;
    this.broadcastPresence();
    await closeSessionTracks(this.env, closed.sfuSessionId, closed.mids, "leave");
  }

  /**
   * Página do histórico, da mensagem mais antiga para a mais nova. `next_before_seq`
   * é o cursor da página anterior (mais antiga) ou `null` se não houver mais.
   */
  async listMessages(
    beforeSeq: number | null,
    limit: number,
  ): Promise<{ messages: ChatMessage[]; has_more: boolean; next_before_seq: number | null }> {
    const rows = this.ctx.storage.sql
      .exec<MessageRow>(
        "SELECT * FROM messages WHERE seq < ? ORDER BY seq DESC LIMIT ?",
        beforeSeq ?? Number.MAX_SAFE_INTEGER,
        limit + 1,
      )
      .toArray();
    const hasMore = rows.length > limit;
    const messages = rows.slice(0, limit).reverse().map(toPublicMessage);
    return {
      messages,
      has_more: hasMore,
      next_before_seq: hasMore ? (messages[0]?.seq ?? null) : null,
    };
  }

  /** Valida, grava e transmite uma mensagem (usado por HTTP e por WebSocket). */
  async postMessage(
    userId: string,
    input: ChatInput,
  ): Promise<{ message: ChatMessage } | { error: string }> {
    const body = input.body ?? "";
    const replyTo = input.reply_to ?? null;
    const mediaId = input.media_id ?? null;
    if (typeof body !== "string") return { error: "invalid_body" };
    if (replyTo !== null && typeof replyTo !== "string") return { error: "invalid_reply_to" };
    if (mediaId !== null && typeof mediaId !== "string") return { error: "invalid_media" };
    if (body.trim() === "" && mediaId === null) return { error: "empty_message" };
    if ([...body].length > MAX_MESSAGE_CHARS) return { error: "message_too_long" };

    // Daqui até o INSERT não há `await`: revogação, mídia e `seq` são vistos de forma atômica.
    const user = this.activeUser(userId);
    if (!user) return { error: "unauthorized" };

    const sql = this.ctx.storage.sql;
    if (
      replyTo !== null &&
      sql.exec("SELECT 1 FROM messages WHERE id = ?", replyTo).toArray().length === 0
    ) {
      return { error: "invalid_reply_to" };
    }

    let media: { mime: string; width: number; height: number } | null = null;
    if (mediaId !== null) {
      media =
        sql
          .exec<{ mime: string; width: number; height: number }>(
            "SELECT mime, width, height FROM media_uploads WHERE media_id = ? AND user_id = ?",
            mediaId,
            userId,
          )
          .toArray()[0] ?? null;
      if (!media) return { error: "invalid_media" };
    }

    // Mensagens nunca são apagadas fisicamente, então MAX(seq) + 1 não reutiliza valores.
    const seq = sql
      .exec<{ next: number }>("SELECT COALESCE(MAX(seq), 0) + 1 AS next FROM messages")
      .one().next;
    const message: ChatMessage = {
      id: `m_${randomBase64Url(12)}`,
      seq,
      user_id: userId,
      display_name: user.display_name,
      body,
      reply_to: replyTo,
      media_id: mediaId,
      media_width: media?.width ?? null,
      media_height: media?.height ?? null,
      media_mime: media?.mime ?? null,
      created_at: Date.now(),
      deleted_at: null,
    };
    sql.exec(
      `INSERT INTO messages (id, seq, user_id, display_name, body, reply_to, media_id,
                             media_width, media_height, media_mime, created_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      message.id,
      message.seq,
      message.user_id,
      message.display_name,
      message.body,
      message.reply_to,
      message.media_id,
      message.media_width,
      message.media_height,
      message.media_mime,
      message.created_at,
    );

    this.broadcast({ type: "chat_message", message });
    await this.syncAlarm();
    return { message };
  }

  /** Soft delete pelo autor ou por um admin. Repetir a operação é inofensivo. */
  async deleteMessage(userId: string, messageId: string): Promise<{ ok: true } | { error: string }> {
    const user = this.activeUser(userId);
    if (!user) return { error: "unauthorized" };

    const sql = this.ctx.storage.sql;
    const row = sql
      .exec<{ user_id: string; media_id: string | null; deleted_at: number | null }>(
        "SELECT user_id, media_id, deleted_at FROM messages WHERE id = ?",
        messageId,
      )
      .toArray()[0];
    if (!row) return { error: "message_not_found" };
    if (row.user_id !== userId && user.is_admin !== 1) return { error: "forbidden" };
    if (row.deleted_at !== null) return { ok: true };

    sql.exec("UPDATE messages SET deleted_at = ? WHERE id = ?", Date.now(), messageId);

    // A mesma mídia pode estar em outra mensagem ainda visível do autor.
    const mediaUnused =
      row.media_id !== null &&
      sql
        .exec("SELECT 1 FROM messages WHERE media_id = ? AND deleted_at IS NULL LIMIT 1", row.media_id)
        .toArray().length === 0;
    if (mediaUnused) {
      // Antes do R2: nenhuma mensagem nova pode referenciar a mídia que está sendo apagada.
      sql.exec("DELETE FROM media_uploads WHERE media_id = ?", row.media_id);
    }

    this.broadcast({ type: "chat_message_deleted", id: messageId });
    await this.syncAlarm();

    if (mediaUnused) {
      try {
        await this.env.MEDIA_BUCKET.delete(`media/${row.media_id}`);
      } catch {
        console.error(JSON.stringify({ event: "media_delete_failed" }));
      }
    }
    return { ok: true };
  }

  /** Registra uma mídia já gravada no R2. `false` se o usuário foi revogado durante o upload. */
  async registerMedia(userId: string, media: MediaUpload): Promise<boolean> {
    if (!this.activeUser(userId)) return false;
    this.ctx.storage.sql.exec(
      `INSERT INTO media_uploads (media_id, user_id, mime, size_bytes, width, height, created_at)
       VALUES (?, ?, ?, ?, ?, ?, ?)`,
      media.mediaId,
      userId,
      media.mime,
      media.sizeBytes,
      media.width,
      media.height,
      Date.now(),
    );
    return true;
  }

  /** Upgrade WebSocket com Hibernation API (headers validados no Worker). */
  override async fetch(request: Request): Promise<Response> {
    if (request.headers.get("Upgrade") !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426 });
    }

    const userId = request.headers.get("X-Disgracord-User-Id");
    const encodedName = request.headers.get("X-Disgracord-Display-Name");
    const displayName = encodedName ? decodeURIComponent(encodedName) : null;
    if (!userId || !displayName) {
      return new Response("Missing authenticated user headers", { status: 401 });
    }
    // O usuário pode ter sido revogado entre a autenticação no Worker e este ponto.
    if (!this.activeUser(userId)) {
      return Response.json({ error: "unauthorized" }, { status: 401 });
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair) as [WebSocket, WebSocket];

    this.ctx.acceptWebSocket(server);
    const attachment: WsAttachment = {
      userId,
      displayName,
      protocolVersion: PROTOCOL_VERSION,
    };
    server.serializeAttachment(attachment);

    // Se o usuário reconectou após queda de WS (ex: deploy), limpa o marcador de desconexão.
    this.ctx.storage.sql.exec(
      "UPDATE voice_sessions SET disconnected_at = NULL WHERE user_id = ?",
      userId,
    );

    this.broadcastPresence();
    return new Response(null, { status: 101, webSocket: client });
  }

  override async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const att = ws.deserializeAttachment() as WsAttachment | null;
    if (!att) {
      ws.close(1008, "missing_attachment");
      return;
    }

    if (typeof message !== "string") {
      return;
    }

    if (message.length > MAX_WS_MESSAGE_LENGTH) {
      ws.send(
        JSON.stringify({ type: "error", code: "message_too_large", message: "Mensagem grande demais." }),
      );
      return;
    }

    let parsed: ClientWsMessage | null;
    try {
      parsed = JSON.parse(message) as ClientWsMessage | null;
    } catch {
      ws.send(JSON.stringify({ type: "error", code: "bad_json", message: "JSON inválido." }));
      return;
    }

    switch (parsed?.type) {
      case "hello": {
        if (parsed.protocol_version < MIN_PROTOCOL_VERSION) {
          ws.send(
            JSON.stringify({
              type: "error",
              code: "protocol_outdated",
              message: `Versão mínima exigida: ${MIN_PROTOCOL_VERSION}. Atualize o Disgraçord.`,
            }),
          );
          ws.close(4000, "protocol_outdated");
          return;
        }
        ws.serializeAttachment({ ...att, protocolVersion: parsed.protocol_version });
        ws.send(
          JSON.stringify({
            type: "welcome",
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            self_user_id: att.userId,
            self_display_name: att.displayName,
            participants: this.buildParticipants(),
          }),
        );
        break;
      }

      case "voice_state": {
        this.ctx.storage.sql.exec(
          "UPDATE voice_sessions SET muted = ?, deafened = ?, updated_at = ? WHERE user_id = ?",
          parsed.muted ? 1 : 0,
          parsed.deafened ? 1 : 0,
          Date.now(),
          att.userId,
        );
        this.broadcastPresence();
        break;
      }

      case "voice_published": {
        // `sfu_session_id` é visível a toda a sala. Só aceita sessões já registradas
        // para este usuário por `POST /api/sfu/publish`; senão daria para assumir a
        // sessão de outra pessoa e passar por `ownsSfuSession`.
        if (!(await this.ownsSfuSession(att.userId, parsed.sfu_session_id))) {
          ws.send(
            JSON.stringify({
              type: "error",
              code: "session_not_owned",
              message: "Sessão de voz desconhecida. Publique novamente.",
            }),
          );
          return;
        }
        await this.registerVoiceSession(
          att.userId,
          att.displayName,
          parsed.sfu_session_id,
          parsed.track_name,
          null,
          parsed.muted,
          parsed.deafened,
        );
        break;
      }

      case "voice_leave": {
        await this.clearVoiceSession(att.userId);
        break;
      }

      case "chat_send": {
        const result = await this.postMessage(att.userId, parsed);
        if ("error" in result) {
          ws.send(
            JSON.stringify({
              type: "error",
              code: result.error,
              message: "Não foi possível enviar a mensagem.",
            }),
          );
        }
        break;
      }
    }
  }

  override async webSocketClose(ws: WebSocket): Promise<void> {
    await this.handleSocketGone(ws);
  }

  override async webSocketError(ws: WebSocket): Promise<void> {
    await this.handleSocketGone(ws);
  }

  private async handleSocketGone(ws: WebSocket): Promise<void> {
    const att = ws.deserializeAttachment() as WsAttachment | null;
    if (!att) return;

    // Verifica se o mesmo usuário ainda tem outro WS ativo.
    const stillConnected = this.ctx.getWebSockets().some((other) => {
      if (other === ws) return false;
      const otherAtt = other.deserializeAttachment() as WsAttachment | null;
      return otherAtt?.userId === att.userId;
    });

    if (!stillConnected) {
      // Não derruba a voz na hora (resiste a deploys do Worker). Agenda limpeza após grace period.
      const now = Date.now();
      this.ctx.storage.sql.exec(
        "UPDATE voice_sessions SET disconnected_at = ? WHERE user_id = ? AND disconnected_at IS NULL",
        now,
        att.userId,
      );
      await this.syncAlarm();
    }

    this.broadcastPresence(ws);
  }

  /** Alarm único compartilhado: sessões fantasma, convites vencidos e backup do chat. */
  override async alarm(): Promise<void> {
    const now = Date.now();

    const ghosts = this.ctx.storage.sql
      .exec<{ user_id: string }>(
        "SELECT user_id FROM voice_sessions WHERE disconnected_at IS NOT NULL AND disconnected_at <= ?",
        now - VOICE_GHOST_GRACE_MS,
      )
      .toArray()
      .map((row) => this.takeVoiceSession(row.user_id))
      .filter((session) => session !== null);

    // Limpa convites expirados e não usados.
    this.ctx.storage.sql.exec(
      "DELETE FROM invites WHERE used_at IS NULL AND expires_at <= ?",
      now,
    );

    if (ghosts.length > 0) {
      this.broadcastPresence();
    }

    const backupAt = this.nextBackupAt();
    if (backupAt !== null && backupAt <= now) {
      // Se o backup falhar ou o DO reiniciar no meio, só tenta de novo depois da espera.
      this.setMeta("backup_retry_at", now + BACKUP_RETRY_MS);
    }

    // Antes de qualquer I/O externo: SFU e R2 lentos não podem atrasar o próximo alarm.
    await this.syncAlarm();

    await Promise.all([
      ...ghosts.map((g) => closeSessionTracks(this.env, g.sfuSessionId, g.mids, "ghost")),
      backupAt !== null && backupAt <= now ? this.backupMessages(now) : null,
    ]);
  }

  /** Exporta o histórico compactado para o R2. Nunca lança: a falha fica para a próxima tentativa. */
  private async backupMessages(now: number): Promise<void> {
    try {
      const lastSeq =
        this.ctx.storage.sql
          .exec<{ seq: number | null }>("SELECT MAX(seq) AS seq FROM messages")
          .one().seq ?? 0;

      const gzip = new CompressionStream("gzip");
      const [data] = await Promise.all([
        new Response(gzip.readable).arrayBuffer(),
        this.writeBackup(gzip.writable, now, lastSeq),
      ]);
      await this.env.MEDIA_BUCKET.put(BACKUP_KEY, data, {
        httpMetadata: { contentType: "application/gzip" },
      });

      this.setMeta("last_backed_up_seq", lastSeq);
      this.setMeta("last_backup_at", now);
      this.ctx.storage.sql.exec("DELETE FROM kv_meta WHERE key = 'backup_retry_at'");
      await this.syncAlarm();
    } catch (err) {
      const name = err instanceof Error ? err.name : "unknown";
      console.error(JSON.stringify({ event: "backup_failed", name }));
    }
  }

  private async writeBackup(
    writable: WritableStream<BufferSource>,
    now: number,
    lastSeq: number,
  ): Promise<void> {
    const encoder = new TextEncoder();
    const writer = writable.getWriter();
    await writer.write(
      encoder.encode(`{"version":1,"exported_at":${now},"last_seq":${lastSeq},"messages":[`),
    );
    let cursor = 0;
    while (cursor < lastSeq) {
      const rows = this.ctx.storage.sql
        .exec<MessageRow>(
          "SELECT * FROM messages WHERE seq > ? AND seq <= ? ORDER BY seq LIMIT ?",
          cursor,
          lastSeq,
          BACKUP_PAGE_SIZE,
        )
        .toArray();
      const last = rows.at(-1);
      if (!last) break;
      const chunk = rows.map((row) => JSON.stringify(toPublicMessage(row))).join(",");
      await writer.write(encoder.encode(cursor === 0 ? chunk : `,${chunk}`));
      cursor = last.seq;
    }
    await writer.write(encoder.encode("]}"));
    await writer.close();
  }

  /** Quando o próximo backup deve rodar, ou `null` se nada mudou desde o último. */
  private nextBackupAt(): number | null {
    const lastBackupAt = this.getMeta("last_backup_at") ?? 0;
    // Deleções também contam: o conteúdo apagado precisa sair do backup.
    const changed = this.ctx.storage.sql
      .exec(
        "SELECT 1 FROM messages WHERE seq > ? OR deleted_at >= ? LIMIT 1",
        this.getMeta("last_backed_up_seq") ?? 0,
        lastBackupAt,
      )
      .toArray();
    if (changed.length === 0) return null;

    const configured = Number(this.env.BACKUP_INTERVAL_MS);
    const interval = configured > 0 ? configured : DEFAULT_BACKUP_INTERVAL_MS;
    return Math.max(lastBackupAt + interval, this.getMeta("backup_retry_at") ?? 0);
  }

  private getMeta(key: string): number | null {
    const row = this.ctx.storage.sql
      .exec<{ value: string }>("SELECT value FROM kv_meta WHERE key = ?", key)
      .toArray()[0];
    return row ? Number(row.value) : null;
  }

  private setMeta(key: string, value: number): void {
    this.ctx.storage.sql.exec(
      "INSERT OR REPLACE INTO kv_meta (key, value) VALUES (?, ?)",
      key,
      String(value),
    );
  }

  /** Aponta o alarm único para o vencimento mais próximo entre todas as tarefas pendentes. */
  private async syncAlarm(): Promise<void> {
    const nextGhost = this.ctx.storage.sql
      .exec<{ next_ts: number | null }>(
        "SELECT MIN(disconnected_at) AS next_ts FROM voice_sessions WHERE disconnected_at IS NOT NULL",
      )
      .one().next_ts;
    const nextInvite = this.ctx.storage.sql
      .exec<{ next_ts: number | null }>(
        "SELECT MIN(expires_at) AS next_ts FROM invites WHERE used_at IS NULL",
      )
      .one().next_ts;

    const candidates = [
      nextGhost === null ? null : nextGhost + VOICE_GHOST_GRACE_MS,
      nextInvite,
      this.nextBackupAt(),
    ].filter((ts) => ts !== null);
    if (candidates.length === 0) return;

    // Um vencimento no passado dispara o quanto antes.
    await this.ctx.storage.setAlarm(Math.max(Math.min(...candidates), Date.now()));
  }

  /** Todos os membros não revogados. `gone` é um socket que está fechando e já não conta. */
  private buildParticipants(gone?: WebSocket): ParticipantState[] {
    const connected = new Set<string>();
    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as WsAttachment | null;
      if (att && ws !== gone) connected.add(att.userId);
    }

    const map = new Map<string, ParticipantState>();
    const users = this.ctx.storage.sql
      .exec<{ user_id: string; display_name: string }>(
        "SELECT user_id, display_name FROM users WHERE revoked_at IS NULL",
      )
      .toArray();
    for (const user of users) {
      map.set(user.user_id, {
        user_id: user.user_id,
        display_name: user.display_name,
        online: connected.has(user.user_id),
        in_voice: false,
        muted: false,
        deafened: false,
        sfu_session_id: null,
        track_name: null,
      });
    }

    const voices = this.ctx.storage.sql
      .exec<VoiceRow>(
        `SELECT v.user_id, u.display_name, v.sfu_session_id, v.track_name, v.muted, v.deafened, v.disconnected_at
         FROM voice_sessions v
         JOIN users u ON u.user_id = v.user_id
         WHERE u.revoked_at IS NULL`,
      )
      .toArray();

    for (const v of voices) {
      map.set(v.user_id, {
        user_id: v.user_id,
        display_name: v.display_name,
        online: true,
        in_voice: true,
        muted: v.muted === 1,
        deafened: v.deafened === 1,
        sfu_session_id: v.sfu_session_id,
        track_name: v.track_name,
      });
    }

    return Array.from(map.values()).sort((a, b) => a.display_name.localeCompare(b.display_name));
  }

  private broadcastPresence(gone?: WebSocket): void {
    this.broadcast({
      type: "presence_snapshot",
      participants: this.buildParticipants(gone),
    });
  }

  private broadcast(payload: unknown): void {
    const data = JSON.stringify(payload);
    for (const ws of this.ctx.getWebSockets()) {
      try {
        ws.send(data);
      } catch {
        // socket morto será limpo em webSocketClose/Error
      }
    }
  }
}
