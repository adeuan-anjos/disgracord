//! Tela de entrada: o servidor e o login com o Google.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, AppContext as _, Context, Entity, IntoElement, ParentElement as _, SharedString,
    Styled as _, Subscription, Window, px,
};
use coss_gpui::{
    ActiveTheme as _, Button, ButtonVariant, Card, CardHeader, CardPanel, Field, FieldDescription,
    FieldError, FieldLabel, Input, InputState, ScrollArea, Spinner,
};
use disgracord_protocol::ipc::{ConnectionState, IpcCommand};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

use crate::app::Root;
use crate::brand::brand;
use crate::model::{capitalize, server_url};
use crate::widgets::{column, error_line, on_click, row};

pub struct Onboarding {
    server: Entity<InputState>,
    pub error: Option<SharedString>,
}

impl Onboarding {
    pub fn new(window: &mut Window, cx: &mut Context<Root>) -> Self {
        Self {
            server: cx.new(|cx| InputState::new(window, cx).placeholder("https://…")),
            error: None,
        }
    }

    pub fn subscription(&self, cx: &mut Context<Root>) -> Subscription {
        cx.observe(&self.server, |_, _, cx| cx.notify())
    }

    /// Sugere o último servidor, sem apagar o que a pessoa digitou.
    pub fn suggest(&self, server: String, window: &mut Window, cx: &mut Context<Root>) {
        if self.server.read(cx).value().trim().is_empty() {
            self.server
                .update(cx, |input, cx| input.set_value(server, window, cx));
        }
    }
}

impl Root {
    fn sign_in(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(server_url) = server_url(&self.onboarding.server.read(cx).value()) else {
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

    pub fn onboarding_screen(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let root = cx.entity();
        let waiting = self.model.login_in_progress;
        let text = self.onboarding.server.read(cx).value();
        let valid = server_url(&text).is_some();
        let invalid = !valid && !text.trim().is_empty();
        let rejected = match &self.model.connection {
            ConnectionState::Rejected { reason } => {
                Some(SharedString::from(format!("{}.", capitalize(reason))))
            }
            _ => None,
        };
        let error = (self.onboarding.error.clone().or(rejected))
            .filter(|_| !waiting)
            .map(|error| error_line(error, cx));
        let server = Field::new()
            .child(FieldLabel::new("Endereço do servidor"))
            .child(
                Input::new(&self.onboarding.server)
                    .invalid(invalid)
                    .disabled(waiting)
                    .accessibility_label("Endereço do servidor"),
            )
            .map(|this| {
                if invalid {
                    this.child(FieldError::new("Use um endereço https:// válido."))
                } else {
                    this.child(FieldDescription::new(
                        "Peça o endereço a quem administra o servidor.",
                    ))
                }
            });
        let action = if waiting {
            row(12.)
                .justify_between()
                .child(
                    row(8.)
                        .text_color(cx.theme().muted_foreground)
                        .child(Spinner::new())
                        .child("Conclua o login no navegador"),
                )
                .child(
                    Button::new("cancel-login")
                        .variant(ButtonVariant::Outline)
                        .label("Cancelar")
                        .on_click(on_click(&root, |root, _, _| {
                            root.send(IpcCommand::CancelLogin);
                        })),
                )
                .into_any_element()
        } else {
            Button::new("sign-in")
                .label("Continuar com o Google")
                .disabled(!valid)
                .on_click(on_click(&root, Self::sign_in))
                .into_any_element()
        };
        let card = Card::new()
            .w(px(420.))
            .header(
                CardHeader::new()
                    .title("Entrar")
                    .description("Use sua conta do Google, pelo navegador."),
            )
            .panel(
                CardPanel::new()
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(server)
                    .when_some(error, |this, error| this.child(error))
                    .child(action),
            );
        ScrollArea::new("onboarding")
            .vertical(true)
            .size_full()
            .child(
                column(20.)
                    .items_center()
                    .px(px(16.))
                    .py(px(48.))
                    .child(brand(56., window))
                    .child(card),
            )
            .into_any_element()
    }
}
