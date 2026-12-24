//! O salto no espaço da tela de entrada: estrelas, a arte ao fundo e o clarão.

use std::hash::{BuildHasher as _, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant};

use coss_gpui::kit::prelude::FluentBuilder as _;
use coss_gpui::kit::{
    App, Bounds, Context, Corners, EventEmitter, FillOptions, FillRule, Hsla, IntoElement,
    ParentElement as _, PathBuilder, PathStyle, Pixels, Point, Render, RenderImage, Rgba,
    Styled as _, Subscription, Task, Window, canvas, div, point, px, rgb, size,
};
use coss_gpui::theme::{over, with_alpha};
use image::RgbaImage;

use crate::wallpaper;

/// O auge do clarão, quando aparece o que está do outro lado, e o fim.
const PEAK: Duration = Duration::from_millis(2400);
const END: Duration = Duration::from_millis(3800);
const PEAK_MS: f32 = 2400.;
const CONTENT_IN_MS: f32 = 700.;
const CONTENT_OUT_MS: f32 = 600.;

const WARP: f32 = 3.6;
const CRUISE: f32 = 0.2;
/// A arte fica de fundo para as estrelas.
const ART: f32 = 0.4;
const VEIL: f32 = 0.6;
const GROUND: u32 = 0x141414;
const SKY: u32 = 0x07080b;
const STAR: u32 = 0xecf0f8;

const MIN_STARS: usize = 240;
const MAX_STARS: usize = 1200;
const STARS_PER_MEGAPIXEL: f32 = 600.;
/// Trechos de cada risco: de onde, até onde e o alfa. O último é a cabeça, que
/// só as estrelas fortes têm.
const BANDS: [(f32, f32, f32); 3] = [(0., 0.55, 0.18), (0.55, 0.85, 0.45), (0.85, 1., 0.95)];

const CRUISE_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);
const MAX_STEP: Duration = Duration::from_millis(100);
/// Acima disto por quadro, em média, as estrelas caem pela metade.
const DRAW_BUDGET: Duration = Duration::from_millis(4);
const COST_SAMPLE: u32 = 30;
/// Lado da imagem do clarão, que é esticada.
const FLASH_SIZE: u32 = 256;

fn ease(t: f32, from: f32, to: f32) -> f32 {
    let k = ((t - from) / (to - from)).clamp(0., 1.);
    k * k * (3. - 2. * k)
}

fn mix(a: f32, b: f32, k: f32) -> f32 {
    a + (b - a) * k
}

/// O `ease-out` das opacidades do conteúdo.
fn ease_out(t: f32, duration: f32) -> f32 {
    1. - (1. - (t / duration).clamp(0., 1.)).powi(3)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Enter,
    Cruise,
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    speed: f32,
    stars: f32,
    /// Parte das estrelas em uso.
    share: f32,
    flash: f32,
    art: f32,
    zoom: f32,
    sky: f32,
}

const CRUISING: Frame = Frame {
    speed: CRUISE,
    stars: 1.,
    share: 0.5,
    flash: 0.,
    art: ART,
    zoom: 1.,
    sky: 1.,
};

/// O quadro em `t` ms. A saída parte de `was`, o último desenhado.
fn frame_at(phase: Phase, t: f32, was: &Frame) -> Frame {
    let flash = ease(t, 2050., 2400.) * (1. - ease(t, 2400., 3100.));
    let speed = |from| {
        let warp = mix(from, WARP, ease(t, 200., 1900.));
        mix(warp, CRUISE, ease(t, 2400., 3500.))
    };
    match phase {
        Phase::Enter => Frame {
            speed: speed(0.06),
            stars: ease(t, 0., 500.),
            share: mix(1., 0.5, ease(t, 2400., 3000.)),
            flash,
            art: ART * ease(t, 2300., 3100.),
            zoom: mix(1.18, 1., ease(t, 2200., 3800.)),
            sky: 1.,
        },
        Phase::Cruise => CRUISING,
        Phase::Leave => Frame {
            speed: speed(was.speed),
            stars: mix(was.stars, 1., ease(t, 0., 500.)) * (1. - ease(t, 2700., 3800.)),
            share: mix(was.share, 1., ease(t, 200., 1500.)),
            flash: flash.max(was.flash * (1. - ease(t, 0., 300.))),
            art: was.art * (1. - ease(t, 1900., 2400.)),
            zoom: was.zoom + 0.2 * ease(t, 200., 2400.),
            sky: 1. - ease(t, 2400., 3400.),
        },
    }
}

