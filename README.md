# Disgraçord

Voz de baixa latência, compartilhamento de tela e chat de texto e imagens para grupos pequenos de amigos que jogam juntos. É um aplicativo nativo para Windows, feito em **Rust + GPUI**, e cada grupo hospeda o próprio servidor na **Cloudflare** (Workers, Durable Objects, Realtime SFU e R2).

O objetivo é não competir com o jogo por memória, CPU ou GPU.

| Situação | Consumo |
| --- | --- |
| RAM privada do daemon em chamada, com 2 amigos falando | ~3,9 MB |
| VRAM com a janela minimizada | 0 MB: a interface encerra e só o daemon continua |
| CPU do daemon ocioso, fora de chamada | ~0% |
| CPU do daemon em chamada, com 2 amigos e microfone aberto | ~27 ms por segundo (menos de 3% de um núcleo) |

Medido com o build de release em um Ryzen 9 9950X3D. A CPU em chamada varia com o processador e com a carga da máquina.

A tabela não inclui o compartilhamento de tela, que usa CPU, GPU, VRAM e rede enquanto está ativo. Ele roda em um processo separado, aberto só para compartilhar ou assistir; ao terminar, o processo fecha e devolve tudo.

## Instalar

Requer Windows 10 ou 11 de 64 bits. Para compartilhar a tela ou assistir a uma, também é preciso:

- Windows 10 versão 1903 ou mais nova;
- placa de vídeo com driver atualizado e H.264 por hardware (codificação para compartilhar, decodificação para assistir);
- nas edições N do Windows, o Media Feature Pack;
- para compartilhar, cerca de 8 Mbps de upload.

