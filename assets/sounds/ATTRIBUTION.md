# Efeitos sonoros

Todos os sons vêm do **SoundKit**, da Soundza: <https://github.com/soundza/soundkit>
(coleção de interface: <https://soundza.com/soundkit/ui>).

- **Licença:** [CC0 1.0 Universal](https://creativecommons.org/publicdomain/zero/1.0/) (domínio público).
  O uso é livre e não exige crédito; este arquivo só registra a origem.
- **Origem:** o projeto declara que são efeitos não gerados por IA, liberados em CC0 por seus criadores.
- **Obtidos em:** 2026-12-23, dos WAVs originais em `https://soundza.com/soundkit/<nome>.wav`.

| Arquivo | Evento | Som original |
| --- | --- | --- |
| `mute.wav` | Microfone desligado | `ui-toggle-switch-off` |
| `unmute.wav` | Microfone ligado | `ui-toggle-switch-on` |
| `deafen.wav` | Fone desligado | `cartoon-ui-cancel` |
| `undeafen.wav` | Fone ligado | `waterdrop-ui-click` |
| `join.wav` | Você entrou na chamada | `confirmation-1` |
| `leave.wav` | Você saiu da chamada | `question-1` |
| `peer_join.wav` | Alguém entrou na chamada | `affirmative-decision-chime` |
| `peer_leave.wav` | Alguém saiu da chamada | `two-tone-hint-chime` |

## Alterações

Conversão para WAV PCM de 16 bits, mono, 48 kHz; filtro passa-altas em 40 Hz; corte do
silêncio nas pontas, com fades curtos; pico normalizado em -6 dBFS.
