# Disgraçord: servidor

Backend self-hosted em Cloudflare Workers: um Durable Object (SQLite + WebSocket Hibernation) para presença, perfis e chat, imagens privadas e backup no R2, login Google com [Better Auth](https://better-auth.com) e D1 e um proxy autenticado para o Cloudflare Realtime SFU.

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
2. Crie o bucket de mídia e o banco de contas (os nomes precisam ser os mesmos de `wrangler.jsonc`):

```bash
npx wrangler r2 bucket create disgracord-media
npx wrangler d1 create disgracord-auth
```

3. Crie as tabelas do banco. Repita este comando antes do deploy sempre que `migrations/` mudar:

```bash
npx wrangler d1 migrations apply disgracord-auth --remote
```

O `wrangler.jsonc` não traz o `database_id`: o Wrangler encontra o banco pelo nome. Se ele gravar ou sugerir o ID no arquivo, não faça commit dessa mudança (`scripts/audit-repo.py` bloqueia).

## 3. Fazer o deploy

```bash
npm run deploy
```

O Wrangler mostra a URL do Worker ao final; ela é necessária no próximo passo. Até os secrets existirem, o login e a API respondem 503.

## 4. Criar o cliente OAuth no Google

No [Google Cloud Console](https://console.cloud.google.com/), crie ou escolha um projeto e abra **Google Auth Platform**:

1. **Branding**: informe o nome do app e os e-mails de suporte e contato.
2. **Audience**: escolha **External**.
3. **Data Access**: não adicione escopos. O servidor pede só `openid`, `email` e `profile`, que não são sensíveis.
4. **Clients → Create client**: tipo **Web application**. Em **Authorized redirect URIs**, adicione exatamente:

```text
https://<url-do-worker>/api/auth/callback/google
```

Para desenvolvimento local, adicione também `http://localhost:8787/api/auth/callback/google`. Anote o Client ID e o Client Secret.

### Quem consegue entrar

Só entra quem tem o e-mail verificado pelo Google e foi aprovado por um admin no app. Quem está em `ADMIN_EMAILS` ou na lista opcional `ALLOWED_EMAILS` (passo 5) entra sem aprovação.

O primeiro login de um desconhecido só cria um pedido de entrada, com nome e e-mail, no Durable Object; nada é gravado no banco de contas. São no máximo 50 pedidos pendentes, e os parados há mais de 30 dias são apagados quando chega um novo.

O modo "Testing" do Google não substitui esse controle: a [documentação](https://support.google.com/cloud/answer/15549945) abre uma exceção para apps que pedem apenas nome, e-mail e perfil, que é o caso deste servidor. Como o servidor decide quem entra, o app pode ficar em produção (**Audience → Publish app**).

## 5. Configurar os secrets

| Secret | Valor |
| --- | --- |
| `BETTER_AUTH_SECRET` | Valor aleatório longo, criado por você. Trocá-lo encerra todas as sessões |
| `GOOGLE_CLIENT_ID` | Client ID do passo anterior |
| `GOOGLE_CLIENT_SECRET` | Client Secret do passo anterior |
| `ADMIN_EMAILS` | E-mails Google dos admins, separados por vírgula ou quebra de linha |
| `ALLOWED_EMAILS` | Opcional: e-mails Google de quem entra sem aprovação, no mesmo formato |
| `SFU_APP_ID` | App ID do Realtime SFU |
| `SFU_APP_SECRET` | App Secret do Realtime SFU |

Para gerar o `BETTER_AUTH_SECRET`:

```bash
node -e "console.log(require('crypto').randomBytes(32).toString('base64url'))"
```

Envie cada um; o Wrangler pede o valor sem gravá-lo em arquivo nem no histórico do shell:

```bash
npx wrangler secret put BETTER_AUTH_SECRET
npx wrangler secret put GOOGLE_CLIENT_ID
npx wrangler secret put GOOGLE_CLIENT_SECRET
npx wrangler secret put ADMIN_EMAILS
npx wrangler secret put SFU_APP_ID
npx wrangler secret put SFU_APP_SECRET
```

Os secrets são mantidos nos próximos deploys. Para trocar um valor, rode o mesmo comando de novo.

O papel é calculado a cada requisição: quem está em `ADMIN_EMAILS`, com o e-mail verificado pelo Google, é `admin`; os demais são `user`. Um admin não pode ser revogado; tire o e-mail da lista antes.

### Liberar ou retirar alguém

1. A pessoa tenta entrar com o Google e o app avisa que o pedido foi enviado.
2. Um admin abre o painel de administração e, em **Pedidos de entrada**, escolhe **Aprovar** ou **Recusar**.
3. Aprovada, a pessoa entra de novo, sempre como `user`. Recusada, o pedido some; uma nova tentativa cria outro.

A aprovação é do e-mail e vale enquanto o Google o disser verificado. Antes do primeiro acesso, ela pode ser desfeita com **Recusar**; depois, use **Revogar**, que corta o acesso na hora. **Restaurar** libera a pessoa de novo.

#### Lista `ALLOWED_EMAILS` (opcional)

Serve para liberar pessoas sem passar por pedidos. O `secret put` **substitui a lista inteira**, e o valor antigo não pode ser lido de volta. Guarde a lista em um arquivo fora do repositório, que é público, com um e-mail por linha, exatamente como aparece na conta Google da pessoa. Para mudar, edite o arquivo e envie-o de novo:

```bash
cat <caminho-do-arquivo> | npx wrangler secret put ALLOWED_EMAILS
```

Se o `cat` não encontrar o arquivo, a lista é trocada por uma vazia: corrija o caminho e rode de novo. No prompt interativo do Wrangler, separe os e-mails por vírgula; um por linha só funciona pelo arquivo.

A mudança costuma valer em até 5 minutos, inclusive para quem está em uma chamada; no pior caso, leva cerca de 10. Parte da espera vem de como a Cloudflare [atualiza Durable Objects em uso](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/).

Quem sai da lista e não foi aprovado pelo app perde o acesso mesmo com sessão aberta e recupera a mesma sessão se voltar ou for aprovado, a menos que tenha saído da conta ou sido revogado. Se tentar entrar, vira um pedido. O painel continua mostrando a pessoa como ativa.

### Conta Google recriada ou e-mail trocado

A identidade é a conta Google, não o e-mail. Se a pessoa apagou a conta e criou outra com o mesmo e-mail, ou trocou o e-mail da conta por um liberado que já era de outro usuário, o login termina com `login_failed`. Confirme com ela e apague a conta antiga, o que também remove as sessões dela:

```bash
npx wrangler d1 execute disgracord-auth --remote --command "DELETE FROM user WHERE email = 'pessoa@example.com'"
```

No próximo login ela entra como um usuário novo, com perfil em branco; o antigo continua na lista de usuários. Atenção: uma revogação vale para o usuário antigo e não passa para o novo; enquanto o antigo estiver revogado, a conta nova com o mesmo e-mail só entra se ele estiver na lista. Para manter a pessoa barrada, tire o e-mail da lista.

### Atualizando de uma versão sem `ALLOWED_EMAILS`

Depois do deploy, quem não é admin perde o acesso até ser aprovado no app. Para evitar a interrupção, envie a lista `ALLOWED_EMAILS` antes.

### Atualizando da versão com convites

O primeiro acesso após o deploy apaga os usuários, tokens e convites antigos, sem volta. Mensagens, imagens e backup continuam, com o nome gravado em cada mensagem. Todos entram de novo com o Google, e só um admin pode apagar as mensagens antigas. O secret `BOOTSTRAP_SECRET` não é mais usado: `npx wrangler secret delete BOOTSTRAP_SECRET`.

## API

Exceto onde indicado, as rotas exigem `Authorization: Bearer <token>`. Erros vêm como `{ "error": "<código>" }`.

| Rota | Uso |
| --- | --- |
| `GET /health` | Saúde do servidor (sem autenticação) |
| `GET /desktop/login?port&state&challenge` | Início do login no navegador (sem autenticação) |
| `GET /api/auth/callback/google` | Retorno do Google (sem autenticação). As demais rotas `/api/auth/*` respondem 404 |
| `GET /desktop/complete` | Fim do login no navegador; volta para o aplicativo |
| `POST /desktop/token` | Troca `{ code, verifier }` por `{ token, user }` (sem autenticação) |
| `POST /api/logout` | Encerra a sessão atual, com a voz e as telas abertas por ela |
| `GET /api/me` | Perfil próprio: `{ user_id, display_name, bio, avatar_id, role }` |
| `PATCH /api/me` | Muda `display_name` (1 a 32, com ao menos um caractere visível) ou `bio` (até 190) |
| `PUT /api/me/avatar`, `DELETE /api/me/avatar` | Troca ou remove o avatar |
| `GET /api/avatars/{id}` | Baixa um avatar |
| `GET /api/admin/users` | Lista usuários em `{ users }`, com e-mail (admin) |
| `POST /api/admin/revoke` | Revoga `{ user_id }`, encerra as sessões e fecha as tracks (admin) |
| `POST /api/admin/restore` | Libera de novo um `{ user_id }` revogado, que precisa refazer o login (admin) |
| `GET /api/admin/requests` | Pedidos pendentes e aprovados que ainda não entraram: `{ requests: [{ email, name, requested_at, approved_at }] }`, dos mais antigos para os mais novos (admin) |
| `POST /api/admin/approve` | Aprova o pedido de `{ email }`; 404 `request_not_found` se não houver (admin) |
| `POST /api/admin/refuse` | Apaga o pedido de `{ email }`, ou a aprovação de quem ainda não entrou; 404 `request_not_found` nos demais casos (admin) |
| `GET /api/ws` | WebSocket de presença, sinalização e chat |
| `GET /api/messages` | Histórico do chat |
| `POST /api/messages` | Envia uma mensagem |
| `DELETE /api/messages/{id}` | Apaga uma mensagem (autor ou admin) |
| `POST /api/media` | Envia uma imagem |
| `GET /api/media/{id}` | Baixa uma imagem |
| `POST /api/sfu/publish`, `POST /api/sfu/subscribe`, `PUT /api/sfu/renegotiate`, `PUT /api/sfu/tracks/close` | Proxy do Realtime SFU (voz) |
| `POST /api/screen/publish` | Compartilha a tela: `{ mid, offer }` → `{ session_id, track_name, answer }` |
| `POST /api/screen/watch` | Assiste à tela de `{ user_id }` → `{ session_id, publisher_session_id, offer }` |
| `PUT /api/screen/renegotiate` | Conclui a recepção com `{ session_id, answer }` |
| `POST /api/screen/stop` | Encerra o próprio envio ou recepção `{ session_id }` |

### Login do aplicativo

Segue a RFC 8252, com PKCE. O aplicativo abre um listener em `127.0.0.1:<port>` e o navegador em `/desktop/login`, com `state` e `challenge` (S256) de 43 caracteres. Depois do Google, o navegador volta para `http://127.0.0.1:<port>/callback` com `code` e `state`, ou com `error` (`access_denied`, `approval_pending`, `not_allowed`, `revoked` ou `login_failed`) e `state`.

`approval_pending` indica que o pedido de entrada foi registrado. `not_allowed` é para e-mail não verificado, pessoa revogada sem liberação ou limite de pedidos atingido.

O código vale 60 segundos e uma única tentativa: um `verifier` errado também o gasta. Revogar o usuário apaga os códigos pendentes dele. `/desktop/token` responde 400 `invalid_code` em todos esses casos. A sessão dura 90 dias e é renovada com o uso. As rotas de login aceitam cerca de 20 requisições por minuto por IP em cada rota (429 `rate_limited`).

### Pedidos de entrada

Só os admins recebem pelo WebSocket `{ "type": "access_requests", "count" }`, com o número de pendentes: logo depois do `welcome` e sempre que ele muda.

### Chat

`GET /api/messages?before_seq=<N>&limit=<1..100>` (padrão 50) responde `{ messages, has_more, next_before_seq }`. A primeira página traz as mensagens mais recentes; dentro de cada página, a ordem é da mais antiga para a mais nova. Para carregar as anteriores, passe `next_before_seq` como `before_seq`. Mensagens apagadas continuam na lista com `deleted_at` preenchido, `body` vazio e mídia nula.

`POST /api/messages` recebe `{ body, reply_to?, media_id? }`: até 4.000 caracteres, com texto ou `media_id` obrigatório. O `media_id` precisa ter sido enviado pelo próprio autor. Responde `201 { message }`.

Pelo WebSocket, `{ "type": "chat_send", body, reply_to?, media_id? }` faz o mesmo envio. Todos os conectados, inclusive o autor, recebem `{ "type": "chat_message", message }` e `{ "type": "chat_message_deleted", id }`.

### Imagens

`POST /api/media` recebe os bytes da imagem no corpo, até 8 MiB:

- `Content-Type`: `image/jpeg`, `image/png` ou `image/webp`, conferido com o conteúdo do arquivo.
- `X-Media-Width` e `X-Media-Height` (ou `?width=&height=`): de 1 a 8192, conferidos com o cabeçalho da imagem.

Responde `201 { media_id, width, height, mime, size_bytes }`. Apagar a última mensagem que usa uma imagem também a apaga do R2.

Avatares seguem as mesmas regras, com limite de 1 MiB e 1024x1024. Trocar ou remover o avatar apaga o anterior do R2.

### Mesma conta em dois computadores

A voz pertence ao login que entrou nela. Eventos de voz de outro login da mesma conta são ignorados, e só a queda do login dono expira a sessão. Se o outro login entrar na chamada, ele assume a voz: as telas do primeiro são encerradas e ele recebe pelo WebSocket `{ "type": "error", "code": "voice_replaced", "message" }`; deve sair da chamada sem reconectar.

### Compartilhamento de tela

Só o login que está na voz pode compartilhar (409 `not_in_voice`), uma tela por usuário: publicar de novo substitui a anterior. `watch` responde 404 `not_sharing`, 400 `cannot_watch_self` ou 502 `sfu_track_rejected` enquanto o vídeo não chega ao SFU; nesse último caso, tente de novo. Cada usuário assiste a até 4 telas; a mais antiga dá lugar à nova. Usar a sessão de outra pessoa, ou uma já encerrada, responde 403 `session_not_owned`.

Sair da voz, fazer logout, ser revogado ou ficar mais de 45 segundos sem conexão encerra o envio e as recepções daquele login, além de quem assistia a ele. Reconectar a voz não derruba a tela. O campo `screen` (`{ session_id, started_at }` ou `null`) de cada participante, em `presence_snapshot`, mostra quem compartilha.

**Custo:** a 8 Mbps, cada espectador consome cerca de 3,6 GB por hora. O Realtime cobra só o tráfego que sai para os clientes: US$ 0,05 por GB depois de 1.000 GB grátis por mês, franquia que inclui a voz e equivale a cerca de 277 horas de espectador ([preços](https://developers.cloudflare.com/realtime/sfu/pricing/), dezembro de 2026).

### Backup

Quando o chat muda, o servidor grava o histórico em `backups/messages-latest.json.gz` no bucket, no máximo a cada 6 horas. Cada backup substitui o anterior. Para mudar o intervalo, defina a variável `BACKUP_INTERVAL_MS`. O arquivo não é acessível pela API; para baixá-lo:

```bash
npx wrangler r2 object get disgracord-media/backups/messages-latest.json.gz --remote --file messages-latest.json.gz
```

## Desenvolvimento

Copie `.dev.vars.example` para `.dev.vars` (não versionado), preencha com os secrets da tabela acima e crie as tabelas do D1 local:

```bash
npx wrangler d1 migrations apply AUTH_DB --local
```

```bash
npm run dev                      # servidor local em http://localhost:8787
npm run types                    # gera worker-configuration.d.ts (não versionado)
npm run typecheck                # gera os tipos e roda tsc em src e test
npm test                         # testes de login, perfil e tela no workerd local, sem rede
npm run auth:schema              # gera o esquema completo do Better Auth (banco novo)
npx wrangler deploy --dry-run    # valida o bundle e os bindings sem publicar
```

Ao atualizar o Better Auth, compare a saída de `auth:schema` com `migrations/`. Se o esquema mudar, desfaça a alteração no arquivo existente e crie uma migração nova com a diferença: arquivos já aplicados não rodam de novo.
