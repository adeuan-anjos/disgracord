/**
 * Cliente REST para a API do Cloudflare Realtime SFU (antigo Cloudflare Calls).
 *
 * Nunca logue `appSecret` nem payloads SDP completos.
 */

const SFU_BASE = "https://rtc.live.cloudflare.com/v1/apps";

export interface SessionDescription {
  type: "offer" | "answer";
  sdp: string;
}

export interface CreateSessionResponse {
  sessionId: string;
}

export interface PublishLocalTrackResponse {
  requiresImmediateRenegotiation?: boolean;
  sessionDescription?: SessionDescription;
  tracks: Array<{
    location?: string;
    mid?: string;
    trackName?: string;
    errorCode?: string;
    errorDescription?: string;
  }>;
}

export interface RemoteTrackInput {
  publisher_session_id: string;
  track_name: string;
}

export interface SubscribeRemoteTracksResponse {
  requiresImmediateRenegotiation?: boolean;
  sessionDescription?: SessionDescription;
  tracks: Array<{
    location?: string;
    sessionId?: string;
    trackName?: string;
    mid?: string;
    errorCode?: string;
    errorDescription?: string;
  }>;
}

export interface CloseTracksResponse {
  tracks?: Array<{
    mid?: string;
    errorCode?: string;
    errorDescription?: string;
  }>;
}

export class SfuError extends Error {
  constructor(
    public readonly status: number,
    message: string,
  ) {
    super(message);
    this.name = "SfuError";
  }
}

async function sfuFetch<T>(
  appId: string,
  appSecret: string,
  path: string,
  init: RequestInit,
): Promise<T> {
  const url = `${SFU_BASE}/${encodeURIComponent(appId)}${path}`;
  const res = await fetch(url, {
    ...init,
    headers: {
      Authorization: `Bearer ${appSecret}`,
      ...(init.body ? { "Content-Type": "application/json" } : {}),
      ...(init.headers ?? {}),
    },
  });

  if (!res.ok) {
    const body = await res.text().catch(() => "");
    throw new SfuError(res.status, `SFU ${init.method ?? "GET"} ${path} falhou (${res.status}): ${body.slice(0, 300)}`);
  }

  return (await res.json()) as T;
}

export async function createSfuSession(
  appId: string,
  appSecret: string,
): Promise<CreateSessionResponse> {
  // Sem oferta SDP inicial, a API documenta o POST sem corpo.
  return sfuFetch<CreateSessionResponse>(appId, appSecret, "/sessions/new", {
    method: "POST",
  });
}

export async function publishLocalTrack(
  appId: string,
  appSecret: string,
  sessionId: string,
  trackName: string,
  mid: string,
  offer: SessionDescription,
): Promise<PublishLocalTrackResponse> {
  return sfuFetch<PublishLocalTrackResponse>(
    appId,
    appSecret,
    `/sessions/${encodeURIComponent(sessionId)}/tracks/new`,
    {
      method: "POST",
      body: JSON.stringify({
        sessionDescription: offer,
        tracks: [
          {
            location: "local",
            mid,
            trackName,
          },
        ],
      }),
    },
  );
}

export async function subscribeRemoteTracks(
  appId: string,
  appSecret: string,
  sessionId: string,
  tracks: RemoteTrackInput[],
): Promise<SubscribeRemoteTracksResponse> {
  return sfuFetch<SubscribeRemoteTracksResponse>(
    appId,
    appSecret,
    `/sessions/${encodeURIComponent(sessionId)}/tracks/new`,
    {
      method: "POST",
      body: JSON.stringify({
        tracks: tracks.map((t) => ({
          location: "remote",
          sessionId: t.publisher_session_id,
          trackName: t.track_name,
        })),
      }),
    },
  );
}

export async function renegotiateSfuSession(
  appId: string,
  appSecret: string,
  sessionId: string,
  answer: SessionDescription,
): Promise<void> {
  await sfuFetch<unknown>(
    appId,
    appSecret,
    `/sessions/${encodeURIComponent(sessionId)}/renegotiate`,
    {
      method: "PUT",
      body: JSON.stringify({
        sessionDescription: answer,
      }),
    },
  );
}

