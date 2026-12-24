/**
 * Configuração usada só pela CLI do Better Auth para gerar a migração do D1
 * (`npm run auth:schema`). O banco em memória serve apenas para informar o dialeto.
 */
import { DatabaseSync } from "node:sqlite";
import { betterAuth } from "better-auth";
import { authOptions } from "./src/auth.ts";

export const auth = betterAuth(
  authOptions(
    "http://localhost:8787",
    { secret: crypto.randomUUID(), googleClientId: "schema", googleClientSecret: "schema" },
    async () => "not_allowed",
    new DatabaseSync(":memory:"),
  ),
);
