import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import { api, connect, login, mockSfu, person, room, worker } from "./harness.ts";

const offer = { type: "offer", sdp: "v=0" };
const answer = { type: "answer", sdp: "v=0" };

let sessions = 0;
/** Sessões ainda abertas no SFU simulado, com os `mid`s. */
const open = new Map<string, Set<string>>();
let trackError: string | null = null;
/** Roda durante a próxima criação de track, para provocar corridas. */
let duringTracksNew: (() => Promise<unknown>) | null = null;

mockSfu(async (method, path, body) => {
  if (path === "/sessions/new") {
    const sessionId = `sfu-${++sessions}`;
    open.set(sessionId, new Set());
    return Response.json({ sessionId });
  }
  const [, sessionId, action] = /^\/sessions\/([^/]+)\/(.+)$/.exec(path)!;
  const mids = open.get(sessionId!)!;
  if (action === "tracks/new") {
    const hook = duringTracksNew;
    duringTracksNew = null;
    await hook?.();
    const [track] = body.tracks;
    if (trackError) return Response.json({ tracks: [{ ...track, errorCode: trackError }] });
    const mid = track.mid ?? "0";
    mids.add(mid);
    const local = track.location === "local";
    return Response.json({ sessionDescription: local ? answer : offer, tracks: [{ ...track, mid }] });
  }
  if (action === "tracks/close") {
    for (const { mid } of body.tracks) mids.delete(mid);
    return Response.json({ tracks: body.tracks });
  }
  assert.equal(`${method} ${action}`, "PUT renegotiate");
  return Response.json({});
});

beforeEach(() => {
  trackError = null;
});

async function call(token: string, method: string, path: string, body: unknown) {
  const response = await api(token, method, path, body);
  return { status: response.status, body: (await response.json()) as any };
}

const publish = (token: string) => call(token, "POST", "/api/screen/publish", { mid: "0", offer });
const watch = (token: string, user_id: string) => call(token, "POST", "/api/screen/watch", { user_id });
const stop = (token: string, session_id: string) => call(token, "POST", "/api/screen/stop", { session_id });
async function joinVoice(token: string): Promise<string> {
  const voice = await call(token, "POST", "/api/sfu/publish", { track_name: "mic", mid: "0", offer });
  assert.equal(voice.status, 200);
  return voice.body.session_id;
}

/** Os fechamentos em segundo plano terminam logo depois da resposta. */
async function assertClosed(...ids: string[]) {
  for (let i = 0; i < 100 && ids.some((id) => open.get(id)!.size > 0); i++) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert.deepEqual(ids.filter((id) => open.get(id)!.size > 0), []);
}

const storage = (): Promise<any> =>
  worker.getDurableObjectStorage("ROOM_DO", { name: "squad-v1" });

async function participant(userId: string) {
  const participants = await (await room()).buildParticipants();
  return participants.find((p: any) => p.user_id === userId);
}

/** Simula o fim da espera de 45 s: vence o que já está marcado e dispara o alarm. */
async function expireDisconnected(token: string) {
  for (const table of ["voice_sessions", "screen_views"]) {
    await (await storage()).exec(`UPDATE ${table} SET disconnected_at = 0 WHERE disconnected_at IS NOT NULL`);
  }
  // Enviar uma mensagem reagenda o alarm, que dispara na hora para o que já venceu.
  await api(token, "POST", "/api/messages", { body: "oi" });
}

async function screenOf(userId: string) {
  return (await participant(userId)).screen;
}

