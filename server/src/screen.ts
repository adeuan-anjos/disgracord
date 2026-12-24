/**
 * Rotas do compartilhamento de tela. Cada envio e cada recepção tem a própria sessão no SFU,
 * separada da de voz e registrada no Durable Object.
 */
import { json, readJson } from "./http.ts";
import type { Env, RoomDurableObject } from "./room_do.ts";
import {
  closeSessionTracks,
  closeSessions,
  createSfuSession,
  publishLocalTrack,
  renegotiateSfuSession,
  requireSfuSecrets,
  subscribeRemoteTracks,
  type SessionDescription,
} from "./sfu.ts";

const SCREEN_TRACK = "screen";

/** Status HTTP das recusas do Durable Object. */
const REJECTION_STATUS = { unauthorized: 401, not_in_voice: 409, not_sharing: 404 } as const;

interface ScreenBody {
  mid?: unknown;
  offer?: Partial<SessionDescription>;
  answer?: Partial<SessionDescription>;
  user_id?: unknown;
  session_id?: unknown;
}

function isDescription(
  value: Partial<SessionDescription> | undefined,
  type: SessionDescription["type"],
): value is SessionDescription {
  return value?.type === type && typeof value.sdp === "string" && value.sdp !== "";
}

function trackRejected(track: { errorCode?: string; errorDescription?: string } | undefined) {
  return json(
    {
      error: "sfu_track_rejected",
      code: track?.errorCode ?? null,
      description: track?.errorDescription ?? null,
    },
    502,
  );
}

/** `null` se a rota não for de tela. `authSessionId` é a sessão do Better Auth. */
export async function handleScreen(
  request: Request,
  url: URL,
  env: Env,
  ctx: ExecutionContext,
  room: DurableObjectStub<RoomDurableObject>,
  userId: string,
  authSessionId: string,
): Promise<Response | null> {
  const route = `${request.method} ${url.pathname}`;
  switch (route) {
    case "POST /api/screen/publish":
    case "POST /api/screen/watch":
    case "PUT /api/screen/renegotiate":
    case "POST /api/screen/stop":
      break;
    default:
      return null;
  }

  const sfu = requireSfuSecrets(env);
  if (!sfu) return json({ error: "sfu_not_configured" }, 503);
  const body = await readJson<ScreenBody>(request);

  if (route === "POST /api/screen/publish") {
    const mid = body?.mid;
    const offer = body?.offer;
    if (typeof mid !== "string" || mid === "" || !isDescription(offer, "offer")) {
      return json({ error: "invalid_publish_payload" }, 400);
    }
    // Antes de gastar uma sessão no SFU; `registerScreenShare` confere de novo.
    if (!(await room.canShareScreen(userId, authSessionId))) return json({ error: "not_in_voice" }, 409);

    const { sessionId } = await createSfuSession(sfu.appId, sfu.appSecret);
    const published = await publishLocalTrack(
      sfu.appId,
      sfu.appSecret,
      sessionId,
      SCREEN_TRACK,
      mid,
      offer,
    );
    const track = published.tracks[0];
    if (track?.errorCode) return trackRejected(track);
    if (!published.sessionDescription) return json({ error: "sfu_missing_answer" }, 502);

    const result = await room.registerScreenShare(userId, authSessionId, sessionId, mid);
    if ("error" in result) {
      // Revogado ou fora da voz enquanto o SFU publicava: a track não pode ficar ativa.
      await closeSessionTracks(env, sessionId, [mid], "rejected");
      return json({ error: result.error }, REJECTION_STATUS[result.error]);
    }
    // Não atrasa a resposta: o cliente ainda precisa concluir ICE/DTLS.
    ctx.waitUntil(closeSessions(env, result.closed, "replaced"));
    return json({
      session_id: sessionId,
      track_name: SCREEN_TRACK,
      answer: published.sessionDescription,
    });
  }

  if (route === "POST /api/screen/watch") {
    const publisherId = body?.user_id;
    if (typeof publisherId !== "string") return json({ error: "missing_user_id" }, 400);
    if (publisherId === userId) return json({ error: "cannot_watch_self" }, 400);
    const publisherSessionId = await room.getScreenSession(publisherId);
    if (!publisherSessionId) return json({ error: "not_sharing" }, 404);

    const { sessionId } = await createSfuSession(sfu.appId, sfu.appSecret);
    const subscribed = await subscribeRemoteTracks(sfu.appId, sfu.appSecret, sessionId, [
      { publisher_session_id: publisherSessionId, track_name: SCREEN_TRACK },
    ]);
    // Sem mídia do publicador (ainda conectando, por exemplo), o SFU responde 200 com
    // `empty_track_error` ou `not_found_track_error` na track; o cliente tenta de novo.
    const track = subscribed.tracks[0];
    if (!track?.mid || track.errorCode) return trackRejected(track);
    if (!subscribed.sessionDescription) {
      await closeSessionTracks(env, sessionId, [track.mid], "rejected");
      return json({ error: "sfu_missing_offer" }, 502);
    }

    const result = await room.registerScreenView(
      userId,
      authSessionId,
      sessionId,
      track.mid,
      publisherSessionId,
    );
    if ("error" in result) {
      await closeSessionTracks(env, sessionId, [track.mid], "rejected");
      return json({ error: result.error }, REJECTION_STATUS[result.error]);
    }
    ctx.waitUntil(closeSessions(env, result.closed, "replaced"));
    return json({
      session_id: sessionId,
      publisher_session_id: publisherSessionId,
      offer: subscribed.sessionDescription,
    });
  }

  const sessionId = body?.session_id;

  if (route === "PUT /api/screen/renegotiate") {
    const answer = body?.answer;
    if (typeof sessionId !== "string" || !isDescription(answer, "answer")) {
      return json({ error: "invalid_renegotiate_payload" }, 400);
    }
    const mid = await room.ownedScreenMid(userId, sessionId);
    if (mid === null) return json({ error: "session_not_owned" }, 403);

    await renegotiateSfuSession(sfu.appId, sfu.appSecret, sessionId, answer);
    // Encerrada durante a chamada: o fechamento pode ter chegado ao SFU antes da conexão.
    if ((await room.ownedScreenMid(userId, sessionId)) === null) {
      await closeSessionTracks(env, sessionId, [mid], "rejected");
      return json({ error: "session_not_owned" }, 403);
    }
    return json({ ok: true });
  }

  if (typeof sessionId !== "string") return json({ error: "missing_session_id" }, 400);
  const closed = await room.stopScreenSession(userId, sessionId);
  if (!closed) return json({ error: "session_not_owned" }, 403);
  ctx.waitUntil(closeSessions(env, closed, "leave"));
  return json({ ok: true });
}
