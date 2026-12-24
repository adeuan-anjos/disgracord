//! Tela de entrada: o servidor e o login com o Google.

use coss_gpui::kit::base::Button;
use coss_gpui::kit::base::input::{InputAccessibility, InputEditorStyle};
use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, BoxShadow, Context, Div, Entity, Focusable as _, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, Transformation, Window,
    div, point, px, radians, rgb, white,
};
use coss_gpui::theme::{over, with_alpha};
use coss_gpui::{ActiveTheme as _, Icon, IconName, InputState};
use disgracord_protocol::ipc::{ConnectionState, IpcCommand};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

use crate::app::Root;
use crate::brand::{brand, google};
use crate::jump::Jump;
use crate::model::{capitalize, server_url};
use crate::widgets::{column, on_click, row};

const NAME: &str = "DISGRAÇORD";
const NAME_SIZE: f32 = 24.;
const CONTROL_HEIGHT: f32 = 48.;
const RADIUS: f32 = 12.;

/// O que o bloco abaixo do nome mostra.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    /// Só o login, no servidor embutido.
    Start { error: Option<SharedString> },
    /// O endereço do servidor. `back`: há um embutido para onde voltar.
    Server {
        error: Option<SharedString>,
        back: bool,
    },
    /// O login está aberto no navegador.
    Waiting,
}

impl Step {
    fn new(built_in: bool, other: bool, waiting: bool, error: Option<SharedString>) -> Self {
        if waiting {
            Self::Waiting
        } else if built_in && !other {
            Self::Start { error }
        } else {
            Self::Server {
                error,
                back: built_in,
            }
        }
    }
}

/// O servidor definido ao compilar; vazio ou inválido conta como ausente.
fn built_in_server(address: Option<&str>) -> Option<String> {
    address.and_then(server_url)
}

/// Se o último servidor usado é outro que não o embutido.
fn is_other_server(built_in: &str, last: &str) -> bool {
    built_in.trim_end_matches('/') != last.trim_end_matches('/')
}

pub struct Onboarding {
    server: Entity<InputState>,
    built_in: Option<String>,
    /// Com um embutido: se a pessoa prefere digitar outro endereço.
    other: bool,
    suggested: bool,
    pub error: Option<SharedString>,
    /// O último desenhado: na saída, é ele que some.
    shown: Step,
}

impl Onboarding {
    pub fn new(window: &mut Window, cx: &mut Context<Root>) -> Self {
        let built_in = built_in_server(option_env!("DISGRACORD_SERVER"));
        Self {
            server: cx.new(|cx| InputState::new(window, cx).placeholder("https://…")),
            shown: Step::new(built_in.is_some(), false, false, None),
            built_in,
            other: false,
            suggested: false,
            error: None,
        }
    }

    pub fn subscription(&self, cx: &mut Context<Root>) -> Subscription {
        cx.observe(&self.server, |_, _, cx| cx.notify())
    }

    /// O endereço do login: o embutido ou o digitado, se for válido.
    fn address(&self, cx: &Context<Root>) -> Option<String> {
        match &self.built_in {
            Some(server) if !self.other => Some(server.clone()),
            _ => server_url(&self.server.read(cx).value()),
        }
    }

    /// Sugere o último servidor, sem apagar o que a pessoa digitou. Com um
    /// embutido, só uma vez: cada snapshot passa por aqui e desfaria a escolha.
    pub fn suggest(&mut self, server: String, window: &mut Window, cx: &mut Context<Root>) {
        if let Some(built_in) = &self.built_in {
            if self.suggested || !is_other_server(built_in, &server) {
                return;
            }
            self.suggested = true;
            self.other = true;
        }
        if self.server.read(cx).value().trim().is_empty() {
            self.server
                .update(cx, |input, cx| input.set_value(server, window, cx));
        }
    }
}

