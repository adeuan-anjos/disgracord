//! Administração: convites e membros.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    App, ClipboardItem, Context, ElementId, Entity, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, px,
};
use coss_gpui::{
    ActiveTheme as _, Badge, BadgeSize, BadgeVariant, Button, ButtonSize, ButtonVariant, Dialog,
    DialogDescription, DialogHandle, DialogHeader, DialogPanel, DialogPopup, DialogTitle, IconName,
    Separator, Spinner, ToastType,
};
use disgracord_protocol::AdminUser;
use disgracord_protocol::ipc::{IpcCommand, Sensitive};

use crate::app::Root;
use crate::model::{clock, day_label, local_time};
use crate::widgets::{caption, column, error_line, heading, on_click, person_avatar, row, toast};

const INVITE_TTL_SECONDS: u64 = 24 * 3600;

pub struct Admin {
    dialog: DialogHandle,
    invite: Option<(Sensitive, i64)>,
    creating: bool,
    /// O convite na tela já foi copiado.
    copied: bool,
    pub loading: bool,
}

impl Admin {
    pub fn new(cx: &mut Context<Root>) -> Self {
        Self {
            dialog: DialogHandle::create(cx),
            invite: None,
            creating: false,
            copied: false,
            loading: false,
        }
    }

    pub fn invite_created(&mut self, token: Sensitive, expires_at: u64) {
        self.creating = false;
        self.copied = false;
        self.invite = Some((token, expires_at as i64));
    }

    pub fn failed(&mut self) {
        self.creating = false;
        self.loading = false;
    }

    pub fn reset(&mut self) {
        self.failed();
        self.invite = None;
    }
}

impl Root {
    pub fn open_admin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Um convite só serve uma vez: o anterior já deve ter sido enviado.
        self.admin.invite = None;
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

    fn create_invite(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.admin.creating = true;
        self.dialog_error = None;
        self.send(IpcCommand::AdminCreateInvite {
            ttl_seconds: INVITE_TTL_SECONDS,
        });
        cx.notify();
    }

    fn copy_invite(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some((token, _)) = &self.admin.invite {
            cx.write_to_clipboard(ClipboardItem::new_string(token.0.clone()));
            toast(ToastType::Success, "Convite copiado", cx);
            self.admin.copied = true;
            cx.notify();
        }
    }

    fn ask_revoke(&mut self, user: &AdminUser, window: &mut Window, cx: &mut Context<Self>) {
        self.admin.dialog.clone().close(window, cx);
        let user_id = user.user_id.clone();
        self.ask(
            format!("Revogar o acesso de {}?", user.display_name),
            "A pessoa sai da voz e do chat na hora. Para voltar, vai precisar de um novo convite.",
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
                            "Convide amigos e controle quem tem acesso ao servidor.",
                        )),
                )
                .panel(
                    DialogPanel::new("admin-panel")
                        .flex()
                        .flex_col()
                        .gap(px(20.))
                        .child(column(20.).children(error).child(invite_section(&root, cx)))
                        .child(Separator::horizontal())
                        .child(members_section(&root, cx)),
                )
        })
    }
}

fn invite_section(root: &Entity<Root>, cx: &App) -> impl IntoElement + use<> {
    let admin = &root.read(cx).admin;
    let theme = cx.theme();
    let invite = admin.invite.as_ref().map(|(token, expires_at)| {
        let expires = local_time(*expires_at);
        let day = day_label(&expires, &jiff::Zoned::now());
        column(8.)
            .child(
                row(8.)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(theme.muted)
                            .child(SharedString::from(token.0.clone())),
                    )
                    .child(
                        Button::new("copy-invite")
                            .variant(ButtonVariant::Outline)
                            .icon(if admin.copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .label(if admin.copied { "Copiado" } else { "Copiar" })
                            .on_click(on_click(root, Root::copy_invite)),
                    ),
            )
            .child(caption(
                format!(
                    "Serve para uma pessoa. Vence em {day}, às {}.",
                    clock(*expires_at)
                ),
                cx,
            ))
    });
    column(12.)
        .child(
            row(12.).justify_between().child(heading("Convite")).child(
                Button::new("create-invite")
                    .size(ButtonSize::Sm)
                    .icon(IconName::UserRoundPlus)
                    .label("Gerar convite (24 h)")
                    .loading(admin.creating)
                    .on_click(on_click(root, Root::create_invite)),
            ),
        )
        .children(invite)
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
    let own = root.read(cx).model.is_own(&user.user_id);
    let (variant, status) = if user.revoked_at.is_some() {
        (BadgeVariant::Error, "Revogado")
    } else if user.in_voice {
        (BadgeVariant::Success, "Em voz")
    } else {
        (BadgeVariant::Secondary, "Ativo")
    };
    let since = day_label(&local_time(user.created_at), &jiff::Zoned::now()).to_lowercase();
    let details = match (own, user.is_admin) {
        (true, _) => "Você".to_owned(),
        (false, true) => format!("Admin, desde {since}"),
        (false, false) => format!("Desde {since}"),
    };
    let target = user.clone();
    row(12.)
        .child(person_avatar(&user.user_id, &user.display_name, 32., 13.))
        .child(
            column(0.)
                .flex_1()
                .min_w_0()
                .child(heading(user.display_name.clone()).truncate())
                .child(caption(details, cx)),
        )
        .child(
            Badge::new(id("member-status"))
                .size(BadgeSize::Sm)
                .variant(variant)
                .label(status),
        )
        .when(!own && user.revoked_at.is_none(), |this| {
            this.child(
                Button::new(id("member-revoke"))
                    .size(ButtonSize::Sm)
                    .variant(ButtonVariant::DestructiveOutline)
                    .label("Revogar")
                    .accessibility_label(format!("Revogar o acesso de {}", user.display_name))
                    .on_click(on_click(root, move |root, window, cx| {
                        root.ask_revoke(&target, window, cx);
                    })),
            )
        })
}