export async function closeSfuTracks(
  appId: string,
  appSecret: string,
  sessionId: string,
  mids: string[],
  force: boolean,
  signal?: AbortSignal,
): Promise<CloseTracksResponse> {
  return sfuFetch<CloseTracksResponse>(
    appId,
    appSecret,
    `/sessions/${encodeURIComponent(sessionId)}/tracks/close`,
    {
      method: "PUT",
      body: JSON.stringify({
        tracks: mids.map((mid) => ({ mid })),
        force,
      }),
      signal,
    },
  );
}

/** Limite para o SFU responder a um fechamento em segundo plano. */
const CLOSE_TIMEOUT_MS = 10_000;

/** Espera antes da segunda e última tentativa de fechamento. */
const CLOSE_RETRY_MS = 1_000;

/** Máximo de tracks por chamada aceito pela API do SFU. */
const MAX_TRACKS_PER_CALL = 64;

export interface SfuSecrets {
  SFU_APP_ID?: string;
  SFU_APP_SECRET?: string;
}

export function requireSfuSecrets(
  env: SfuSecrets,
): { appId: string; appSecret: string } | null {
  if (!env.SFU_APP_ID || !env.SFU_APP_SECRET) return null;
  return { appId: env.SFU_APP_ID, appSecret: env.SFU_APP_SECRET };
}

/** Sessão já removida do banco, com os `mid`s que ainda precisam ser fechados no SFU. */
export interface ClosedSession {
  sfuSessionId: string;
  mids: string[];
}

type CloseReason = "leave" | "ghost" | "replaced" | "revoked" | "rejected";

/**
 * Fecha as tracks (envio e recepção) de uma sessão já descartada pelo servidor.
 *
 * Nunca lança: o estado da sala já mudou e uma falha no SFU não pode revertê-lo.
 * Retorna `true` se o SFU confirmou todos os fechamentos ou se a sessão já não existe.
 */
export async function closeSessionTracks(
  secrets: SfuSecrets,
  sessionId: string,
  mids: string[],
  reason: CloseReason,
): Promise<boolean> {
  const { SFU_APP_ID: appId, SFU_APP_SECRET: appSecret } = secrets;
  if (!appId || !appSecret || mids.length === 0) return false;

  let allClosed = true;
  for (let i = 0; i < mids.length; i += MAX_TRACKS_PER_CALL) {
    const batch = mids.slice(i, i + MAX_TRACKS_PER_CALL);
    const close = () => tryCloseTracks(appId, appSecret, sessionId, batch, reason);
    if (await close()) continue;
    // Uma falha passageira deixaria a track ativa, e cobrada, até o cliente sair.
    await new Promise((resolve) => setTimeout(resolve, CLOSE_RETRY_MS));
    if (!(await close())) allClosed = false;
  }
  return allClosed;
}

async function tryCloseTracks(
  appId: string,
  appSecret: string,
  sessionId: string,
  mids: string[],
  reason: CloseReason,
): Promise<boolean> {
  try {
    const signal = AbortSignal.timeout(CLOSE_TIMEOUT_MS);
    const closed = await closeSfuTracks(appId, appSecret, sessionId, mids, true, signal);
    // O SFU pode responder 200 com erro por track. `close_track_error` é track já fechada.
    const rejected = closed.tracks?.some(
      (track) => track.errorCode && track.errorCode !== "close_track_error",
    );
    if (rejected) console.error(JSON.stringify({ event: "sfu_close_rejected", reason }));
    return !rejected;
  } catch (err) {
    const status = err instanceof SfuError ? err.status : null;
    // O cliente costuma encerrar o DTLS antes (ao sair ou ao ser avisado da
    // revogação); o SFU então responde 410 Gone e não há mais nada a fechar.
    if (status === 410) return true;
    console.error(JSON.stringify({ event: "sfu_close_failed", reason, status }));
    return false;
  }
}

/** Fecha várias sessões em paralelo; como `closeSessionTracks`, nunca lança. */
export async function closeSessions(
  secrets: SfuSecrets,
  sessions: ClosedSession[],
  reason: CloseReason,
): Promise<boolean> {
  const results = await Promise.all(
    sessions.map((s) => closeSessionTracks(secrets, s.sfuSessionId, s.mids, reason)),
  );
  return results.every(Boolean);
}
