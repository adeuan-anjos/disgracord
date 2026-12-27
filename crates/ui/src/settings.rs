//! Configurações: perfil, áudio, atalhos, janela e diagnóstico.

use std::time::Duration;

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, IntoElement, ParentElement as _,
    SharedString, Styled as _, Subscription, Window, div, px,
};
use coss_gpui::{
    ActiveTheme as _, Align, Badge, BadgeSize, BadgeVariant, Button, ButtonSize, ButtonVariant,
    Dialog, DialogHandle, DialogHeader, DialogPanel, DialogPopup, DialogTitle, Icon, IconName,
    Menu, MenuRadioGroup, MenuRadioItem, Separator, Slider, Tabs, TabsList, TabsPanel, TabsTab,
};
use disgracord_protocol::ipc::{AudioDevice, DaemonDiagnostics, IpcCommand, UpdatePhase};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use crate::app::Root;
use crate::ipc::set_game_launch;
use crate::model::{capitalize, device_label, game_line, hotkey_from_keys};
use crate::profile::{ProfileForm, profile_tab};
use crate::widgets::{
    caption, column, error_line, heading, level_bar, on_click, on_value, row, switch_row,
};

const DIAGNOSTICS: &str = "diagnostics";
/// Valor do menu para "Padrão do Windows"; não é um ID de dispositivo.
const SYSTEM_DEFAULT: &str = "";
const CAPTURE_POLL: Duration = Duration::from_millis(25);
const VK_ESCAPE: u16 = 0x1B;

/// Qual atalho está sendo definido.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeySlot {
    Mute,
    Deafen,
    PushToTalk,
}

pub struct SettingsView {
    dialog: DialogHandle,
    pub profile: ProfileForm,
    tab: SharedString,
    pub capture: Option<HotkeySlot>,
    /// Impede as teclas de chegarem à janela durante a captura.
    keystrokes: Option<Subscription>,
}

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Root>) -> Self {
        Self {
            dialog: DialogHandle::create(cx),
            profile: ProfileForm::new(window, cx),
            tab: "profile".into(),
            capture: None,
            keystrokes: None,
        }
    }

    pub fn shows_diagnostics(&self, cx: &App) -> bool {
        self.dialog.is_open(cx) && self.tab == DIAGNOSTICS
    }
}

