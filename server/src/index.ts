import { bearerSession, createAuth, endSession, endUserSessions } from "./auth.ts";
import {
  completeLogin,
  exchangeCode,
  failurePage,
  loginRateLimited,
  startLogin,
  withLoginHeaders,
} from "./desktop.ts";
import { json, readJson } from "./http.ts";
import { downloadImage, uploadAvatar, uploadMedia } from "./media.ts";
import { parseBio, parseDisplayName, parseEmail } from "./profile.ts";
import {
  PROTOCOL_VERSION,
  RoomDurableObject,
  type ChatInput,
  type Env,
} from "./room_do.ts";
import { handleScreen } from "./screen.ts";
import {
  SfuError,
  closeSessionTracks,
  closeSessions,
  closeSfuTracks,
  createSfuSession,
  publishLocalTrack,
  renegotiateSfuSession,
  requireSfuSecrets,
  subscribeRemoteTracks,
  type RemoteTrackInput,
  type SessionDescription,
} from "./sfu.ts";

export { RoomDurableObject };

const ROOM_NAME = "squad-v1";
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

/** O domínio público atende por HTTPS; em HTTP só o `wrangler dev`. */
function isInsecure(url: URL): boolean {
  return url.protocol === "http:" && !["localhost", "127.0.0.1"].includes(url.hostname);
}

/**
 * Rotas públicas do login. São as únicas que chegam ao Better Auth: cadastro por e-mail,
 * edição de usuário e o restante das rotas dele respondem 404.
 */