test("publicar, assistir, renegociar e parar", async () => {
  const [ana, bia] = [await login(person("ana")), await login(person("bia"))];
  const before = sessions;
  assert.deepEqual(await publish(ana.token), { status: 409, body: { error: "not_in_voice" } });
  assert.equal(sessions, before, "sem voz não gasta sessão no SFU");
  assert.deepEqual(await watch(bia.token, ana.user.user_id), { status: 404, body: { error: "not_sharing" } });

  await joinVoice(ana.token);
  const { ws, next } = await connect(bia.token);
  const share = await publish(ana.token);
  assert.deepEqual([share.status, share.body.track_name, share.body.answer], [200, "screen", answer]);
  const id = share.body.session_id;
  const shared = await next(
    (m) => m.type === "presence_snapshot" && m.participants.some((p: any) => p.screen?.session_id === id),
  );
  assert.equal(typeof shared.participants.find((p: any) => p.screen).screen.started_at, "number");
  assert.equal((await watch(ana.token, ana.user.user_id)).body.error, "cannot_watch_self");

  trackError = "empty_track_error";
  const early = await watch(bia.token, ana.user.user_id);
  assert.deepEqual([early.status, early.body.error], [502, "sfu_track_rejected"]);
  trackError = null;

  const orphan = await watch(bia.token, ana.user.user_id);
  const view = await watch(bia.token, ana.user.user_id);
  assert.deepEqual([view.body.publisher_session_id, view.body.offer], [id, offer]);
  await assertClosed(orphan.body.session_id);

  const renegotiate = (token: string) =>
    call(token, "PUT", "/api/screen/renegotiate", { session_id: view.body.session_id, answer });
  assert.equal((await renegotiate(ana.token)).status, 403);
  assert.deepEqual(await renegotiate(bia.token), { status: 200, body: { ok: true } });
  assert.equal((await stop(bia.token, id)).status, 403);
  assert.notEqual(await screenOf(ana.user.user_id), null);

  // Publicar de novo substitui o anterior e encerra quem o assistia.
  const again = await publish(ana.token);
  await assertClosed(id, view.body.session_id);
  const lastView = await watch(bia.token, ana.user.user_id);
  assert.equal((await stop(ana.token, again.body.session_id)).status, 200);
  await assertClosed(again.body.session_id, lastView.body.session_id);
  assert.equal(await screenOf(ana.user.user_id), null);
  ws.close();
});

test("reconexão da voz preserva a tela; sair, logout e revogação encerram", async () => {
  const [caio, duda] = [await login(person("caio")), await login(person("duda"))];
  const admin = await login(person("admin"));
  const oldVoice = await joinVoice(caio.token);
  await joinVoice(duda.token);
  const { ws } = await connect(caio.token);
  const share = await publish(caio.token);
  const dudaShare = await publish(duda.token);
  const incoming = await watch(duda.token, caio.user.user_id);
  const own = await watch(caio.token, duda.user.user_id);

  const newVoice = await joinVoice(caio.token);
  await assertClosed(oldVoice);
  assert.equal((await screenOf(caio.user.user_id)).session_id, share.body.session_id);
  assert.equal(open.get(share.body.session_id)!.size, 1);

  ws.send(JSON.stringify({ type: "voice_leave" }));
  await assertClosed(newVoice, share.body.session_id, incoming.body.session_id, own.body.session_id);
  assert.equal(await screenOf(caio.user.user_id), null);
  assert.equal((await screenOf(duda.user.user_id)).session_id, dudaShare.body.session_id);

  // Sair da voz enquanto o SFU publica: a track nova é recusada e fechada.
  await joinVoice(caio.token);
  const [voice] = await (await storage()).exec(
    `SELECT auth_session_id AS login FROM voice_sessions WHERE user_id = '${caio.user.user_id}'`,
  );
  duringTracksNew = async () => (await room()).clearVoiceSession(caio.user.user_id, voice.login);
  assert.deepEqual(await publish(caio.token), { status: 409, body: { error: "not_in_voice" } });
  await assertClosed(`sfu-${sessions}`);

  const last = await watch(caio.token, duda.user.user_id);
  assert.equal((await api(caio.token, "POST", "/api/logout")).status, 200);
  await assertClosed(last.body.session_id);
  assert.equal(open.get(dudaShare.body.session_id)!.size, 1);

  const revoked = await call(admin.token, "POST", "/api/admin/revoke", { user_id: duda.user.user_id });
  assert.deepEqual([revoked.status, revoked.body.sfu_closed], [200, true]);
  await assertClosed(dudaShare.body.session_id);
});

