//! Administração: quem tem acesso ao servidor.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    App, Context, ElementId, Entity, IntoElement, ParentElement as _, Styled as _, Window, div, px,
};
use coss_gpui::{
    Button, ButtonSize, ButtonVariant, Dialog, DialogDescription, DialogHandle, DialogHeader,
    DialogPanel, DialogPopup, DialogTitle, IconName, Spinner,
};
use disgracord_protocol::ipc::IpcCommand;
use disgracord_protocol::{AdminUser, Role};

use crate::app::Root;
use crate::widgets::{caption, column, error_line, heading, on_click, person_avatar, row};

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
                        .child(DialogDescription::new(
                            "Quem já entrou neste servidor com o Google.",
                        )),
                )
                .panel(
                    DialogPanel::new("admin-panel")
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .children(error)
                        .child(members_section(&root, cx)),
                )
        })
    }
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
