import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import { isAllowedEmail } from "../src/profile.ts";
import {
  ADMIN_EMAIL,
  ORIGIN,
  api,
  browserLogin,
  connect,
  exchange,
  get,
  login,
  mockSfu,
  person,
  random,
  room,
  s256,
  server,
  worker,
} from "./harness.ts";

// Primeiro: a reinicialização forçada do DO espera qualquer referência aberta por outros testes.
test("migração do banco antigo", async () => {
  const storage = await worker.getDurableObjectStorage("ROOM_DO", { name: "squad-v1" });
  await storage.exec("CREATE TABLE users (user_id TEXT)");
  await storage.exec("CREATE TABLE invites (code_hash TEXT)");
  await storage.exec("ALTER TABLE voice_sessions DROP COLUMN auth_session_id");
  await storage.exec(
    `INSERT INTO voice_sessions (user_id, sfu_session_id, track_name, updated_at)
     VALUES ('u_antigo', 's', 't', 0)`,
  );
  await worker.evictDurableObject("ROOM_DO", { name: "squad-v1", webSockets: "close" });

  const { token } = await login(person("eva"));
  assert.equal((await api(token, "GET", "/api/messages")).status, 200);
  const tables = await storage.exec("SELECT name FROM sqlite_master WHERE name IN ('users', 'invites')");
  assert.deepEqual(tables, []);
  // O alarm imediato remove a sessão de voz órfã.
  for (let i = 0; i < 40; i++) {
    if ((await storage.exec("SELECT 1 FROM voice_sessions")).length === 0) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  assert.fail("sessão de voz antiga não foi removida");
});

test("sair da lista de e-mails corta o acesso", async () => {
  const closed: string[] = [];
  mockSfu((_method, path, body) => {
    for (const { mid } of body.tracks) closed.push(`${path} ${mid}`);
    return Response.json({ tracks: body.tracks });
  });
  const [bia, biaOther, eva] = [
    await login(person("bia")),
    await login(person("bia")),
    await login(person("eva")),
  ];
  const storage = await worker.getDurableObjectStorage("ROOM_DO", { name: "squad-v1" });
  const { AUTH_DB } = await worker.getEnv();
  const { id: evaLogin } = await AUTH_DB.prepare(
    "SELECT id FROM session WHERE userId = ? ORDER BY createdAt DESC LIMIT 1",
  ).bind(eva.user.user_id).first();
  const old = await connect(bia.token);
  const evaOld = await connect(eva.token);
  const setEmail = (email: string) =>
    storage.exec(`UPDATE members SET email = '${email}' WHERE display_name = 'bia'`);
  await storage.exec(
    `INSERT INTO voice_sessions (user_id, auth_session_id, sfu_session_id, track_name, mid, updated_at)
     VALUES ('${bia.user.user_id}', 'b', 'voz-bia', 't', '1', 0),
            ('${eva.user.user_id}', '${evaLogin}', 'voz-eva', 't', '1', 0)`,
  );
  // A tela da eva é de um login que caiu sem `webSocketClose`.
  await storage.exec(
    `INSERT INTO screen_views
       (sfu_session_id, user_id, auth_session_id, publisher_session_id, mid, created_at)
     VALUES ('tela-bia', '${bia.user.user_id}', 'b', 'p', '2', 0),
            ('tela-eva', '${eva.user.user_id}', 'caiu', 'p', '2', 0)`,
  );
  const wake = async () => {
    await worker.evictDurableObject("ROOM_DO", { name: "squad-v1", webSockets: "hibernate" });
    assert.equal((await api(eva.token, "GET", "/api/messages")).status, 200);
  };
  const droppedAt = () =>
    storage.exec("SELECT disconnected_at FROM screen_views WHERE sfu_session_id = 'tela-eva'");
  await wake();
  const firstDrop = await droppedAt();

  await setEmail("fora@example.com");
  assert.equal((await api(bia.token, "GET", "/api/messages")).status, 401);
  // Mudar o secret recria o DO, que então fecha o WebSocket, a voz e a tela de quem saiu.
  await wake();
  assert.deepEqual(await droppedAt(), firstDrop, "a carência não recomeça quando o DO acorda");
  await old.next((m) => m.code === "revoked");
  assert.equal(old.ws.readyState, WebSocket.CLOSING);
  for (let i = 0; i < 100 && closed.length < 2; i++) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  assert.deepEqual(closed.sort(), ["/sessions/tela-bia/tracks/close 2", "/sessions/voz-bia/tracks/close 1"]);

  // Quem ficou não perde nada: só o login sem socket entra na carência.
  const left = await storage.exec(
    `SELECT sfu_session_id AS id, disconnected_at > 0 AS dropped FROM voice_sessions
     UNION ALL SELECT sfu_session_id, disconnected_at > 0 FROM screen_views`,
  );
  assert.deepEqual(left, [{ id: "voz-eva", dropped: null }, { id: "tela-eva", dropped: 1 }]);
  const { ws, next } = await connect(eva.token);
  const { participants } = await next((m) => m.type === "presence_snapshot");
  assert.deepEqual(participants.map((p: any) => p.display_name), ["eva"]);
  ws.close();
  evaOld.ws.close();

  // O logout vale mesmo fora da lista: a sessão não volta se a pessoa for liberada de novo.
  assert.equal((await api(bia.token, "POST", "/api/logout")).status, 200);
  await setEmail("bia@example.com");
  assert.equal((await api(biaOther.token, "GET", "/api/me")).status, 200);
  assert.equal((await api(bia.token, "GET", "/api/me")).status, 401);
  assert.equal((await api(eva.token, "POST", "/api/logout")).status, 200);
  await storage.exec("DELETE FROM screen_views");
});

test("só entra quem está na lista, com e-mail verificado", async () => {
  const { AUTH_DB } = await worker.getEnv();
  const storage = await worker.getDurableObjectStorage("ROOM_DO", { name: "squad-v1" });
  const rows = async () => [
    await AUTH_DB.prepare(
      `SELECT (SELECT count(*) FROM user) AS users, (SELECT count(*) FROM account) AS accounts,
         (SELECT count(*) FROM session) AS sessions`,
    ).first(),
    await storage.exec("SELECT user_id, email FROM members ORDER BY user_id"),
  ];

  const before = await rows();
  for (const refused of [
    person("estranho"),
    person("ana", { email_verified: false }),
    person("admin", { email_verified: false }),
    // Já tem conta, mas o e-mail dela no Google mudou para um fora da lista.
    person("bia", { email: "fora@example.com" }),
  ]) {
    assert.equal((await browserLogin(refused)).error, "not_allowed");
  }
  // A lista também vale no DO, caso mude entre o callback do Google e o fim do login.
  const direct = await (await room()).beginSession(
    { userId: "y", name: "y", email: "fora@example.com", emailVerified: true },
    { codeHash: "h", challenge: "c", expiresAt: Date.now() + 60_000 },
  );
  assert.equal(direct.error, "not_allowed");
  assert.deepEqual(await rows(), before, "nada é gravado");

  // Sem a lista, só os admins.
  for (const ALLOWED_EMAILS of [undefined, "", " ,\n"]) {
    const lists = { ADMIN_EMAILS: ADMIN_EMAIL, ALLOWED_EMAILS };
    assert.equal(isAllowedEmail(lists, ADMIN_EMAIL, true), true);
    assert.equal(isAllowedEmail(lists, ADMIN_EMAIL, false), false);
    assert.equal(isAllowedEmail(lists, "ana@example.com", true), false);
    assert.equal(isAllowedEmail(lists, "", true), false);
  }
});

test("papel, revogação e restauração", async () => {
  const admin = await login(person("admin"));
  assert.equal(admin.user.role, "admin");
  const ana = await login(person("ana", { name: `${"a".repeat(31)}😀` }));
  assert.deepEqual(
    { ...ana.user, user_id: "" },
    { user_id: "", display_name: "a".repeat(31), bio: "", avatar_id: null, role: "user" },
  );
  assert.equal((await api(ana.token, "GET", "/api/admin/users")).status, 403);
  // O token cru do banco, sem assinatura, não autentica.
  assert.equal((await api(ana.token.split(".")[0]!, "GET", "/api/me")).status, 401);

  const self = await api(admin.token, "POST", "/api/admin/revoke", { user_id: admin.user.user_id });
  assert.equal(self.status, 400);
  assert.deepEqual(await self.json(), { error: "cannot_revoke_admin" });

  // Código emitido antes da revogação também não vale depois dela.
  const pending = await browserLogin(person("ana"));
  const target = { user_id: ana.user.user_id };
  assert.equal((await api(admin.token, "POST", "/api/admin/revoke", target)).status, 200);
  assert.equal((await api(ana.token, "GET", "/api/me")).status, 401);
  assert.equal((await exchange(pending.code!, pending.verifier)).status, 400);
  assert.equal((await browserLogin(person("ana"))).error, "revoked");

  assert.equal((await api(admin.token, "POST", "/api/admin/restore", target)).status, 200);
  assert.equal((await api(ana.token, "GET", "/api/me")).status, 401, "sessão antiga não volta");
  const back = await login(person("ana"));
  assert.equal(back.user.user_id, ana.user.user_id);

  const list = (await (await api(admin.token, "GET", "/api/admin/users")).json()) as any;
  assert.deepEqual(
    list.users.filter((u: any) => !["eva", "bia"].includes(u.display_name)).map((u: any) => [u.email, u.role, u.revoked_at]),
    [[ADMIN_EMAIL, "admin", null], ["ana@example.com", "user", null]],
  );
  assert.equal((await api(back.token, "POST", "/api/logout")).status, 200);
  assert.equal((await api(back.token, "GET", "/api/me")).status, 401);

  // Nenhum token do Google fica guardado.
  const { AUTH_DB } = await worker.getEnv();
  const stored = await AUTH_DB.prepare(
    "SELECT count(*) AS n FROM account WHERE accessToken IS NOT NULL OR idToken IS NOT NULL",
  ).first();
  assert.equal(stored.n, 0);
});

test("código de uso único", async () => {
  const wrong = await browserLogin(person("bia"));
  assert.equal((await exchange(wrong.code!, random())).status, 400);
  assert.equal((await exchange(wrong.code!, wrong.verifier)).status, 400, "verifier errado gasta o código");

  const ok = await browserLogin(person("bia"));
  const race = await Promise.all([1, 2, 3].map(() => exchange(ok.code!, ok.verifier)));
  assert.deepEqual(race.map((r) => r.status).sort(), [200, 400, 400]);

  const code = random();
  const verifier = random();
  await (await room()).beginSession(
    { userId: "x", name: "x", email: "x@example.com", emailVerified: true },
    { codeHash: createHash("sha256").update(code).digest("hex"), challenge: s256(verifier), expiresAt: Date.now() - 1 },
  );
  const expired = await exchange(code, verifier);
  assert.deepEqual(await expired.json(), { error: "invalid_code" });
});

test("perfil, avatar e presença", async () => {
  const { token, user } = await login(person("caio"));
  const patch = async (body: unknown) => {
    const response = await api(token, "PATCH", "/api/me", body);
    return [response.status, await response.json()] as [number, any];
  };
  for (const display_name of ["", "   ", "a".repeat(33), "a\u202Eb", "a\nb", 1]) {
    assert.deepEqual(await patch({ display_name }), [400, { error: "invalid_display_name" }]);
  }
  assert.deepEqual(await patch({ bio: "b".repeat(191) }), [400, { error: "invalid_bio" }]);

  const { ws, next } = await connect(token);

  assert.equal((await patch({ display_name: "  Caio S.  ", bio: "oi\nmundo" }))[0], 200);
  ws.send(JSON.stringify({ type: "hello", protocol_version: 2, client_version: "test" }));
  const welcome = await next((m) => m.type === "welcome");
  assert.equal(welcome.protocol_version, 2);
  assert.equal(welcome.self_display_name, "Caio S.");

  const png = Buffer.alloc(24);
  png.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  png.write("IHDR", 12);
  png.writeUInt32BE(64, 16);
  png.writeUInt32BE(64, 20);
  const put = async (body: Buffer) =>
    server.fetch(`${ORIGIN}/api/me/avatar`, {
      method: "PUT",
      headers: {
        Authorization: `Bearer ${token}`,
        "Content-Type": "image/png",
        "X-Media-Width": "64",
        "X-Media-Height": "64",
      },
      body: new Uint8Array(body),
    });
  assert.equal((await put(Buffer.concat([png, Buffer.alloc(1024 * 1024)]))).status, 413);
  const first = ((await (await put(png)).json()) as any).avatar_id;
  const second = ((await (await put(png)).json()) as any).avatar_id;
  assert.equal((await api(token, "GET", `/api/avatars/${first}`)).status, 404, "o anterior é apagado");
  assert.equal((await api(token, "GET", `/api/avatars/${second}`)).status, 200);

  const snapshot = await next(
    (m) => m.type === "presence_snapshot" && m.participants.some((p: any) => p.avatar_id === second),
  );
  const self = snapshot.participants.find((p: any) => p.user_id === user.user_id);
  assert.deepEqual(
    [self.display_name, self.bio, self.role, self.online, "email" in self],
    ["Caio S.", "oi\nmundo", "user", true, false],
  );

  const closed = new Promise<any>((resolve) => (ws.onclose = resolve));
  await api(token, "POST", "/api/logout");
  assert.equal((await closed).code, 4001);
});

test("só as rotas previstas do Better Auth existem", async () => {
  for (const [method, path] of [
    ["POST", "sign-up/email"],
    ["POST", "sign-in/social"],
    ["POST", "update-user"],
    ["POST", "change-email"],
    ["GET", "get-session"],
    ["GET", "callback/github"],
    ["POST", "callback/google"],
    ["GET", "error"],
  ] as const) {
    const response = await server.fetch(`${ORIGIN}/api/auth/${path}`, { method });
    assert.equal(response.status, 404, path);
  }
  const bad = await get(`${ORIGIN}/desktop/login?port=80&state=${random()}&challenge=${random()}`);
  assert.equal(bad.status, 400);

  const statuses: number[] = [];
  for (let i = 0; i < 25; i++) {
    const response = await get(`${ORIGIN}/desktop/login`, { "CF-Connecting-IP": "198.51.100.1" });
    statuses.push(response.status);
  }
  assert.equal(statuses.at(-1), 429, "rotas de login têm limite por IP");
});