impl Root {
    fn sign_in(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(server_url) = self.onboarding.address(cx) else {
            return;
        };
        self.onboarding.error = None;
        // O clique foi aqui, mas quem abre o navegador é o daemon: sem isto ele
        // surgiria atrás desta janela.
        // SAFETY: sem ponteiros; falhar só mantém o comportamento padrão.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        self.send(IpcCommand::LoginWithGoogle { server_url });
        cx.notify();
    }

    fn login_step(&self) -> Step {
        let rejected = match &self.model.connection {
            ConnectionState::Rejected { reason } => {
                Some(SharedString::from(format!("{}.", capitalize(reason))))
            }
            _ => None,
        };
        Step::new(
            self.onboarding.built_in.is_some(),
            self.onboarding.other,
            self.model.login_in_progress,
            self.onboarding.error.clone().or(rejected),
        )
    }

    /// Com o campo do endereço à vista, ele recebe o foco.
    pub fn focus_server(&self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.login_step(), Step::Server { .. }) {
            self.onboarding
                .server
                .update(cx, |server, cx| server.focus(window, cx));
        }
    }

    fn set_other_server(&mut self, other: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.onboarding.other = other;
        self.onboarding.error = None;
        self.focus_server(window, cx);
        cx.notify();
    }

    /// O conteúdo da entrada, sobre as estrelas.
    pub fn onboarding_screen(
        &mut self,
        jump: &Entity<Jump>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let jump = jump.read(cx);
        if !jump.leaving() {
            self.onboarding.shown = self.login_step();
        }
        let look = Look {
            opacity: jump.content_opacity(cx),
            backdrop: jump.backdrop(),
        };
        if look.opacity <= 0. {
            return None;
        }
        let turn = jump.turn(cx);
        let root = cx.entity();
        let valid = self.onboarding.address(cx).is_some();
        let sign_in = |window: &Window, cx: &App| {
            look.google_button(valid, window, cx)
                .on_click(on_click(&root, Self::sign_in))
        };
        let other = |other: bool| {
            on_click(&root, move |root, window, cx| {
                root.set_other_server(other, window, cx);
            })
        };
        let step = match self.onboarding.shown.clone() {
            Step::Start { error } => column(0.)
                .child(sign_in(window, cx))
                .when_some(error, |this, error| this.child(look.error_box(error)))
                .child(
                    look.link("other-server", "Usar outro servidor")
                        .on_click(other(true)),
                ),
            Step::Server { error, back } => column(0.)
                .child(self.server_field(error, look, window, cx))
                .child(sign_in(window, cx))
                .when(back, |this| {
                    this.child(
                        look.link("default-server", "Voltar ao servidor padrão")
                            .on_click(other(false)),
                    )
                }),
            Step::Waiting => column(0.).child(look.waiting_box(turn)).child(
                look.link("cancel-login", "Cancelar")
                    .on_click(on_click(&root, |root, _, _| {
                        root.send(IpcCommand::CancelLogin)
                    })),
            ),
        };
        let space = |parts: f32| div().flex_basis(px(0.)).flex_grow(parts);
        Some(
            div()
                .id("onboarding")
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .overflow_y_scroll()
                .px(px(16.))
                .pt(px(56.))
                .pb(px(24.))
                .child(space(3.))
                .child(brand(72., window).opacity(look.opacity))
                .child(name().opacity(look.opacity))
                .child(step.flex_shrink_0().mt(px(32.)).w(px(320.)).min_h(px(216.)))
                .child(space(4.))
                .into_any_element(),
        )
    }

    /// O texto, o cursor e o teclado são do `InputState`. A moldura é daqui: a
    /// do `Input` não chega a esta altura.
    fn server_field(
        &self,
        error: Option<SharedString>,
        look: Look,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = *cx.theme();
        let server = &self.onboarding.server;
        let text = server.read(cx).value();
        let error = if self.onboarding.address(cx).is_none() && !text.trim().is_empty() {
            Some("Use um endereço https:// válido.".into())
        } else {
            error
        };
        server.update(cx, |server, _| {
            server.set_editor_style(InputEditorStyle {
                foreground: theme.foreground,
                muted_foreground: theme.muted_foreground,
                background: theme.background,
                border: theme.input,
                selection: with_alpha(theme.info, 0.32),
                caret: theme.foreground,
                ..InputEditorStyle::default()
            });
            server.set_caret_height(Some(px(18.)));
            server.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Endereço do servidor".into()))
                    .with_placeholder(Some("https://…".into())),
            );
        });
        let focus = server.read(cx).focus_handle(cx);
        let border = match (&error, focus.is_focused(window)) {
            (Some(_), _) => with_alpha(theme.destructive_foreground, 0.6),
            (None, true) => with_alpha(white(), 0.4),
            (None, false) => with_alpha(white(), 0.12),
        };
        let field = server.clone();
        let line = CONTROL_HEIGHT - 2.;
        column(0.)
            .opacity(look.opacity)
            .text_size(px(13.))
            .child(div().mb(px(8.)).child("Endereço do servidor"))
            .child(
                look.panel()
                    .h(px(CONTROL_HEIGHT))
                    .border_1()
                    .border_color(border)
                    .px(px(15.))
                    .text_size(px(14.))
                    .line_height(px(line))
                    .cursor_text()
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        field.update(cx, |field, cx| field.focus(window, cx));
                        window.prevent_default();
                    })
                    .on_mouse_down_out(move |_, window, cx| {
                        // Só se o clique não levou o foco a outro lugar.
                        let focus = focus.clone();
                        window.defer(cx, move |window, cx| {
                            if !window.default_prevented() && focus.is_focused(window) {
                                window.blur(cx);
                            }
                        });
                    })
                    .child(div().h(px(line)).child(server.clone())),
            )
            .child(
                div()
                    .id("server-hint")
                    .mt(px(8.))
                    .mb(px(16.))
                    .min_h(px(20.))
                    .map(|this| match error {
                        Some(error) => this
                            .role(Role::Alert)
                            .aria_label(error.clone())
                            .text_color(theme.destructive_foreground)
                            .child(error),
                        None => this
                            .text_color(with_alpha(theme.foreground, 0.8))
                            .child("Peça o endereço a quem administra o servidor."),
                    }),
            )
    }
}

