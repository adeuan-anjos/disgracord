import { sha256Hex, timingSafeEqualStrings } from "./crypto.ts";
import { downloadMedia, readBodyLimited, uploadMedia } from "./media.ts";
import {
  PROTOCOL_VERSION,
  RoomDurableObject,
  type AuthUser,
  type ChatInput,
  type Env,
} from "./room_do.ts";
import {
  SfuError,
  closeSessionTracks,
  closeSfuTracks,
  createSfuSession,
  publishLocalTrack,
  renegotiateSfuSession,
  subscribeRemoteTracks,
  type RemoteTrackInput,
  type SessionDescription,
} from "./sfu.ts";

export { RoomDurableObject };

const ROOM_NAME = "squad-v1";
const MAX_JSON_BODY = 64 * 1024;
const DEFAULT_PAGE_SIZE = 50;
const MAX_PAGE_SIZE = 100;

/** Status HTTP dos erros do chat; os demais são de validação (400). */
const CHAT_ERROR_STATUS: Record<string, number> = {
  unauthorized: 401,
  forbidden: 403,
  message_not_found: 404,
};

function chatError(error: string): Response {
  return json({ error }, CHAT_ERROR_STATUS[error] ?? 400);
}

/** Lê um inteiro positivo da query; `undefined` se for inválido. */
function positiveIntParam<T>(url: URL, name: string, fallback: T): number | T | undefined {
  const raw = url.searchParams.get(name);
  if (raw === null) return fallback;
  const value = Number(raw);
  return /^\d+$/.test(raw) && Number.isSafeInteger(value) && value > 0 ? value : undefined;
}

function json(data: unknown, status = 200): Response {
  return Response.json(data, { status });
}

async function readJson<T>(request: Request): Promise<T | null> {
  try {
    const bytes = await readBodyLimited(request, MAX_JSON_BODY);
    return bytes && (JSON.parse(new TextDecoder().decode(bytes)) as T);
  } catch {
    return null;
  }
}

function extractBearer(request: Request): string | null {
  const auth = request.headers.get("Authorization");
  if (!auth) return null;
  const prefix = "Bearer ";
  if (!auth.startsWith(prefix)) return null;
  const token = auth.slice(prefix.length).trim();
  return token.length > 0 ? token : null;
}

async function requireAuth(request: Request, env: Env): Promise<AuthUser | null> {
  const token = extractBearer(request);
  if (!token) return null;
  const tokenHash = await sha256Hex(token);
  const stub = env.ROOM_DO.getByName(ROOM_NAME);
  return stub.authenticateByHash(tokenHash);
}

function requireSfuSecrets(env: Env): { appId: string; appSecret: string } | null {
  if (!env.SFU_APP_ID || !env.SFU_APP_SECRET) return null;
  return { appId: env.SFU_APP_ID, appSecret: env.SFU_APP_SECRET };
}

