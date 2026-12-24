/**
 * Roda o Worker de verdade (workerd, D1, DO e R2 locais) pelo `createTestHarness` do Wrangler.
 * Só o endpoint de token do Google e o SFU são simulados; o resto do OAuth passa pelo Better Auth.
 * Cada arquivo de teste roda em um processo, com servidor e armazenamento próprios.
 */
import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { after, before } from "node:test";
import { createTestHarness } from "wrangler";

export const ORIGIN = "http://localhost:8787";
export const ADMIN_EMAIL = "admin@example.com";

const ALLOWED = ["ana", "bia", "caio", "duda", "enzo", "eva", "fabi", "gabi", "hugo"];

interface GoogleUser {
  sub: string;
  email: string;
  email_verified: boolean;
  name: string;
}

export const random = () => randomBytes(32).toString("base64url");
export const s256 = (value: string) => createHash("sha256").update(value).digest("base64url");

export const server = createTestHarness({
  workers: [
    {
      configPath: "./wrangler.jsonc",
      secrets: {
        BETTER_AUTH_SECRET: random(),
        GOOGLE_CLIENT_ID: "test-client",
        GOOGLE_CLIENT_SECRET: random(),
        SFU_APP_ID: "test-app",
        SFU_APP_SECRET: random(),
        ALLOWED_EMAILS: ` ${ALLOWED.join("@example.com\r\n").toUpperCase()}@example.com, x@example.com,`,
        ADMIN_EMAILS: ` Outra@example.com, ${ADMIN_EMAIL.toUpperCase()} `,
      },
    },
  ],
});
export const worker = server.getWorker<any>();
export const room = async () => (await worker.getEnv()).ROOM_DO.getByName("squad-v1");

const realFetch = globalThis.fetch;
let googleUser: GoogleUser;

type SfuHandler = (method: string, path: string, body: any) => Response | Promise<Response>;
let sfuHandler: SfuHandler = () => Response.json({}, { status: 500 });
/** Define as respostas do SFU simulado; `path` vem sem o prefixo do app. */
export const mockSfu = (handler: SfuHandler) => {
  sfuHandler = handler;
};

before(async () => {
  // O harness encaminha as requisições externas do Worker por este `fetch`.
  globalThis.fetch = (async (input: any, init?: any) => {
    const url = String(input?.url ?? input);
    const sfuPath = url.split("https://rtc.live.cloudflare.com/v1/apps/test-app")[1];
    if (sfuPath !== undefined) {
      const request = new Request(input, init);
      const text = await request.text();
      return sfuHandler(request.method, sfuPath, text ? JSON.parse(text) : null);
    }
    if (url !== "https://oauth2.googleapis.com/token") return realFetch(input, init);
    const part = (value: unknown) => Buffer.from(JSON.stringify(value)).toString("base64url");
    const idToken = `${part({ alg: "RS256" })}.${part(googleUser)}.x`;
    return Response.json({ access_token: "a", token_type: "Bearer", expires_in: 60, id_token: idToken });
  }) as typeof fetch;
  await server.listen();
  await worker.applyD1Migrations("AUTH_DB");
});

after(async () => {
  globalThis.fetch = realFetch;
  await server.close();
});

// Um IP por requisição: os testes juntos passariam do limite das rotas de login.
let requests = 0;
const clientIp = () => ({ "CF-Connecting-IP": `192.0.2.${++requests % 250}` });

export const get = (url: string, headers: Record<string, string> = {}) =>
  server.fetch(url, { headers: { ...clientIp(), ...headers }, redirect: "manual" });

export function api(token: string, method: string, path: string, body?: unknown) {
  return server.fetch(`${ORIGIN}${path}`, {
    method,
    headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
}

export const exchange = (code: string, verifier: string) =>
  server.fetch(`${ORIGIN}/desktop/token`, {
    method: "POST",
    headers: { ...clientIp(), "Content-Type": "application/json" },
    body: JSON.stringify({ code, verifier }),
  });

/** Faz o papel do navegador, com cookies, até o redirecionamento para o aplicativo. */
export async function browserLogin(user: GoogleUser) {
  googleUser = user;
  const verifier = random();
  const state = random();
  const cookies = new Map<string, string>();
  const visit = async (url: string) => {
    const cookie = [...cookies].map(([name, value]) => `${name}=${value}`).join("; ");
    const response = await get(url, { cookie });
    for (const header of response.headers.getSetCookie()) {
      const [, name, value] = /^([^=]+)=([^;]*)/.exec(header)!;
      if (/max-age=0/i.test(header)) cookies.delete(name!);
      else cookies.set(name!, value!);
    }
    assert.equal(response.status, 302);
    assert.equal(response.headers.get("cache-control"), "no-store");
    assert.equal(response.headers.get("referrer-policy"), "no-referrer");
    return new URL(response.headers.get("location")!);
  };

  const query = new URLSearchParams({ port: "54321", state, challenge: s256(verifier) });
  const google = await visit(`${ORIGIN}/desktop/login?${query}`);
  assert.equal(google.origin, "https://accounts.google.com");
  assert.equal(google.searchParams.get("redirect_uri"), `${ORIGIN}/api/auth/callback/google`);

  const callback = `${ORIGIN}/api/auth/callback/google?code=g&state=${google.searchParams.get("state")}`;
  // Outro navegador, sem o cookie de estado, não conclui este login.
  const stolen = await get(callback);
  assert.match(stolen.headers.get("location")!, /error=state_mismatch/);
  assert.equal(stolen.headers.getSetCookie().some((c) => c.includes("session_token")), false);

  const app = await visit((await visit(callback)).href);
  assert.equal(app.origin, "http://127.0.0.1:54321");
  assert.equal(app.searchParams.get("state"), state);
  assert.equal(cookies.size, 0, "a sessão do navegador termina junto com o login");
  return { verifier, code: app.searchParams.get("code"), error: app.searchParams.get("error") };
}

export async function login(user: GoogleUser): Promise<{ token: string; user: any }> {
  const { code, verifier } = await browserLogin(user);
  const response = await exchange(code!, verifier);
  assert.equal(response.status, 200);
  return (await response.json()) as any;
}

export const person = (id: string, over: Partial<GoogleUser> = {}): GoogleUser => ({
  sub: id,
  email: `${id}@example.com`,
  email_verified: true,
  name: id,
  ...over,
});

/** Abre o WebSocket; `next` espera até 5 s (ou acha entre as já recebidas) uma mensagem. */
export async function connect(token: string) {
  // O WebSocket nativo do Node aceita cabeçalhos por esta opção.
  const { url } = await server.listen();
  const ws = new WebSocket(new URL("/api/ws", url).href.replace("http", "ws"), {
    headers: { Authorization: `Bearer ${token}` },
  } as any);
  const received: any[] = [];
  const waiting: (() => void)[] = [];
  ws.onmessage = (event) => {
    received.push(JSON.parse(event.data));
    waiting.splice(0).forEach((wake) => wake());
  };
  const next = async (match: (message: any) => boolean) => {
    const deadline = Date.now() + 5_000;
    for (;;) {
      const found = received.find(match);
      if (found) return found;
      if (Date.now() >= deadline) throw new Error(`mensagem não recebida: ${match}`);
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, deadline - Date.now());
        waiting.push(() => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  };
  await new Promise((resolve, reject) => {
    ws.onopen = resolve;
    ws.onerror = reject;
  });
  return { ws, received, next };
}