1. Em [**Releases**](https://github.com/adeuan-anjos/disgracord/releases/latest), baixe `Disgracord-Setup-v<versão>.exe`.
2. Execute. Não precisa de administrador: ele instala em `%LOCALAPPDATA%\Programs\Disgraçord` e cria os atalhos no Menu Iniciar e, se você quiser, na área de trabalho.

Os executáveis não têm certificado Authenticode, então o SmartScreen pode exibir um aviso: clique em **Mais informações** e em **Executar assim mesmo**. Para conferir o arquivo antes, compare `Get-FileHash .\Disgracord-Setup-v<versão>.exe` com o `SHA256SUMS.txt` da release.

Para remover, use **Aplicativos instalados** do Windows. Sua conta e suas preferências continuam em `%LOCALAPPDATA%\Disgracord`; apague essa pasta se não for voltar.

Quem usava o `.zip` da v0.1.0 precisa executar o instalador uma vez: aquela versão não sabe se atualizar para este formato.

### Entrar com o Google

Clique em **Continuar com o Google**. Se a tela inicial pedir o endereço do servidor (`https://...`), peça-o a quem o administra e cole-o antes. Quando o instalador já traz um servidor, dá para trocar em **Usar outro servidor**. O login acontece no seu navegador; ao terminar, volte ao programa. Se desistir, clique em **Cancelar**: a espera também acaba sozinha em 5 minutos. Se o servidor ainda não liberou seu e-mail, o login envia um pedido de entrada; depois que um administrador aprovar, entre de novo.

Entre só em um servidor em que você confia: quem administra o servidor vê seu nome e seu e-mail do Google. Nome, foto e bio podem ser mudados em **Configurações → Perfil**.

Quem usava um convite de uma versão anterior precisa entrar de novo. O endereço do servidor já aparece preenchido.

### Compartilhar a tela

Na chamada, clique em **Compartilhar tela**, ao lado dos botões de voz, e escolha uma tela ou janela. O vídeo sai em 1080p, com meta de 60 quadros por segundo; se a rede não der conta, a qualidade diminui. O som do computador não é transmitido, e ninguém controla o seu computador.

Para ver a tela de alguém, clique em **Assistir** ao lado do nome. Ela abre em um painel sobre as mensagens, uma por vez, e o campo de escrever continua à vista; o painel avisa quando chegam mensagens novas. No alto dele ficam **Abrir em janela** e **Fechar** (ou aperte Esc). Em janelas separadas dá para ver até 4 telas ao mesmo tempo, com tela cheia pelo F11. Se a placa de vídeo não puder mostrar a tela dentro do programa, a janela separada abre sozinha.

Sair da chamada encerra tudo. Fechar o programa, ou deixá-lo minimizado até ele se fechar, também encerra a tela que estava dentro dele, mas não a voz, o seu compartilhamento nem as janelas separadas.

Enquanto você compartilha, o **Assistir** ao lado do seu próprio nome mostra a sua tela como os outros a veem, sem gastar internet. Se você compartilha um monitor inteiro, a janela do Disgraçord fica fora das capturas de tela enquanto a prévia estiver aberta nela, para não aparecer dentro de si mesma.

### Prioridade para o jogo

Com um jogo em uso, o programa faz os outros aplicativos cederem processador, placa de vídeo e memória. Cerca de dez segundos depois de você sair do jogo, tudo volta ao que era; se o programa for encerrado à força, volta quando ele abrir de novo. Dá para desligar em **Configurações → Janela e jogo**.

- **Como o jogo é reconhecido:** é a janela em foco que o próprio Windows registrou como jogo (a mesma lista do Modo de Jogo), ou que usa a tela cheia exclusiva do Direct3D. PUBG, League of Legends e alguns outros são reconhecidos também pelo nome.
- **O que muda:** os outros aplicativos da sua sessão passam a prioridade abaixo do normal, modo de eficiência, prioridade de memória baixa (a memória deles é a primeira a ser liberada se faltar) e prioridade de GPU abaixo do normal, no que o Windows permitir. Um jogo sem anti-cheat também sobe: prioridade alta no processador e acima do normal na placa de vídeo.
- **O que não muda:** o que é do Windows, o que roda como Administrador e programas conhecidos de voz, transmissão, áudio e sobreposição, como Discord e OBS. Uma chamada de voz dentro do navegador não é reconhecida e cede como o resto do navegador.
- **Ryzen X3D com 3D V-Cache em um só CCD:** o Windows com o driver de chipset da AMD já costuma levar o jogo para esse CCD, e o programa mostra se isso está acontecendo. Se não estiver, ele leva o jogo para lá e os outros aplicativos para o outro CCD.
- **Anti-cheat:** o processo de um jogo protegido, como PUBG e League of Legends, nunca é ajustado pelo programa. Em **Configurações → Janela e jogo**, o botão **Ativar** faz o próprio Windows abrir esses jogos com prioridade alta (`PerfOptions` no registro). Pede administrador uma vez e vale na próxima abertura do jogo. Antes de desinstalar, clique em **Desfazer**: o desinstalador não remove essa configuração.
- **Outros processadores, inclusive Intel antigos:** não há CCD a escolher; vale a prioridade sobre os outros aplicativos.

### Atualizações automáticas

Ao abrir, o programa procura uma versão nova em `adeuan-anjos/disgracord`, baixa o instalador, fecha, atualiza e reabre sozinho. Durante uma chamada ele não interrompe: mostra o botão **Atualizar agora**, que encerra a chamada e atualiza. Só são aceitos instaladores assinados pela chave embutida no programa.

Se uma versão der problema, baixe a anterior em Releases e execute o instalador dela. A versão que o programa já tentou instalar sozinho não é reinstalada sem você clicar no botão.

Para usar outro repositório, mude `update_repo` em `%LOCALAPPDATA%\Disgracord\config.toml` com o programa fechado; com o campo vazio (`""`), a busca fica desligada.

## Hospedar o servidor

O backend fica em [`server/`](server/) e roda na sua conta da Cloudflare. O passo a passo de deploy, secrets, login com o Google e administradores está em [`server/README.md`](server/README.md).

## Arquitetura

| Parte | Papel |
| --- | --- |
| `disgracord-daemon.exe` (`crates/daemon`) | Login, voz, rede, uploads, bandeja, atalhos globais e atualizações. Não usa GPU. |
| `disgracord.exe` (`crates/ui`) | Interface em GPUI. Só mostra o estado recebido do daemon e encerra depois de um tempo minimizada. |
| `disgracord-screen.exe` (`crates/screen`) | Compartilhamento de tela: captura, H.264 por hardware e exibição, em texturas compartilhadas com a interface ou em uma janela própria. O daemon o abre sob demanda, um processo por tela. |
| `crates/audio` | WASAPI, supressão de ruído, Opus 48 kbps com FEC e DTX, jitter buffer e mixer |
| `crates/net` | WebRTC (`str0m`) com o Cloudflare Realtime SFU, para voz e tela, e sinalização |
| `crates/protocol` | Mensagens entre daemon, interface e servidor |
| `server/` | Worker e Durable Object: login (Better Auth), presença, perfis, chat e proxy do SFU |
| `installer/` | Instalador por usuário (Inno Setup) |
| `tools/release-signer` | Assinatura offline das versões |

## Segurança

- **Login:** feito no navegador do sistema (RFC 8252) com PKCE. O programa nunca vê sua senha do Google. A resposta chega por uma porta temporária, aberta só em `127.0.0.1` e só durante o login.
- **Token da sessão:** cifrado no disco com o Windows DPAPI, vinculado ao seu usuário do Windows. Sair da conta encerra a sessão também no servidor; se ele estiver fora do ar, o programa avisa, e a sessão só vence depois de 90 dias sem uso.
- **Named Pipe:** a ACL só dá acesso ao usuário que iniciou o daemon.
- **Atualizações:** manifesto assinado com Ed25519 e instalador conferido por SHA-256. Versões iguais ou mais antigas são recusadas.
- **Imagens:** o bucket R2 é privado, e o Worker só entrega arquivos a usuários autenticados.
- **Segredos do servidor:** existem apenas como secrets do Worker. O código que conclui o login vale 60 segundos, serve uma vez e só o hash dele é gravado.
- **Compartilhamento de tela:** os títulos das janelas só aparecem no seletor; não vão para o servidor nem para os logs. A imagem mostrada dentro do programa passa entre os processos por objetos com nome aleatório, abertos só para o seu usuário.

O áudio e o vídeo são cifrados em trânsito, mas não de ponta a ponta: eles passam pelo SFU da Cloudflare.

### Auditar o código

Você precisa de Python 3, Rust estável, das ferramentas de C++ do Visual Studio e do CMake.

```powershell
python scripts/audit-repo.py      # segredos, chaves e caminhos locais
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --manifest-path tools/release-signer/Cargo.toml
```

Pontos de partida para a leitura:

- [`login.rs`](crates/daemon/src/login.rs): login pelo navegador
- [`storage.rs`](crates/daemon/src/storage.rs): DPAPI
- [`security.rs`](crates/daemon/src/security.rs): ACL
- [`ipc.rs`](crates/daemon/src/ipc.rs): Named Pipe
- [`game_mode`](crates/daemon/src/game_mode/mod.rs): prioridade para o jogo
- [`updater.rs`](crates/daemon/src/updater.rs): assinatura, download e execução do instalador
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

1. Atualize `version` em `Cargo.toml` (`[workspace.package]`) e em `crates/ui/Cargo.toml`. O script recusa uma versão diferente da compilada.
2. Teste o instalador localmente. O resultado fica em `dist/`:

   ```powershell
   .\scripts\release.ps1 -Version 0.2.0
   ```

3. Faça o commit, envie-o ao GitHub e publique (requer o [GitHub CLI](https://cli.github.com/) autenticado):

   ```powershell
   .\scripts\release.ps1 -Version 0.2.0 -Repo dono/repositorio -SigningKey E:\chaves\disgracord.key -Server https://voz.example -Publish
   ```

   `-Server` põe o endereço do seu servidor no instalador, e as pessoas só precisam entrar com o Google. Repita-o em toda versão: sem ele, a tela inicial pede o endereço. Ele fica legível no executável, então não o trate como segredo.

O script audita o repositório, roda os testes, compila, confere se os executáveis não contêm caminhos da sua máquina, gera o instalador, assina o manifesto e publica. `-SkipTests` pula os testes e o clippy em builds locais. O Inno Setup, usado no instalador, é baixado para `target/` na primeira vez. Se o Windows bloquear o script, use `powershell -ExecutionPolicy Bypass -File scripts\release.ps1 ...`.

Para conferir uma release já baixada:

```powershell
cargo run --release --manifest-path tools/release-signer/Cargo.toml -- verify --pubkey <chave-pública> --manifest manifest.json --sig manifest.json.sig --package Disgracord-Setup-v0.2.0.exe
```

## Licença

MIT. Consulte [LICENSE](LICENSE).
