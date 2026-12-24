const MAX_DISPLAY_NAME = 32;
const MAX_BIO = 190;
const MAX_EMAIL = 254;
const FALLBACK_NAME = "Usuário";

/** Controles e marcas de direção de texto permitiriam forjar ou esconder nomes na interface. */
const UNSAFE_CHARS = /[\p{Cc}\u061C\u200E\u200F\u2028\u2029\u202A-\u202E\u2066-\u2069]/u;
const UNSAFE_CHARS_ALL = new RegExp(UNSAFE_CHARS, "gu");
/** Ao menos um caractere que aparece na tela (U+2800 é um símbolo em branco). */
const VISIBLE_CHAR = /[^\p{Cc}\p{Cf}\p{Z}\p{M}\p{Default_Ignorable_Code_Point}\u2800]/u;

/** Nome sem espaços nas pontas, ou `null` se for inválido. Tamanhos em unidades UTF-16. */
export function parseDisplayName(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const name = value.trim();
  const valid =
    name.length <= MAX_DISPLAY_NAME &&
    name.isWellFormed() &&
    VISIBLE_CHAR.test(name) &&
    !UNSAFE_CHARS.test(name);
  return valid ? name : null;
}

/** Bio com quebras de linha permitidas, ou `null` se for inválida. */
export function parseBio(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const bio = value.replace(/\r\n?/g, "\n").trim();
  const valid =
    bio.length <= MAX_BIO && bio.isWellFormed() && !UNSAFE_CHARS.test(bio.replaceAll("\n", ""));
  return valid ? bio : null;
}

/** Nome inicial a partir da conta Google, sempre válido. */
export function initialDisplayName(googleName: string): string {
  const clean = googleName.toWellFormed().replace(UNSAFE_CHARS_ALL, "").trim();
  // O corte pode separar um par substituto no meio: descarta a metade que sobrar.
  const cut = clean.slice(0, MAX_DISPLAY_NAME).replace(/[\uD800-\uDBFF]$/, "").trim();
  return VISIBLE_CHAR.test(cut) ? cut : FALLBACK_NAME;
}

/** E-mail em minúsculas e sem espaços nas pontas, ou `null` se for vazio ou grande demais. */
export function parseEmail(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const email = value.trim().toLowerCase();
  return email !== "" && email.length <= MAX_EMAIL ? email : null;
}

/** Listas de e-mails, separados por vírgula ou quebra de linha. */
export interface AccessLists {
  /** Têm papel de admin e sempre podem entrar. */
  ADMIN_EMAILS?: string;
  /** Podem entrar como `user`. */
  ALLOWED_EMAILS?: string;
}

function inList(list: string | undefined, email: string): boolean {
  const entries = (list ?? "").split(/[,\n]/).map((entry) => entry.trim().toLowerCase());
  return email !== "" && entries.includes(email.toLowerCase());
}

/** `ADMIN_EMAILS` só vale para e-mail verificado pelo Google. */
export function isAdminEmail(lists: AccessLists, email: string, verified: boolean): boolean {
  return verified && inList(lists.ADMIN_EMAILS, email);
}

/** Quem as listas deixam entrar. Quem foi aprovado pelo app fica no Durable Object. */
export function isAllowedEmail(lists: AccessLists, email: string, verified: boolean): boolean {
  return isAdminEmail(lists, email, verified) || (verified && inList(lists.ALLOWED_EMAILS, email));
}