/// O GPUI multiplica a opacidade em cada camada, e não no grupo. Alfas da arte
/// e do véu que, sobrepostos, dão o grupo com opacidade `opacity`.
fn art_and_veil(opacity: f32) -> (f32, f32) {
    let veil = VEIL * opacity;
    ((1. - VEIL) * opacity / (1. - veil), veil)
}

struct Star {
    x: f32,
    y: f32,
    z: f32,
    strong: bool,
}

struct Stars {
    list: Vec<Star>,
    /// Cai pela metade quando o desenho pesa.
    limit: usize,
    /// Tempo e quantidade de desenhos desde a última conferência.
    cost: (Duration, u32),
    random: u64,
}

impl Stars {
    fn new() -> Self {
        Self {
            list: Vec::new(),
            limit: MAX_STARS,
            cost: (Duration::ZERO, 0),
            random: RandomState::new().hash_one(()) | 1,
        }
    }

    /// De 0 a 1 (xorshift).
    fn random(&mut self) -> f32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random >> 40) as f32 / (1u64 << 24) as f32
    }

    fn star(&mut self, z: f32) -> Star {
        Star {
            x: self.random() * 2. - 1.,
            y: self.random() * 2. - 1.,
            z: z.max(0.02),
            strong: self.random() < 0.4,
        }
    }

    /// Acompanha o tamanho da janela.
    fn fit(&mut self, width: f32, height: f32) {
        let count = (width * height / 1e6 * STARS_PER_MEGAPIXEL).round() as usize;
        let count = count.clamp(MIN_STARS, MAX_STARS).min(self.limit);
        self.list.truncate(count);
        while self.list.len() < count {
            let z = self.random();
            let star = self.star(z);
            self.list.push(star);
        }
    }

    fn used(&self, share: f32) -> usize {
        (self.list.len() as f32 * share).ceil() as usize
    }

    fn advance(&mut self, frame: &Frame, step: Duration, width: f32, height: f32) {
        self.fit(width, height);
        let focus = width.max(height) / 2.;
        let distance = frame.speed * step.as_secs_f32();
        for index in 0..self.used(frame.share) {
            let star = &mut self.list[index];
            star.z -= distance;
            let (x, y) = (star.x / star.z * focus, star.y / star.z * focus);
            if star.z <= 0.02 || x.abs() > width / 2. || y.abs() > height / 2. {
                self.list[index] = self.star(1.);
            }
        }
    }

    /// No máximo seis traçados: três trechos em duas espessuras.
    fn paint(&self, frame: &Frame, area: Bounds<Pixels>, window: &mut Window) {
        let center = area.center();
        let (cx, cy) = (f32::from(center.x), f32::from(center.y));
        let focus = f32::from(area.size.width.max(area.size.height)) / 2.;
        let trail = (frame.speed * 0.12).min(0.6);
        let used = &self.list[..self.used(frame.share)];
        for (band, (from, to, alpha)) in BANDS.into_iter().enumerate() {
            for near in [false, true] {
                let width = if near { 2.2 } else { 1.1 };
                let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
                    fill_rule: FillRule::NonZero,
                }));
                let mut empty = true;
                for star in used {
                    if (star.z < 0.35) != near || (band == 2 && !star.strong) {
                        continue;
                    }
                    let tail = (star.z + trail).min(1.);
                    let at = |k| {
                        let z = mix(tail, star.z, k);
                        (cx + star.x / z * focus, cy + star.y / z * focus)
                    };
                    let [first, rest @ ..] = streak(at(from), at(to), width);
                    path.move_to(first);
                    for corner in rest {
                        path.line_to(corner);
                    }
                    path.close();
                    empty = false;
                }
                if !empty && let Ok(path) = path.build() {
                    window.paint_path(path, with_alpha(rgb(STAR).into(), alpha * frame.stars));
                }
            }
        }
    }

    fn record_cost(&mut self, cost: Duration) {
        self.cost.0 += cost;
        self.cost.1 += 1;
        if self.cost.1 == COST_SAMPLE {
            if self.cost.0 / COST_SAMPLE > DRAW_BUDGET {
                self.limit = (self.list.len() / 2).max(MIN_STARS);
            }
            self.cost = (Duration::ZERO, 0);
        }
    }
}

