# Disgraçord

Voz de baixa latência e chat de texto e imagens para grupos pequenos de amigos que jogam juntos. É um aplicativo nativo para Windows, feito em **Rust + GPUI**, e cada grupo hospeda o próprio servidor na **Cloudflare** (Workers, Durable Objects, Realtime SFU e R2).

O objetivo é não competir com o jogo por memória, CPU ou GPU.

| Situação | Consumo |
| --- | --- |
| RAM privada do daemon em chamada, com 2 amigos falando | ~3,9 MB |
| VRAM com a janela minimizada | 0 MB: a interface encerra e só o daemon continua |
| CPU do daemon ocioso, fora de chamada | ~0% |
| CPU do daemon em chamada, com 2 amigos e microfone aberto | ~27 ms por segundo (menos de 3% de um núcleo) |

Medido com o build de release em um Ryzen 9 9950X3D. A CPU em chamada varia com o processador e com a carga da máquina.

## Instalar

Requer Windows 10 ou 11 de 64 bits.

1. Em [**Releases**](https://github.com/adeuan-anjos/disgracord/releases/latest), baixe `disgracord-v<versão>-windows-x64.zip` e `SHA256SUMS.txt`.
2. Confira o arquivo no PowerShell. O resultado precisa ser igual ao de `SHA256SUMS.txt`:

   ```powershell
   Get-FileHash .\disgracord-v<versão>-windows-x64.zip
   ```

3. Extraia tudo para uma pasta sua, como `%LOCALAPPDATA%\Programs\Disgracord`, e abra `disgracord.exe`. Mantenha os dois executáveis juntos.

Os executáveis não têm certificado Authenticode, então o SmartScreen pode exibir um aviso na primeira execução.

### Entrar com um convite

Peça um código `DG1-...` a quem administra o servidor e cole-o na tela inicial. Antes de entrar, confira o domínio do servidor que aparece na tela. Cada código funciona uma vez e vale por 24 horas. Trate-o como uma senha até usá-lo.

### Atualizações automáticas

O daemon procura versões novas em `adeuan-anjos/disgracord`. Para usar outro repositório, mude `update_repo` em `%LOCALAPPDATA%\Disgracord\config.toml` com o programa fechado; com o campo vazio (`""`), a busca fica desligada. Ele só instala pacotes assinados pela chave embutida no programa, nunca durante uma chamada, e volta à versão anterior se a nova não iniciar.

## Hospedar o servidor

O backend fica em [`server/`](server/) e roda na sua conta da Cloudflare. O passo a passo de deploy, secrets, primeiro administrador e convites está em [`server/README.md`](server/README.md).

## Arquitetura

| Parte | Papel |
| --- | --- |
| `disgracord-daemon.exe` (`crates/daemon`) | Voz, rede, uploads, bandeja, atalhos globais e atualizações. Não usa GPU. |
| `disgracord.exe` (`crates/ui`) | Interface em GPUI. Só mostra o estado recebido do daemon e encerra depois de um tempo minimizada. |
| `crates/audio` | WASAPI, supressão de ruído, Opus 48 kbps com FEC e DTX, jitter buffer e mixer |
| `crates/net` | WebRTC (`str0m`) com o Cloudflare Realtime SFU e sinalização |
| `crates/protocol` | Mensagens entre daemon, interface e servidor |
| `server/` | Worker e Durable Object: presença, convites, chat e proxy do SFU |
| `tools/release-signer` | Assinatura offline das versões |

## Segurança

- **Token da conta:** cifrado no disco com o Windows DPAPI, vinculado ao seu usuário do Windows.
- **Named Pipe:** a ACL só dá acesso ao usuário que iniciou o daemon.
- **Atualizações:** manifesto assinado com Ed25519 e pacote conferido por SHA-256. Versões iguais ou mais antigas são recusadas.
- **Imagens:** o bucket R2 é privado, e o Worker só entrega arquivos a usuários autenticados.
- **Segredos do servidor:** existem apenas como secrets do Worker. O banco guarda somente o hash dos tokens.

O áudio é cifrado em trânsito, mas não de ponta a ponta: ele passa pelo SFU da Cloudflare.

### Auditar o código

Você precisa de Python 3, Rust estável, das ferramentas de C++ do Visual Studio e do CMake.

```powershell
python scripts/audit-repo.py      # segredos, chaves e caminhos locais
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --manifest-path tools/release-signer/Cargo.toml
```

Pontos de partida para a leitura:

- [`security.rs`](crates/daemon/src/security.rs): DPAPI e ACL
- [`ipc.rs`](crates/daemon/src/ipc.rs): Named Pipe
- [`updater.rs`](crates/daemon/src/updater.rs): assinatura, instalação e rollback
- [`media.ts`](server/src/media.ts): acesso às imagens

## Gerar uma release

O build é feito na máquina de quem publica, com [`scripts/release.ps1`](scripts/release.ps1) (Windows PowerShell 5.1 ou mais novo).

### Uma vez: criar a chave de assinatura

```powershell
cargo run --release --manifest-path tools/release-signer/Cargo.toml -- keygen --out E:\chaves\disgracord.key
```

O comando imprime a chave pública. Cole-a em `UPDATE_PUBLIC_KEY_HEX`, em `crates/daemon/src/updater.rs`, e faça o commit. Enquanto o valor estiver zerado, o programa recusa qualquer atualização.

O arquivo da chave privada não é cifrado. Guarde-o fora do repositório, com um backup offline: sem ele, quem já instalou o programa não recebe mais atualizações automáticas.

### A cada versão

1. Atualize `version` em `Cargo.toml` (`[workspace.package]`) e em `crates/ui/Cargo.toml`. O script recusa uma versão diferente da compilada, porque o updater a desfaria.
2. Teste o pacote localmente. O resultado fica em `dist/`:

   ```powershell
   .\scripts\release.ps1 -Version 0.2.0
   ```

3. Faça o commit, envie-o ao GitHub e publique (requer o [GitHub CLI](https://cli.github.com/) autenticado):

   ```powershell
   .\scripts\release.ps1 -Version 0.2.0 -Repo dono/repositorio -SigningKey E:\chaves\disgracord.key -Publish
   ```

O script audita o repositório, roda os testes, compila, confere se os executáveis não contêm caminhos da sua máquina, monta o `.zip`, assina o manifesto e publica. `-SkipTests` pula os testes e o clippy em builds locais. Se o Windows bloquear o script, use `powershell -ExecutionPolicy Bypass -File scripts\release.ps1 ...`.

Para conferir uma release já baixada:

```powershell
cargo run --release --manifest-path tools/release-signer/Cargo.toml -- verify --pubkey <chave-pública> --manifest manifest.json --sig manifest.json.sig --zip disgracord-v0.2.0-windows-x64.zip
```

## Licença

MIT. Consulte [LICENSE](LICENSE).
