//! Coluna da esquerda: conexão, voz, participantes e controles locais.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    App, Context, ElementId, Entity, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, px,
};
use coss_gpui::{
    ActiveTheme as _, Align, Badge, BadgeSize, BadgeVariant, Button, ButtonSize, ButtonVariant,
    Icon, IconName, Popover, PopoverDescription, PopoverTitle, ScrollArea, Separator, Side,
    SidebarGroupLabel, Slider, Switch,
};
use disgracord_protocol::ParticipantState;
use disgracord_protocol::ipc::{ConnectionState, IpcCommand};

use crate::app::{Root, connection_label};
use crate::brand::brand;
use crate::widgets::{
    caption, column, heading, icon_button, level_bar, mic_icon, on_value, row, sound_icon,
    speaking_avatar,
};

const WIDTH: f32 = 252.;
/// Largura útil de uma linha de pessoa. O botão encolheria até o conteúdo.
const ROW_WIDTH: f32 = WIDTH - 32.;

impl Root {
    pub fn sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        column(0.)
            .w(px(WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(cx.theme().sidebar)
            .child(self.squad_header(window, cx))
            .child(Separator::horizontal())
            .child(
                ScrollArea::new("sidebar-people")
                    .vertical(true)
                    .flex_1()
                    .min_h_0()
                    .surface(cx.theme().sidebar)
                    .child(self.people(cx)),
            )
            .child(Separator::horizontal())
            .child(self.local_controls(cx))
    }

    fn squad_header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let domain = self
            .model
            .account
            .as_ref()
            .map(|a| a.server_url.trim_start_matches("https://").to_owned())
            .unwrap_or_default();
        let variant = match self.model.connection {
            ConnectionState::Connected => BadgeVariant::Success,
            ConnectionState::Rejected { .. } => BadgeVariant::Error,
            ConnectionState::LoggedOut => BadgeVariant::Secondary,
            ConnectionState::Connecting | ConnectionState::Reconnecting => BadgeVariant::Warning,
        };
        let voice = self.model.voice;
        let rejected = match &self.model.connection {
            ConnectionState::Rejected { reason } => Some(reason.clone()),
            _ => None,
        };
        column(8.)
            .p(px(16.))
            .child(
                row(10.).child(brand(36., window)).child(
                    column(2.)
                        .flex_1()
                        .min_w_0()
                        .child(heading("Squad"))
                        .child(caption(domain, cx).truncate()),
                ),
            )
            .child(
                row(6.)
                    .child(
                        Badge::new("connection")
                            .size(BadgeSize::Sm)
                            .variant(variant)
                            .label(connection_label(&self.model.connection)),
                    )
                    .when(voice.in_voice, |this| {
                        let (variant, label) = if voice.connected {
                            (BadgeVariant::Success, "Voz ativa")
                        } else {
                            (BadgeVariant::Warning, "Conectando voz")
                        };
                        this.child(
                            Badge::new("voice-connection")
                                .size(BadgeSize::Sm)
                                .variant(variant)
                                .label(label),
                        )
                    }),
            )
            .when_some(rejected, |this, reason| {
                this.child(caption(crate::model::capitalize(&reason), cx))
                    .child(
                        Button::new("rejected-logout")
                            .size(ButtonSize::Sm)
                            .variant(ButtonVariant::Outline)
                            .label("Sair da conta")
                            .on_click(cx.listener(|this, _, _, _| this.send(IpcCommand::Logout))),
                    )
            })
    }