/// Um traço como retângulo de pontas chanfradas, quase redondas, com meia
/// espessura a mais em cada uma: parado, ele ainda é um ponto visível. Poupa ao
/// `PathBuilder` calcular o contorno.
fn streak(a: (f32, f32), b: (f32, f32), width: f32) -> [Point<Pixels>; 8] {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx.hypot(dy);
    let (dx, dy) = if length < 0.01 {
        (1., 0.)
    } else {
        (dx / length, dy / length)
    };
    let half = width / 2.;
    // Metade do lado de um octógono com esta espessura.
    let side = half * (std::f32::consts::SQRT_2 - 1.);
    let (start, end) = (-side, length.max(0.5) + side);
    let (tail, head) = (-half, length.max(0.5) + half);
    [
        (start, half),
        (end, half),
        (head, side),
        (head, -side),
        (end, -half),
        (start, -half),
        (tail, -side),
        (tail, side),
    ]
    .map(|(along, across)| {
        point(
            px(a.0 + dx * along - dy * across),
            px(a.1 + dy * along + dx * across),
        )
    })
}

/// O degradê do clarão a `k` do raio, com a cor multiplicada pelo alfa, como no
/// navegador.
fn flash_color(k: f32) -> [f32; 4] {
    let stop = |color: [f32; 3], alpha: f32| {
        let [r, g, b] = color.map(|c| c / 255. * alpha);
        [r, g, b, alpha]
    };
    let center = stop([246., 248., 252.], 0.98);
    let middle = stop([212., 219., 232.], 0.75);
    let edge = stop([160., 171., 194.], 0.4);
    let (from, to, k) = if k < 0.4 {
        (center, middle, k / 0.4)
    } else {
        (middle, edge, ((k - 0.4) / 0.6).min(1.))
    };
    std::array::from_fn(|i| mix(from[i], to[i], k))
}

