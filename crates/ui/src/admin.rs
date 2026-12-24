//! Administração: quem tem acesso ao servidor e quem pediu para entrar.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    App, Context, ElementId, Entity, IntoElement, ParentElement as _, Styled as _, Window, div, px,
};
use coss_gpui::{
    Button, ButtonSize, ButtonVariant, Dialog, DialogDescription, DialogHandle, DialogHeader,
    DialogPanel, DialogPopup, DialogTitle, IconName, Spinner,
};
use disgracord_protocol::ipc::IpcCommand;
use disgracord_protocol::{AccessRequest, AdminUser, Role};

use crate::app::Root;
use crate::model::untrusted_line;
use crate::widgets::{caption, column, error_line, heading, on_click, person_avatar, row};

/// Letras mostradas do nome que um desconhecido escolheu.
const MAX_REQUEST_NAME: usize = 40;
/// O limite do servidor.
const MAX_REQUEST_EMAIL: usize = 254;

pub struct Admin {
    dialog: DialogHandle,
    pub loading: bool,
}

impl Admin {
    pub fn new(cx: &mut Context<Root>) -> Self {
        Self {
            dialog: DialogHandle::create(cx),
            loading: false,
        }
    }
}

impl Root {
    pub fn open_admin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog_error = None;
        self.load_users(cx);
        let dialog = self.admin.dialog.clone();
        window.defer(cx, move |window, cx| dialog.open(window, cx));
    }

    fn load_users(&mut self, cx: &mut Context<Self>) {
        self.admin.loading = true;
        self.send(IpcCommand::AdminListUsers);
        cx.notify();
    }

    /// Com o painel aberto, a lista acompanha os pedidos que chegam.
    pub fn refresh_admin(&mut self, cx: &mut Context<Self>) {
        if self.admin.dialog.is_open(cx) {
            self.load_users(cx);
        }
    }

    /// A lista nova vem sozinha depois da resposta.
    fn answer_request(&mut self, command: IpcCommand, cx: &mut Context<Self>) {
        self.dialog_error = None;
        self.admin.loading = true;
        self.send(command);
        cx.notify();
    }

    fn ask_revoke(&mut self, user: &AdminUser, window: &mut Window, cx: &mut Context<Self>) {
        self.admin.dialog.clone().close(window, cx);
        let user_id = user.user_id.clone();
        self.ask(
            format!("Revogar o acesso de {}?", user.display_name),
            "A pessoa sai da voz e do chat na hora e só volta se você restaurar o acesso.",
            "Revogar acesso",
            move |root, _| {
                root.send(IpcCommand::AdminRevokeUser {
                    user_id: user_id.clone(),
                });
            },
            window,
            cx,
        );
    }

    pub fn admin_dialog(&self, cx: &Context<Self>) -> Dialog {
        let root = cx.entity();
        Dialog::new(&self.admin.dialog).popup(move |_, _, cx| {
            let error = root.read(cx).dialog_error.clone();
            let error = error.map(|error| error_line(error, cx));
            DialogPopup::new()
                .max_w(px(520.))
                .header(
                    DialogHeader::new()
                        .child(DialogTitle::new("Administração"))
                        .child(DialogDescription::new("Quem pode entrar neste servidor.")),
                )
                .panel(
                    DialogPanel::new("admin-panel")
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .children(error)
                        .children(requests_section(&root, cx))
                        .child(members_section(&root, cx)),
                )
        })
    }
}

/// Só aparece se houver algum pedido.
fn requests_section(root: &Entity<Root>, cx: &App) -> Option<impl IntoElement + use<>> {
    let requests = &root.read(cx).model.requests;
    (!requests.is_empty()).then(|| {
        column(12.)
            .pb(px(8.))
            .child(heading("Pedidos de entrada"))
            .children(requests.iter().map(|r| request_row(root, r, cx)))
    })
}

fn request_row(root: &Entity<Root>, request: &AccessRequest, cx: &App) -> impl IntoElement + use<> {
    let email = untrusted_line(&request.email, MAX_REQUEST_EMAIL);
    let name = match untrusted_line(&request.name, MAX_REQUEST_NAME) {
        name if name.is_empty() => email.clone(),
        name => name,
    };
    let approved = request.approved_at.is_some();
    let loading = root.read(cx).admin.loading;
    let button = |part: &str, label: &'static str, action: &str| {
        Button::new(ElementId::Name(format!("{part}-{}", request.email).into()))
            .size(ButtonSize::Sm)
            .label(label)
            .accessibility_label(format!("{action} de {name} ({email})"))
            .disabled(loading)
    };
    let refuse = {
        let email = request.email.clone();
        on_click(root, move |root, _, cx| {
            let email = email.clone();
            root.answer_request(IpcCommand::AdminRefuseRequest { email }, cx);
        })
    };
    let actions = if approved {
        // A largura da ação em `member_row`, para alinhar as duas listas.
        row(4.).w(px(88.)).justify_end().child(
            button("request-cancel", "Cancelar", "Cancelar a aprovação")
                .variant(ButtonVariant::Outline)
                .on_click(refuse),
        )
    } else {
        let email = request.email.clone();
        row(4.)
            .child(
                button("request-refuse", "Recusar", "Recusar o pedido")
                    .variant(ButtonVariant::Ghost)
                    .on_click(refuse),
            )
            .child(
                button("request-approve", "Aprovar", "Aprovar o pedido").on_click(on_click(
                    root,
                    move |root, _, cx| {
                        let email = email.clone();
                        root.answer_request(IpcCommand::AdminApproveRequest { email }, cx);
                    },
                )),
            )
    };
    row(12.)
        .min_h(px(36.))
        .child(person_avatar(&name, None, 28., 11.))
        .child(
            column(0.)
                .flex_1()
                .min_w_0()
                .child(heading(name.clone()).truncate())
                // É por ele que se decide: quebra a linha em vez de ser cortado.
                .child(caption(email.clone(), cx).line_clamp(3).text_ellipsis()),
        )
        .when(approved, |this| {
            this.child(caption("Aprovado", cx).w(px(88.)).flex_shrink_0())
        })
        .child(actions.flex_shrink_0())
}

