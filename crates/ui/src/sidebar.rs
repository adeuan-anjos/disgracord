//! Coluna da esquerda: a sala de voz, quem está por perto e os controles.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    div, px, rgb, white,
};
use coss_gpui::theme::with_alpha;
use coss_gpui::{
    ActiveTheme as _, Align, Avatar, Button, ButtonSize, ButtonVariant, Icon, IconName, Label,
    Popover, PopoverDescription, PopoverTitle, ScrollArea, Separator, Side, Slider, Switch,
    Tooltip,
};
use disgracord_protocol::ParticipantState;
use disgracord_protocol::ipc::{ConnectionState, IpcCommand};

use crate::app::Root;
use crate::icons::{Glyph, glyph};
use crate::model::capitalize;
use crate::widgets::{caption, column, heading, icon_button, on_value, person_avatar, row};

const WIDTH: f32 = 320.;
/// Sem a borda da direita.
const INNER_WIDTH: f32 = WIDTH - 1.;
/// Largura de uma linha de pessoa. O botão encolheria até o conteúdo.
const ROW_WIDTH: f32 = INNER_WIDTH - 24.;
const DOCK_WIDTH: f32 = INNER_WIDTH - 32.;
const DOCK_GAP: f32 = 8.;
const STATE_ICON: f32 = 18.;

/// O que a coluna da direita mostra de quem está na voz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceMark {
    Deafened,
    Muted,
    LocalMuted,
    Talking,
    Quiet,
}

impl VoiceMark {
    /// Só um estado aparece: o que mais explica por que não se ouve a pessoa.
    fn of(own_deafened: bool, muted: bool, local_muted: bool, talking: bool) -> Self {
        if own_deafened {
            Self::Deafened
        } else if muted {
            Self::Muted
        } else if local_muted {
            Self::LocalMuted
        } else if talking {
            Self::Talking
        } else {
            Self::Quiet
        }
    }

    fn description(self) -> Option<&'static str> {
        match self {
            Self::Deafened => Some("sem áudio"),
            Self::Muted => Some("microfone desligado"),
            Self::LocalMuted => Some("silenciado para você"),
            Self::Talking => Some("falando"),
            Self::Quiet => None,
        }
    }

    fn icon(self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (icon, color) = match self {
            Self::Deafened => (Glyph::HeadphonesOff, theme.destructive_foreground),
            Self::Muted => (Glyph::MicOff, theme.destructive_foreground),
            Self::LocalMuted => (Glyph::HeadphonesOff, theme.muted_foreground),
            Self::Talking => (Glyph::Mic, theme.success),
            Self::Quiet => (Glyph::Mic, with_alpha(white(), 0.3)),
        };
        glyph(icon, STATE_ICON, color)
    }
}

