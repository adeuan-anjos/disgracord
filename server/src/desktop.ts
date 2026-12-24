import { createAppSession, type Auth } from "./auth.ts";
import { randomBase64Url, sha256Base64Url, sha256Hex } from "./crypto.ts";
import { readJson } from "./http.ts";
import type { Env, RoomDurableObject } from "./room_do.ts";

/** `state`, `challenge`, `verifier` e código: 32 bytes em base64url. */
const TOKEN_PATTERN = /^[A-Za-z0-9_-]{43}$/;
const LOGIN_CODE_TTL_MS = 60_000;

type Room = DurableObjectStub<RoomDurableObject>;

interface DesktopFlow {
  port: number;
  state: string;
  challenge: string;
}

function parseFlow(url: URL): DesktopFlow | null {
  const port = url.searchParams.get("port") ?? "";
  const state = url.searchParams.get("state") ?? "";
  const challenge = url.searchParams.get("challenge") ?? "";
  if (!/^\d{4,5}$/.test(port) || Number(port) < 1024 || Number(port) > 65_535) return null;
  if (!TOKEN_PATTERN.test(state) || !TOKEN_PATTERN.test(challenge)) return null;
  return { port: Number(port), state, challenge };
}

/** Volta para o aplicativo. O host é fixo; da requisição só vem a porta, já validada. */
function toApp(flow: DesktopFlow, result: { code: string } | { error: string }): Response {
  const params = new URLSearchParams({ ...result, state: flow.state });
  return new Response(null, {
    status: 302,
    headers: { Location: `http://127.0.0.1:${flow.port}/callback?${params}` },
  });
}

export function failurePage(status: number): Response {
  return new Response(
    `<!doctype html><html lang="pt-BR"><meta charset="utf-8"><title>Disgraçord</title>
<p>Não foi possível concluir o login. Volte ao Disgraçord e tente novamente.</p></html>`,
    {
      status,
      headers: {
        "Content-Type": "text/html; charset=utf-8",
        "Content-Security-Policy": "default-src 'none'; frame-ancestors 'none'",
      },
    },
  );
}

/** Início do login: valida os dados do aplicativo e redireciona para o Google. */
export async function startLogin(url: URL, auth: Auth): Promise<Response> {
  const flow = parseFlow(url);
  if (!flow) return failurePage(400);

  // O Better Auth guarda esta URL no D1 junto com o `state` do Google: cada login carrega os
  // próprios dados, e dois logins ao mesmo tempo não se misturam.
  const params = new URLSearchParams({
    port: String(flow.port),
    state: flow.state,
    challenge: flow.challenge,
  });
  const completeUrl = `${url.origin}/desktop/complete?${params}`;
  const { headers, response } = await auth.api.signInSocial({
    body: { provider: "google", callbackURL: completeUrl, errorCallbackURL: completeUrl },
    returnHeaders: true,
  });
  if (!response.url) throw new Error("missing_authorization_url");

  const redirect = new Response(null, { status: 302, headers: { Location: response.url } });
  // Cookie que prende o `state` do Google a este navegador (evita login CSRF).
  for (const cookie of headers.getSetCookie()) redirect.headers.append("Set-Cookie", cookie);
  return redirect;
}

/** Fim do login no navegador: troca a sessão do cookie por um código de uso único. */
export async function completeLogin(
  request: Request,
  url: URL,
  auth: Auth,
  room: Room,
): Promise<Response> {
  const flow = parseFlow(url);
  if (!flow) return failurePage(400);

  const providerError = url.searchParams.get("error");
  if (providerError !== null) {
    // O valor vem da URL: só repassa o que o aplicativo conhece.
    const known = ["access_denied", "not_allowed", "approval_pending"].includes(providerError);
    return toApp(flow, { error: known ? providerError : "login_failed" });
  }

  const headers = new Headers({ cookie: request.headers.get("cookie") ?? "" });
  const session = await auth.api.getSession({ headers, query: { disableRefresh: true } });
  if (!session) return toApp(flow, { error: "login_failed" });

  // Encerra a sessão do navegador antes de emitir o código: ela não serve para mais nada.
  const signedOut = await auth.api.signOut({ headers, returnHeaders: true });

  const code = randomBase64Url(32);
  const { error } = await room.beginSession(
    {
      userId: session.user.id,
      name: session.user.name,
      email: session.user.email,
      emailVerified: session.user.emailVerified,
    },
    { codeHash: await sha256Hex(code), challenge: flow.challenge, expiresAt: Date.now() + LOGIN_CODE_TTL_MS },
  );

  const redirect = toApp(flow, error ? { error } : { code });
  for (const cookie of signedOut.headers.getSetCookie()) {
    redirect.headers.append("Set-Cookie", cookie);
  }
  return redirect;
}

/** Troca o código e o `verifier` (PKCE) pelo token de sessão do aplicativo. */
export async function exchangeCode(request: Request, auth: Auth, room: Room): Promise<Response> {
  const body = await readJson<{ code?: unknown; verifier?: unknown }>(request);
  const code = body?.code;
  const verifier = body?.verifier;
  if (
    typeof code !== "string" ||
    typeof verifier !== "string" ||
    !TOKEN_PATTERN.test(code) ||
    !TOKEN_PATTERN.test(verifier)
  ) {
    return Response.json({ error: "invalid_code" }, { status: 400 });
  }

  const result = await room.redeemLoginCode(await sha256Hex(code), await sha256Base64Url(verifier));
  if ("error" in result) {
    return Response.json(result, { status: result.error === "revoked" ? 403 : 400 });
  }
  const token = await createAppSession(auth, result.user.user_id);
  return Response.json({ token, user: result.user });
}

/** As respostas do login carregam códigos e cookies: nada de cache nem de `Referer`. */
export function withLoginHeaders(response: Response): Response {
  const out = new Response(response.body, response);
  out.headers.set("Cache-Control", "no-store");
  out.headers.set("Referrer-Policy", "no-referrer");
  out.headers.set("X-Content-Type-Options", "nosniff");
  return out;
}

/** Login vem antes de qualquer autenticação: limita por IP e rota o que pode gravar no D1. */
export async function loginRateLimited(request: Request, url: URL, env: Env): Promise<boolean> {
  const ip = request.headers.get("CF-Connecting-IP") ?? "local";
  const { success } = await env.AUTH_RATE_LIMIT.limit({ key: `${ip}:${url.pathname}` });
  return !success;
}