/// Como desenhar as peças enquanto o conteúdo aparece ou some.
#[derive(Clone, Copy)]
struct Look {
    opacity: f32,
    backdrop: Hsla,
}

impl Look {
    fn fade(self, color: Hsla) -> Hsla {
        with_alpha(color, self.opacity)
    }

    /// Texto sobre uma superfície clara que também está transparente. Só com o
    /// alfa, a superfície vazaria pelo texto; por isso ele cobre mais, já na cor
    /// misturada com o fundo.
    fn ink(self, color: Hsla) -> Hsla {
        let mixed = over(self.fade(color), self.backdrop);
        with_alpha(mixed, (self.opacity * 4.).min(1.))
    }

    fn panel(self) -> Div {
        div()
            .rounded(px(RADIUS))
            .bg(with_alpha(rgb(0x141414).into(), 0.9))
    }

    fn google_button(self, enabled: bool, window: &Window, cx: &App) -> Button {
        let theme = cx.theme();
        let background = if enabled {
            theme.foreground
        } else {
            rgb(0x737373).into()
        };
        let label = "Continuar com o Google";
        Button::new("sign-in")
            .accessibility_label(label)
            .disabled(!enabled)
            .flex_shrink_0()
            .h(px(CONTROL_HEIGHT))
            .w_full()
            .gap(px(12.))
            .rounded(px(RADIUS))
            .bg(self.fade(background))
            .text_color(self.ink(rgb(0x171717).into()))
            .font_weight(FontWeight::MEDIUM)
            .line_height(px(20.))
            .when(enabled, |this| this.cursor_pointer())
            .hover(move |style| style.bg(self.fade(white())))
            .focus_visible(|style| style.shadow(focus_ring()))
            .child(google(18., window, cx).opacity(self.opacity))
            .child(label)
    }

