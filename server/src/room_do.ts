import { DurableObject } from "cloudflare:workers";
import { randomBase64Url, timingSafeEqualStrings } from "./crypto.ts";
import {
  initialDisplayName,
  isAdminEmail,
  isAllowedEmail,
  parseEmail,
  type AccessLists,
} from "./profile.ts";
import { closeSessions, type ClosedSession } from "./sfu.ts";

export const PROTOCOL_VERSION = 2;
export const MIN_PROTOCOL_VERSION = 2;

/** Tempo de graça antes de expirar sessão de voz se o WebSocket cair (ex: deploy). */
const VOICE_GHOST_GRACE_MS = 45_000;
/** Com mídia ativa, o DO acorda ao menos nesse intervalo. */
const MEDIA_CHECK_MS = 5 * 60_000;

/** Por quanto tempo lembrar um logout: basta cobrir as requisições que já estavam em andamento. */
const ENDED_LOGIN_TTL_MS = 10 * 60_000;

/** Telas que um usuário assiste ao mesmo tempo; a mais antiga dá lugar à nova. */
const MAX_SCREEN_VIEWS = 4;

/** Intervalo mínimo entre backups de mensagens (ajustável pela var `BACKUP_INTERVAL_MS`). */
const DEFAULT_BACKUP_INTERVAL_MS = 6 * 60 * 60 * 1000;
/** Espera antes de tentar de novo um backup que falhou. */
const BACKUP_RETRY_MS = 15 * 60 * 1000;
const BACKUP_KEY = "backups/messages-latest.json.gz";
/** Mensagens lidas do SQLite por vez no backup (não carrega o histórico todo na memória). */
const BACKUP_PAGE_SIZE = 500;

/** O endereço do servidor é público: limita o que desconhecidos podem gravar. */
const MAX_PENDING_REQUESTS = 50;
const PENDING_REQUEST_TTL_MS = 30 * 86_400_000;
/** Repetir o login antes disso, com o mesmo nome, não grava nada. */
const REQUEST_REFRESH_MS = 86_400_000;
/** Pendentes e aprovados que ainda não entraram: o que o admin vê e pode recusar. */
const OPEN_REQUEST = `(approved_at IS NULL
  OR NOT EXISTS (SELECT 1 FROM members WHERE lower(members.email) = access_requests.email))`;

/** Limite do texto de uma mensagem, em caracteres (code points). */
const MAX_MESSAGE_CHARS = 4_000;
/** Limite de um frame WebSocket recebido, em unidades UTF-16. */
const MAX_WS_MESSAGE_LENGTH = 64 * 1024;

export interface Env extends AccessLists {
  ROOM_DO: DurableObjectNamespace<RoomDurableObject>;
  MEDIA_BUCKET: R2Bucket;
  /** Contas e sessões do Better Auth. */
  AUTH_DB: D1Database;
  AUTH_RATE_LIMIT: RateLimit;
  BETTER_AUTH_SECRET?: string;
  GOOGLE_CLIENT_ID?: string;
  GOOGLE_CLIENT_SECRET?: string;
  SFU_APP_ID?: string;
  SFU_APP_SECRET?: string;
  /** Opcional: intervalo entre backups, em milissegundos. */
  BACKUP_INTERVAL_MS?: string;
}

export type Role = "admin" | "user";

/** Perfil como o próprio usuário o vê. */
export interface SelfProfile {
  user_id: string;
  display_name: string;
  bio: string;
  avatar_id: string | null;
  role: Role;
}

/** Identidade confirmada pelo Google no login. */
export interface LoginIdentity {
  userId: string;
  name: string;
  email: string;
  emailVerified: boolean;
}

/** Login a conferir antes de o Better Auth gravar algo; `userId` nulo é uma conta nova. */
export type AccessCheck = Omit<LoginIdentity, "userId"> & { userId: string | null };
export type AccessError = "not_allowed" | "approval_pending";

export interface LoginCode {
  codeHash: string;
  challenge: string;
  expiresAt: number;
}

interface WsAttachment {
  userId: string;
  /** Sessão do Better Auth que abriu o socket, para fechá-lo no logout. */
  sessionId: string;
  protocolVersion: number;
}

export interface ParticipantState {
  user_id: string;
  display_name: string;
  avatar_id: string | null;
  bio: string;
  role: Role;
  /** Tem WebSocket aberto ou sessão de voz. */
  online: boolean;
  in_voice: boolean;
  muted: boolean;
  deafened: boolean;
  sfu_session_id: string | null;
  track_name: string | null;
  screen: { session_id: string; started_at: number } | null;
}

type MemberRow = {
  user_id: string;
  display_name: string;
  bio: string;
  avatar_id: string | null;
  email: string;
  email_verified: number;
  created_at: number;
  revoked_at: number | null;
};

type VoiceRow = {
  user_id: string;
  sfu_session_id: string;
  track_name: string;
  muted: number;
  deafened: number;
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
  email: string;
  role: Role;
  avatar_id: string | null;
  created_at: number;
  revoked_at: number | null;
  in_voice: boolean;
}

export interface AccessRequest {
  email: string;
  name: string;
  requested_at: number;
  approved_at: number | null;
}

/** Sessão já removida do banco; o chamador deve fechar todos os `mids` no SFU. */
export interface ClosedVoiceSession extends ClosedSession {
  /** `mid` publicado; `mids` traz também os inscritos. */
  mid: string | null;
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
 * - Um único `alarm()` compartilhado: sessões fantasma e backup no R2.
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