fn members_section(root: &Entity<Root>, cx: &App) -> impl IntoElement + use<> {
    let state = root.read(cx);
    let users = state.model.users.as_deref().unwrap_or_default();
    let loading = state.admin.loading;
    column(12.)
        .child(
            row(12.).justify_between().child(heading("Membros")).child(
                Button::new("reload-members")
                    .size(ButtonSize::Sm)
                    .variant(ButtonVariant::Ghost)
                    .icon(IconName::RefreshCw)
                    .label("Atualizar")
                    .disabled(loading)
                    .on_click(on_click(root, |root, _, cx| root.load_users(cx))),
            ),
        )
        .when(loading && users.is_empty(), |this| {
            this.child(div().flex().justify_center().child(Spinner::new()))
        })
        .when(!loading && users.is_empty(), |this| {
            this.child(caption("A lista não foi carregada. Tente atualizar.", cx))
        })
        .children(users.iter().map(|user| member_row(root, user, cx)))
}

fn member_row(root: &Entity<Root>, user: &AdminUser, cx: &App) -> impl IntoElement + use<> {
    let id = |part: &str| ElementId::Name(format!("{part}-{}", user.user_id).into());
    let state = root.read(cx);
    let own = state.model.is_own(&user.user_id);
    let revoked = user.revoked_at.is_some();
    let name = if own {
        format!("{} (você)", user.display_name)
    } else {
        user.display_name.clone()
    };
    let role = match (revoked, user.role) {
        (true, _) => "Revogado",
        (false, Role::Admin) => "Administrador",
        (false, Role::User) => "Usuário",
    };
    let button = |part, label: &'static str| {
        Button::new(id(part))
            .size(ButtonSize::Sm)
            .variant(ButtonVariant::Outline)
            .label(label)
            .accessibility_label(format!("{label} o acesso de {}", user.display_name))
    };
    // O servidor não deixa revogar um administrador.
    let action = if revoked {
        let user_id = user.user_id.clone();
        Some(
            button("member-restore", "Restaurar").on_click(on_click(root, move |root, _, _| {
                root.dialog_error = None;
                root.send(IpcCommand::AdminRestoreUser {
                    user_id: user_id.clone(),
                });
            })),
        )
    } else if user.role == Role::User {
        let target = user.clone();
        Some(
            button("member-revoke", "Revogar").on_click(on_click(root, move |root, window, cx| {
                root.ask_revoke(&target, window, cx)
            })),
        )
    } else {
        None
    };
    let photo = state.photo(user.avatar_id.as_deref());
    row(12.)
        .min_h(px(36.))
        .child(person_avatar(&user.display_name, photo, 28., 11.))
        .child(
            column(0.)
                .flex_1()
                .min_w_0()
                .child(heading(name).truncate())
                .child(caption(user.email.clone(), cx).truncate()),
        )
        .child(caption(role, cx).w(px(88.)).flex_shrink_0())
        .child(
            div()
                .w(px(88.))
                .flex_shrink_0()
                .flex()
                .justify_end()
                .children(action),
        )
}

#[cfg(test)]
mod tests {
    use disgracord_protocol::ipc::IpcEvent;
    use gpui::TestAppContext;

    use super::*;
    use crate::ipc::{Daemon, Link};

    #[gpui::test]
    fn requests_show_up_only_when_there_are_any(cx: &mut TestAppContext) {
        cx.update(coss_gpui::init);
        let (daemon, mut sent) = Daemon::recorded();
        let (links, receiver) = async_channel::unbounded();
        let (root, cx) = cx.add_window_view(|window, cx| Root::new(daemon, receiver, window, cx));
        let mut event = |event, cx: &mut gpui::VisualTestContext| {
            links.try_send(Link::Event(Box::new(event))).unwrap();
            cx.run_until_parked();
            let listed = |c: &IpcCommand| matches!(c, IpcCommand::AdminListUsers);
            let visible = cx.update(|_, cx| requests_section(&root, cx).is_some());
            (sent().iter().any(listed), visible)
        };
        let request = AccessRequest {
            email: "ana@example.com".into(),
            name: "Ana".into(),
            requested_at: 1,
            approved_at: None,
        };
        // Fechado, o painel não pede nada; aberto, acompanha os pedidos.
        assert_eq!(event(IpcEvent::AccessRequestCount(1), cx), (false, false));
        root.update_in(cx, |root, window, cx| root.open_admin(window, cx));
        cx.run_until_parked();
        assert_eq!(event(IpcEvent::AccessRequestCount(2), cx), (true, false));
        let loaded = IpcEvent::AccessRequestsLoaded(vec![request]);
        assert_eq!(event(loaded, cx), (false, true));
        let empty = IpcEvent::AccessRequestsLoaded(Vec::new());
        assert_eq!(event(empty, cx), (false, false));
    }
}