/// Um quadrado cuja meia largura é o raio do degradê.
fn flash_image() -> RgbaImage {
    let half = FLASH_SIZE as f32 / 2.;
    RgbaImage::from_fn(FLASH_SIZE, FLASH_SIZE, |x, y| {
        let distance = (x as f32 + 0.5 - half).hypot(y as f32 + 0.5 - half) / half;
        let [r, g, b, a] = flash_color(distance);
        // O GPUI espera BGRA, com alfa não pré-multiplicado.
        image::Rgba([b / a, g / a, r / a, a].map(|c| (c * 255.).round() as u8))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpEvent {
    /// O auge de um salto: o outro lado aparece.
    Peak,
    /// A saída terminou: já pode ser descartado.
    Left,
}

/// Vive enquanto a tela de entrada estiver à vista, saída inclusa.
pub struct Jump {
    phase: Phase,
    peaked: bool,
    started: Instant,
    /// Último quadro desenhado e quando.
    drawn: Frame,
    drawn_at: Instant,
    /// O último quadro antes da saída, e a opacidade do conteúdo nele.
    was: (Frame, f32),
    stars: Stars,
    flash: Option<Arc<RenderImage>>,
    /// Auge e fim do salto atual, pelo relógio. Trocar cancela os anteriores.
    _clock: Task<()>,
    /// Quando a entidade nasceu, para o giro do spinner não saltar entre etapas.
    born: Instant,
    /// Muda a cada quadro agendado: só o último pedido do cruzeiro vale.
    scheduled: u64,
    /// Na saída, prende o teclado.
    keys: Option<Subscription>,
    _visibility: Subscription,
}

impl EventEmitter<JumpEvent> for Jump {}

impl Jump {
    /// A entrada; com movimento reduzido, já o cruzeiro, parado.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let now = cx.background_executor().now();
        let still = cx.reduce_motion();
        Self {
            phase: if still { Phase::Cruise } else { Phase::Enter },
            peaked: still,
            started: now,
            drawn: CRUISING,
            drawn_at: now,
            was: (CRUISING, 1.),
            stars: Stars::new(),
            flash: (!still).then(|| Arc::new(RenderImage::new([image::Frame::new(flash_image())]))),
            _clock: if still {
                Task::ready(())
            } else {
                Self::clock(cx)
            },
            born: now,
            scheduled: 0,
            keys: None,
            _visibility: cx.observe_window_visibility(window, |this, visibility, _, cx| {
                if visibility.is_visible() {
                    cx.notify();
                } else {
                    this.scheduled += 1;
                }
            }),
        }
    }

    /// Do relógio, e não dos quadros: com a janela escondida eles param, mas o
    /// login segue.
    fn clock(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PEAK).await;
            let _ = this.update(cx, |this, cx| {
                this.peaked = true;
                cx.emit(JumpEvent::Peak);
                cx.notify();
            });
            cx.background_executor().timer(END - PEAK).await;
            let _ = this.update(cx, |this, cx| {
                if this.phase == Phase::Leave {
                    cx.emit(JumpEvent::Left);
                } else {
                    this.phase = Phase::Cruise;
                }
                cx.notify();
            });
        })
    }

    /// A saída, a partir das estrelas que já estavam passando.
    pub fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.was = (self.drawn, self.content_opacity(cx));
        self.phase = Phase::Leave;
        self.peaked = false;
        self.started = cx.background_executor().now();
        self._clock = Self::clock(cx);
        window.blur(cx);
        self.keys = Some(cx.intercept_keystrokes(|event, _, cx| {
            let key = &event.keystroke;
            // Alt+F4 é do Windows.
            if !(key.modifiers.alt && key.key == "f4") {
                cx.stop_propagation();
            }
        }));
        cx.notify();
    }

    pub fn leaving(&self) -> bool {
        self.phase == Phase::Leave
    }

    /// Se a barra de título já é a do aplicativo.
    pub fn arrived(&self) -> bool {
        self.leaving() && self.peaked
    }

    fn elapsed(&self, cx: &App) -> f32 {
        let now = cx.background_executor().now();
        now.saturating_duration_since(self.started).as_secs_f32() * 1000.
    }

    /// A opacidade do conteúdo da entrada.
    pub fn content_opacity(&self, cx: &App) -> f32 {
        match self.phase {
            Phase::Enter if !self.peaked => 0.,
            Phase::Enter => ease_out((self.elapsed(cx) - PEAK_MS).max(0.), CONTENT_IN_MS),
            Phase::Cruise => 1.,
            Phase::Leave => self.was.1 * (1. - ease_out(self.elapsed(cx), CONTENT_OUT_MS)),
        }
    }

    /// Mais ou menos o que está atrás do conteúdo.
    pub fn backdrop(&self) -> Hsla {
        let [r, g, b, a] = flash_color(0.2);
        let flash = Rgba {
            r: r / a,
            g: g / a,
            b: b / a,
            a: a * self.drawn.flash * 0.9,
        };
        over(flash.into(), rgb(0x101115).into())
    }

    /// Uma volta por segundo, no ritmo das estrelas. Parado com movimento
    /// reduzido.
    pub fn turn(&self, cx: &App) -> f32 {
        if cx.reduce_motion() {
            return 0.;
        }
        let now = cx.background_executor().now();
        now.saturating_duration_since(self.born)
            .as_secs_f32()
            .fract()
    }

    /// Solta o teclado e a memória já, sem depender de quando a entidade sai.
    pub fn release(&mut self, window: &mut Window, cx: &mut App) {
        self.keys = None;
        self.stars.list = Vec::new();
        if let Some(flash) = self.flash.take() {
            cx.drop_image(flash, Some(window));
        }
    }

    /// Pede o próximo quadro. Nos saltos, no ritmo do monitor. No cruzeiro,
    /// perto de 60 por segundo, para um monitor rápido não redesenhar a janela à
    /// toa.
    fn schedule(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.scheduled += 1;
        if cx.reduce_motion() || !window.visibility().is_visible() {
            return;
        }
        if self.phase != Phase::Cruise {
            window.request_animation_frame();
            return;
        }
        let refresh = window.refresh_interval(cx).unwrap_or(CRUISE_INTERVAL);
        let due = self.drawn_at + cruise_wait(refresh);
        Self::draw_when_due(self.scheduled, due, window, cx);
    }

    /// Confere a hora a cada atualização do monitor, sem redesenhar até lá. Um
    /// timer do Windows não serve: atrasa até 15,6 ms.
    fn draw_when_due(scheduled: u64, due: Instant, window: &Window, cx: &Context<Self>) {
        // Fraca: um pedido parado com a janela escondida não segura a entidade.
        let this = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = this.update(cx, |this, cx| {
                // Trocado por outro pedido, ou a janela foi escondida.
                if this.scheduled != scheduled {
                    return;
                }
                if window.frame_time(cx) >= due {
                    cx.notify();
                } else {
                    Self::draw_when_due(scheduled, due, window, cx);
                }
            });
        });
    }

    fn paint_stars(&mut self, step: Duration, area: Bounds<Pixels>, window: &mut Window) {
        let start = Instant::now();
        let frame = self.drawn;
        let (width, height) = (f32::from(area.size.width), f32::from(area.size.height));
        self.stars.advance(&frame, step, width, height);
        if frame.stars < 0.01 {
            return;
        }
        self.stars.paint(&frame, area, window);
        self.stars.record_cost(start.elapsed());
    }
}

