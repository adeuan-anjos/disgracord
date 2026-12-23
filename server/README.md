# Disgraçord: servidor

Backend self-hosted em Cloudflare Workers: um Durable Object (SQLite + WebSocket Hibernation) para presença, convites e chat, imagens privadas e backup no R2, e um proxy autenticado para o Cloudflare Realtime SFU.

Requisitos: Node.js 22.19+ e uma conta Cloudflare com R2 ativado.

## 1. Instalar e fazer login

```bash
npm install
npx wrangler login
npx wrangler whoami
```

Se o login tiver acesso a mais de uma conta, defina `CLOUDFLARE_ACCOUNT_ID` no ambiente. Não coloque o `account_id` em `wrangler.jsonc`.

## 2. Criar os recursos

1. No painel da Cloudflare, em **Realtime → SFU**, crie um app e anote o App ID e o App Secret.
2. Crie o bucket de mídia (o nome precisa ser o mesmo de `wrangler.jsonc`):

```bash
npx wrangler r2 bucket create disgracord-media
```

## 3. Fazer o deploy e configurar os secrets

```bash
npm run deploy
```

O Wrangler mostra a URL do Worker ao final. Até os secrets existirem, `/api/bootstrap` responde 403 e as rotas `/api/sfu/*` respondem 503.

| Secret | Valor |
| --- | --- |
| `SFU_APP_ID` | App ID do Realtime SFU |
| `SFU_APP_SECRET` | App Secret do Realtime SFU |
| `BOOTSTRAP_SECRET` | Valor aleatório longo, criado por você |

Para gerar o `BOOTSTRAP_SECRET`:

```bash
node -e "console.log(require('crypto').randomBytes(32).toString('base64url'))"
```

Envie cada um; o Wrangler pede o valor sem gravá-lo em arquivo nem no histórico do shell:

```bash
npx wrangler secret put SFU_APP_ID
npx wrangler secret put SFU_APP_SECRET
npx wrangler secret put BOOTSTRAP_SECRET
```

Os secrets valem imediatamente e são mantidos nos próximos deploys. Para trocar um valor, rode o mesmo comando de novo.

## 4. Criar o primeiro admin

Só funciona uma vez. Use a URL mostrada no deploy:

```bash
curl -X POST "https://<url-do-worker>/api/bootstrap" \
  -H "X-Bootstrap-Secret: <BOOTSTRAP_SECRET>" \
  -H "Content-Type: application/json" \
  -d '{"display_name":"Admin"}'
```

A resposta traz `user_id` e `token`. **Guarde o token: ele não é mostrado de novo** (o servidor só armazena o hash).

Para convidar alguém (código de uso único, válido por 24h):

```bash
curl -X POST "https://<url-do-worker>/api/invites" -H "Authorization: Bearer <token-do-admin>"
```

## API

Exceto onde indicado, as rotas exigem `Authorization: Bearer <token>`. Erros vêm como `{ "error": "<código>" }`.

| Rota | Uso |
| --- | --- |
| `GET /health` | Saúde do servidor (sem autenticação) |
| `POST /api/bootstrap` | Cria o primeiro admin (exige `X-Bootstrap-Secret`) |
| `POST /api/invites/redeem` | Resgata um convite (sem token) |
| `POST /api/invites` | Cria um convite (admin) |
| `GET /api/admin/users` | Lista usuários em `{ users }` (admin) |
| `POST /api/admin/revoke` | Revoga um usuário e fecha suas tracks de envio e recepção (admin) |
| `GET /api/ws` | WebSocket de presença, sinalização e chat |
| `GET /api/messages` | Histórico do chat |
| `POST /api/messages` | Envia uma mensagem |
| `DELETE /api/messages/{id}` | Apaga uma mensagem (autor ou admin) |
| `POST /api/media` | Envia uma imagem |
| `GET /api/media/{id}` | Baixa uma imagem |
| `POST /api/sfu/publish`, `POST /api/sfu/subscribe`, `PUT /api/sfu/renegotiate`, `PUT /api/sfu/tracks/close` | Proxy do Realtime SFU |

### Chat

`GET /api/messages?before_seq=<N>&limit=<1..100>` (padrão 50) responde `{ messages, has_more, next_before_seq }`. A primeira página traz as mensagens mais recentes; dentro de cada página, a ordem é da mais antiga para a mais nova. Para carregar as anteriores, passe `next_before_seq` como `before_seq`. Mensagens apagadas continuam na lista com `deleted_at` preenchido, `body` vazio e mídia nula.

`POST /api/messages` recebe `{ body, reply_to?, media_id? }`: até 4.000 caracteres, com texto ou `media_id` obrigatório. O `media_id` precisa ter sido enviado pelo próprio autor. Responde `201 { message }`.

Pelo WebSocket, `{ "type": "chat_send", body, reply_to?, media_id? }` faz o mesmo envio. Todos os conectados, inclusive o autor, recebem `{ "type": "chat_message", message }` e `{ "type": "chat_message_deleted", id }`.

### Imagens

`POST /api/media` recebe os bytes da imagem no corpo, até 8 MiB:

- `Content-Type`: `image/jpeg`, `image/png` ou `image/webp`, conferido com o conteúdo do arquivo.
- `X-Media-Width` e `X-Media-Height` (ou `?width=&height=`): de 1 a 8192, conferidos com o cabeçalho da imagem.

Responde `201 { media_id, width, height, mime, size_bytes }`. Apagar a última mensagem que usa uma imagem também a apaga do R2.

### Backup

Quando o chat muda, o servidor grava o histórico em `backups/messages-latest.json.gz` no bucket, no máximo a cada 6 horas. Cada backup substitui o anterior. Para mudar o intervalo, defina a variável `BACKUP_INTERVAL_MS`. O arquivo não é acessível pela API; para baixá-lo:

```bash
npx wrangler r2 object get disgracord-media/backups/messages-latest.json.gz --remote --file messages-latest.json.gz
```

## Desenvolvimento

```bash
npm run dev                      # servidor local; lê os secrets de .dev.vars (NOME=valor)
npm run types                    # gera worker-configuration.d.ts (não versionado)
npm run typecheck                # gera os tipos e roda tsc
npx wrangler deploy --dry-run    # valida o bundle e os bindings sem publicar
```
