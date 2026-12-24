# Efeitos sonoros do Disgraçord

Copyright (c) 2026 Disgraçord Contributors

Os oito efeitos originais desta pasta são distribuídos sob a
[licença MIT do projeto](../../LICENSE).

Os toques de base foram gerados para o Disgraçord com OpenAI Sound.
Nenhum trecho de áudio do Discord foi usado. Cada aviso combina dois
toques curtos e arredondados, editados com reamostragem, filtro
passa-baixas e ajustes de volume. A afinação varia nos primeiros 13,5 ms
de cada ataque para dar a sensação de uma bolha. Não há eco nem
reverberação adicionada.

O microfone tem o par mais rápido. O fone usa um registro mais grave,
com a segunda nota abafada ao desligar e mais aberta ao ligar. A entrada
e a saída da chamada usam um salto de quinta. Os avisos de outras pessoas
repetem esse salto em um registro mais agudo e duram 43 ms a menos.

| Arquivo | Evento | Notas aproximadas | Entre ataques | Duração | Pico bruto | Ganho | Pico reproduzido |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| `mute.wav` | Desligar o microfone | Sol4 → Ré4 | 57 ms | 136 ms | 0,375 | 1,0 | 0,375 |
| `unmute.wav` | Ligar o microfone | Ré4 → Sol4 | 57 ms | 136 ms | 0,370 | 1,0 | 0,370 |
| `deafen.wav` | Desligar o fone | Ré4 → Lá3 | 79 ms | 188 ms | 0,735 | 0,5 | 0,367 |
| `undeafen.wav` | Ligar o fone | Lá3 → Ré4 | 79 ms | 188 ms | 0,730 | 0,5 | 0,365 |
| `join.wav` | Entrar na chamada | Mi4 → Si4 | 84 ms | 207 ms | 0,790 | 0,5 | 0,395 |
| `leave.wav` | Sair da chamada | Si4 → Mi4 | 84 ms | 207 ms | 0,780 | 0,5 | 0,390 |
| `peer_join.wav` | Outra pessoa entrou | Sol4 → Ré5 | 67 ms | 164 ms | 0,678 | 0,4 | 0,271 |
| `peer_leave.wav` | Outra pessoa saiu | Ré5 → Sol4 | 67 ms | 164 ms | 0,666 | 0,4 | 0,266 |

Os picos são amplitudes lineares de 0 a 1, arredondadas após a medição.
Com os ganhos de [`chimes.rs`](../../crates/audio/src/chimes.rs), os avisos
de outras pessoas ficam 4,5 LU abaixo dos respectivos avisos pessoais.
A medição usa o filtro `ebur128` do FFmpeg em uma janela de 400 ms
a partir do início de cada arquivo, completada com silêncio.

Os arquivos são RIFF/WAVE PCM de 16 bits, mono, a 48 kHz. Cada toque
começa com uma subida suave de volume. Os oito arquivos têm média
exatamente zero e terminam com pelo menos 1 ms de silêncio digital.