        CREATE TABLE IF NOT EXISTS members (
          user_id TEXT PRIMARY KEY,
          display_name TEXT NOT NULL,
          bio TEXT NOT NULL DEFAULT '',
          avatar_id TEXT,
          email TEXT NOT NULL,
          email_verified INTEGER NOT NULL,
          created_at INTEGER NOT NULL,
          revoked_at INTEGER
        );

        -- Pedidos de entrada; os aprovados ficam aqui e valem como ALLOWED_EMAILS.
        CREATE TABLE IF NOT EXISTS access_requests (
          email TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          requested_at INTEGER NOT NULL,
          approved_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS login_codes (
          code_hash TEXT PRIMARY KEY,
          user_id TEXT NOT NULL,
          challenge TEXT NOT NULL,
          expires_at INTEGER NOT NULL
        );

        -- Logins encerrados há pouco: uma requisição autenticada antes não pode reabri-los.
        CREATE TABLE IF NOT EXISTS ended_logins (
          auth_session_id TEXT PRIMARY KEY,
          ended_at INTEGER NOT NULL
        );

        -- auth_session_id: login que está na voz; a mesma conta pode estar aberta em outro PC.
        CREATE TABLE IF NOT EXISTS voice_sessions (
          user_id TEXT PRIMARY KEY,
          auth_session_id TEXT,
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

        -- auth_session_id: login que abriu a sessão, para o logout encerrar só as dele.
        CREATE TABLE IF NOT EXISTS screen_shares (
          user_id TEXT PRIMARY KEY,
          auth_session_id TEXT NOT NULL,
          sfu_session_id TEXT NOT NULL,
          mid TEXT NOT NULL,
          started_at INTEGER NOT NULL
        );

        -- disconnected_at: quem só assiste não tem sessão de voz que expire por ele.
        CREATE TABLE IF NOT EXISTS screen_views (
          sfu_session_id TEXT PRIMARY KEY,
          user_id TEXT NOT NULL,
          auth_session_id TEXT NOT NULL,
          publisher_session_id TEXT NOT NULL,
          mid TEXT NOT NULL,
          created_at INTEGER NOT NULL,
          disconnected_at INTEGER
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
      if (!voiceColumns.some((column) => column.name === "auth_session_id")) {
        // Sem login conhecido, ninguém poderia encerrá-las: já nascem vencidas para o alarm.
        this.ctx.storage.sql.exec(`
          ALTER TABLE voice_sessions ADD COLUMN auth_session_id TEXT;
          UPDATE voice_sessions SET disconnected_at = 0;
        `);
        await this.syncAlarm();
      }

      // Migração: troca do login por convite (só de teste) pelo login Google.
      const legacyUsers = this.ctx.storage.sql
        .exec("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'users'")
        .toArray();
      if (legacyUsers.length > 0) {
        this.ctx.storage.sql.exec(`
          DROP TABLE users;
          DROP TABLE IF EXISTS invites;
          DELETE FROM kv_meta WHERE key = 'bootstrapped';
          -- Vencidas desde já: o alarm as remove e fecha as tracks no SFU.
          UPDATE voice_sessions SET disconnected_at = 0;
        `);
        // Sockets de contas que não existem mais não podem continuar recebendo o chat.
        for (const ws of this.ctx.getWebSockets()) ws.close(4000, "protocol_outdated");
        await this.syncAlarm();
      }

      // Mudar `ALLOWED_EMAILS` recria o DO, mas os WebSockets em hibernação e a mídia no SFU
      // continuam. Fecha os de quem saiu da lista; voz e telas ficam para o alarm.
      this.closeSockets(
        (att) => !this.activeMember(att.userId),
        4003,
        "revoked",
        "Acesso revogado.",
      );
      const media = this.ctx.storage.sql
        .exec<{ user_id: string; auth_session_id: string | null }>(
          `SELECT user_id, auth_session_id FROM voice_sessions
           UNION SELECT user_id, auth_session_id FROM screen_views`,
        )
        .toArray();
      for (const { user_id, auth_session_id } of media) {
        const expired = this.activeMember(user_id) ? null : 0;
        // Um reset forçado derruba o socket sem `webSocketClose`: a carência começa aqui.
        const droppedAt = this.initialDisconnectedAt(auth_session_id);
        for (const table of ["voice_sessions", "screen_views"]) {
          this.ctx.storage.sql.exec(
            `UPDATE ${table} SET disconnected_at = COALESCE(?, disconnected_at, ?)
             WHERE user_id = ? AND auth_session_id IS ?`,
            expired,
            droppedAt,
            user_id,
            auth_session_id,
          );
        }
      }
      if (media.length > 0) await this.syncAlarm();
    });
  }