/// Quanto esperar depois de um quadro do cruzeiro: até meia atualização antes
/// daquela que fica mais perto de 1/60 s.
fn cruise_wait(refresh: Duration) -> Duration {
    let refreshes = (CRUISE_INTERVAL.as_secs_f32() / refresh.as_secs_f32()).round();
    refresh.mul_f32(refreshes.max(1.) - 0.5)
}

impl Render for Jump {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = window.frame_time(cx);
        let step = if cx.reduce_motion() {
            Duration::ZERO
        } else {
            now.saturating_duration_since(self.drawn_at).min(MAX_STEP)
        };
        let t = now.saturating_duration_since(self.started).as_secs_f32() * 1000.;
        let frame = frame_at(self.phase, t, &self.was.0);
        self.drawn = frame;
        self.drawn_at = now;
        self.schedule(window, cx);

        let layer = || div().absolute().inset_0();
        let (art, veil) = art_and_veil(frame.art);
        let this = cx.entity();
        layer()
            .overflow_hidden()
            .child(layer().bg(with_alpha(rgb(SKY).into(), frame.sky)))
            .when(frame.art > 0., |root| {
                root.child(
                    layer().opacity(art).child(
                        canvas(
                            |_, _, _| {},
                            move |area, (), window, _| {
                                wallpaper::paint_centered(area, frame.zoom, window);
                            },
                        )
                        .size_full(),
                    ),
                )
                .child(layer().bg(with_alpha(rgb(GROUND).into(), veil)))
            })
            .child(
                canvas(
                    |_, _, _| {},
                    move |area, (), window, cx| {
                        this.update(cx, |this, _| this.paint_stars(step, area, window));
                    },
                )
                .absolute()
                .inset_0()
                .size_full(),
            )
            .when_some(
                self.flash.clone().filter(|_| frame.flash > 0.),
                |root, image| {
                    root.child(
                        layer().opacity(frame.flash * 0.9).child(
                            canvas(
                                |_, _, _| {},
                                move |area, (), window, _| paint_flash(area, image, window),
                            )
                            .size_full(),
                        ),
                    )
                },
            )
    }
}

