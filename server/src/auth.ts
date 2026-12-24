import { betterAuth, type BetterAuthOptions } from "better-auth";
import { bearer } from "better-auth/plugins/bearer";
import type { AccessCheck, AccessError, Env, RoomDurableObject } from "./room_do.ts";

/** Sessão do aplicativo: deslizante, renovada no máximo uma vez por dia. */
const SESSION_TTL_SECONDS = 90 * 86_400;
const SESSION_REFRESH_SECONDS = 86_400;
/** Sessão do navegador: só precisa durar do callback do Google até `/desktop/complete`. */
const BROWSER_SESSION_TTL_MS = 5 * 60_000;

interface AuthSecrets {
  secret: string;
  googleClientId: string;
  googleClientSecret: string;
}

/** Também usado por `auth.schema.ts` para gerar a migração, por isso recebe o banco pronto. */
export function authOptions(
  origin: string,
  secrets: AuthSecrets,
  checkAccess: (login: AccessCheck) => Promise<AccessError | null>,
  database: BetterAuthOptions["database"],
) {
  return {
    appName: "Disgraçord",
    baseURL: origin,
    secret: secrets.secret,
    database,
    socialProviders: {
      google: {
        clientId: secrets.googleClientId,
        clientSecret: secrets.googleClientSecret,
        // Exige um clique da pessoa: sem isso, um site poderia completar o login em silêncio.
        prompt: "select_account",
        includeGrantedScopes: false,
        // O e-mail define o papel de admin, então precisa acompanhar o do Google.
        overrideUserInfoOnSignIn: true,
        // A foto do Google não é usada: o avatar é enviado pelo próprio aplicativo.
        mapProfileToUser: () => ({ image: undefined }),
      },
    },
    plugins: [
      // Com assinatura obrigatória, um vazamento do D1 não basta para usar as sessões.
      bearer({ requireSignature: true }),
    ],
    user: {
      // Roda antes de qualquer gravação de usuário, conta ou sessão, com os dados que acabaram
      // de vir do Google. A recusa volta ao aplicativo como erro.
      validateUserInfo: async ({ user, source }, { context }) => {
        const error = await checkAccess({
          userId: user.id ?? null,
          name: user.name ?? "",
          email: user.email ?? "",
          emailVerified: user.emailVerified === true,
        });
        if (error) return { error };
        // O e-mail é único no banco. Se o do Google mudou para o de outro usuário, atualizá-lo
        // daria erro 500.
        if (source.action !== "sign-in" || !user.email) return;
        const owner = await context.internalAdapter.findUserByEmail(user.email);
        if (owner && owner.user.id !== user.id) return { error: "email_taken" };
      },
    },
    session: { expiresIn: SESSION_TTL_SECONDS, updateAge: SESSION_REFRESH_SECONDS },
    account: {
      // A identidade é o `sub` do Google; e-mail igual nunca une duas contas.
      accountLinking: { enabled: false },
      updateAccountOnSignIn: false,
    },
    databaseHooks: {
      account: {
        create: {
          // Os tokens do Google só servem para identificar a pessoa; não há por que guardá-los.
          before: async (account) => ({
            data: { ...account, accessToken: null, refreshToken: null, idToken: null },
          }),
        },
      },
      session: {
        create: {
          // Só o callback do Google roda dentro de um endpoint do Better Auth; a sessão do
          // aplicativo é criada direto por `createAppSession` e mantém os 90 dias.
          before: async (session, context) =>
            context
              ? { data: { ...session, expiresAt: new Date(Date.now() + BROWSER_SESSION_TTL_MS) } }
              : { data: session },
        },
      },
    },
    onAPIError: { errorURL: `${origin}/desktop/complete` },
    // O limite de requisições é o binding `AUTH_RATE_LIMIT`; a memória não é compartilhada
    // entre isolates.
    rateLimit: { enabled: false },
    telemetry: { enabled: false },
    advanced: {
      ipAddress: { disableIpTracking: true },
      // O padrão (5 min) é menor que a validade do `state` no banco (10 min) e curto para quem
      // precisa digitar senha e segundo fator no Google.
      cookies: { state: { attributes: { maxAge: 600 } } },
      database: { validateSchema: false },
    },
    logger: {
      level: "error",
      // Só a mensagem: os argumentos podem trazer `state`, e-mail ou resposta do Google.
      log: (_level, message) =>
        console.error(JSON.stringify({ event: "better_auth_error", message })),
    },
  } satisfies BetterAuthOptions;
}

/**
 * Uma instância por requisição: promessas guardadas entre requisições travam no Workers
 * quando a que as iniciou é cancelada. `null` se faltar algum secret.
 */
export function createAuth(env: Env, origin: string, room: DurableObjectStub<RoomDurableObject>) {
  if (!env.BETTER_AUTH_SECRET || !env.GOOGLE_CLIENT_ID || !env.GOOGLE_CLIENT_SECRET) return null;
  return betterAuth(
    authOptions(
      origin,
      {
        secret: env.BETTER_AUTH_SECRET,
        googleClientId: env.GOOGLE_CLIENT_ID,
        googleClientSecret: env.GOOGLE_CLIENT_SECRET,
      },
      (login) => room.checkAccess(login),
      env.AUTH_DB,
    ),
  );
}

export type Auth = NonNullable<ReturnType<typeof createAuth>>;

/** Cria a sessão do aplicativo e devolve o token assinado, aceito pelo plugin bearer. */
export async function createAppSession(auth: Auth, userId: string): Promise<string> {
  const { internalAdapter, secret } = await auth.$context;
  const session = await internalAdapter.createSession(userId);
  const encoder = new TextEncoder();
  const key = await crypto.subtle.importKey(
    "raw",
    encoder.encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const signature = await crypto.subtle.sign("HMAC", key, encoder.encode(session.token));
  const base64 = btoa(String.fromCharCode(...new Uint8Array(signature)));
  return encodeURIComponent(`${session.token}.${base64}`);
}

/** Sessão do cabeçalho `Authorization`. Cookies são ignorados: só o aplicativo usa a API. */
export async function bearerSession(
  auth: Auth,
  request: Request,
): Promise<{ id: string; token: string; userId: string } | null> {
  const authorization = request.headers.get("Authorization");
  if (!authorization) return null;
  const found = await auth.api.getSession({ headers: new Headers({ authorization }) });
  return found && { id: found.session.id, token: found.session.token, userId: found.user.id };
}

export async function endSession(auth: Auth, token: string): Promise<void> {
  await (await auth.$context).internalAdapter.deleteSession(token);
}

export async function endUserSessions(auth: Auth, userId: string): Promise<void> {
  await (await auth.$context).internalAdapter.deleteUserSessions(userId);
}