    fn people(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let voice = self.model.voice;
        let connected = self.model.connection == ConnectionState::Connected;
        let (in_voice, online) = self.model.split_participants();
        let root = cx.entity();
        let join = if voice.in_voice {
            Button::new("leave-voice")
                .variant(ButtonVariant::DestructiveOutline)
                .label("Sair da Voz")
                .on_click(cx.listener(|this, _, _, _| this.send(IpcCommand::LeaveVoice)))
        } else {
            Button::new("join-voice")
                .icon(IconName::Phone)
                .label("Entrar na Voz")
                .disabled(!connected)
                .on_click(cx.listener(|this, _, _, _| this.send(IpcCommand::JoinVoice)))
        };
        column(4.)
            .p(px(8.))
            .child(SidebarGroupLabel::new("Voz — Sala Principal"))
            .child(div().px(px(8.)).pb(px(4.)).child(column(0.).child(join)))
            .when(in_voice.is_empty(), |this| {
                this.child(div().px(px(8.)).child(caption("Ninguém na voz ainda.", cx)))
            })
            .children(in_voice.iter().map(|p| self.participant(p, &root, cx)))
            .when(!online.is_empty(), |this| {
                this.child(SidebarGroupLabel::new("Online"))
                    .children(online.iter().map(|p| self.participant(p, &root, cx)))
            })
    }

