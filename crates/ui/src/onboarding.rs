//! Tela de entrada: convite ou criação do primeiro administrador.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _,
    SharedString, Styled as _, Subscription, Window, div, px,
};
use coss_gpui::{
    ActiveTheme as _, Button, ButtonVariant, Card, CardHeader, CardPanel, Collapsible, Field,
    FieldDescription, FieldError, FieldLabel, Icon, IconName, Input, InputState, ScrollArea,
};
use disgracord_protocol::ipc::{ConnectionState, IpcCommand};

use crate::app::Root;
use crate::brand::brand;
use crate::model::{InviteField, capitalize, invite_field, valid_name, valid_server_url};
use crate::widgets::{column, error_line, on_click, row};

pub struct Onboarding {
    invite: Entity<InputState>,
    name: Entity<InputState>,
    url: Entity<InputState>,
    secret: Entity<InputState>,
    admin_name: Entity<InputState>,
    pub submitting: bool,
    pub error: Option<SharedString>,
}

impl Onboarding {
    pub fn new(window: &mut Window, cx: &mut Context<Root>) -> Self {
        let mut input = |placeholder: &'static str, masked: bool| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        Self {
            invite: input("DG1-…", false),
            name: input("Como a galera chama você", false),
            url: input("https://…", false),
            secret: input("BOOTSTRAP_SECRET do servidor", true),
            admin_name: input("Como a galera chama você", false),
            submitting: false,
            error: None,
        }
    }

    fn inputs(&self) -> [&Entity<InputState>; 5] {
        [
            &self.invite,
            &self.name,
            &self.url,
            &self.secret,
            &self.admin_name,
        ]
    }

    pub fn subscriptions(&self, cx: &mut Context<Root>) -> Vec<Subscription> {
        self.inputs()
            .into_iter()
            .map(|input| cx.observe(input, |_, _, cx| cx.notify()))
            .collect()
    }

    /// Depois de entrar, convite e segredo não ficam na memória dos campos.
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Root>) {
        for input in self.inputs() {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.submitting = false;
        self.error = None;
    }

    fn text(input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_owned()
    }
}

fn name_field(state: &Entity<InputState>, cx: &App) -> Field {
    let name = Onboarding::text(state, cx);
    let invalid = !name.is_empty() && !valid_name(&name);
    Field::new()
        .child(FieldLabel::new("Apelido"))
        .child(
            Input::new(state)
                .invalid(invalid)
                .accessibility_label("Apelido"),
        )
        .when(invalid, |this| {
            this.child(FieldError::new("Use até 32 caracteres."))
        })
}

impl Root {
    fn join(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.submit(
            IpcCommand::RedeemInvite {
                invite_token: Onboarding::text(&self.onboarding.invite, cx).into(),
                display_name: Onboarding::text(&self.onboarding.name, cx),
            },
            cx,
        );
    }

    fn bootstrap(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.submit(
            IpcCommand::Bootstrap {
                server_url: Onboarding::text(&self.onboarding.url, cx),
                bootstrap_secret: Onboarding::text(&self.onboarding.secret, cx).into(),
                display_name: Onboarding::text(&self.onboarding.admin_name, cx),
            },
            cx,
        );
    }

    fn submit(&mut self, command: IpcCommand, cx: &mut Context<Self>) {
        self.onboarding.submitting = true;
        self.onboarding.error = None;
        self.send(command);
        cx.notify();
    }

    pub fn onboarding_screen(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let form = &self.onboarding;
        let theme = *cx.theme();
        let root = cx.entity();
        let invite = invite_field(&form.invite.read(cx).value());
        let can_join = matches!(invite, InviteField::Server(_))
            && valid_name(&Onboarding::text(&form.name, cx))
            && !form.submitting;
        let invite_input = Field::new()
            .child(FieldLabel::new("Código de convite"))
            .child(
                Input::new(&form.invite)
                    .invalid(matches!(invite, InviteField::Invalid(_)))
                    .sensitive(true)
                    .accessibility_label("Código de convite"),
            );
        let invite_input = match invite {
            InviteField::Empty => invite_input.child(FieldDescription::new(
                "Peça o convite a quem administra o servidor.",
            )),
            InviteField::Invalid(error) => invite_input.child(FieldError::new(format!(
                "{}.",
                capitalize(&error.to_string())
            ))),
            InviteField::Server(domain) => invite_input.child(
                row(6.)
                    .text_color(theme.success_foreground)
                    .child(Icon::new(IconName::Lock).size(14.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(SharedString::from(format!("Servidor: {domain}"))),
                    ),
            ),
        };
        let rejected = match &self.model.connection {
            ConnectionState::Rejected { reason } => {
                Some(SharedString::from(format!("{}.", capitalize(reason))))
            }
            _ => None,
        };
        let error = form
            .error
            .clone()
            .or(rejected)
            .map(|error| error_line(error, cx));

        let card = Card::new()
            .w(px(420.))
            .header(
                CardHeader::new()
                    .title("Entrar no squad")
                    .description("Cole o convite que você recebeu e escolha um apelido."),
            )
            .panel(
                CardPanel::new()
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(invite_input)
                    .child(name_field(&form.name, cx))
                    .when_some(error, |this, error| this.child(error))
                    .child(
                        Button::new("join")
                            .label("Entrar no Squad")
                            .loading(form.submitting)
                            .disabled(!can_join)
                            .on_click(on_click(&root, Self::join)),
                    )
                    .child(self.bootstrap_section(cx)),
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

    fn bootstrap_section(&self, cx: &mut Context<Self>) -> Collapsible {
        let form = &self.onboarding;
        let (url, secret, name) = (
            form.url.clone(),
            form.secret.clone(),
            form.admin_name.clone(),
        );
        let submitting = form.submitting;
        let root = cx.entity();
        Collapsible::new("bootstrap").content(move |state, _, cx| {
            let address = Onboarding::text(&url, cx);
            let bad_address = !address.is_empty() && !valid_server_url(&address);
            let ready = valid_server_url(&address)
                && !Onboarding::text(&secret, cx).is_empty()
                && valid_name(&Onboarding::text(&name, cx))
                && !submitting;
            let chevron = if state.is_open() {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            };
            let trigger = state
                .trigger("bootstrap-trigger")
                .gap(px(6.))
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(cx.theme().muted_foreground)
                .child("Primeiro acesso como Admin (Bootstrap)")
                .child(Icon::new(chevron).size(14.));
            let panel = state.panel().child(
                column(16.)
                    .pt(px(16.))
                    .child(
                        Field::new()
                            .child(FieldLabel::new("Endereço do servidor"))
                            .child(
                                Input::new(&url)
                                    .invalid(bad_address)
                                    .accessibility_label("Endereço do servidor"),
                            )
                            .when(bad_address, |this| {
                                this.child(FieldError::new("Use um endereço https:// válido."))
                            }),
                    )
                    .child(
                        Field::new()
                            .child(FieldLabel::new("Bootstrap Secret"))
                            .child(
                                Input::new(&secret)
                                    .sensitive(true)
                                    .accessibility_label("Bootstrap Secret"),
                            ),
                    )
                    .child(name_field(&name, cx))
                    .child(
                        Button::new("bootstrap-submit")
                            .variant(ButtonVariant::Outline)
                            .label("Criar administrador")
                            .loading(submitting)
                            .disabled(!ready)
                            .on_click(on_click(&root, Self::bootstrap)),
                    ),
            );
            div().child(div().flex().child(trigger)).child(panel)
        })
    }
}
