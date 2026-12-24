import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import {
  ADMIN_EMAIL,
  ORIGIN,
  api,
  browserLogin,
  connect,
  exchange,
  get,
  login,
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

test("papel, revogação e restauração", async () => {
  // Mesmo e-mail do admin, mas não verificado: não ganha o papel.
  const fake = await login(person("fake", { email: "outra@example.com", email_verified: false }));
  assert.equal(fake.user.role, "user");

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
    list.users.filter((u: any) => u.display_name !== "eva").map((u: any) => [u.email, u.role, u.revoked_at]),
    [["outra@example.com", "user", null], [ADMIN_EMAIL, "admin", null], ["ana@example.com", "user", null]],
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
