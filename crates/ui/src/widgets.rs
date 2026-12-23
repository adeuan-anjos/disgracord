//! Peças pequenas usadas em mais de uma tela.

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FontWeight, Hsla, IntoElement,
    ParentElement as _, PathBuilder, SharedString, Styled as _, Window, canvas, div, point, px,
};
use coss_gpui::{
    ActiveTheme as _, Avatar, Button, ButtonSize, ButtonVariant, Icon, IconName, Label, Switch,
    ToastManager, ToastOptions, ToastType, Tooltip,
};

use crate::app::Root;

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

pub fn toast(kind: ToastType, message: impl Into<SharedString>, cx: &mut App) {
    ToastManager::add(ToastOptions::new().kind(kind).title(message), cx);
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

/// Avatar com o anel de quem está falando. O espaço do anel é sempre o mesmo.
pub fn speaking_avatar(name: &str, size: f32, speaking: bool, cx: &App) -> Div {
    let ring = if speaking {
        cx.theme().success
    } else {
        coss_gpui::kit::transparent_black()
    };
    div()
        .flex_shrink_0()
        .p(px(1.))
        .rounded_full()
        .border_2()
        .border_color(ring)
        .child(
            Avatar::new()
                .size(size)
                .fallback(Avatar::initials(name))
                .text_size(size * 0.4),
        )
}

/// Ícone riscado: o conjunto do coss-gpui não tem microfone desligado.
pub fn slashed_icon(icon: IconName, size: f32, color: Hsla) -> Div {
    div()
        .relative()
        .size(px(size))
        .flex_shrink_0()
        .child(Icon::new(icon).size(size).color(color))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let inset = bounds.size.width * 0.1;
                    let mut line = PathBuilder::stroke(px(1.75));
                    line.move_to(bounds.origin + point(inset, inset));
                    line.line_to(bounds.bottom_right() - point(inset, inset));
                    if let Ok(path) = line.build() {
                        window.paint_path(path, color);
                    }
                },
            )
            .absolute()
            .inset_0()
            .size_full(),
        )
}

pub fn mic_icon(muted: bool, size: f32, color: Hsla) -> AnyElement {
    if muted {
        slashed_icon(IconName::Mic, size, color).into_any_element()
    } else {
        Icon::new(IconName::Mic)
            .size(size)
            .color(color)
            .into_any_element()
    }
}

pub fn sound_icon(deafened: bool, size: f32, color: Hsla) -> AnyElement {
    let icon = if deafened {
        IconName::VolumeX
    } else {
        IconName::Volume2
    };
    Icon::new(icon).size(size).color(color).into_any_element()
}

/// Botão só com ícone, com o mesmo texto na dica e para leitores de tela.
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
            .size(ButtonSize::Icon)
            .accessibility_label(label.clone())
            .child(icon)
            .on_click(handler),
    )
    .content(label)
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