impl Root {
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog_error = None;
        self.fill_profile_form(window, cx);
        self.send(IpcCommand::RefreshDevices);
        let dialog = self.settings.dialog.clone();
        window.defer(cx, move |window, cx| dialog.open(window, cx));
    }

    fn settings_closed(&mut self) {
        self.end_capture();
        if self.model.voice.mic_test {
            self.send(IpcCommand::SetMicTest(false));
        }
    }

    fn end_capture(&mut self) {
        self.settings.capture = None;
        self.settings.keystrokes = None;
    }

    /// Lê o estado físico das teclas: pega botões do mouse e teclas que não
    /// chegam como texto.
    fn capture_hotkey(&mut self, slot: HotkeySlot, window: &mut Window, cx: &mut Context<Self>) {
        let restarting = self.settings.capture.replace(slot).is_some();
        self.settings.keystrokes = Some(cx.intercept_keystrokes(|_, _, cx| cx.stop_propagation()));
        cx.notify();
        if restarting {
            return; // o laço em andamento segue com o novo atalho
        }
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(CAPTURE_POLL).await;
                let capturing = this.update_in(cx, |this, window, cx| {
                    let Some(slot) = this.settings.capture else {
                        return false;
                    };
                    // SAFETY: consulta sem ponteiros. O bit alto é "pressionada".
                    let down = |vk: u16| unsafe { GetAsyncKeyState(vk.into()) } < 0;
                    if !window.is_window_active() || down(VK_ESCAPE) {
                        this.end_capture();
                    } else if let Some(hotkey) = hotkey_from_keys(down) {
                        this.end_capture();
                        this.set_hotkey(slot, Some(hotkey));
                    } else {
                        return true;
                    }
                    cx.notify();
                    false
                });
                if !capturing.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// O daemon responde com um snapshot, ou recusa e mantém o anterior.
    fn set_hotkey(&mut self, slot: HotkeySlot, hotkey: Option<String>) {
        self.dialog_error = None;
        let mut hotkeys = self.model.settings.hotkeys.clone();
        *match slot {
            HotkeySlot::Mute => &mut hotkeys.mute,
            HotkeySlot::Deafen => &mut hotkeys.deafen,
            HotkeySlot::PushToTalk => &mut hotkeys.ptt,
        } = hotkey;
        self.send(IpcCommand::SetHotkeys(hotkeys));
    }

    fn set_device(&mut self, input: bool, id: &str) {
        let id = (id != SYSTEM_DEFAULT).then(|| id.to_owned());
        if input {
            self.model.settings.input_device.clone_from(&id);
            self.send(IpcCommand::SetInputDevice(id));
        } else {
            self.model.settings.output_device.clone_from(&id);
            self.send(IpcCommand::SetOutputDevice(id));
        }
    }

    fn save_minimize_behavior(&self) {
        let behavior = self.model.settings.minimize_behavior;
        self.send(IpcCommand::SetMinimizeBehavior(behavior));
    }

    fn set_game_launch(&mut self, on: bool, cx: &mut Context<Self>) {
        self.dialog_error = None;
        let changed = cx.background_spawn(async move { set_game_launch(on) });
        cx.spawn(async move |this, cx| {
            let result = changed.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(true) => this.send(IpcCommand::RefreshGameLaunch),
                    Ok(false) => {} // recusou o pedido do Windows
                    Err(error) => {
                        this.dialog_error =
                            Some(format!("A prioridade não foi alterada: {error}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn ask_logout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.dialog.clone().close(window, cx);
        self.ask(
            "Sair da conta?",
            "Este computador perde o acesso ao servidor até você entrar de novo com o Google.",
            "Sair da conta",
            |root, _| root.send(IpcCommand::Logout),
            window,
            cx,
        );
    }

    pub fn settings_dialog(&self, cx: &Context<Self>) -> Dialog {
        let root = cx.entity();
        let closed = root.downgrade();
        Dialog::new(&self.settings.dialog)
            .on_open_change_complete(move |open, _, cx| {
                if !open {
                    let _ = closed.update(cx, |root, _| root.settings_closed());
                }
            })
            .popup(move |_, _, cx| {
                let tab = root.read(cx).settings.tab.clone();
                let body = match tab.as_ref() {
                    "audio" => audio_tab(&root, cx).into_any_element(),
                    "hotkeys" => hotkeys_tab(&root, cx).into_any_element(),
                    "window" => window_tab(&root, cx).into_any_element(),
                    DIAGNOSTICS => diagnostics_tab(&root, cx).into_any_element(),
                    _ => profile_tab(&root, cx).into_any_element(),
                };
                let error = root.read(cx).dialog_error.clone();
                let error = error.map(|error| error_line(error, cx).pb(px(16.)));
                let change = root.clone();
                DialogPopup::new()
                    .max_w(px(600.))
                    .header(DialogHeader::new().child(DialogTitle::new("Configurações")))
                    .panel(
                        DialogPanel::new("settings-panel").child(
                            Tabs::new("settings-tabs")
                                .value(tab.clone())
                                .on_value_change(move |value, _, cx| {
                                    change.update(cx, |root, cx| {
                                        root.settings_closed();
                                        root.dialog_error = None;
                                        root.settings.tab = value.clone();
                                        cx.notify();
                                    });
                                })
                                .list(
                                    TabsList::new()
                                        .tab(TabsTab::new("profile").label("Perfil"))
                                        .tab(TabsTab::new("audio").label("Áudio"))
                                        .tab(TabsTab::new("hotkeys").label("Atalhos"))
                                        .tab(TabsTab::new("window").label("Janela e jogo"))
                                        .tab(TabsTab::new(DIAGNOSTICS).label("Diagnóstico")),
                                )
                                .panel(
                                    TabsPanel::new(tab).child(
                                        div()
                                            .pt(px(16.))
                                            .min_h(px(380.))
                                            .children(error)
                                            .child(body),
                                    ),
                                ),
                        ),
                    )
            })
    }
}

fn notice(text: &'static str, cx: &App) -> Div {
    let theme = cx.theme();
    row(8.)
        .items_start()
        .text_size(px(12.))
        .line_height(px(16.))
        .text_color(theme.warning_foreground)
        .child(Icon::new(IconName::TriangleAlert).size(14.))
        .child(div().flex_1().min_w_0().child(text))
}

fn device_menu(root: &Entity<Root>, input: bool, cx: &App) -> Div {
    let model = &root.read(cx).model;
    let (id, menu_id, title, devices, selected): (_, _, _, &[AudioDevice], _) = if input {
        (
            "input-device",
            "input-device-menu",
            "Microfone",
            &model.devices.inputs,
            model.settings.input_device.as_deref(),
        )
    } else {
        (
            "output-device",
            "output-device-menu",
            "Fone",
            &model.devices.outputs,
            model.settings.output_device.as_deref(),
        )
    };
    let (label, handsfree) = device_label(devices, selected);
    let trigger = Button::new(id)
        .variant(ButtonVariant::Outline)
        .accessibility_label(format!("{title}: {label}"))
        .child(
            row(8.)
                .w_full()
                .min_w_0()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(label)),
                )
                .child(Icon::new(IconName::ChevronsUpDown).size(16.)),
        );
    let change = root.clone();
    let group = devices.iter().fold(
        MenuRadioGroup::new()
            .value(selected.unwrap_or(SYSTEM_DEFAULT).to_owned())
            .close_on_click(true)
            .item(MenuRadioItem::new(SYSTEM_DEFAULT, "Padrão do Windows"))
            .on_change(move |value, _, cx| {
                change.update(cx, |root, cx| {
                    root.set_device(input, value);
                    cx.notify();
                });
            }),
        |group, device| {
            let name = if device.is_likely_bluetooth_handsfree {
                format!("{} (Bluetooth, modo chamada)", device.name)
            } else {
                device.name.clone()
            };
            group.item(MenuRadioItem::new(device.id.clone(), name))
        },
    );
    column(8.)
        .child(heading(title))
        .child(
            Menu::new(menu_id, trigger)
                .align(Align::Start)
                .radio_group(group),
        )
        .when(handsfree, |this| {
            this.child(notice(
                "Este fone Bluetooth está no modo chamada, que derruba a qualidade do som. \
                 Prefira o microfone de outro aparelho.",
                cx,
            ))
        })
}

fn slider_header(title: &'static str, value: String) -> Div {
    row(4.)
        .mb(px(8.))
        .justify_between()
        .child(heading(title))
        .child(SharedString::from(value))
}

fn audio_tab(root: &Entity<Root>, cx: &App) -> Div {
    let model = &root.read(cx).model;
    let settings = &model.settings;
    let (gain, vad) = (settings.input_gain * 100., settings.vad_threshold * 100.);
    let voice = model.voice;
    let surface = cx.theme().popover;
    column(20.)
        .child(device_menu(root, true, cx))
        .child(device_menu(root, false, cx))
        .child(switch_row(
            "noise-suppression",
            "Supressão de ruído",
            "Reduz teclado, ventilador e outros ruídos de fundo.",
            settings.noise_suppression,
            on_value(root, |root, enabled, _| {
                root.model.settings.noise_suppression = enabled;
                root.send(IpcCommand::SetNoiseSuppression(enabled));
            }),
            cx,
        ))
        .child(
            Slider::new("input-gain", gain)
                .max(200.)
                .step(5.)
                .surface(surface)
                .accessibility_label("Ganho de entrada")
                .on_value_change(on_value(root, |root, percent: f32, _| {
                    root.model.settings.input_gain = percent / 100.;
                    root.send(IpcCommand::SetInputGain(percent / 100.));
                }))
                .child(slider_header("Ganho de entrada", format!("{gain:.0}%"))),
        )
        .child(
            column(8.)
                .child(
                    Slider::new("vad-threshold", vad)
                        .max(100.)
                        .step(1.)
                        .surface(surface)
                        .accessibility_label("Limiar de detecção de voz")
                        .on_value_change(on_value(root, |root, percent: f32, _| {
                            root.model.settings.vad_threshold = percent / 100.;
                            root.send(IpcCommand::SetVadThreshold(percent / 100.));
                        }))
                        .child(slider_header(
                            "Limiar de detecção de voz",
                            format!("{vad:.0}%"),
                        )),
                )
                .child(caption(
                    "Mais alto corta mais ruído, mas pode cortar fala baixa.",
                    cx,
                )),
        )
        .child(
            column(8.)
                .child(
                    row(12.)
                        .child(
                            Button::new("mic-test")
                                .variant(ButtonVariant::Outline)
                                .icon(IconName::Mic)
                                .label(if voice.mic_test {
                                    "Parar teste"
                                } else {
                                    "Testar microfone"
                                })
                                .pressed(voice.mic_test)
                                .on_click(on_click(root, move |root, _, _| {
                                    let enabled = !root.model.voice.mic_test;
                                    root.send(IpcCommand::SetMicTest(enabled));
                                })),
                        )
                        .child(div().flex_1().child(level_bar(
                            model.mic_level,
                            voice.mic_test,
                            cx,
                        ))),
                )
                .child(caption(
                    "Você ouve o próprio microfone no fone. Durante o teste, a sala não ouve você.",
                    cx,
                )),
        )
}

fn hotkey_row(
    root: &Entity<Root>,
    slot: HotkeySlot,
    title: &'static str,
    ids: [&'static str; 2],
    current: Option<&str>,
    capturing: bool,
) -> Div {
    let text = match (capturing, current) {
        (true, _) => "Aperte a tecla…".to_owned(),
        (false, Some(hotkey)) => hotkey.to_owned(),
        (false, None) => "Definir".to_owned(),
    };
    row(8.)
        .child(heading(title).flex_1())
        .when(current.is_some() && !capturing, |this| {
            this.child(
                Button::new(ids[1])
                    .variant(ButtonVariant::Ghost)
                    .size(ButtonSize::IconSm)
                    .icon(IconName::X)
                    .accessibility_label(format!("Remover atalho: {title}"))
                    .on_click(on_click(root, move |root, _, _| {
                        root.set_hotkey(slot, None);
                    })),
            )
        })
        .child(
            Button::new(ids[0])
                .variant(ButtonVariant::Outline)
                .min_w(160.)
                .accessibility_label(format!("{title}: {text}"))
                .label(text)
                .pressed(capturing)
                .on_click(on_click(root, move |root, window, cx| {
                    root.capture_hotkey(slot, window, cx);
                })),
        )
}

fn hotkeys_tab(root: &Entity<Root>, cx: &App) -> Div {
    let state = root.read(cx);
    let hotkeys = &state.model.settings.hotkeys;
    let capture = state.settings.capture;
    let slots = [
        (
            HotkeySlot::Mute,
            "Ligar ou desligar o microfone",
            ["hotkey-mute", "clear-mute"],
            &hotkeys.mute,
        ),
        (
            HotkeySlot::Deafen,
            "Ligar ou desligar o áudio da call",
            ["hotkey-deafen", "clear-deafen"],
            &hotkeys.deafen,
        ),
        (
            HotkeySlot::PushToTalk,
            "Apertar para falar",
            ["hotkey-ptt", "clear-ptt"],
            &hotkeys.ptt,
        ),
    ];
    column(16.)
        .child(caption(
            "Funcionam em qualquer programa. Aceitam letras, números, F1 a F24, teclas de navegação \
             e os botões laterais do mouse, com ou sem Ctrl, Alt e Shift. Esc cancela.",
            cx,
        ))
        .children(slots.map(|(slot, title, ids, current)| {
            hotkey_row(
                root,
                slot,
                title,
                ids,
                current.as_deref(),
                capture == Some(slot),
            )
        }))
        .child(Separator::horizontal())
        .child(switch_row(
            "hotkey-fallback",
            "Compatibilidade com jogos como Administrador",
            "Ative se os atalhos não funcionarem dentro do jogo. A tecla deixa de chegar aos outros \
             programas, e os botões do mouse não são aceitos.",
            hotkeys.use_register_hotkey_fallback,
            on_value(root, |root, enabled, _| {
                let mut hotkeys = root.model.settings.hotkeys.clone();
                hotkeys.use_register_hotkey_fallback = enabled;
                root.send(IpcCommand::SetHotkeys(hotkeys));
            }),
            cx,
        ))
}

fn window_tab(root: &Entity<Root>, cx: &App) -> Div {
    let game = game_line(&root.read(cx).model.game);
    let game_launch = root.read(cx).model.game_launch;
    let settings = &root.read(cx).model.settings;
    let behavior = settings.minimize_behavior;
    column(20.)
        .child(switch_row(
            "notifications",
            "Notificações de mensagens",
            "O Windows avisa quando alguém escreve e esta janela não está em uso, mesmo fechada.",
            settings.notifications_enabled,
            on_value(root, |root, enabled, _| {
                root.model.settings.notifications_enabled = enabled;
                root.send(IpcCommand::SetNotificationsEnabled(enabled));
            }),
            cx,
        ))
        .child(
            column(8.)
                .child(
                    Slider::new("quit-delay", behavior.quit_delay_secs as f32)
                        .min(5.)
                        .max(120.)
                        .step(5.)
                        .surface(cx.theme().popover)
                        .accessibility_label("Fechar a janela depois de minimizar, em segundos")
                        .on_value_change(on_value(root, |root, seconds: f32, _| {
                            root.model.settings.minimize_behavior.quit_delay_secs =
                                seconds.round() as u32;
                            root.save_minimize_behavior();
                        }))
                        .child(slider_header(
                            "Fechar a janela depois de minimizar",
                            format!("{} s", behavior.quit_delay_secs),
                        )),
                )
                .child(caption(
                    "A voz continua na bandeja do sistema, e o rascunho fica salvo.",
                    cx,
                )),
        )
        .child(switch_row(
            "close-on-game",
            "Fechar quando um jogo ocupar a tela inteira",
            "Libera memória e placa de vídeo para o jogo. A voz continua.",
            behavior.auto_close_on_fullscreen_game,
            on_value(root, |root, enabled, _| {
                root.model
                    .settings
                    .minimize_behavior
                    .auto_close_on_fullscreen_game = enabled;
                root.save_minimize_behavior();
            }),
            cx,
        ))
        .child(
            column(8.)
                .child(switch_row(
                    "game-priority",
                    "Prioridade para o jogo",
                    "Com um jogo em uso, os outros programas cedem processador, placa de vídeo e \
                     memória, e voltam ao normal depois. Discord, OBS e outros programas \
                     conhecidos de voz e transmissão não mudam.",
                    settings.game_priority,
                    on_value(root, |root, enabled, _| {
                        root.model.settings.game_priority = enabled;
                        root.send(IpcCommand::SetGamePriority(enabled));
                    }),
                    cx,
                ))
                .children(game.map(|line| caption(line, cx))),
        )
        .child(
            row(12.)
                .items_start()
                .child(
                    column(2.)
                        .flex_1()
                        .min_w_0()
                        .child(heading("PUBG, League of Legends e outros com anti-cheat"))
                        .child(caption(
                            if game_launch {
                                "O Windows já abre estes jogos com prioridade alta."
                            } else {
                                "O Windows passa a abrir estes jogos com prioridade alta. Pede \
                                 permissão de administrador uma vez e vale na próxima abertura."
                            },
                            cx,
                        )),
                )
                .child(
                    Button::new("game-launch")
                        .size(ButtonSize::Sm)
                        .variant(ButtonVariant::Outline)
                        .label(if game_launch { "Desfazer" } else { "Ativar" })
                        .on_click(on_click(root, move |root, _, cx| {
                            root.set_game_launch(!game_launch, cx);
                        })),
                ),
        )
}

/// Uma casa decimal, com vírgula.
fn decimal(value: f32) -> String {
    format!("{value:.1}").replace('.', ",")
}

fn metric(title: &'static str, value: String, cx: &App) -> Div {
    column(2.)
        .flex_1()
        .min_w_0()
        .child(caption(title, cx))
        .child(heading(value))
}

fn status(id: &'static str, title: &'static str, up: bool, cx: &App) -> Div {
    let (variant, label) = if up {
        (BadgeVariant::Success, "Conectado")
    } else {
        (BadgeVariant::Secondary, "Desconectado")
    };
    column(4.)
        .flex_1()
        .items_start()
        .child(caption(title, cx))
        .child(
            Badge::new(id)
                .size(BadgeSize::Sm)
                .variant(variant)
                .label(label),
        )
}

fn diagnostics_tab(root: &Entity<Root>, cx: &App) -> Div {
    let model = &root.read(cx).model;
    let update = &model.update;
    let checking = update.phase == UpdatePhase::Checking;
    let update_text = match &update.phase {
        UpdatePhase::UpToDate => "Esta é a versão mais recente.".to_owned(),
        UpdatePhase::Failed { message } => format!("{}.", capitalize(message)),
        _ => String::new(),
    };
    let version = row(12.)
        .justify_between()
        .child(
            column(2.)
                .flex_1()
                .min_w_0()
                .child(heading(format!("Versão {}", update.current_version)))
                .when(!update_text.is_empty(), |this| {
                    this.child(caption(update_text, cx))
                }),
        )
        .child(
            Button::new("check-update")
                .size(ButtonSize::Sm)
                .variant(ButtonVariant::Outline)
                .label("Procurar atualização")
                .loading(checking)
                .on_click(on_click(root, |root, _, _| {
                    root.send(IpcCommand::CheckForUpdate);
                })),
        );
    let body: AnyElement = match &model.diagnostics {
        Some(diagnostics) => column(20.)
            .child(
                row(12.)
                    .child(metric(
                        "Memória do serviço",
                        format!("{} MB", decimal(diagnostics.private_mb)),
                        cx,
                    ))
                    .child(metric(
                        "CPU do serviço",
                        format!("{} ms/s", decimal(diagnostics.cpu_ms_per_s)),
                        cx,
                    ))
                    .child(metric(
                        "Envio",
                        format!("{:.0} kbps", diagnostics.tx_kbps),
                        cx,
                    )),
            )
            .child(
                row(12.)
                    .child(status(
                        "ws-status",
                        "Servidor (WebSocket)",
                        diagnostics.ws_connected,
                        cx,
                    ))
                    .child(status(
                        "ice-status",
                        "Voz (ICE)",
                        diagnostics.ice_connected,
                        cx,
                    ))
                    .child(div().flex_1()),
            )
            .child(peers_table(root, diagnostics, cx))
            .into_any_element(),
        None => caption("Aguardando a primeira medição…", cx).into_any_element(),
    };
    column(20.)
        .child(body)
        .child(Separator::horizontal())
        .child(version)
}

fn peers_table(root: &Entity<Root>, diagnostics: &DaemonDiagnostics, cx: &App) -> Div {
    if diagnostics.per_peer.is_empty() {
        return caption(
            "As medições por pessoa aparecem quando houver mais alguém na voz.",
            cx,
        );
    }
    let model = &root.read(cx).model;
    let line = |cells: [String; 6]| {
        let mut cells = cells.into_iter().map(SharedString::from);
        row(8.)
            .text_size(px(12.))
            .line_height(px(16.))
            .py(px(6.))
            .child(
                div()
                    .w(px(130.))
                    .flex_shrink_0()
                    .truncate()
                    .children(cells.next()),
            )
            .children(cells.map(|cell| div().flex_1().min_w_0().text_right().child(cell)))
    };
    let header = ["Pessoa", "Jitter", "Buffer", "Perda", "FEC", "Falhas"].map(str::to_owned);
    column(0.)
        .child(
            line(header)
                .text_color(cx.theme().muted_foreground)
                .border_b_1()
                .border_color(cx.theme().border),
        )
        .children(diagnostics.per_peer.iter().map(|peer| {
            let total = (peer.packets_received + peer.packets_lost).max(1);
            let loss = peer.packets_lost as f64 * 100. / total as f64;
            line([
                model.display_name(&peer.user_id).to_owned(),
                format!("{} ms", decimal(peer.jitter_ms)),
                format!("{:.0} ms", peer.buffer_ms),
                format!("{}%", decimal(loss as f32)),
                peer.fec_recovered.to_string(),
                peer.underruns.to_string(),
            ])
        }))
}