    /// A ação secundária.
    fn link(self, id: &'static str, label: &'static str) -> Button {
        Button::new(id)
            .accessibility_label(label)
            .self_center()
            .flex_shrink_0()
            .mt(px(12.))
            .px(px(12.))
            .py(px(6.))
            .rounded(px(8.))
            .text_size(px(13.))
            .line_height(px(20.))
            .text_color(self.fade(with_alpha(white(), 0.8)))
            .cursor_pointer()
            .hover(move |style| {
                style
                    .bg(self.fade(with_alpha(white(), 0.06)))
                    .text_color(self.fade(white()))
            })
            .focus_visible(|style| style.shadow(focus_ring()))
            .child(label)
    }

    fn waiting_box(self, turn: f32) -> impl IntoElement {
        let label = "Conclua o login no navegador";
        self.panel()
            .id("login-waiting")
            .role(Role::Status)
            .aria_label(label)
            .opacity(self.opacity)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .h(px(CONTROL_HEIGHT))
            .border_1()
            .border_color(with_alpha(white(), 0.12))
            .child(
                // O `Spinner` pediria quadros no ritmo do monitor; este gira
                // com as estrelas.
                Icon::new(IconName::LoaderCircle)
                    .size(16.)
                    .with_transformation(Transformation::rotate(radians(
                        turn * std::f32::consts::TAU,
                    ))),
            )
            .child(label)
    }

    fn error_box(self, error: SharedString) -> impl IntoElement {
        self.panel()
            .id("login-error")
            .role(Role::Alert)
            .aria_label(error.clone())
            .opacity(self.opacity)
            .flex_shrink_0()
            .mt(px(12.))
            .px(px(16.))
            .py(px(12.))
            .text_size(px(13.))
            .line_height(px(20.))
            .child(error)
    }
}

/// O contorno do foco pelo teclado, afastado 2 px do botão.
fn focus_ring() -> Vec<BoxShadow> {
    let ring = |spread, color| BoxShadow {
        color,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(spread),
        inset: false,
    };
    vec![
        ring(4., rgb(0xa3a3a3).into()),
        ring(2., rgb(0x141414).into()),
    ]
}

/// O nome, com 0,08 em entre as letras: o GPUI não tem esse espaçamento, então
/// cada letra é um elemento. Leitores de tela recebem o nome inteiro.
fn name() -> impl IntoElement + Styled {
    row(NAME_SIZE * 0.08)
        .id("login-title")
        .role(Role::Heading)
        .aria_label(NAME)
        .flex_shrink_0()
        .mt(px(20.))
        .text_size(px(NAME_SIZE))
        .line_height(px(32.))
        .font_weight(FontWeight::BOLD)
        .children(NAME.chars().map(|letter| letter.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_server_is_optional_and_compared_with_the_last() {
        for missing in [None, Some(""), Some("voz"), Some("http://voz.example")] {
            assert_eq!(built_in_server(missing), None, "{missing:?}");
        }
        let server = built_in_server(Some("https://voz.example")).unwrap();
        assert!(!is_other_server(&server, "https://voz.example"));
        assert!(!is_other_server(&server, "https://voz.example/"));
        assert!(is_other_server(&server, "https://outra.example"));
    }

    #[test]
    fn the_step_depends_on_the_built_in_server() {
        let error = || Some(SharedString::from("Este e-mail não tem acesso."));
        // Com embutido: direto ao login, ou o endereço de outro com volta.
        assert_eq!(
            Step::new(true, false, false, None),
            Step::Start { error: None }
        );
        assert_eq!(
            Step::new(true, false, false, error()),
            Step::Start { error: error() }
        );
        assert_eq!(
            Step::new(true, true, false, error()),
            Step::Server {
                error: error(),
                back: true
            }
        );
        // Sem embutido: sempre o endereço, sem ter para onde voltar.
        for other in [false, true] {
            assert_eq!(
                Step::new(false, other, false, None),
                Step::Server {
                    error: None,
                    back: false
                }
            );
        }
        for built_in in [false, true] {
            assert_eq!(Step::new(built_in, false, true, error()), Step::Waiting);
        }
    }
}
