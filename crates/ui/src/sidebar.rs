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
    Popover, PopoverTitle, ScrollArea, Side, Slider, Switch, Tooltip,
};
use disgracord_protocol::ParticipantState;
use disgracord_protocol::ipc::{ConnectionState, IpcCommand};

use crate::app::Root;
use crate::icons::{Glyph, glyph};
use crate::model::capitalize;
use crate::theme::AVATAR_BACKGROUND;
use crate::widgets::{caption, column, heading, on_value, row};

const WIDTH: f32 = 280.;
/// Sem a borda da direita.
const INNER_WIDTH: f32 = WIDTH - 1.;
const LIST_PADDING: f32 = 8.;
/// Largura de quem está na chamada. O botão encolheria até o conteúdo.
const ROW_WIDTH: f32 = INNER_WIDTH - 2. * LIST_PADDING;
const ROW_RADIUS: f32 = 8.;
const DOCK_PADDING: f32 = 12.;
const DOCK_WIDTH: f32 = INNER_WIDTH - 2. * DOCK_PADDING;
const DOCK_GAP: f32 = 8.;
const WATCH_WIDTH: f32 = 72.;
/// Fundo da faixa de quem está na chamada.
const CALL_BACKGROUND: u32 = 0x1a1a1a;

/// O estado de quem está na voz.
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

    /// Só quem foge do normal ganha ícone. Quem fala já tem o anel.
    fn icon(self) -> Option<Glyph> {
        match self {
            Self::Deafened | Self::LocalMuted => Some(Glyph::HeadphonesOff),
            Self::Muted => Some(Glyph::MicOff),
            Self::Talking | Self::Quiet => None,
        }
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
            .child(
                ScrollArea::new("sidebar-people")
                    .vertical(true)
                    .flex_1()
                    .min_h_0()
                    .surface(theme.sidebar)
                    .child(self.people(cx)),
            )
            .children(self.rejected_notice(cx))
            .children(self.share_notice(cx))
            .child(self.dock(cx))
    }

    fn people(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let people = self.model.people();
        let root = cx.entity();
        column(0.)
            .pb(px(16.))
            .children(self.call(&people.in_voice, &root, cx))
            .child(
                column(0.)
                    .px(px(LIST_PADDING))
                    .pt(px(8.))
                    .children(self.group("Disponíveis", &people.available, &root, cx))
                    .children(self.group("Offline", &people.offline, &root, cx)),
            )
    }

    /// Quem está na chamada, em uma faixa mais clara de borda a borda.
    fn call(
        &self,
        people: &[&ParticipantState],
        root: &Entity<Self>,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme();
        let voice = self.model.voice;
        let connecting = voice.in_voice && !voice.connected;
        if people.is_empty() && !connecting {
            return None;
        }
        let status = if connecting {
            "Conectando...".to_owned()
        } else {
            people.len().to_string()
        };
        Some(
            column(0.)
                .px(px(LIST_PADDING))
                .pt(px(8.))
                .pb(px(10.))
                .border_b_1()
                .border_color(theme.sidebar_border)
                .bg(rgb(CALL_BACKGROUND))
                .child(
                    row(8.)
                        .justify_between()
                        .h(px(36.))
                        .px(px(8.))
                        .child(div().font_weight(FontWeight::MEDIUM).child("Em chamada"))
                        .child(div().text_color(theme.muted_foreground).child(status)),
                )
                .children(people.iter().map(|person| self.voice_row(person, root, cx))),
        )
    }

    fn avatar(
        &self,
        person: &ParticipantState,
        size: f32,
        text_size: f32,
        background: Hsla,
    ) -> Avatar {
        Avatar::new()
            .size(size)
            .text_size(text_size)
            .fallback(Avatar::initials(&person.display_name))
            .fallback_background(background)
            .when_some(self.photo(person.avatar_id.as_deref()), |this, photo| {
                this.image(photo)
            })
    }

    fn name_of(&self, person: &ParticipantState) -> SharedString {
        if self.model.is_own(&person.user_id) {
            format!("{} (você)", person.display_name).into()
        } else {
            person.display_name.clone().into()
        }
    }

    /// Alguém na sala de voz.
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
        let watch = self.watch_button(person, root, WATCH_WIDTH);
        let width = match watch {
            Some(_) => ROW_WIDTH - WATCH_WIDTH - 12.,
            None => ROW_WIDTH,
        };
        let content = row(12.)
            .w(px(width))
            .h(px(44.))
            .px(px(8.))
            .rounded(px(ROW_RADIUS))
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    // O anel de 2 px, a 2 px do avatar.
                    .when(talking, |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset(px(-4.))
                                .rounded_full()
                                .border_2()
                                .border_color(theme.success)
                                .bg(rgb(CALL_BACKGROUND)),
                        )
                    })
                    .child(self.avatar(person, 32., 13., rgb(AVATAR_BACKGROUND).into())),
            )
            .child(div().flex_1().min_w_0().truncate().child(name.clone()))
            .children(
                (person.screen.as_ref().map(|_| Glyph::Screen))
                    .into_iter()
                    .chain(mark.icon())
                    .map(|icon| glyph(icon, 16., theme.muted_foreground)),
            );
        let mut label = name.to_string();
        let sharing = person.screen.as_ref().map(|_| "compartilhando a tela");
        for state in mark.description().into_iter().chain(sharing) {
            label = format!("{label}, {state}");
        }
        let line = row(0.)
            .justify_between()
            // Alinhado aos ícones das outras linhas.
            .when(watch.is_some(), |this| this.pr(px(8.)))
            .child(person_popover(root, person, name, label, content))
            .children(watch);
        let inside = self
            .model
            .embedded()
            .is_some_and(|(id, _)| id == person.user_id);
        column(0.)
            .child(line)
            // O painel já mostra o aviso da tela que está nele.
            .when(
                self.model.is_overloaded(&person.user_id) && !inside,
                |this| {
                    this.child(
                        caption("Sua conexão não está comportando o vídeo", cx)
                            .px(px(8.))
                            .pb(px(8.)),
                    )
                },
            )
            .into_any_element()
    }

    /// Quem está fora da voz, com o título e a contagem.
    fn group(
        &self,
        title: &'static str,
        people: &[&ParticipantState],
        root: &Entity<Self>,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        if people.is_empty() {
            return None;
        }
        Some(
            column(0.)
                .pt(px(8.))
                .child(
                    row(8.)
                        .justify_between()
                        .h(px(32.))
                        .px(px(8.))
                        .text_size(px(13.))
                        .text_color(cx.theme().muted_foreground)
                        .child(title)
                        .child(people.len().to_string()),
                )
                .children(
                    people
                        .iter()
                        .map(|person| self.nearby_row(person, root, cx)),
                ),
        )
    }

    fn nearby_row(&self, person: &ParticipantState, root: &Entity<Self>, cx: &App) -> AnyElement {
        let (text, background) = if person.online {
            (cx.theme().muted_foreground, 0.1)
        } else {
            (with_alpha(white(), 0.35), 0.05)
        };
        let name = self.name_of(person);
        let label = if person.online {
            name.to_string()
        } else {
            format!("{name}, offline")
        };
        let content = row(12.)
            .w(px(ROW_WIDTH))
            .h(px(36.))
            .px(px(8.))
            .rounded(px(ROW_RADIUS))
            .font_weight(FontWeight::NORMAL)
            .text_color(text)
            .child(self.avatar(person, 24., 11., with_alpha(white(), background)))
            .child(div().flex_1().min_w_0().truncate().child(name.clone()));
        person_popover(root, person, name, label, content)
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
        let dock = row(DOCK_GAP).flex_shrink_0().p(px(DOCK_PADDING));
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
        let width = (DOCK_WIDTH - 3. * DOCK_GAP) / 4.;
        let sharing = self.model.screen.share.is_active();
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
            "toggle-screen",
            if sharing {
                "Parar de compartilhar a tela"
            } else {
                "Compartilhar tela"
            },
            if sharing {
                let dark = rgb(0x171717).into();
                dock_surface(width, theme.primary).child(glyph(Glyph::Screen, 20., dark))
            } else {
                toggle(false, Glyph::Screen, Glyph::Screen)
            },
            cx.listener(move |this, _, window, cx| {
                if sharing {
                    this.send(IpcCommand::StopScreenShare);
                } else {
                    this.open_screen_picker(window, cx);
                }
            }),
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

/// Uma linha da lista que abre o perfil da pessoa ao lado.
fn person_popover(
    root: &Entity<Root>,
    person: &ParticipantState,
    name: SharedString,
    label: String,
    content: Div,
) -> AnyElement {
    let id = |part: &str| ElementId::Name(format!("{part}-{}", person.user_id).into());
    let (root, user_id) = (root.clone(), person.user_id.clone());
    Popover::new(
        id("person-popover"),
        filled_button(id("person"), content)
            .radius(ROW_RADIUS)
            .accessibility_label(label),
    )
    .side(Side::Right)
    .align(Align::Start)
    .side_offset(8.)
    .width(272.)
    .radius(16.)
    .content(move |_, _, cx| person_card(&root, &user_id, &name, cx))
    .into_any_element()
}

/// Foto, nome e bio e, para os outros na chamada, o volume.
fn person_card(
    root: &Entity<Root>,
    user_id: &str,
    name: &SharedString,
    cx: &App,
) -> impl IntoElement + use<> {
    let state = root.read(cx);
    let person = state.model.person(user_id);
    let bio = person.map(|p| p.bio.clone()).filter(|bio| !bio.is_empty());
    let adjustable = person.is_some_and(|p| p.in_voice) && !state.model.is_own(user_id);
    column(16.)
        .child(
            row(12.)
                .children(person.map(|p| state.avatar(p, 40., 15., rgb(AVATAR_BACKGROUND).into())))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(PopoverTitle::new(name.clone()).size(16.)),
                ),
        )
        .children(bio.map(|bio| {
            // Uma bio só de quebras de linha não pode ocupar a tela.
            div()
                .max_h(px(200.))
                .overflow_hidden()
                .text_size(px(13.))
                .child(SharedString::from(bio))
        }))
        .when(adjustable, |this| {
            this.child(person_controls(root, user_id, name, cx))
        })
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
        .child(caption("Só muda o que você ouve.", cx))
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

    #[test]
    fn only_who_is_silenced_gets_an_icon() {
        let icon = |own_deafened, muted, local_muted, talking| {
            VoiceMark::of(own_deafened, muted, local_muted, talking).icon()
        };
        assert_eq!(icon(false, false, false, false), None);
        assert_eq!(icon(false, false, false, true), None);
        for talking in [false, true] {
            assert_eq!(icon(true, true, false, talking), Some(Glyph::HeadphonesOff));
            assert_eq!(icon(false, true, false, talking), Some(Glyph::MicOff));
            assert_eq!(
                icon(false, false, true, talking),
                Some(Glyph::HeadphonesOff)
            );
        }
    }
}
