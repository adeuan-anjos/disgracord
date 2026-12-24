//! Peças pequenas usadas em mais de uma tela.

use std::sync::Arc;

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FontWeight, IntoElement, ParentElement as _,
    RenderImage, SharedString, Styled as _, Window, div, px, rgb,
};
use coss_gpui::{
    ActiveTheme as _, Avatar, Button, ButtonSize, ButtonVariant, Icon, IconName, Label, Side,
    Switch, ToastManager, ToastOptions, ToastType, Tooltip,
};

use crate::app::Root;
use crate::theme::AVATAR_BACKGROUND;

/// Tratador de clique que altera a raiz, para conteúdo de popups (que só têm
/// o `App`).
pub fn on_click(
    root: &Entity<Root>,
    action: impl Fn(&mut Root, &mut Window, &mut Context<Root>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let root = root.clone();
    move |_, window, cx| root.update(cx, |root, cx| action(root, window, cx))
}

/// O mesmo para controles que entregam um valor.
pub fn on_value<T: 'static>(
    root: &Entity<Root>,
    action: impl Fn(&mut Root, T, &mut Context<Root>) + 'static,
) -> impl Fn(T, &mut Window, &mut App) + 'static {
    let root = root.clone();
    move |value, _, cx| {
        root.update(cx, |root, cx| {
            action(root, value, cx);
            cx.notify();
        })
    }
}

pub fn row(gap: f32) -> Div {
    div().flex().items_center().gap(px(gap))
}

pub fn column(gap: f32) -> Div {
    div().flex().flex_col().gap(px(gap))
}

/// Texto secundário pequeno.
pub fn caption(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_size(px(12.))
        .line_height(px(16.))
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

pub fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(14.))
        .line_height(px(20.))
        .font_weight(FontWeight::MEDIUM)
        .child(text.into())
}

/// O que vier depois de uma quebra de linha vira a descrição, que não é cortada.
pub fn toast(kind: ToastType, message: impl Into<SharedString>, cx: &mut App) {
    let message: SharedString = message.into();
    let options = ToastOptions::new().kind(kind);
    let options = match message.split_once('\n') {
        Some((title, detail)) => options
            .title(title.to_owned())
            .description(detail.to_owned()),
        None => options.title(message),
    };
    ToastManager::add(options, cx);
}

/// Mensagem de erro no corpo da tela.
pub fn error_line(text: impl Into<SharedString>, cx: &App) -> Div {
    row(8.)
        .items_start()
        .text_color(cx.theme().destructive_foreground)
        .child(
            div()
                .pt(px(2.))
                .child(Icon::new(IconName::CircleAlert).size(16.)),
        )
        .child(div().flex_1().min_w_0().child(text.into()))
}

/// Avatar da pessoa: a foto ou, sem ela, as iniciais.
pub fn person_avatar(
    name: &str,
    photo: Option<Arc<RenderImage>>,
    size: f32,
    text_size: f32,
) -> Avatar {
    Avatar::new()
        .size(size)
        .fallback(Avatar::initials(name))
        .fallback_background(rgb(AVATAR_BACKGROUND).into())
        .text_size(text_size)
        .when_some(photo, |this, photo| this.image(photo))
}

/// Botão da barra de título: só o ícone, com o mesmo texto na dica e para
/// leitores de tela.
pub fn icon_button(
    id: &'static str,
    label: impl Into<SharedString>,
    icon: impl IntoElement,
    handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Tooltip {
    let label = label.into();
    Tooltip::new(
        (id, 0usize),
        Button::new(id)
            .variant(ButtonVariant::Ghost)
            .size(ButtonSize::IconSm)
            .radius(6.)
            .accessibility_label(label.clone())
            .child(icon)
            .on_click(handler),
    )
    .side(Side::Bottom)
    .content(label)
}

/// Um número pequeno e neutro no canto do ícone.
pub fn with_counter(icon: impl IntoElement, count: Option<String>, cx: &App) -> Div {
    let theme = cx.theme();
    div().relative().child(icon).children(count.map(|count| {
        row(0.)
            .absolute()
            .top(px(-6.))
            .right(px(-7.))
            .justify_center()
            .min_w(px(14.))
            .h(px(14.))
            .px(px(3.))
            .rounded_full()
            .bg(theme.foreground)
            .text_color(theme.background)
            .text_size(px(9.))
            .line_height(px(14.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(count)
    }))
}

/// Barra de nível do microfone.
pub fn level_bar(level: f32, active: bool, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .h(px(4.))
        .w_full()
        .rounded_full()
        .bg(theme.input)
        .when(active, |this| {
            this.child(
                div()
                    .h_full()
                    .w(coss_gpui::kit::relative(level))
                    .rounded_full()
                    .bg(theme.success),
            )
        })
}

/// Linha de configuração: interruptor com título e explicação.
pub fn switch_row(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    checked: bool,
    on_change: impl Fn(bool, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let description = caption(description, cx);
    Switch::new(id)
        .checked(checked)
        .accessibility_label(title)
        .on_change(on_change)
        .label_layout(move |switch, label, _| {
            div()
                .flex()
                .items_start()
                .gap(px(12.))
                .child(switch)
                .child(
                    column(2.)
                        .flex_1()
                        .min_w_0()
                        .child(label.wrap(Label::new(title)))
                        .child(description),
                )
                .into_any_element()
        })
        .into_any_element()
}
