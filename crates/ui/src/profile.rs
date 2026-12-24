//! Configurações → Perfil: foto, nome, bio e a saída da conta.

use coss_gpui::kit::base::input::TextareaState;
use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    App, AppContext as _, Context, Div, Entity, ParentElement as _, Styled as _, Subscription,
    Window, div,
};
use coss_gpui::textarea::{Textarea, textarea_state};
use coss_gpui::{
    Button, ButtonSize, ButtonVariant, Field, FieldLabel, IconName, Input, InputState, Separator,
};
use disgracord_protocol::ipc::IpcCommand;
use disgracord_protocol::{MAX_BIO, MAX_DISPLAY_NAME};

use crate::app::Root;
use crate::model::{valid_bio, valid_name};
use crate::widgets::{caption, column, heading, on_click, person_avatar, row};

pub struct ProfileForm {
    name: Entity<InputState>,
    bio: Entity<TextareaState>,
    /// Esperando o servidor confirmar uma mudança.
    pub busy: bool,
}

impl ProfileForm {
    pub fn new(window: &mut Window, cx: &mut Context<Root>) -> Self {
        Self {
            name: cx.new(|cx| InputState::new(window, cx)),
            bio: cx.new(|cx| textarea_state(window, cx)),
            busy: false,
        }
    }

    pub fn subscriptions(&self, cx: &mut Context<Root>) -> [Subscription; 2] {
        [
            cx.observe(&self.name, |_, _, cx| cx.notify()),
            cx.observe(&self.bio, |_, _, cx| cx.notify()),
        ]
    }

    /// Nome e bio como serão enviados.
    fn values(&self, cx: &App) -> (String, String) {
        let name = self.name.read(cx).value().trim().to_owned();
        (name, self.bio.read(cx).value().trim().to_owned())
    }
}

impl Root {
    /// Mostra o perfil atual, sem o que ficou digitado da última vez.
    pub fn fill_profile_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = &self.model.account else {
            return;
        };
        let (name, bio) = (account.display_name.clone(), account.bio.clone());
        let form = &self.settings.profile;
        form.name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        form.bio
            .update(cx, |input, cx| input.set_value(bio, window, cx));
    }

    fn change_profile(&mut self, command: IpcCommand, cx: &mut Context<Self>) {
        self.settings.profile.busy = true;
        self.dialog_error = None;
        self.send(command);
        cx.notify();
    }

    fn save_profile(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let (display_name, bio) = self.settings.profile.values(cx);
        self.change_profile(IpcCommand::UpdateProfile { display_name, bio }, cx);
    }

    fn pick_avatar(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.choose_image(
            "Escolher",
            |root, paths, cx| {
                if let Some(path) = paths.first() {
                    let image_path = path.to_string_lossy().into_owned();
                    root.change_profile(IpcCommand::SetAvatar { image_path }, cx);
                }
            },
            cx,
        );
    }
}

fn counter(text: &str, max: usize, cx: &App) -> Div {
    caption(format!("{}/{max}", text.encode_utf16().count()), cx)
}

pub fn profile_tab(root: &Entity<Root>, cx: &App) -> Div {
    let state = root.read(cx);
    let Some(account) = &state.model.account else {
        return div();
    };
    let form = &state.settings.profile;
    let (name, bio) = form.values(cx);
    let changed = name != account.display_name || bio != account.bio;
    let valid = valid_name(&name) && valid_bio(&bio);
    let avatar = person_avatar(
        &account.display_name,
        state.photo(account.avatar_id.as_deref()),
        64.,
        22.,
    );
    let photo = row(16.).child(avatar).child(
        column(8.)
            .child(heading("Foto"))
            .child(
                row(8.)
                    .child(
                        Button::new("pick-avatar")
                            .size(ButtonSize::Sm)
                            .variant(ButtonVariant::Outline)
                            .label("Escolher imagem")
                            .disabled(form.busy)
                            .on_click(on_click(root, Root::pick_avatar)),
                    )
                    .when(account.avatar_id.is_some(), |this| {
                        this.child(
                            Button::new("remove-avatar")
                                .size(ButtonSize::Sm)
                                .variant(ButtonVariant::Ghost)
                                .label("Remover")
                                .disabled(form.busy)
                                .on_click(on_click(root, |root, _, cx| {
                                    root.change_profile(IpcCommand::RemoveAvatar, cx);
                                })),
                        )
                    }),
            )
            .child(caption(
                "PNG, JPEG ou WebP. Só a parte central aparece.",
                cx,
            )),
    );
    let label = |text: &'static str, counter: Div| {
        row(8.)
            .w_full()
            .justify_between()
            .child(FieldLabel::new(text))
            .child(counter)
    };
    column(20.)
        .child(photo)
        .child(
            Field::new()
                .child(label("Nome", counter(&name, MAX_DISPLAY_NAME, cx)))
                .child(
                    Input::new(&form.name)
                        .invalid(!valid_name(&name))
                        .accessibility_label("Nome"),
                ),
        )
        .child(
            Field::new()
                .child(label("Bio", counter(&bio, MAX_BIO, cx)))
                .child(
                    Textarea::new(&form.bio)
                        .invalid(!valid_bio(&bio))
                        .accessibility_label("Bio"),
                ),
        )
        .child(
            div().flex().child(
                Button::new("save-profile")
                    .label("Salvar")
                    .loading(form.busy)
                    .disabled(!changed || !valid || form.busy)
                    .on_click(on_click(root, Root::save_profile)),
            ),
        )
        .child(Separator::horizontal())
        .child(
            row(12.)
                .justify_between()
                .child(
                    column(2.)
                        .flex_1()
                        .min_w_0()
                        .child(heading("Conta"))
                        .child(caption(account.server_url.clone(), cx).truncate()),
                )
                .child(
                    Button::new("logout")
                        .size(ButtonSize::Sm)
                        .variant(ButtonVariant::Outline)
                        .icon(IconName::LogOut)
                        .label("Sair da conta")
                        .on_click(on_click(root, Root::ask_logout)),
                ),
        )
}
