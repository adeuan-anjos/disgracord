#![windows_subsystem = "windows"]
//! `disgracord.exe`: a janela. Só desenha o estado que o daemon envia pelo
//! Named Pipe; rede, áudio e credenciais ficam nele.

mod admin;
mod app;
mod brand;
mod chat;
mod clipboard;
mod icons;
mod ipc;
mod jump;
mod lifecycle;
mod memory;
mod model;
mod onboarding;
mod photos;
mod profile;
mod screen;
mod settings;
mod sidebar;
mod stage;
mod store;
mod suggestion;
mod theme;
mod wallpaper;
mod widgets;

use std::time::Duration;

use coss_gpui::kit::{
    App, AppContext as _, Bounds, QuitMode, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};

use disgracord_protocol::ipc::APP_ID;

use crate::app::Root;
use crate::ipc::Daemon;

const TITLE: &str = "Disgraçord";
/// Quanto o daemon tem para ler os últimos comandos antes de a janela sair.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// `--profile <nome>`: pipe e dados separados, como no daemon (testes).
fn profile_from_args() -> Option<String> {
    let mut args = std::env::args().skip(1);
    args.find(|arg| arg == "--profile")?;
    args.next()
}

fn main() -> anyhow::Result<()> {
    memory::init();
    let profile = profile_from_args();
    let mut instance = "disgracord-ui".to_owned();
    let mut title = TITLE.to_owned();
    if let Some(profile) = &profile {
        instance = format!("{instance}-{profile}");
        title = format!("{title} ({profile})");
    }
    if !lifecycle::claim_single_instance(&instance, &title) {
        return Ok(());
    }
    let (daemon, links) = Daemon::start(profile)?;

    coss_gpui::kit::application().run(move |cx: &mut App| {
        // Quem encerra é o `on_window_closed`, depois de o daemon ler o estado.
        cx.set_quit_mode(QuitMode::Explicit);
        // Antes da janela: é o que a liga ao atalho e aos avisos do daemon.
        cx.set_app_identity(APP_ID, TITLE);
        coss_gpui::init(cx);
        theme::init(cx);
        cx.background_spawn(async { clipboard::clean_temporary() })
            .detach();
        cx.background_spawn(async { wallpaper::preload() }).detach();

        let last = daemon.clone();
        cx.on_window_closed(move |cx, _| {
            if !cx.windows().is_empty() {
                return;
            }
            let flushed = last.flush();
            let (done, finished) = async_channel::bounded::<()>(1);
            let late = done.clone();
            cx.spawn(async move |_| {
                flushed.await;
                let _ = done.try_send(());
            })
            .detach();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(FLUSH_TIMEOUT).await;
                let _ = late.try_send(());
            })
            .detach();
            cx.spawn(async move |cx| {
                let _ = finished.recv().await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        })
        .detach();

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1080.), px(720.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_min_size: Some(size(px(720.), px(480.))),
            // Sem o limite de quadros das janelas sem foco: o Windows rola a
            // janela sob o mouse mesmo assim. Parada, ela não desenha.
            inactive_frame_interval: None,
            ..Default::default()
        };
        let opened = coss_gpui::kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Root::new(daemon, links, window, cx))
        });
        cx.spawn(async move |cx| {
            let opened = opened.await;
            cx.update(|cx| match opened {
                Ok(_) => cx.activate(true),
                Err(error) => {
                    eprintln!("não foi possível abrir a janela: {error:#}");
                    cx.quit();
                }
            });
        })
        .detach();
    });
    Ok(())
}