async function handleLogin(request: Request, url: URL, env: Env): Promise<Response | null> {
  const route = `${request.method} ${url.pathname}`;
  const isBrowserPage = route !== "POST /desktop/token";
  switch (route) {
    case "GET /desktop/login":
    case "GET /desktop/complete":
    case "GET /api/auth/callback/google":
    case "POST /desktop/token":
      break;
    default:
      return /^\/(api\/auth|desktop)(\/|$)/.test(url.pathname) ? json({ error: "not_found" }, 404) : null;
  }

  if (isInsecure(url)) {
    // Sem HTTPS o navegador descartaria os cookies `Secure` do login.
    if (!isBrowserPage) return json({ error: "https_required" }, 400);
    url.protocol = "https:";
    return Response.redirect(url.href, 302);
  }
  if (await loginRateLimited(request, url, env)) return json({ error: "rate_limited" }, 429);
  const room = env.ROOM_DO.getByName(ROOM_NAME);
  const auth = createAuth(env, url.origin, room);
  if (!auth) return json({ error: "auth_not_configured" }, 503);

  try {
    switch (route) {
      case "GET /desktop/login":
        return await startLogin(url, auth);
      case "GET /desktop/complete":
        return await completeLogin(request, url, auth, room);
      case "GET /api/auth/callback/google": {
        const response = await auth.handler(request);
        // O callback sempre redireciona; qualquer outra coisa é falha interna.
        return response.status === 302 ? response : failurePage(500);
      }
      default:
        return await exchangeCode(request, auth, room);
    }
  } catch (err) {
    if (!isBrowserPage) throw err;
    const name = err instanceof Error ? err.name : "unknown";
    console.error(JSON.stringify({ event: "login_failed", name }));
    return failurePage(500);
  }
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

      const login = await handleLogin(request, url, env);
      if (login) return withLoginHeaders(login);

      // Todas as rotas abaixo exigem uma sessão válida e, menos o logout, um membro com acesso
      const auth = createAuth(env, url.origin, stub);
      if (!auth) return json({ error: "auth_not_configured" }, 503);
      const session = await bearerSession(auth, request);
      if (!session) return json({ error: "unauthorized" }, 401);

      // Encerra só esta sessão; as de outros computadores continuam. Vale também para quem
      // perdeu o acesso: a sessão não pode voltar a valer se a pessoa for liberada de novo.
      if (request.method === "POST" && url.pathname === "/api/logout") {
        await endSession(auth, session.token);
        const closed = await stub.endLoginSession(session.userId, session.id);
        ctx.waitUntil(closeSessions(env, closed, "leave"));
        return json({ ok: true });
      }

      const user = await stub.getProfile(session.userId);
      if (!user) return json({ error: "unauthorized" }, 401);
      const isAdmin = user.role === "admin";

      // Perfil próprio
      if (url.pathname === "/api/me") {
        if (request.method === "GET") return json(user);
        if (request.method === "PATCH") {
          const body = await readJson<{ display_name?: unknown; bio?: unknown }>(request);
          if (body === null || typeof body !== "object") return json({ error: "invalid_request" }, 400);
          const displayName =
            body.display_name === undefined ? undefined : parseDisplayName(body.display_name);
          if (displayName === null) return json({ error: "invalid_display_name" }, 400);
          const bio = body.bio === undefined ? undefined : parseBio(body.bio);
          if (bio === null) return json({ error: "invalid_bio" }, 400);
          const updated = await stub.updateProfile(user.user_id, { displayName, bio });
          return updated ? json(updated) : json({ error: "unauthorized" }, 401);
        }
      }
      if (url.pathname === "/api/me/avatar") {
        if (request.method === "PUT") {
          const result = await uploadAvatar(request, url, env, (avatarId) =>
            stub.setAvatar(user.user_id, avatarId),
          );
          return result instanceof Response ? result : json(result);
        }
        if (request.method === "DELETE") {
          const updated = await stub.setAvatar(user.user_id, null);
          return updated ? json(updated) : json({ error: "unauthorized" }, 401);
        }
      }
      if (request.method === "GET" && url.pathname.startsWith("/api/avatars/")) {
        return downloadImage("avatars", url.pathname.slice("/api/avatars/".length), env);
      }

      // WebSocket de presença e sinalização
      if (request.method === "GET" && url.pathname === "/api/ws") {
        const headers = new Headers(request.headers);
        headers.delete("Authorization"); // o DO não precisa do token
        headers.set("X-Disgracord-User-Id", user.user_id);
        headers.set("X-Disgracord-Session-Id", session.id);
        return stub.fetch(new Request(request, { headers }));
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
        const res = await stub.postMessage(user.user_id, {
          body: body.body,
          reply_to: body.reply_to,
          media_id: body.media_id,
        });
        return "error" in res ? chatError(res.error) : json(res, 201);
      }

      // Chat: deletar mensagem (autor ou admin)
      if (request.method === "DELETE" && url.pathname.startsWith("/api/messages/")) {
        const id = url.pathname.slice("/api/messages/".length);
        const res = await stub.deleteMessage(user.user_id, id);
        return "error" in res ? chatError(res.error) : json(res);
      }

      // Mídia privada no R2
      if (request.method === "POST" && url.pathname === "/api/media") {
        return uploadMedia(request, url, env, (media) => stub.registerMedia(user.user_id, media));
      }
      if (request.method === "GET" && url.pathname.startsWith("/api/media/")) {
        return downloadImage("media", url.pathname.slice("/api/media/".length), env);
      }

      // Admin: listar usuários
      if (request.method === "GET" && url.pathname === "/api/admin/users") {
        if (!isAdmin) return json({ error: "forbidden" }, 403);
        return json({ users: await stub.listUsers() });
      }

      // Admin: revogar usuário
      if (request.method === "POST" && url.pathname === "/api/admin/revoke") {
        if (!isAdmin) return json({ error: "forbidden" }, 403);
        const body = await readJson<{ user_id?: string }>(request);
        if (typeof body?.user_id !== "string") return json({ error: "missing_user_id" }, 400);
        const result = await stub.revokeUser(body.user_id);
        if ("error" in result) return json(result, result.error === "user_not_found" ? 404 : 400);

        // O DO já nega o acesso a cada requisição: falha aqui também não desfaz a revogação.
        try {
          await endUserSessions(auth, body.user_id);
        } catch {
          console.error(JSON.stringify({ event: "revoke_sessions_failed" }));
        }

        // O usuário já foi revogado no DO: falha no SFU não pode falhar a revogação.
        const { screens, ...voice } = result;
        const sessions = voice.sfuSessionId
          ? [{ sfuSessionId: voice.sfuSessionId, mids: voice.mids }, ...screens]
          : screens;
        const sfuClosed = sessions.length > 0 && (await closeSessions(env, sessions, "revoked"));
        return json({ ...voice, sfu_closed: sfuClosed });
      }

      // Admin: restaurar usuário revogado (ele precisa entrar de novo)
      if (request.method === "POST" && url.pathname === "/api/admin/restore") {
        if (!isAdmin) return json({ error: "forbidden" }, 403);
        const body = await readJson<{ user_id?: string }>(request);
        if (typeof body?.user_id !== "string") return json({ error: "missing_user_id" }, 400);
        // Antes de liberar: nenhuma sessão de antes da revogação pode voltar a valer.
        await endUserSessions(auth, body.user_id);
        const result = await stub.restoreUser(body.user_id);
        return json(result, "error" in result ? 404 : 200);
      }

      // Admin: pedidos de entrada
      if (request.method === "GET" && url.pathname === "/api/admin/requests") {
        if (!isAdmin) return json({ error: "forbidden" }, 403);
        return json({ requests: await stub.listAccessRequests() });
      }

      // Admin: aprovar ou recusar um pedido de entrada
      if (
        request.method === "POST" &&
        (url.pathname === "/api/admin/approve" || url.pathname === "/api/admin/refuse")
      ) {
        if (!isAdmin) return json({ error: "forbidden" }, 403);
        const body = await readJson<{ email?: unknown }>(request);
        const email = parseEmail(body?.email);
        if (email === null) return json({ error: "missing_email" }, 400);
        const result = url.pathname.endsWith("/approve")
          ? await stub.approveAccess(email)
          : await stub.refuseAccess(email);
        return json(result, "error" in result ? 404 : 200);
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

        const created = await createSfuSession(sfu.appId, sfu.appSecret);
        const published = await publishLocalTrack(
          sfu.appId,
          sfu.appSecret,
          created.sessionId,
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
          user.user_id,
          session.id,
          created.sessionId,
          body.track_name,
          body.mid,
          body.muted === true,
          body.deafened === true,
        );
        if (!accepted) {
          // Revogado ou deslogado enquanto o SFU publicava: a track nova não pode ficar ativa.
          await closeSessionTracks(env, created.sessionId, [body.mid], "revoked");
          return json({ error: "unauthorized" }, 401);
        }
        // Não atrasa a resposta: o cliente ainda precisa concluir ICE/DTLS.
        ctx.waitUntil(closeSessions(env, replaced, "replaced"));

        return json({
          session_id: created.sessionId,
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
        if (!(await stub.ownsSfuSession(user.user_id, body.session_id))) {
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
        if (!(await stub.recordSubscriptions(user.user_id, body.session_id, subscribed))) {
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
        if (!(await stub.ownsSfuSession(user.user_id, body.session_id))) {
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
        if (!(await stub.ownsSfuSession(user.user_id, body.session_id))) {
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
          user.user_id,
          body.session_id,
          body.mids.filter((mid) => !failedMids.has(mid)),
        );
        return json({ ok: true });
      }

      const screen = await handleScreen(
        request,
        url,
        env,
        ctx,
        stub,
        user.user_id,
        session.id,
      );
      if (screen) return screen;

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