impl Root {
    pub fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.theme();
        column(0.)
            .w(px(WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(self.room_header(cx))
            .child(
                ScrollArea::new("sidebar-people")
                    .vertical(true)
                    .flex_1()
                    .min_h_0()
                    .surface(theme.sidebar)
                    .child(self.people(cx)),
            )
            .children(self.rejected_notice(cx))
            .child(self.dock(cx))
    }

    fn room_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let dim = cx.theme().muted_foreground;
        let voice = self.model.voice;
        let summary = if voice.in_voice && !voice.connected {
            "Conectando à voz...".to_owned()
        } else {
            match self.model.people().in_voice.len() {
                0 => "Ninguém na voz".to_owned(),
                1 => "1 participante".to_owned(),
                count => format!("{count} participantes"),
            }
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_start()
            .pt(px(16.))
            .pr(px(12.))
            .pb(px(16.))
            .pl(px(20.))
            .child(
                column(0.)
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(20.))
                            .line_height(px(28.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Sala principal"),
                    )
                    .child(div().text_color(dim).child(summary)),
            )
            .when(self.model.is_admin(), |this| {
                this.child(icon_button(
                    "open-admin",
                    "Administração",
                    Icon::new(IconName::ShieldAlert).size(18.).color(dim),
                    cx.listener(|this, _, window, cx| this.open_admin(window, cx)),
                ))
            })
            .child(icon_button(
                "open-settings",
                "Configurações",
                glyph(Glyph::Sliders, 18., dim),
                cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
            ))
    }

    fn people(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let people = self.model.people();
        let root = cx.entity();
        let nearby = !people.available.is_empty() || !people.offline.is_empty();
        column(0.)
            .px(px(12.))
            .pb(px(16.))
            .child(
                column(2.).children(
                    people
                        .in_voice
                        .iter()
                        .map(|person| self.voice_row(person, &root, cx)),
                ),
            )
            .when(nearby && !people.in_voice.is_empty(), |this| {
                this.child(div().pt(px(12.)).child(Separator::horizontal()))
            })
            .children(self.group("Disponíveis", &people.available, cx))
            .children(self.group("Offline", &people.offline, cx))
    }

    fn name_of(&self, person: &ParticipantState) -> SharedString {
        if self.model.is_own(&person.user_id) {
            format!("{} (você)", person.display_name).into()
        } else {
            person.display_name.clone().into()
        }
    }

    /// Alguém na sala de voz. Um clique nos outros abre o volume da pessoa.
    fn voice_row(&self, person: &ParticipantState, root: &Entity<Self>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let own = self.model.is_own(&person.user_id);
        let voice = self.model.voice;
        // O próprio estado muda na hora, sem esperar a volta do servidor.
        let muted = if own && voice.in_voice {
            voice.muted
        } else {
            person.muted
        };
        let mark = VoiceMark::of(
            own && voice.deafened,
            muted,
            self.model.settings.local_mutes.contains(&person.user_id),
            self.model.speaking.contains(&person.user_id),
        );
        let talking = mark == VoiceMark::Talking;
        let name = self.name_of(person);
        let content = row(12.)
            .w(px(ROW_WIDTH))
            .h(px(52.))
            .px(px(8.))
            .rounded(px(12.))
            .when(talking, |this| this.bg(with_alpha(theme.success, 0.1)))
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(person_avatar(
                        &person.user_id,
                        &person.display_name,
                        36.,
                        15.,
                    ))
                    .when(talking, |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset(px(-2.))
                                .rounded_full()
                                .border_2()
                                .border_color(theme.success),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(15.))
                    .line_height(px(20.))
                    .map(|this| {
                        if talking {
                            this.font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                        } else {
                            this.font_weight(FontWeight::NORMAL)
                                .text_color(with_alpha(theme.foreground, 0.85))
                        }
                    })
                    .child(name.clone()),
            )
            .child(mark.icon(cx));
        if own {
            let hover = theme.accent;
            return content
                .id("own-voice-row")
                .when(!talking, |this| this.hover(move |style| style.bg(hover)))
                .into_any_element();
        }
        let label = match mark.description() {
            Some(state) => format!("{name}, {state}"),
            None => name.to_string(),
        };
        let id = |part: &str| ElementId::Name(format!("{part}-{}", person.user_id).into());
        let (root, user_id) = (root.clone(), person.user_id.clone());
        Popover::new(
            id("person-popover"),
            filled_button(id("person"), content).accessibility_label(label),
        )
        .side(Side::Right)
        .align(Align::Start)
        .side_offset(16.)
        .width(272.)
        .radius(16.)
        .content(move |_, _, cx| person_controls(&root, &user_id, &name, cx))
        .into_any_element()
    }

    /// Quem está fora da voz, com o título e a contagem.
    fn group(
        &self,
        title: &'static str,
        people: &[&ParticipantState],
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        if people.is_empty() {
            return None;
        }
        Some(
            column(0.)
                .pt(px(16.))
                .child(
                    row(8.)
                        .justify_between()
                        .px(px(8.))
                        .mb(px(4.))
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(cx.theme().muted_foreground)
                        .child(title)
                        .child(people.len().to_string()),
                )
                .children(people.iter().map(|person| self.nearby_row(person, cx))),
        )
    }

    fn nearby_row(&self, person: &ParticipantState, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let avatar = if person.online {
            person_avatar(&person.user_id, &person.display_name, 28., 12.)
        } else {
            Avatar::new()
                .size(28.)
                .text_size(12.)
                .fallback(Avatar::initials(&person.display_name))
                .fallback_background(with_alpha(rgb(0x4a4a4a).into(), 0.4))
                .fallback_color(with_alpha(theme.foreground, 0.4))
        };
        row(12.)
            .h(px(40.))
            .px(px(8.))
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(avatar)
                    .when(person.online, |this| {
                        this.child(
                            div()
                                .absolute()
                                .right(px(-2.))
                                .bottom(px(-2.))
                                .size(px(10.))
                                .rounded_full()
                                .border_2()
                                .border_color(theme.sidebar)
                                .bg(theme.success),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if person.online {
                        with_alpha(theme.foreground, 0.85)
                    } else {
                        with_alpha(white(), 0.45)
                    })
                    .child(self.name_of(person)),
            )
    }

    /// O servidor recusou a conta: o motivo e a saída.
    fn rejected_notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let ConnectionState::Rejected { reason } = &self.model.connection else {
            return None;
        };
        Some(
            column(8.)
                .flex_shrink_0()
                .items_start()
                .px(px(20.))
                .pt(px(12.))
                .child(caption(capitalize(reason), cx))
                .child(
                    Button::new("rejected-logout")
                        .size(ButtonSize::Sm)
                        .variant(ButtonVariant::Outline)
                        .label("Sair da conta")
                        .on_click(cx.listener(|this, _, _, _| this.send(IpcCommand::Logout))),
                ),
        )
    }