export default {
  async fetch(request: Request, env: Env, ctx: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    const stub = env.ROOM_DO.getByName(ROOM_NAME);

    try {
      // Saúde básica (sem expor versão de dependências ou segredos)
      if (request.method === "GET" && url.pathname === "/health") {
        return json({ ok: true, protocol_version: PROTOCOL_VERSION });
      }

      // Bootstrap único do primeiro admin
      if (request.method === "POST" && url.pathname === "/api/bootstrap") {
        if (!env.BOOTSTRAP_SECRET) {
          return json({ error: "bootstrap_disabled" }, 403);
        }
        const provided = request.headers.get("X-Bootstrap-Secret") ?? "";
        if (!(await timingSafeEqualStrings(provided, env.BOOTSTRAP_SECRET))) {
          return json({ error: "unauthorized" }, 401);
        }
        const body = await readJson<{ display_name?: string }>(request);
        const displayName = body?.display_name?.trim();
        if (!displayName || displayName.length > 32) {
          return json({ error: "invalid_display_name" }, 400);
        }
        const res = await stub.bootstrapAdmin(displayName);
        if ("error" in res) return json(res, 409);
        return json(res, 201);
      }

      // Resgate de convite de uso único
      if (request.method === "POST" && url.pathname === "/api/invites/redeem") {
        const body = await readJson<{ code?: string; display_name?: string }>(request);
        const code = body?.code?.trim();
        const displayName = body?.display_name?.trim();
        if (!code || !displayName || displayName.length > 32) {
          return json({ error: "invalid_request" }, 400);
        }
        const codeHash = await sha256Hex(code);
        const res = await stub.redeemInvite(codeHash, displayName);
        if ("error" in res) return json(res, 400);
        return json(res, 201);
      }

      // Todas as rotas abaixo exigem Bearer token válido
      const user = await requireAuth(request, env);
      if (!user) {
        return json({ error: "unauthorized" }, 401);
      }

      // WebSocket de presença e sinalização
      if (request.method === "GET" && url.pathname === "/api/ws") {
        const headers = new Headers(request.headers);
        headers.set("X-Disgracord-User-Id", user.userId);
        headers.set("X-Disgracord-Display-Name", encodeURIComponent(user.displayName));
        return stub.fetch(new Request(request, { headers }));
      }

      // Admin: criar convite de uso único (validade padrão 24h)
      if (request.method === "POST" && url.pathname === "/api/invites") {
        if (!user.isAdmin) return json({ error: "forbidden" }, 403);
        const body = await readJson<{ ttl_seconds?: number }>(request);
        const requestedTtl = body?.ttl_seconds ?? 86_400;
        if (!Number.isFinite(requestedTtl)) return json({ error: "invalid_ttl" }, 400);
        const ttl = Math.min(Math.max(requestedTtl, 60), 7 * 86_400);
        const invite = await stub.createInvite(user.userId, ttl);
        return json(invite, 201);
      }

      // Chat: histórico paginado (da mais antiga para a mais nova dentro da página)
      if (request.method === "GET" && url.pathname === "/api/messages") {
        const beforeSeq = positiveIntParam(url, "before_seq", null);
        const limit = positiveIntParam(url, "limit", DEFAULT_PAGE_SIZE);
        if (beforeSeq === undefined) return json({ error: "invalid_before_seq" }, 400);
        if (limit === undefined || limit > MAX_PAGE_SIZE) return json({ error: "invalid_limit" }, 400);
        return json(await stub.listMessages(beforeSeq, limit));
      }

      // Chat: enviar mensagem
      if (request.method === "POST" && url.pathname === "/api/messages") {
        const body = await readJson<ChatInput>(request);
        if (!body) return json({ error: "invalid_request" }, 400);
        const res = await stub.postMessage(user.userId, {
          body: body.body,
          reply_to: body.reply_to,
          media_id: body.media_id,
        });
        return "error" in res ? chatError(res.error) : json(res, 201);
      }

      // Chat: deletar mensagem (autor ou admin)
      if (request.method === "DELETE" && url.pathname.startsWith("/api/messages/")) {
        const id = url.pathname.slice("/api/messages/".length);
        const res = await stub.deleteMessage(user.userId, id);
        return "error" in res ? chatError(res.error) : json(res);
      }

      // Mídia privada no R2
      if (request.method === "POST" && url.pathname === "/api/media") {
        return uploadMedia(request, url, env, (media) => stub.registerMedia(user.userId, media));
      }
      if (request.method === "GET" && url.pathname.startsWith("/api/media/")) {
        return downloadMedia(url.pathname.slice("/api/media/".length), env);
      }

      // Admin: listar usuários
      if (request.method === "GET" && url.pathname === "/api/admin/users") {
        if (!user.isAdmin) return json({ error: "forbidden" }, 403);
        return json({ users: await stub.listUsers() });
      }

      // Admin: revogar usuário
      if (request.method === "POST" && url.pathname === "/api/admin/revoke") {
        if (!user.isAdmin) return json({ error: "forbidden" }, 403);
        const body = await readJson<{ user_id?: string }>(request);
        if (!body?.user_id) return json({ error: "missing_user_id" }, 400);
        const result = await stub.revokeUser(body.user_id);

        // O usuário já foi revogado no DO: falha no SFU não pode falhar a revogação.
        const sfuClosed = result.sfuSessionId
          ? await closeSessionTracks(env, result.sfuSessionId, result.mids, "revoked")
          : false;
        return json({ ...result, sfu_closed: sfuClosed });
      }

      // SFU: criar sessão + publicar track local de áudio
      if (request.method === "POST" && url.pathname === "/api/sfu/publish") {
        const sfu = requireSfuSecrets(env);
        if (!sfu) return json({ error: "sfu_not_configured" }, 503);

        const body = await readJson<{
          track_name?: string;
          mid?: string;
          offer?: SessionDescription;
          muted?: boolean;
          deafened?: boolean;
        }>(request);

        if (!body?.track_name || !body?.mid || !body?.offer?.sdp || body.offer.type !== "offer") {
          return json({ error: "invalid_publish_payload" }, 400);
        }

        const session = await createSfuSession(sfu.appId, sfu.appSecret);
        const published = await publishLocalTrack(
          sfu.appId,
          sfu.appSecret,
          session.sessionId,
          body.track_name,
          body.mid,
          body.offer,
        );

        const firstTrack = published.tracks[0];
        if (firstTrack?.errorCode) {
          return json(
            {
              error: "sfu_track_rejected",
              code: firstTrack.errorCode,
              description: firstTrack.errorDescription,
            },
            502,
          );
        }
        if (!published.sessionDescription) {
          return json({ error: "sfu_missing_answer" }, 502);
        }

        const { accepted, replaced } = await stub.registerVoiceSession(
          user.userId,
          user.displayName,
          session.sessionId,
          body.track_name,
          body.mid,
          body.muted === true,
          body.deafened === true,
        );
        if (!accepted) {
          // Revogado enquanto o SFU publicava: a track recém-criada não pode ficar ativa.
          await closeSessionTracks(env, session.sessionId, [body.mid], "revoked");
          return json({ error: "unauthorized" }, 401);
        }
        if (replaced) {
          // Não atrasa a resposta: o cliente ainda precisa concluir ICE/DTLS.
          ctx.waitUntil(
            closeSessionTracks(env, replaced.sfuSessionId, replaced.mids, "replaced"),
          );
        }

        return json({
          session_id: session.sessionId,
          track_name: body.track_name,
          answer: published.sessionDescription,
        });
      }

      // SFU: inscrever em tracks remotas (retorna SDP Offer para renegociação)
      if (request.method === "POST" && url.pathname === "/api/sfu/subscribe") {
        const sfu = requireSfuSecrets(env);
        if (!sfu) return json({ error: "sfu_not_configured" }, 503);

        const body = await readJson<{
          session_id?: string;
          tracks?: RemoteTrackInput[];
        }>(request);

        if (!body?.session_id || !Array.isArray(body.tracks) || body.tracks.length === 0) {
          return json({ error: "invalid_subscribe_payload" }, 400);
        }
        if (!(await stub.ownsSfuSession(user.userId, body.session_id))) {
          return json({ error: "session_not_owned" }, 403);
        }

        const result = await subscribeRemoteTracks(
          sfu.appId,
          sfu.appSecret,
          body.session_id,
          body.tracks,
        );

        const subscribed = result.tracks.flatMap((t, i) =>
          t.mid && !t.errorCode
            ? [
                {
                  mid: t.mid,
                  publisherSessionId: t.sessionId ?? body.tracks?.[i]?.publisher_session_id ?? "",
                  trackName: t.trackName ?? body.tracks?.[i]?.track_name ?? "",
                },
              ]
            : [],
        );
        if (!(await stub.recordSubscriptions(user.userId, body.session_id, subscribed))) {
          // Revogado ou sessão substituída durante a chamada ao SFU: não deixa a recepção ativa.
          await closeSessionTracks(
            env,
            body.session_id,
            subscribed.map((t) => t.mid),
            "revoked",
          );
          return json({ error: "session_not_owned" }, 403);
        }

        return json({
          requires_immediate_renegotiation: Boolean(result.requiresImmediateRenegotiation),
          offer: result.sessionDescription ?? null,
          tracks: result.tracks.map((t) => ({
            publisher_session_id: t.sessionId ?? "",
            track_name: t.trackName ?? "",
            mid: t.mid ?? null,
            error_code: t.errorCode ?? null,
            error_description: t.errorDescription ?? null,
          })),
        });
      }

      // SFU: concluir renegociação enviando SDP Answer do cliente
      if (request.method === "PUT" && url.pathname === "/api/sfu/renegotiate") {
        const sfu = requireSfuSecrets(env);
        if (!sfu) return json({ error: "sfu_not_configured" }, 503);

        const body = await readJson<{
          session_id?: string;
          answer?: SessionDescription;
        }>(request);

        if (!body?.session_id || !body?.answer?.sdp || body.answer.type !== "answer") {
          return json({ error: "invalid_renegotiate_payload" }, 400);
        }
        if (!(await stub.ownsSfuSession(user.userId, body.session_id))) {
          return json({ error: "session_not_owned" }, 403);
        }

        await renegotiateSfuSession(sfu.appId, sfu.appSecret, body.session_id, body.answer);
        return json({ ok: true });
      }

      // SFU: fechar tracks específicas de uma sessão
      if (request.method === "PUT" && url.pathname === "/api/sfu/tracks/close") {
        const sfu = requireSfuSecrets(env);
        if (!sfu) return json({ error: "sfu_not_configured" }, 503);

        const body = await readJson<{
          session_id?: string;
          mids?: string[];
          force?: boolean;
        }>(request);

        if (!body?.session_id || !Array.isArray(body.mids) || body.mids.length === 0 || !body.mids.every((mid) => typeof mid === "string")) {
          return json({ error: "invalid_close_payload" }, 400);
        }
        if (!(await stub.ownsSfuSession(user.userId, body.session_id))) {
          return json({ error: "session_not_owned" }, 403);
        }

        const failedMids = new Set<string | undefined>();
        try {
          const closed = await closeSfuTracks(
            sfu.appId,
            sfu.appSecret,
            body.session_id,
            body.mids,
            body.force ?? true,
          );
          for (const track of closed.tracks ?? []) {
            if (track.errorCode) failedMids.add(track.mid);
          }
        } catch (err) {
          // 410 Gone: a sessão já terminou no SFU, então os `mid`s já estão fechados.
          if (!(err instanceof SfuError && err.status === 410)) throw err;
        }
        // Um `mid` que o SFU não fechou continua registrado para a limpeza da sessão.
        await stub.removeSubscriptions(
          user.userId,
          body.session_id,
          body.mids.filter((mid) => !failedMids.has(mid)),
        );
        return json({ ok: true });
      }

      return json({ error: "not_found" }, 404);
    } catch (err) {
      if (err instanceof SfuError) {
        console.error(JSON.stringify({ event: "sfu_error", status: err.status }));
        return json({ error: "sfu_upstream_error", detail: err.message }, 502);
      }
      // Só o nome: a mensagem pode conter trechos de payload (ex: erro de parse de SDP/JSON).
      const name = err instanceof Error ? err.name : "unknown";
      console.error(JSON.stringify({ event: "internal_error", name }));
      return json({ error: "internal_error" }, 500);
    }
  },
};