  /**
   * Primeira etapa do login, antes de qualquer gravação no D1: `null` se a pessoa pode entrar.
   * Um e-mail verificado ainda sem acesso vira um pedido para os admins.
   */
  async checkAccess(login: AccessCheck): Promise<AccessError | null> {
    if (this.canLogin(login)) return null;
    const email = parseEmail(login.email);
    if (!login.emailVerified || email === null) return "not_allowed";

    const sql = this.ctx.storage.sql;
    const revoked = sql
      .exec(
        "SELECT 1 FROM members WHERE revoked_at IS NOT NULL AND (lower(email) = ? OR user_id = ?)",
        email,
        login.userId,
      )
      .toArray();
    if (revoked.length > 0) return "not_allowed";

    const now = Date.now();
    const name = initialDisplayName(login.name);
    const recent = sql
      .exec(
        "SELECT 1 FROM access_requests WHERE email = ? AND name = ? AND requested_at > ?",
        email,
        name,
        now - REQUEST_REFRESH_MS,
      )
      .toArray();
    if (recent.length > 0) return "approval_pending";

    const before = this.pendingRequests();
    sql.exec(
      "DELETE FROM access_requests WHERE approved_at IS NULL AND requested_at <= ?",
      now - PENDING_REQUEST_TTL_MS,
    );
    // Lotado, só quem já tem pedido pode atualizá-lo.
    const saved = sql
      .exec(
        `INSERT INTO access_requests (email, name, requested_at)
         SELECT ?1, ?2, ?3
         WHERE (SELECT COUNT(*) FROM access_requests WHERE approved_at IS NULL AND email <> ?1) < ?4
         ON CONFLICT(email) DO UPDATE SET name = excluded.name, requested_at = excluded.requested_at
         RETURNING email`,
        email,
        name,
        now,
        MAX_PENDING_REQUESTS,
      )
      .toArray();
    this.notifyPendingRequests(before);
    return saved.length > 0 ? "approval_pending" : "not_allowed";
  }

  async listAccessRequests(): Promise<AccessRequest[]> {
    return this.ctx.storage.sql
      .exec<AccessRequest & Record<string, SqlStorageValue>>(
        `SELECT email, name, requested_at, approved_at FROM access_requests
         WHERE ${OPEN_REQUEST} ORDER BY requested_at, email`,
      )
      .toArray();
  }

  /** Recebe o e-mail já normalizado, como `refuseAccess`. */
  async approveAccess(email: string): Promise<{ ok: true } | { error: "request_not_found" }> {
    const before = this.pendingRequests();
    const found = this.ctx.storage.sql
      .exec(
        `UPDATE access_requests SET approved_at = COALESCE(approved_at, ?)
         WHERE email = ? RETURNING email`,
        Date.now(),
        email,
      )
      .toArray();
    if (found.length === 0) return { error: "request_not_found" };
    this.notifyPendingRequests(before);
    // Um membro que tinha saído da lista volta a aparecer na hora.
    this.broadcastPresence();
    return { ok: true };
  }

  async refuseAccess(email: string): Promise<{ ok: true } | { error: "request_not_found" }> {
    const before = this.pendingRequests();
    const found = this.ctx.storage.sql
      .exec(`DELETE FROM access_requests WHERE email = ? AND ${OPEN_REQUEST} RETURNING email`, email)
      .toArray();
    if (found.length === 0) return { error: "request_not_found" };
    this.notifyPendingRequests(before);
    return { ok: true };
  }

  private pendingRequests(): number {
    return this.ctx.storage.sql
      .exec<{ total: number }>(
        "SELECT COUNT(*) AS total FROM access_requests WHERE approved_at IS NULL",
      )
      .one().total;
  }