/// O círculo do degradê vai até os cantos da janela.
fn paint_flash(area: Bounds<Pixels>, image: Arc<RenderImage>, window: &mut Window) {
    let diagonal = f32::from(area.size.width).hypot(area.size.height.into());
    let square = Bounds::centered_at(area.center(), size(px(diagonal), px(diagonal)));
    // Só falha se a textura não couber na placa de vídeo: fica sem clarão.
    let _ = window.paint_image(square, square, Corners::default(), image, 0, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    const T_END: f32 = 3800.;

    fn close(a: Frame, b: Frame) -> bool {
        let values = |f: Frame| [f.speed, f.stars, f.share, f.flash, f.art, f.zoom, f.sky];
        (values(a).iter().zip(values(b))).all(|(a, b)| (a - b).abs() < 1e-4)
    }

    #[test]
    fn the_entrance_peaks_in_the_flash_and_ends_in_the_cruise() {
        let at = |t| frame_at(Phase::Enter, t, &CRUISING);
        let start = at(0.);
        assert_eq!((start.stars, start.art, start.flash), (0., 0., 0.));
        assert_eq!((start.speed, start.share, start.sky), (0.06, 1., 1.));
        let peak = at(PEAK_MS);
        assert_eq!((peak.flash, peak.speed), (1., WARP));
        assert!(peak.art < 0.1);
        assert!(close(at(T_END), CRUISING));
    }

    #[test]
    fn the_exit_starts_at_the_cruise_and_uncovers_the_app() {
        let at = |t| frame_at(Phase::Leave, t, &CRUISING);
        assert_eq!(at(0.), CRUISING);
        let peak = at(PEAK_MS);
        assert_eq!((peak.flash, peak.speed, peak.share), (1., WARP, 1.));
        assert_eq!((peak.art, peak.sky, peak.stars), (0., 1., 1.));
        assert!((peak.zoom - 1.2).abs() < 1e-4);
        let end = at(T_END);
        assert_eq!((end.stars, end.sky, end.flash, end.art), (0., 0., 0., 0.));
        // Uma entrada interrompida também não dá tranco.
        let was = frame_at(Phase::Enter, 2700., &CRUISING);
        assert!(close(frame_at(Phase::Leave, 0., &was), was));
    }

    #[test]
    fn art_and_veil_add_up_to_a_group() {
        let (art, veil) = art_and_veil(ART);
        // O que resta do céu, e a parte da arte.
        assert!(((1. - art) * (1. - veil) - (1. - ART)).abs() < 1e-5);
        assert!((art * (1. - veil) - ART * (1. - VEIL)).abs() < 1e-5);
    }

    #[test]
    fn the_cruise_stays_near_sixty_frames_on_any_monitor() {
        for (hertz, expected) in [
            (60., 60.),
            (75., 75.),
            (120., 60.),
            (144., 72.),
            (240., 60.),
        ] {
            let refresh = Duration::from_secs_f32(1. / hertz);
            // O quadro sai na primeira atualização depois da espera.
            let refreshes = (cruise_wait(refresh).as_secs_f32() * hertz).ceil();
            assert_eq!(hertz / refreshes, expected);
        }
    }

    #[test]
    fn stars_follow_the_window_and_stay_inside_it() {
        let mut stars = Stars::new();
        for (width, height, count) in [(720., 480., 240), (1000., 1000., 600), (3840., 2160., 1200)]
        {
            for _ in 0..200 {
                stars.advance(&CRUISING, Duration::from_millis(16), width, height);
            }
            assert_eq!(stars.list.len(), count);
            let focus = f32::max(width, height) / 2.;
            for star in &stars.list[..stars.used(CRUISING.share)] {
                assert!((star.x / star.z * focus).abs() <= width / 2. || star.z == 1.);
            }
        }
        // Pesado: metade, e não volta a crescer.
        for _ in 0..COST_SAMPLE {
            stars.record_cost(DRAW_BUDGET * 2);
        }
        stars.fit(3840., 2160.);
        assert_eq!(stars.list.len(), 600);
    }

    #[test]
    fn a_still_star_is_still_a_visible_dot() {
        let [top, _, head, _, _, bottom, tail, _] = streak((10., 10.), (10., 10.), 1.1);
        assert!(head.x - tail.x >= px(1.1) && top.y - bottom.y >= px(1.09));
    }

    #[test]
    fn the_flash_fades_to_the_corners() {
        let image = flash_image();
        let [b, _, r, a] = image.get_pixel(FLASH_SIZE / 2, FLASH_SIZE / 2).0;
        assert!(b > r && a >= 248);
        assert_eq!(image.get_pixel(0, 0).0, [194, 171, 160, 102]);
    }

    /// Só o quadro na hora redesenha, há um pedido por vez e, escondida, nenhum.
    #[gpui::test]
    fn the_cruise_draws_only_when_due(cx: &mut gpui::TestAppContext) {
        let (jump, cx) = cx.add_window_view(Jump::new);
        cx.executor().advance_clock(END);
        cx.run_until_parked();
        let drawn_at = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            jump.read_with(cx, |jump, _| (jump.phase, jump.drawn_at))
        };
        // Os pedidos da entrada, e o que eles substituíram, acabam aqui.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        let (phase, first) = drawn_at(cx);
        assert_eq!(phase, Phase::Cruise);
        let refresh = cx.update(|window, cx| window.refresh_interval(cx));
        let wait = cruise_wait(refresh.unwrap_or(CRUISE_INTERVAL));

        cx.executor().advance_clock(wait / 2);
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 1);
        assert_eq!(drawn_at(cx).1, first);
        cx.executor().advance_clock(wait);
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 1);
        let (_, second) = drawn_at(cx);
        assert!(second > first);

        let window = cx.update(|window, _| window.window_handle());
        cx.simulate_window_visibility_change(window, gpui::WindowVisibility::Hidden);
        cx.executor().advance_clock(wait * 2);
        cx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(drawn_at(cx).1, second);
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
        cx.simulate_window_visibility_change(window, gpui::WindowVisibility::Visible);
        assert!(drawn_at(cx).1 > second);
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 1);
    }
}