    fn participant(
        &self,
        person: &ParticipantState,
        root: &Entity<Self>,
        cx: &App,
    ) -> coss_gpui::kit::AnyElement {
        let theme = cx.theme();
        let own = self.model.is_own(&person.user_id);
        let silenced = self.model.settings.local_mutes.contains(&person.user_id);
        let speaking = person.in_voice && self.model.speaking.contains(&person.user_id);
        let name = if own {
            format!("{} (você)", person.display_name)
        } else {
            person.display_name.clone()
        };
        let mut status: Vec<&str> = Vec::new();
        if speaking {
            status.push("falando");
        }
        if person.in_voice && person.muted {
            status.push("microfone desligado");
        }
        if person.in_voice && person.deafened {
            status.push("sem áudio");
        }
        if silenced {
            status.push("silenciado por você");
        }
        let label = if status.is_empty() {
            name.clone()
        } else {
            format!("{name}, {}", status.join(", "))
        };
        let content = row(8.)
            .w(px(ROW_WIDTH))
            .child(speaking_avatar(&person.display_name, 28., speaking, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .line_height(px(20.))
                    .text_color(if person.in_voice {
                        theme.foreground
                    } else {
                        theme.sidebar_foreground
                    })
                    .child(SharedString::from(name)),
            )
            .when(silenced, |this| {
                this.child(sound_icon(true, 14., theme.warning_foreground))
            })
            .when(person.in_voice && person.muted, |this| {
                this.child(mic_icon(true, 14., theme.destructive_foreground))
            })
            .when(person.in_voice && person.deafened, |this| {
                this.child(sound_icon(true, 14., theme.destructive_foreground))
            });
        if own {
            return div()
                .px(px(8.))
                .py(px(4.))
                .child(content)
                .into_any_element();
        }
        let id = |part: &str| ElementId::Name(format!("{part}-{}", person.user_id).into());
        let trigger = Button::new(id("person"))
            .variant(ButtonVariant::Ghost)
            .h_auto()
            .justify_start()
            .padding_x(7.)
            .padding_y(3.)
            .accessibility_label(label)
            .child(content);
        let (root, user_id, name) = (
            root.clone(),
            person.user_id.clone(),
            SharedString::from(person.display_name.clone()),
        );
        Popover::new(id("person-popover"), trigger)
            .side(Side::Right)
            .align(Align::Start)
            .side_offset(8.)
            .width(272.)
            .content(move |_, _, cx| person_controls(&root, &user_id, &name, cx))
            .into_any_element()
    }

    fn local_controls(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.theme();
        let voice = self.model.voice;
        let name = self
            .model
            .account
            .as_ref()
            .map(|a| a.display_name.clone())
            .unwrap_or_default();
        let own = self.model.user_id().unwrap_or_default();
        let speaking = voice.in_voice && self.model.speaking.contains(own);
        let status = if voice.mic_test {
            "Testando microfone"
        } else if voice.deafened {
            "Áudio desligado"
        } else if voice.muted {
            "Microfone desligado"
        } else if voice.push_to_talk {
            "Aperte para falar"
        } else if voice.in_voice {
            "Na voz"
        } else {
            "Fora da voz"
        };
        let color = |off: bool| {
            if off {
                theme.destructive_foreground
            } else {
                theme.foreground
            }
        };
        column(8.)
            .p(px(12.))
            .child(
                row(8.)
                    .child(speaking_avatar(&name, 32., speaking, cx))
                    .child(
                        column(4.)
                            .flex_1()
                            .min_w_0()
                            .child(heading(name).truncate())
                            .child(caption(status, cx)),
                    ),
            )
            .child(level_bar(
                self.model.mic_level,
                (voice.in_voice && !voice.muted) || voice.mic_test,
                cx,
            ))
            .child(
                row(4.)
                    .child(icon_button(
                        "toggle-mute",
                        if voice.muted {
                            "Ligar microfone"
                        } else {
                            "Desligar microfone"
                        },
                        mic_icon(voice.muted, 18., color(voice.muted)),
                        cx.listener(|this, _, _, _| this.send(IpcCommand::ToggleMuted)),
                    ))
                    .child(icon_button(
                        "toggle-deafen",
                        if voice.deafened {
                            "Ligar áudio da call"
                        } else {
                            "Desligar áudio da call"
                        },
                        sound_icon(voice.deafened, 18., color(voice.deafened)),
                        cx.listener(|this, _, _, _| this.send(IpcCommand::ToggleDeafened)),
                    ))
                    .child(div().flex_1())
                    .when(self.model.is_admin(), |this| {
                        this.child(icon_button(
                            "open-admin",
                            "Administração",
                            Icon::new(IconName::ShieldAlert).size(18.),
                            cx.listener(|this, _, window, cx| this.open_admin(window, cx)),
                        ))
                    })
                    .child(icon_button(
                        "open-settings",
                        "Configurações",
                        Icon::new(IconName::Settings).size(18.),
                        cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
                    )),
            )
    }

    fn set_user_volume(&mut self, user_id: &str, percent: f32) {
        let volume = percent / 100.;
        self.model
            .settings
            .user_volumes
            .insert(user_id.to_owned(), volume);
        self.send(IpcCommand::SetUserVolume {
            user_id: user_id.to_owned(),
            volume,
        });
    }

    fn set_user_mute(&mut self, user_id: &str, muted: bool) {
        let mutes = &mut self.model.settings.local_mutes;
        if muted {
            mutes.insert(user_id.to_owned());
        } else {
            mutes.remove(user_id);
        }
        self.send(IpcCommand::SetUserLocalMute {
            user_id: user_id.to_owned(),
            muted,
        });
    }
}

/// Volume e silêncio de uma pessoa, só neste computador.
fn person_controls(
    root: &Entity<Root>,
    user_id: &str,
    name: &SharedString,
    cx: &App,
) -> impl IntoElement + use<> {
    let settings = &root.read(cx).model.settings;
    let volume = settings.user_volumes.get(user_id).copied().unwrap_or(1.0) * 100.;
    let muted = settings.local_mutes.contains(user_id);
    let (slider_id, switch_id) = (user_id.to_owned(), user_id.to_owned());
    let change = on_value(root, move |root, percent, _| {
        root.set_user_volume(&slider_id, percent);
    });
    column(16.)
        .child(
            div()
                .child(PopoverTitle::new(name.clone()).size(16.))
                .child(PopoverDescription::new("Só muda o que você ouve.")),
        )
        .child(
            Slider::new("person-volume", volume)
                .max(200.)
                .step(5.)
                .disabled(muted)
                .surface(cx.theme().popover)
                .accessibility_label(format!("Volume de {name}"))
                .on_value_change(move |value: f32, window: &mut Window, cx: &mut App| {
                    change(value, window, cx);
                })
                .child(
                    row(4.)
                        .mb(px(8.))
                        .justify_between()
                        .child(heading("Volume"))
                        .child(SharedString::from(format!("{volume:.0}%"))),
                ),
        )
        .child(
            Switch::new("person-mute")
                .label("Mutar só para mim")
                .checked(muted)
                .surface(cx.theme().popover)
                .on_change(on_value(root, move |root, muted, _| {
                    root.set_user_mute(&switch_id, muted);
                })),
        )
}