test("queda do socket marca e expira a tela e as recepções", async () => {
  const [enzo, fabi] = [await login(person("enzo")), await login(person("fabi"))];
  const enzoWs = (await connect(enzo.token)).ws;
  const fabiWs = (await connect(fabi.token)).ws;
  await joinVoice(enzo.token);
  const share = await publish(enzo.token);
  const view = await watch(fabi.token, enzo.user.user_id);
  const marked = async (table: string, userId: string) => {
    for (let i = 0; i < 100; i++) {
      const [row] = await (await storage()).exec(
        `SELECT disconnected_at AS at FROM ${table} WHERE user_id = '${userId}'`,
      );
      if (row.at !== null) return;
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    assert.fail(`${table} sem disconnected_at`);
  };

  // Quem só assiste e some perde a recepção, sem afetar quem compartilha.
  fabiWs.close();
  await marked("screen_views", fabi.user.user_id);
  await expireDisconnected(fabi.token);
  await assertClosed(view.body.session_id);
  assert.notEqual(await screenOf(enzo.user.user_id), null);

  enzoWs.close();
  await marked("voice_sessions", enzo.user.user_id);
  await expireDisconnected(fabi.token);
  await assertClosed(share.body.session_id);
  assert.equal(await screenOf(enzo.user.user_id), null);
});

test("dois logins da mesma conta", async () => {
  const [pc1, pc2] = [await login(person("gabi")), await login(person("gabi"))];
  const id = pc1.user.user_id;
  const [ws1, ws2] = [await connect(pc1.token), await connect(pc2.token)];
  const voice1 = await joinVoice(pc1.token);
  const share1 = await publish(pc1.token);

  // O ocioso não derruba nem altera a voz do ativo.
  ws2.ws.send(JSON.stringify({ type: "voice_leave" }));
  ws2.ws.send(JSON.stringify({ type: "voice_state", muted: true, deafened: true }));
  ws2.ws.send(JSON.stringify({ type: "voice_published", sfu_session_id: voice1, track_name: "mic" }));
  await ws2.next((m) => m.code === "session_not_owned");
  const before = await participant(id);
  assert.deepEqual(
    [before.sfu_session_id, before.muted, before.screen.session_id],
    [voice1, false, share1.body.session_id],
  );
  assert.equal((await publish(pc2.token)).body.error, "not_in_voice");

  // Assumir a voz avisa o outro e encerra a tela dele.
  const voice2 = await joinVoice(pc2.token);
  await ws1.next((m) => m.type === "error" && m.code === "voice_replaced");
  await assertClosed(voice1, share1.body.session_id);
  assert.equal(ws2.received.some((m) => m.code === "voice_replaced"), false);

  // A queda do ativo expira mesmo com o ocioso conectado.
  ws2.ws.close();
  for (let i = 0; i < 100 && open.get(voice2)!.size > 0; i++) {
    await expireDisconnected(pc1.token);
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  await assertClosed(voice2);
  assert.equal((await participant(id)).in_voice, false);
  ws1.ws.close();
});

test("revogação fecha o WebSocket", async () => {
  const [admin, hugo] = [await login(person("admin")), await login(person("hugo"))];
  const { ws, next } = await connect(hugo.token);
  // Como o cliente real. Sem nenhuma mensagem, o workerd local não conclui o fechamento.
  ws.send(JSON.stringify({ type: "hello", protocol_version: 2, client_version: "test" }));
  await next((m) => m.type === "welcome");
  const closed = new Promise<any>((resolve) => (ws.onclose = resolve));
  const target = { user_id: hugo.user.user_id };
  assert.equal((await api(admin.token, "POST", "/api/admin/revoke", target)).status, 200);
  assert.equal((await closed).code, 4003);
});