    /// Controles de voz do rodapé.
    fn dock(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.theme();
        let voice = self.model.voice;
        let dock = row(DOCK_GAP)
            .flex_shrink_0()
            .px(px(16.))
            .pt(px(12.))
            .pb(px(16.));
        if !voice.in_voice {
            let connected = self.model.connection == ConnectionState::Connected;
            let content = dock_surface(DOCK_WIDTH, theme.primary)
                .gap(px(8.))
                .text_color(rgb(0x171717))
                .map(|this| {
                    if connected {
                        this.hover(|style| style.bg(white()))
                    } else {
                        this.opacity(0.5)
                    }
                })
                .child(Icon::new(IconName::Phone).size(16.))
                .child("Entrar na voz");
            return dock.child(
                filled_button("join-voice", content)
                    .disabled(!connected)
                    .accessibility_label("Entrar na voz")
                    .on_click(cx.listener(|this, _, _, _| this.send(IpcCommand::JoinVoice))),
            );
        }
        let width = (DOCK_WIDTH - 2. * DOCK_GAP) / 3.;
        let toggle = |off: bool, on_icon, off_icon| {
            let (background, icon, color) = if off {
                let red = theme.destructive_foreground;
                (with_alpha(red, 0.15), off_icon, red)
            } else {
                (with_alpha(white(), 0.08), on_icon, theme.foreground)
            };
            // O hover do botão, por baixo, clareia estes fundos translúcidos.
            dock_surface(width, background).child(glyph(icon, 20., color))
        };
        dock.child(dock_button(
            "toggle-mute",
            if voice.muted {
                "Ligar microfone"
            } else {
                "Desligar microfone"
            },
            toggle(voice.muted, Glyph::Mic, Glyph::MicOff),
            cx.listener(|this, _, _, _| this.send(IpcCommand::ToggleMuted)),
        ))
        .child(dock_button(
            "toggle-deafen",
            if voice.deafened {
                "Ligar áudio"
            } else {
                "Desligar áudio"
            },
            toggle(voice.deafened, Glyph::Headphones, Glyph::HeadphonesOff),
            cx.listener(|this, _, _, _| this.send(IpcCommand::ToggleDeafened)),
        ))
        .child(dock_button(
            "leave-voice",
            "Sair da voz",
            dock_surface(width, rgb(0xb91c1c).into())
                .hover(|style| style.bg(rgb(0xdc2626)))
                .child(Icon::new(IconName::LogOut).size(20.).color(white())),
            cx.listener(|this, _, _, _| this.send(IpcCommand::LeaveVoice)),
        ))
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

/// Botão do coss-gpui ocupado inteiro por `content`, que traz o tamanho e o
/// fundo. O fundo do próprio botão some no hover, e estes têm de continuar.
fn filled_button(id: impl Into<ElementId>, content: Div) -> Button {
    Button::new(id)
        .variant(ButtonVariant::Ghost)
        .h_auto()
        .padding_x(0.)
        .padding_y(0.)
        .radius(12.)
        // Por cima da borda transparente do botão.
        .child(content.m(px(-1.)))
}

fn dock_surface(width: f32, background: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(width))
        .h(px(48.))
        .rounded(px(12.))
        .bg(background)
}

fn dock_button(
    id: &'static str,
    label: &'static str,
    content: Div,
    handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Tooltip {
    Tooltip::new(
        (id, 0usize),
        filled_button(id, content)
            .accessibility_label(label)
            .on_click(handler),
    )
    .content(label)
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
                .accessibility_label("Silenciar para mim")
                .checked(muted)
                .surface(cx.theme().popover)
                .on_change(on_value(root, move |root, muted, _| {
                    root.set_user_mute(&switch_id, muted);
                }))
                .label_layout(|switch, label, _| {
                    row(12.)
                        .justify_between()
                        .child(label.wrap(Label::new("Silenciar para mim")))
                        .child(switch)
                        .into_any_element()
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_most_relevant_voice_state_is_shown() {
        assert_eq!(VoiceMark::of(true, true, true, true), VoiceMark::Deafened);
        assert_eq!(VoiceMark::of(false, true, true, true), VoiceMark::Muted);
        assert_eq!(
            VoiceMark::of(false, false, true, true),
            VoiceMark::LocalMuted
        );
        assert_eq!(VoiceMark::of(false, false, false, true), VoiceMark::Talking);
        assert_eq!(VoiceMark::of(false, false, false, false), VoiceMark::Quiet);
    }
}