  /** Avisa os admins conectados, se o número de pendentes mudou. */
  private notifyPendingRequests(before: number): void {
    const count = this.pendingRequests();
    if (count === before) return;
    const data = JSON.stringify({ type: "access_requests", count });
    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as WsAttachment | null;
      const member = att && this.activeMember(att.userId);
      if (!member || this.roleOf(member) !== "admin") continue;
      try {
        ws.send(data);
      } catch {
        // socket morto será limpo em webSocketClose/Error
      }
    }
  }

  /**
   * Fim do login no navegador: cria ou atualiza o membro e guarda o código de uso único.
   * Quem foi revogado continua revogado e não recebe código.
   */
  async beginSession(
    identity: LoginIdentity,
    code: LoginCode,
  ): Promise<{ error: "not_allowed" | "revoked" | null }> {
    // As listas ou a aprovação podem ter mudado desde o callback do Google.
    if (!this.canLogin(identity)) {
      return { error: "not_allowed" };
    }
    const sql = this.ctx.storage.sql;
    const now = Date.now();
    const pending = this.pendingRequests();
    const email = parseEmail(identity.email);
    const previous = parseEmail(this.member(identity.userId)?.email);
    if (previous !== email) {
      // A aprovação não fica para trás na troca de e-mail, a menos que já seja de outro membro.
      sql.exec(
        `DELETE FROM access_requests WHERE email = ?1 AND NOT EXISTS
           (SELECT 1 FROM members WHERE lower(email) = ?1 AND user_id <> ?2)`,
        previous,
        identity.userId,
      );
    }
    sql.exec(
      `INSERT INTO members (user_id, display_name, email, email_verified, created_at)
       VALUES (?, ?, ?, ?, ?)
       ON CONFLICT(user_id) DO UPDATE SET
         email = excluded.email,
         email_verified = excluded.email_verified`,
      identity.userId,
      initialDisplayName(identity.name),
      identity.email,
      identity.emailVerified ? 1 : 0,
      now,
    );
    // Quem entrou por uma das listas não precisa mais do pedido que tinha feito.
    sql.exec("DELETE FROM access_requests WHERE email = ? AND approved_at IS NULL", email);
    this.notifyPendingRequests(pending);
    sql.exec("DELETE FROM login_codes WHERE expires_at <= ?", now);
    if (!this.activeMember(identity.userId)) return { error: "revoked" };

    sql.exec(
      "INSERT INTO login_codes (code_hash, user_id, challenge, expires_at) VALUES (?, ?, ?, ?)",
      code.codeHash,
      identity.userId,
      code.challenge,
      code.expiresAt,
    );
    this.broadcastPresence();
    return { error: null };
  }

  /** Consome o código. Um `verifier` errado também o gasta: não há segunda tentativa. */
  async redeemLoginCode(
    codeHash: string,
    challenge: string,
  ): Promise<{ user: SelfProfile } | { error: "invalid_code" | "revoked" }> {
    // Leitura e remoção na mesma instrução: de duas trocas concorrentes, só uma acha a linha.
    const row = this.ctx.storage.sql
      .exec<{ user_id: string; challenge: string; expires_at: number }>(
        "DELETE FROM login_codes WHERE code_hash = ? RETURNING user_id, challenge, expires_at",
        codeHash,
      )
      .toArray()[0];
    if (!row || row.expires_at <= Date.now()) return { error: "invalid_code" };
    if (!(await timingSafeEqualStrings(row.challenge, challenge))) return { error: "invalid_code" };

    const member = this.activeMember(row.user_id);
    return member ? { user: this.toSelfProfile(member) } : { error: "revoked" };
  }

  private roleOf(member: MemberRow): Role {
    return isAdminEmail(this.env, member.email, member.email_verified === 1) ? "admin" : "user";
  }

  private toSelfProfile(member: MemberRow): SelfProfile {
    return {
      user_id: member.user_id,
      display_name: member.display_name,
      bio: member.bio,
      avatar_id: member.avatar_id,
      role: this.roleOf(member),
    };
  }

  private member(userId: string): MemberRow | null {
    return (
      this.ctx.storage.sql
        .exec<MemberRow>("SELECT * FROM members WHERE user_id = ?", userId)
        .toArray()[0] ?? null
    );
  }

  /** Está em uma das listas ou foi aprovado pelo app, sempre com e-mail verificado. */
  private canEnter(email: string, verified: boolean): boolean {
    if (isAllowedEmail(this.env, email, verified)) return true;
    if (!verified) return false;
    // Leitura pela chave primária: roda para cada membro fora das listas a cada presença.
    const approved = this.ctx.storage.sql
      .exec(
        "SELECT 1 FROM access_requests WHERE email = ? AND approved_at IS NOT NULL",
        parseEmail(email),
      )
      .toArray();
    return approved.length > 0;
  }

  /**
   * `canEnter` para quem está fazendo login: a aprovação de um e-mail não serve a outra conta
   * se o membro que o usava foi revogado. As listas são decisão direta do admin e continuam valendo.
   */
  private canLogin({ userId, email, emailVerified }: AccessCheck): boolean {
    if (!this.canEnter(email, emailVerified)) return false;
    if (isAllowedEmail(this.env, email, emailVerified)) return true;
    const revoked = this.ctx.storage.sql
      .exec(
        "SELECT 1 FROM members WHERE revoked_at IS NOT NULL AND lower(email) = ? AND user_id IS NOT ?",
        parseEmail(email),
        userId,
      )
      .toArray();
    return revoked.length === 0;
  }

  /** Não foi revogado e continua podendo entrar. */
  private hasAccess(member: MemberRow): boolean {
    return member.revoked_at === null && this.canEnter(member.email, member.email_verified === 1);
  }

  /** Retorna o membro se ele existe e tem acesso. */
  private activeMember(userId: string): MemberRow | null {
    const member = this.member(userId);
    return member && this.hasAccess(member) ? member : null;
  }

  /** Como `activeMember`, e o login também não pode ter sido encerrado. */
  private activeLogin(userId: string, authSessionId: string): MemberRow | null {
    const ended = this.ctx.storage.sql
      .exec("SELECT 1 FROM ended_logins WHERE auth_session_id = ?", authSessionId)
      .toArray();
    return ended.length === 0 ? this.activeMember(userId) : null;
  }

  private loginSockets(authSessionId: string | null): WebSocket[] {
    return this.ctx.getWebSockets().filter((ws) => {
      const att = ws.deserializeAttachment() as WsAttachment | null;
      return att?.sessionId === authSessionId;
    });
  }

  /** Sem WebSocket aberto, a sessão já começa a contar para expirar. */
  private initialDisconnectedAt(authSessionId: string | null): number | null {
    return this.loginSockets(authSessionId).length > 0 ? null : Date.now();
  }

  async getProfile(userId: string): Promise<SelfProfile | null> {
    const member = this.activeMember(userId);
    return member && this.toSelfProfile(member);
  }

  /** Recebe valores já validados; campos ausentes não mudam. `null` se perdeu o acesso. */
  async updateProfile(
    userId: string,
    changes: { displayName?: string; bio?: string },
  ): Promise<SelfProfile | null> {
    if (!this.activeMember(userId)) return null;
    this.ctx.storage.sql.exec(
      `UPDATE members SET display_name = COALESCE(?, display_name), bio = COALESCE(?, bio)
       WHERE user_id = ?`,
      changes.displayName ?? null,
      changes.bio ?? null,
      userId,
    );
    this.broadcastPresence();
    return this.getProfile(userId);
  }

  /** Troca ou remove o avatar e apaga o anterior do R2. `null` se foi revogado. */
  async setAvatar(userId: string, avatarId: string | null): Promise<SelfProfile | null> {
    const member = this.activeMember(userId);
    if (!member) return null;
    this.ctx.storage.sql.exec(
      "UPDATE members SET avatar_id = ? WHERE user_id = ?",
      avatarId,
      userId,
    );
    this.broadcastPresence();

    if (member.avatar_id !== null) {
      try {
        await this.env.MEDIA_BUCKET.delete(`avatars/${member.avatar_id}`);
      } catch {
        console.error(JSON.stringify({ event: "avatar_delete_failed" }));
      }
    }
    return this.toSelfProfile({ ...member, avatar_id: avatarId });
  }

  /** Lista todos os membros para o admin; é o único lugar que expõe o e-mail. */
  async listUsers(): Promise<AdminUserInfo[]> {
    return this.ctx.storage.sql
      .exec<MemberRow & { in_voice: number }>(
        `SELECT m.*, v.user_id IS NOT NULL AS in_voice
         FROM members m
         LEFT JOIN voice_sessions v ON v.user_id = m.user_id
         ORDER BY m.created_at, m.user_id`,
      )
      .toArray()
      .map((row) => ({
        user_id: row.user_id,
        display_name: row.display_name,
        email: row.email,
        role: this.roleOf(row),
        avatar_id: row.avatar_id,
        created_at: row.created_at,
        revoked_at: row.revoked_at,
        in_voice: row.in_voice === 1,
      }));
  }

  async revokeUser(
    targetUserId: string,
  ): Promise<
    | {
        revoked: true;
        sfuSessionId: string | null;
        mid: string | null;
        mids: string[];
        screens: ClosedSession[];
      }
    | { error: "user_not_found" | "cannot_revoke_admin" }
  > {
    const target = this.member(targetUserId);
    if (!target) return { error: "user_not_found" };
    if (this.roleOf(target) === "admin") return { error: "cannot_revoke_admin" };

    this.ctx.storage.sql.exec(
      "UPDATE members SET revoked_at = ? WHERE user_id = ? AND revoked_at IS NULL",
      Date.now(),
      targetUserId,
    );
    this.ctx.storage.sql.exec("DELETE FROM login_codes WHERE user_id = ?", targetUserId);
    const pending = this.pendingRequests();
    this.ctx.storage.sql.exec(
      "DELETE FROM access_requests WHERE email = ? AND approved_at IS NULL",
      parseEmail(target.email),
    );
    this.notifyPendingRequests(pending);
    const voice = this.takeVoiceSession(targetUserId);
    const screens = this.takeScreens("user_id", targetUserId);
    this.closeSockets((att) => att.userId === targetUserId, 4003, "revoked", "Acesso revogado.");
    this.broadcastPresence();
    return {
      revoked: true,
      sfuSessionId: voice?.sfuSessionId ?? null,
      mid: voice?.mid ?? null,
      mids: voice?.mids ?? [],
      screens,
    };
  }

  async restoreUser(targetUserId: string): Promise<{ ok: true } | { error: "user_not_found" }> {
    if (!this.member(targetUserId)) return { error: "user_not_found" };
    this.ctx.storage.sql.exec(
      "UPDATE members SET revoked_at = NULL WHERE user_id = ?",
      targetUserId,
    );
    this.broadcastPresence();
    return { ok: true };
  }

  /** Logout: fecha os sockets deste login e devolve a voz e as telas dele, a fechar no SFU. */
  async endLoginSession(userId: string, sessionId: string): Promise<ClosedSession[]> {
    const now = Date.now();
    this.ctx.storage.sql.exec(
      "DELETE FROM ended_logins WHERE ended_at <= ?",
      now - ENDED_LOGIN_TTL_MS,
    );
    this.ctx.storage.sql.exec(
      "INSERT OR REPLACE INTO ended_logins (auth_session_id, ended_at) VALUES (?, ?)",
      sessionId,
      now,
    );
    const voice = this.isLoginInVoice(userId, sessionId) ? this.takeVoiceSession(userId) : null;
    const screens = this.takeScreens("auth_session_id", sessionId);
    const closed = voice ? [voice, ...screens] : screens;
    this.closeSockets((att) => att.sessionId === sessionId, 4001, "logged_out", "Sessão encerrada.");
    if (closed.length > 0) this.broadcastPresence();
    return closed;
  }

  private sendError(sockets: WebSocket[], code: string, message: string): void {
    for (const ws of sockets) {
      try {
        ws.send(JSON.stringify({ type: "error", code, message }));
      } catch {
        // socket morto será limpo em webSocketClose/Error
      }
    }
  }

  private closeSockets(
    matches: (att: WsAttachment) => boolean,
    closeCode: number,
    code: string,
    message: string,
  ): void {
    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as WsAttachment | null;
      if (!att || !matches(att)) continue;
      this.sendError([ws], code, message);
      ws.close(closeCode, code);
    }
  }

  /**
   * Remove do banco a sessão de voz do usuário e suas inscrições, avisa a sala e
   * devolve todos os `mid`s que ainda precisam ser fechados no SFU. Não mexe nas telas:
   * uma reconexão da voz também passa por aqui.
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

  /** Verifica se a `sfuSessionId` pertence ao usuário e se ele tem acesso. */
  async ownsSfuSession(userId: string, sfuSessionId: string): Promise<boolean> {
    if (!this.activeMember(userId)) return false;
    const rows = this.ctx.storage.sql
      .exec<{ user_id: string }>(
        "SELECT user_id FROM voice_sessions WHERE user_id = ? AND sfu_session_id = ?",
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
   * Recusa (`accepted: false`) se o usuário foi revogado ou o login encerrado, mesmo que a
   * requisição tenha sido autenticada antes. `replaced` é o que fechar no SFU: a sessão
   * substituída e, se ela era de outro login, as telas dele.
   */
  async registerVoiceSession(
    userId: string,
    authSessionId: string,
    sfuSessionId: string,
    trackName: string,
    mid: string | null,
    muted: boolean,
    deafened: boolean,
  ): Promise<{ accepted: boolean; replaced: ClosedSession[] }> {
    const member = this.activeLogin(userId, authSessionId);
    if (!member) return { accepted: false, replaced: [] };

    const prev = this.ctx.storage.sql
      .exec<{ sfu_session_id: string; track_name: string; auth_session_id: string | null }>(
        "SELECT sfu_session_id, track_name, auth_session_id FROM voice_sessions WHERE user_id = ?",
        userId,
      )
      .toArray()[0];

    const replaced: ClosedSession[] = [];
    if (prev && prev.sfu_session_id !== sfuSessionId) {
      const voice = this.takeVoiceSession(userId);
      if (voice) replaced.push(voice);
      if (prev.auth_session_id !== null && prev.auth_session_id !== authSessionId) {
        replaced.push(...this.takeScreens("auth_session_id", prev.auth_session_id));
        // Sem o aviso, o outro computador reconectaria e os dois disputariam a voz.
        this.sendError(
          this.loginSockets(prev.auth_session_id),
          "voice_replaced",
          "Você entrou na chamada em outro computador.",
        );
      }
    } else if (prev && prev.track_name !== trackName) {
      this.broadcast({
        type: "track_removed",
        user_id: userId,
        session_id: prev.sfu_session_id,
        track_name: prev.track_name,
      });
    }

    this.ctx.storage.sql.exec(
      `INSERT INTO voice_sessions (user_id, auth_session_id, sfu_session_id, track_name, mid, muted, deafened, updated_at, disconnected_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT(user_id) DO UPDATE SET
         mid = CASE
           WHEN excluded.mid IS NULL AND voice_sessions.sfu_session_id = excluded.sfu_session_id
             THEN voice_sessions.mid
           ELSE excluded.mid
         END,
         auth_session_id = excluded.auth_session_id,
         sfu_session_id = excluded.sfu_session_id,
         track_name = excluded.track_name,
         muted = excluded.muted,
         deafened = excluded.deafened,
         updated_at = excluded.updated_at,
         disconnected_at = excluded.disconnected_at`,
      userId,
      authSessionId,
      sfuSessionId,
      trackName,
      mid,
      muted ? 1 : 0,
      deafened ? 1 : 0,
      Date.now(),
      this.initialDisconnectedAt(authSessionId),
    );
    await this.syncAlarm();

    this.broadcast({
      type: "track_published",
      track: {
        user_id: userId,
        display_name: member.display_name,
        session_id: sfuSessionId,
        track_name: trackName,
        muted,
        deafened,
      },
    });
    this.broadcastPresence();

    return { accepted: true, replaced };
  }

  /** Sai da voz com as telas do login; não faz nada se quem está na voz é outro login. */
  async clearVoiceSession(userId: string, authSessionId: string): Promise<void> {
    const voice = this.isLoginInVoice(userId, authSessionId) ? this.takeVoiceSession(userId) : null;
    if (!voice) return;
    const screens = this.takeScreens("auth_session_id", authSessionId);
    this.broadcastPresence();
    await closeSessions(this.env, [voice, ...screens], "leave");
  }

  /**
   * Remove os compartilhamentos e as recepções que casam com a coluna, mais as recepções
   * de terceiros ligadas a esses compartilhamentos. O chamador avisa a sala e fecha tudo no SFU.
   */
  private takeScreens(
    column: "user_id" | "auth_session_id" | "sfu_session_id",
    value: string,
  ): ClosedSession[] {
    const take = (table: "screen_shares" | "screen_views", key: string, match: string) =>
      this.ctx.storage.sql
        .exec<{ sfu_session_id: string; mid: string }>(
          `DELETE FROM ${table} WHERE ${key} = ? RETURNING sfu_session_id, mid`,
          match,
        )
        .toArray()
        .map((row) => ({ sfuSessionId: row.sfu_session_id, mids: [row.mid] }));

    const shares = take("screen_shares", column, value);
    return [
      ...shares,
      ...take("screen_views", column, value),
      ...shares.flatMap((share) => take("screen_views", "publisher_session_id", share.sfuSessionId)),
    ];
  }

  private isLoginInVoice(userId: string, authSessionId: string): boolean {
    return (
      this.ctx.storage.sql
        .exec(
          "SELECT 1 FROM voice_sessions WHERE user_id = ? AND auth_session_id = ?",
          userId,
          authSessionId,
        )
        .toArray().length > 0
    );
  }

  /** A voz precisa ser deste login: o compartilhamento termina junto com ela. */
  async canShareScreen(userId: string, authSessionId: string): Promise<boolean> {
    return this.isLoginInVoice(userId, authSessionId);
  }

  /** Sessão SFU em que o usuário compartilha a tela, ou `null`. */
  async getScreenSession(userId: string): Promise<string | null> {
    return (
      this.ctx.storage.sql
        .exec<{ sfu_session_id: string }>(
          "SELECT sfu_session_id FROM screen_shares WHERE user_id = ?",
          userId,
        )
        .toArray()[0]?.sfu_session_id ?? null
    );
  }

  /**
   * Registra o compartilhamento e substitui o anterior do usuário. Recusa se, durante a
   * chamada ao SFU, ele foi revogado ou saiu da voz. `closed` é o que fechar no SFU.
   */
  async registerScreenShare(
    userId: string,
    authSessionId: string,
    sfuSessionId: string,
    mid: string,
  ): Promise<{ closed: ClosedSession[] } | { error: "unauthorized" | "not_in_voice" }> {
    if (!this.activeLogin(userId, authSessionId)) return { error: "unauthorized" };
    if (!this.isLoginInVoice(userId, authSessionId)) return { error: "not_in_voice" };

    // Este `await` não faz I/O: nada entra entre as conferências e o INSERT.
    const previous = await this.getScreenSession(userId);
    const closed = previous === null ? [] : this.takeScreens("sfu_session_id", previous);
    this.ctx.storage.sql.exec(
      `INSERT INTO screen_shares (user_id, auth_session_id, sfu_session_id, mid, started_at)
       VALUES (?, ?, ?, ?, ?)`,
      userId,
      authSessionId,
      sfuSessionId,
      mid,
      Date.now(),
    );
    this.broadcastPresence();
    return { closed };
  }

  /**
   * Registra uma recepção. Substitui a que o usuário já tinha da mesma tela (de um processo
   * que morreu, por exemplo) e as mais antigas além do limite.
   */
  async registerScreenView(
    userId: string,
    authSessionId: string,
    sfuSessionId: string,
    mid: string,
    publisherSessionId: string,
  ): Promise<{ closed: ClosedSession[] } | { error: "unauthorized" | "not_sharing" }> {
    const sql = this.ctx.storage.sql;
    if (!this.activeLogin(userId, authSessionId)) return { error: "unauthorized" };
    if (
      sql.exec("SELECT 1 FROM screen_shares WHERE sfu_session_id = ?", publisherSessionId).toArray()
        .length === 0
    ) {
      return { error: "not_sharing" };
    }

    const replaced = sql
      .exec<{ sfu_session_id: string }>(
        `SELECT sfu_session_id FROM screen_views WHERE user_id = ?1 AND publisher_session_id = ?2
         UNION
         SELECT sfu_session_id FROM (
           SELECT sfu_session_id FROM screen_views WHERE user_id = ?1 AND publisher_session_id <> ?2
           ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?3
         )`,
        userId,
        publisherSessionId,
        MAX_SCREEN_VIEWS - 1,
      )
      .toArray();
    const closed = replaced.flatMap((v) => this.takeScreens("sfu_session_id", v.sfu_session_id));
    sql.exec(
      `INSERT INTO screen_views
         (sfu_session_id, user_id, auth_session_id, publisher_session_id, mid, created_at, disconnected_at)
       VALUES (?, ?, ?, ?, ?, ?, ?)`,
      sfuSessionId,
      userId,
      authSessionId,
      publisherSessionId,
      mid,
      Date.now(),
      this.initialDisconnectedAt(authSessionId),
    );
    await this.syncAlarm();
    return { closed };
  }

  /** `mid` da sessão de tela (envio ou recepção), ou `null` se ela não é do usuário. */
  async ownedScreenMid(userId: string, sfuSessionId: string): Promise<string | null> {
    return (
      this.ctx.storage.sql
        .exec<{ mid: string }>(
          `SELECT mid FROM screen_shares WHERE user_id = ?1 AND sfu_session_id = ?2
           UNION ALL
           SELECT mid FROM screen_views WHERE user_id = ?1 AND sfu_session_id = ?2`,
          userId,
          sfuSessionId,
        )
        .toArray()[0]?.mid ?? null
    );
  }

  /** Encerra um envio ou uma recepção do usuário; `null` se a sessão não é dele. */
  async stopScreenSession(userId: string, sfuSessionId: string): Promise<ClosedSession[] | null> {
    if ((await this.ownedScreenMid(userId, sfuSessionId)) === null) return null;
    const closed = this.takeScreens("sfu_session_id", sfuSessionId);
    this.broadcastPresence();
    return closed;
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
    const user = this.activeMember(userId);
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
    const user = this.activeMember(userId);
    if (!user) return { error: "unauthorized" };

    const sql = this.ctx.storage.sql;
    const row = sql
      .exec<{ user_id: string; media_id: string | null; deleted_at: number | null }>(
        "SELECT user_id, media_id, deleted_at FROM messages WHERE id = ?",
        messageId,
      )
      .toArray()[0];
    if (!row) return { error: "message_not_found" };
    if (row.user_id !== userId && this.roleOf(user) !== "admin") return { error: "forbidden" };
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
    if (!this.activeMember(userId)) return false;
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
    const sessionId = request.headers.get("X-Disgracord-Session-Id");
    if (!userId || !sessionId) {
      return new Response("Missing authenticated user headers", { status: 401 });
    }
    // Revogação ou logout podem ter ocorrido entre a autenticação no Worker e este ponto.
    if (!this.activeLogin(userId, sessionId)) {
      return Response.json({ error: "unauthorized" }, { status: 401 });
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair) as [WebSocket, WebSocket];

    this.ctx.acceptWebSocket(server);
    const attachment: WsAttachment = {
      userId,
      sessionId,
      protocolVersion: PROTOCOL_VERSION,
    };
    server.serializeAttachment(attachment);

    // Se este login reconectou após queda de WS (ex: deploy), limpa o marcador de desconexão.
    for (const table of ["voice_sessions", "screen_views"]) {
      this.ctx.storage.sql.exec(
        `UPDATE ${table} SET disconnected_at = NULL WHERE auth_session_id = ?`,
        sessionId,
      );
    }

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
        const self = this.activeMember(att.userId);
        if (!self) {
          ws.close(4003, "revoked");
          return;
        }
        ws.serializeAttachment({ ...att, protocolVersion: parsed.protocol_version });
        ws.send(
          JSON.stringify({
            type: "welcome",
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            self_user_id: att.userId,
            self_display_name: self.display_name,
            participants: this.buildParticipants(),
          }),
        );
        if (this.roleOf(self) === "admin") {
          ws.send(JSON.stringify({ type: "access_requests", count: this.pendingRequests() }));
        }
        break;
      }

      // Eventos de voz só valem do login que está nela. Dos outros, nem a presença é
      // reenviada: o cliente reagiria a ela com o mesmo evento, em laço.
      case "voice_state": {
        if (!this.isLoginInVoice(att.userId, att.sessionId)) return;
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
        if (
          !this.isLoginInVoice(att.userId, att.sessionId) ||
          !(await this.ownsSfuSession(att.userId, parsed.sfu_session_id))
        ) {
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
          att.sessionId,
          parsed.sfu_session_id,
          parsed.track_name,
          null,
          parsed.muted,
          parsed.deafened,
        );
        break;
      }

      case "voice_leave": {
        await this.clearVoiceSession(att.userId, att.sessionId);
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

    // Por login: a mesma conta aberta em outro PC não mantém viva a voz deste.
    const stillConnected = this.loginSockets(att.sessionId).some((other) => other !== ws);

    if (!stillConnected) {
      // Não derruba a voz na hora (resiste a deploys do Worker). Agenda limpeza após grace period.
      const now = Date.now();
      for (const table of ["voice_sessions", "screen_views"]) {
        this.ctx.storage.sql.exec(
          `UPDATE ${table} SET disconnected_at = ? WHERE auth_session_id = ? AND disconnected_at IS NULL`,
          now,
          att.sessionId,
        );
      }
      await this.syncAlarm();
    }

    this.broadcastPresence(ws);
  }

  /** Alarm único compartilhado: sessões fantasma e backup do chat. */
  override async alarm(): Promise<void> {
    const now = Date.now();

    const expired = (table: "voice_sessions" | "screen_views") =>
      this.ctx.storage.sql
        .exec<{ user_id: string; auth_session_id: string | null; sfu_session_id: string }>(
          `SELECT user_id, auth_session_id, sfu_session_id FROM ${table} WHERE disconnected_at <= ?`,
          now - VOICE_GHOST_GRACE_MS,
        )
        .toArray();
    const ghosts: ClosedSession[] = [];
    for (const { user_id, auth_session_id } of expired("voice_sessions")) {
      const voice = this.takeVoiceSession(user_id);
      if (voice) ghosts.push(voice);
      if (auth_session_id !== null) {
        ghosts.push(...this.takeScreens("auth_session_id", auth_session_id));
      }
    }
    // Quem só assistia, sem estar na voz.
    for (const { sfu_session_id } of expired("screen_views")) {
      ghosts.push(...this.takeScreens("sfu_session_id", sfu_session_id));
    }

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
      closeSessions(this.env, ghosts, "ghost"),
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
    const media = this.ctx.storage.sql
      .exec<{ next_ghost: number | null; total: number }>(
        `SELECT MIN(disconnected_at) AS next_ghost, COUNT(*) AS total FROM (
           SELECT disconnected_at FROM voice_sessions
           UNION ALL
           SELECT disconnected_at FROM screen_views
         )`,
      )
      .one();

    const candidates = [
      media.next_ghost === null ? null : media.next_ghost + VOICE_GHOST_GRACE_MS,
      // Em hibernação, o DO só assume uma `ALLOWED_EMAILS` nova quando acorda, e a mídia no
      // SFU não o acorda: sem isto, uma chamada parada nunca seria cortada.
      media.total === 0 ? null : Date.now() + MEDIA_CHECK_MS,
      this.nextBackupAt(),
    ].filter((ts) => ts !== null);
    if (candidates.length === 0) return;

    // Um vencimento no passado dispara o quanto antes.
    await this.ctx.storage.setAlarm(Math.max(Math.min(...candidates), Date.now()));
  }

  /** Todos os membros com acesso. `gone` é um socket que está fechando e já não conta. */
  private buildParticipants(gone?: WebSocket): ParticipantState[] {
    const connected = new Set<string>();
    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as WsAttachment | null;
      if (att && ws !== gone) connected.add(att.userId);
    }

    const map = new Map<string, ParticipantState>();
    const members = this.ctx.storage.sql
      .exec<MemberRow>("SELECT * FROM members")
      .toArray()
      .filter((member) => this.hasAccess(member));
    for (const member of members) {
      map.set(member.user_id, {
        ...this.toSelfProfile(member),
        online: connected.has(member.user_id),
        in_voice: false,
        muted: false,
        deafened: false,
        sfu_session_id: null,
        track_name: null,
        screen: null,
      });
    }

    const voices = this.ctx.storage.sql
      .exec<VoiceRow>(
        "SELECT user_id, sfu_session_id, track_name, muted, deafened FROM voice_sessions",
      )
      .toArray();

    for (const v of voices) {
      const participant = map.get(v.user_id);
      if (!participant) continue; // sem acesso ou de antes do login Google
      participant.online = true;
      participant.in_voice = true;
      participant.muted = v.muted === 1;
      participant.deafened = v.deafened === 1;
      participant.sfu_session_id = v.sfu_session_id;
      participant.track_name = v.track_name;
    }

    const shares = this.ctx.storage.sql
      .exec<{ user_id: string; sfu_session_id: string; started_at: number }>(
        "SELECT user_id, sfu_session_id, started_at FROM screen_shares",
      )
      .toArray();
    for (const share of shares) {
      const participant = map.get(share.user_id);
      if (!participant) continue;
      participant.screen = { session_id: share.sfu_session_id, started_at: share.started_at };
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
